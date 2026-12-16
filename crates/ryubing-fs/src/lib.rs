#![forbid(unsafe_code)]

//! ryubing-fs — private, deterministic, in-memory guest filesystem.
//!
//! Reference: AOE-234/metal-backend, Smash Couch 59.0.0,
//! Ryujinx.HLE/HOS/Services/Fs/FileSystemProxy/{IFileSystem,IFile,
//! IDirectory}.cs and Fs/ResultCode.cs.
//!
//! Copyright (c) Ryujinx Team and Contributors
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in
//! all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
//! THE SOFTWARE.
//!
//! The reference forwards operations to LibHac. This crate supplies a bounded
//! local provider. Its validation, locking, ordering, quotas and persistence
//! record format are local policy. No IPC, host paths, clocks or persistence.
//!
//! Paths are canonical, rooted, case-sensitive ASCII guest names. The root
//! always exists and counts toward the node quota. File contents alone count
//! toward the data quota. Handles are scoped to their originating instance.
//!
//! Export produces owned records in lexical path order. A large file occupies
//! several consecutive records. Each record transfers at most MAX_IO data
//! bytes. Collect them into a caller-owned Vec<Record> for round trips.
//! Import validates the complete stream before returning a new filesystem.
//! The implicit root is omitted. Handles and dirty state are never serialized.
//!
//! No filesystem, snapshot, handle table or content record implements Debug.

pub mod snapshot;

use std::collections::BTreeMap;
use std::sync::Arc;

pub const MAX_DATA: usize = 32 * 1024 * 1024;
pub const MAX_NODES: usize = 4096;
pub const MAX_HANDLES: usize = 256;
pub const MAX_IO: usize = 1024 * 1024;

/// Fixed path buffer size documented by IFileSystem.cs.
pub const PATH_BYTES: usize = 0x301;
pub const MAX_PATH: usize = PATH_BYTES - 1;

/// Stricter local component limit.
pub const MAX_NAME: usize = 255;

/// Bounds the aggregate number of retained directory snapshot entries.
pub const MAX_SNAPSHOT_ENTRIES: usize = 65_536;

/// A minimal stream has one record per non-root node, plus continuations.
pub const MAX_RECORDS: usize = MAX_NODES - 1 + MAX_DATA / MAX_IO;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidInput,
    NotFound,
    AlreadyExists,
    InUse,
    NotFile,
    NotDirectory,
    NotEmpty,
    PermissionDenied,
    BadHandle,
    NoSpace,
    TooManyNodes,
    TooManyHandles,
    SnapshotLimit,
    TransferTooLarge,
    InvalidRecord,
    Unsupported,
}

impl Error {
    /// Only mappings explicitly present in the ResultCode.cs.
    /// Other provider errors require a decision by the IPC adapter.
    pub const fn known_guest_code(self) -> Option<u32> {
        match self {
            Self::NotFound => Some((1 << 9) | 2),
            Self::AlreadyExists => Some((2 << 9) | 2),
            Self::InUse => Some((7 << 9) | 2),
            Self::InvalidInput => Some((6001 << 9) | 2),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryType {
    File,
    Directory,
}

/// Semantic modes. Raw LibHac bit assignments are absent from the extract.
/// Append grants permission to extend a positional write beyond EOF.
/// It does not silently replace the offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    Read,
    Write,
    ReadWrite,
    WriteAppend,
    ReadWriteAppend,
}

impl FileMode {
    fn readable(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite | Self::ReadWriteAppend)
    }

    fn writable(self) -> bool {
        !matches!(self, Self::Read)
    }

    fn extend(self) -> bool {
        matches!(self, Self::WriteAppend | Self::ReadWriteAppend)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectoryFilter {
    Files,
    Directories,
    All,
}

impl DirectoryFilter {
    fn accepts(self, kind: EntryType) -> bool {
        matches!(
            (self, kind),
            (Self::All, _)
                | (Self::Files, EntryType::File)
                | (Self::Directories, EntryType::Directory)
        )
    }
}

/// Semantic record, with no claimed binary representation.
#[derive(Clone, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub is_directory: bool,
    pub size: u64,
}

/// Caller-owned persistence records. No raw structs, metadata blobs or serde.
/// A nonempty file uses full MAX_IO chunks except for its final chunk.
/// An empty file uses exactly one empty chunk at offset zero.
#[derive(Clone, PartialEq, Eq)]
pub enum Record {
    Directory {
        path: String,
    },
    File {
        path: String,
        size: u64,
        offset: u64,
        data: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DirectoryId(u64);

enum Node {
    Directory,
    File(Vec<u8>),
}

impl Node {
    fn kind(&self) -> EntryType {
        match self {
            Self::Directory => EntryType::Directory,
            Self::File(_) => EntryType::File,
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Directory => 0,
            Self::File(data) => data.len(),
        }
    }
}

struct OpenFile {
    path: String,
    mode: FileMode,
}

struct SnapshotEntry {
    name: Arc<str>,
    is_directory: bool,
    size: u64,
}

struct OpenDirectory {
    path: String,
    entries: Vec<SnapshotEntry>,
    cursor: usize,
}

pub struct FileSystem {
    nodes: BTreeMap<String, Node>,
    files: BTreeMap<FileId, OpenFile>,
    directories: BTreeMap<DirectoryId, OpenDirectory>,
    next_id: u64,
    used: usize,
    snapshot_entries: usize,
    dirty: bool,
}

fn valid_component(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_NAME
        || name == "."
        || name == ".."
        || name.ends_with('.')
        || name.starts_with(' ')
        || name.ends_with(' ')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b' '))
    {
        return false;
    }

    // Reject common device-name aliases even when followed by an extension.
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|s| stem.eq_ignore_ascii_case(s))
    {
        return false;
    }
    let bytes = stem.as_bytes();
    if bytes.len() == 4
        && (stem[..3].eq_ignore_ascii_case("COM") || stem[..3].eq_ignore_ascii_case("LPT"))
        && matches!(bytes[3], b'1'..=b'9')
    {
        return false;
    }
    true
}

/// Validate without normalization, component collapse or host interpretation.
pub fn validate_path(path: &str) -> Result<()> {
    if path == "/" {
        return Ok(());
    }
    if path.len() > MAX_PATH || !path.starts_with('/') || !path[1..].split('/').all(valid_component)
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

/// Strict local decoding policy for the documented fixed-size guest buffer.
/// Require a NUL terminator and reject hidden nonzero suffixes.
pub fn decode_path(bytes: &[u8; PATH_BYTES]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or(Error::InvalidInput)?;
    if bytes[end..].iter().any(|&b| b != 0) {
        return Err(Error::InvalidInput);
    }
    let path = std::str::from_utf8(&bytes[..end]).map_err(|_| Error::InvalidInput)?;
    validate_path(path)?;
    Ok(path)
}

pub fn encode_path(path: &str) -> Result<[u8; PATH_BYTES]> {
    validate_path(path)?;
    let mut out = [0; PATH_BYTES];
    out[..path.len()].copy_from_slice(path.as_bytes());
    Ok(out)
}

fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((prefix, _)) => prefix,
    }
}

fn below(path: &str, base: &str) -> bool {
    path != base && (base == "/" || path.strip_prefix(base).is_some_and(|s| s.starts_with('/')))
}

fn in_tree(path: &str, base: &str) -> bool {
    path == base || below(path, base)
}

fn checked_size(size: i64) -> Result<usize> {
    if size < 0 {
        return Err(Error::InvalidInput);
    }
    if size > MAX_DATA as i64 {
        return Err(Error::NoSpace);
    }
    Ok(size as usize)
}

fn checked_io(offset: i64, size: i64) -> Result<(u64, usize)> {
    if offset < 0 || size < 0 || offset.checked_add(size).is_none() {
        return Err(Error::InvalidInput);
    }
    if size > MAX_IO as i64 {
        return Err(Error::TransferTooLarge);
    }
    Ok((offset as u64, size as usize))
}

/// The extract does not define any nonzero create/read/write options.
fn plain_option(option: u32) -> Result<()> {
    if option == 0 {
        Ok(())
    } else {
        Err(Error::Unsupported)
    }
}

impl Default for FileSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSystem {
    pub fn new() -> Self {
        Self {
            nodes: BTreeMap::from([("/".into(), Node::Directory)]),
            files: BTreeMap::new(),
            directories: BTreeMap::new(),
            next_id: 1,
            used: 0,
            snapshot_entries: 0,
            dirty: false,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Local checkpoint acknowledgement. No external persistence occurs.
    pub fn commit(&mut self) {
        self.dirty = false;
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn handle_count(&self) -> usize {
        self.files.len() + self.directories.len()
    }

    pub fn entry_type(&self, path: &str) -> Result<EntryType> {
        validate_path(path)?;
        self.nodes.get(path).map(Node::kind).ok_or(Error::NotFound)
    }

    pub fn total_space(&self, path: &str) -> Result<u64> {
        self.entry_type(path)?;
        Ok(MAX_DATA as u64)
    }

    pub fn free_space(&self, path: &str) -> Result<u64> {
        self.entry_type(path)?;
        Ok((MAX_DATA - self.used) as u64)
    }

    fn require(&self, path: &str, expected: EntryType) -> Result<()> {
        if self.entry_type(path)? != expected {
            return Err(match expected {
                EntryType::Directory => Error::NotDirectory,
                EntryType::File => Error::NotFile,
            });
        }
        Ok(())
    }

    fn vacant(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        if self.nodes.contains_key(path) {
            return Err(Error::AlreadyExists);
        }
        self.require(parent(path), EntryType::Directory)
    }

    fn check_create(&self, path: &str, size: usize) -> Result<()> {
        self.vacant(path)?;
        if self.nodes.len() >= MAX_NODES {
            return Err(Error::TooManyNodes);
        }
        if size > MAX_DATA - self.used {
            return Err(Error::NoSpace);
        }
        Ok(())
    }

    pub fn create_directory(&mut self, path: &str) -> Result<()> {
        self.check_create(path, 0)?;
        self.nodes.insert(path.into(), Node::Directory);
        self.dirty = true;
        Ok(())
    }

    pub fn create_file(&mut self, path: &str, size: i64, option: u32) -> Result<()> {
        plain_option(option)?;
        let size = checked_size(size)?;
        self.check_create(path, size)?;
        self.nodes.insert(path.into(), Node::File(vec![0; size]));
        self.used += size;
        self.dirty = true;
        Ok(())
    }

    fn busy(&self, path: &str, include_self: bool) -> bool {
        let affected = |p: &str| below(p, path) || (include_self && p == path);
        self.files.values().any(|f| affected(&f.path))
            || self.directories.values().any(|d| affected(&d.path))
    }

    pub fn delete_file(&mut self, path: &str) -> Result<()> {
        self.require(path, EntryType::File)?;
        if self.busy(path, true) {
            return Err(Error::InUse);
        }
        let removed = self.nodes.remove(path).ok_or(Error::NotFound)?;
        self.used -= removed.size();
        self.dirty = true;
        Ok(())
    }

    pub fn delete_directory(&mut self, path: &str) -> Result<()> {
        self.require(path, EntryType::Directory)?;
        if path == "/" {
            return Err(Error::InvalidInput);
        }
        if self.busy(path, true) {
            return Err(Error::InUse);
        }
        if self.nodes.keys().any(|p| below(p, path)) {
            return Err(Error::NotEmpty);
        }
        self.nodes.remove(path);
        self.dirty = true;
        Ok(())
    }

    pub fn delete_directory_recursively(&mut self, path: &str) -> Result<()> {
        self.remove_tree(path, true)
    }

    pub fn clean_directory_recursively(&mut self, path: &str) -> Result<()> {
        self.remove_tree(path, false)
    }

    fn remove_tree(&mut self, path: &str, include_self: bool) -> Result<()> {
        self.require(path, EntryType::Directory)?;
        if include_self && path == "/" {
            return Err(Error::InvalidInput);
        }
        if self.busy(path, include_self) {
            return Err(Error::InUse);
        }

        let before = self.nodes.len();
        let mut released = 0;
        self.nodes.retain(|p, node| {
            let remove = below(p, path) || (include_self && p == path);
            if remove {
                released += node.size();
            }
            !remove
        });
        self.used -= released;
        self.dirty |= self.nodes.len() != before;
        Ok(())
    }

    pub fn rename_file(&mut self, old: &str, new: &str) -> Result<()> {
        self.rename(old, new, EntryType::File)
    }

    pub fn rename_directory(&mut self, old: &str, new: &str) -> Result<()> {
        self.rename(old, new, EntryType::Directory)
    }

    fn rename(&mut self, old: &str, new: &str, kind: EntryType) -> Result<()> {
        self.require(old, kind)?;
        validate_path(new)?;
        if old == "/" || new == "/" || old == new || below(new, old) {
            return Err(Error::InvalidInput);
        }
        self.vacant(new)?;
        if self.busy(old, true) {
            return Err(Error::InUse);
        }

        // Validate every descendant before moving even the first node.
        let mut moves = Vec::new();
        for source in self.nodes.keys().filter(|p| in_tree(p, old)) {
            let suffix = &source[old.len()..];
            if new.len() + suffix.len() > MAX_PATH {
                return Err(Error::InvalidInput);
            }
            let destination = format!("{new}{suffix}");
            if self.nodes.contains_key(&destination) {
                return Err(Error::AlreadyExists);
            }
            moves.push((source.clone(), destination));
        }

        // The source and destination trees are disjoint by construction.
        for (source, destination) in moves {
            if let Some(node) = self.nodes.remove(&source) {
                self.nodes.insert(destination, node);
            }
        }
        self.dirty = true;
        Ok(())
    }

    fn allocate_id(&mut self) -> Result<u64> {
        if self.handle_count() >= MAX_HANDLES {
            return Err(Error::TooManyHandles);
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(Error::TooManyHandles)?;
        Ok(id)
    }

    pub fn open_file(&mut self, path: &str, mode: FileMode) -> Result<FileId> {
        self.require(path, EntryType::File)?;
        let id = FileId(self.allocate_id()?);
        self.files.insert(
            id,
            OpenFile {
                path: path.into(),
                mode,
            },
        );
        Ok(id)
    }

    pub fn close_file(&mut self, id: FileId) -> Result<()> {
        self.files.remove(&id).map(|_| ()).ok_or(Error::BadHandle)
    }

    fn file(&self, id: FileId) -> Result<(&OpenFile, &[u8])> {
        let handle = self.files.get(&id).ok_or(Error::BadHandle)?;
        match self.nodes.get(&handle.path) {
            Some(Node::File(data)) => Ok((handle, data)),
            _ => Err(Error::BadHandle),
        }
    }

    pub fn get_size(&self, id: FileId) -> Result<u64> {
        Ok(self.file(id)?.1.len() as u64)
    }

    /// A validated in-memory flush leaves the filesystem dirty.
    pub fn flush(&self, id: FileId) -> Result<()> {
        self.file(id)?;
        Ok(())
    }

    /// Positional reads return a short result at EOF.
    pub fn read(&self, id: FileId, offset: i64, size: i64, option: u32) -> Result<Vec<u8>> {
        plain_option(option)?;
        let (offset, size) = checked_io(offset, size)?;
        let (handle, data) = self.file(id)?;
        if !handle.mode.readable() {
            return Err(Error::PermissionDenied);
        }
        if offset >= data.len() as u64 {
            return Ok(Vec::new());
        }
        let start = offset as usize;
        let count = size.min(data.len() - start);
        Ok(data[start..start + count].to_vec())
    }

    /// The input slice is the exact requested write payload.
    /// The adapter must validate any separate IPC size against its buffer.
    pub fn write(&mut self, id: FileId, offset: i64, data: &[u8], option: u32) -> Result<()> {
        plain_option(option)?;
        if data.len() > MAX_IO {
            return Err(Error::TransferTooLarge);
        }
        let (offset, len) = checked_io(offset, data.len() as i64)?;
        let (handle, contents) = self.file(id)?;
        if !handle.mode.writable() {
            return Err(Error::PermissionDenied);
        }
        if len == 0 {
            return Ok(());
        }
        let old = contents.len();
        let end = offset + len as u64;
        if end > old as u64 && !handle.mode.extend() {
            return Err(Error::PermissionDenied);
        }
        if end > MAX_DATA as u64 {
            return Err(Error::NoSpace);
        }
        let end = end as usize;
        let growth = end.saturating_sub(old);
        if growth > MAX_DATA - self.used {
            return Err(Error::NoSpace);
        }

        let path = handle.path.clone();
        let Some(Node::File(contents)) = self.nodes.get_mut(&path) else {
            return Err(Error::BadHandle);
        };
        if growth != 0 {
            contents.reserve_exact(growth);
            contents.resize(end, 0);
        }
        contents[offset as usize..end].copy_from_slice(data);
        self.used += growth;
        self.dirty = true;
        Ok(())
    }

    /// Explicit resizing requires write permission. Growth is zero-filled.
    pub fn set_size(&mut self, id: FileId, size: i64) -> Result<()> {
        let size = checked_size(size)?;
        let (handle, contents) = self.file(id)?;
        if !handle.mode.writable() {
            return Err(Error::PermissionDenied);
        }
        let old = contents.len();
        if old == size {
            return Ok(());
        }
        if size.saturating_sub(old) > MAX_DATA - self.used {
            return Err(Error::NoSpace);
        }
        let path = handle.path.clone();
        let Some(Node::File(contents)) = self.nodes.get_mut(&path) else {
            return Err(Error::BadHandle);
        };
        if size > old {
            contents.reserve_exact(size - old);
        }
        contents.resize(size, 0);
        if size < old {
            contents.shrink_to_fit();
        }
        self.used = self.used - old + size;
        self.dirty = true;
        Ok(())
    }

    /// Snapshots contain immediate children in ascending guest-name order.
    /// A snapshot holds its directory open but does not lock its children.
    pub fn open_directory(&mut self, path: &str, filter: DirectoryFilter) -> Result<DirectoryId> {
        self.require(path, EntryType::Directory)?;
        if self.handle_count() >= MAX_HANDLES {
            return Err(Error::TooManyHandles);
        }
        let mut entries = Vec::new();
        for (child, node) in &self.nodes {
            if child == "/" || parent(child) != path || !filter.accepts(node.kind()) {
                continue;
            }
            if entries.len() >= MAX_SNAPSHOT_ENTRIES - self.snapshot_entries {
                return Err(Error::SnapshotLimit);
            }
            let name = child.rsplit('/').next().unwrap_or_default();
            entries.push(SnapshotEntry {
                name: Arc::from(name),
                is_directory: node.kind() == EntryType::Directory,
                size: node.size() as u64,
            });
        }
        let id = DirectoryId(self.allocate_id()?);
        self.snapshot_entries += entries.len();
        self.directories.insert(
            id,
            OpenDirectory {
                path: path.into(),
                entries,
                cursor: 0,
            },
        );
        Ok(id)
    }

    pub fn close_directory(&mut self, id: DirectoryId) -> Result<()> {
        let directory = self.directories.remove(&id).ok_or(Error::BadHandle)?;
        self.snapshot_entries -= directory.entries.len();
        Ok(())
    }

    pub fn entry_count(&self, id: DirectoryId) -> Result<u64> {
        let directory = self.directories.get(&id).ok_or(Error::BadHandle)?;
        Ok(directory.entries.len() as u64)
    }

    pub fn remaining(&self, id: DirectoryId) -> Result<u64> {
        let directory = self.directories.get(&id).ok_or(Error::BadHandle)?;
        Ok((directory.entries.len() - directory.cursor) as u64)
    }

    /// Local transfer accounting charges name bytes plus one flag and u64.
    /// This is a quota calculation, not a guest binary layout.
    pub fn read_directory(&mut self, id: DirectoryId, count: i64) -> Result<Vec<DirectoryEntry>> {
        if count < 0 {
            return Err(Error::InvalidInput);
        }
        if count > MAX_NODES as i64 {
            return Err(Error::TransferTooLarge);
        }
        let directory = self.directories.get_mut(&id).ok_or(Error::BadHandle)?;
        let start = directory.cursor;
        let end = (start + count as usize).min(directory.entries.len());
        let mut bytes = 0;
        let mut out = Vec::new();
        for entry in &directory.entries[start..end] {
            let cost = entry.name.len() + 9;
            if cost > MAX_IO - bytes {
                break;
            }
            bytes += cost;
            out.push(DirectoryEntry {
                name: entry.name.to_string(),
                is_directory: entry.is_directory,
                size: entry.size,
            });
        }
        directory.cursor += out.len();
        Ok(out)
    }

    /// The reference requires a provider timestamp. None exists here.
    pub fn file_timestamp_raw(&self, path: &str) -> Result<[u8; 0x20]> {
        self.entry_type(path)?;
        Err(Error::Unsupported)
    }

    /// The extract does not specify FileSystemAttribute's fields or size.
    pub fn filesystem_attribute(&self) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Each iterator step returns one owned, bounded transfer.
    /// The immutable borrow prevents changes during export.
    pub fn export(&self) -> impl Iterator<Item = Record> + '_ {
        self.nodes
            .iter()
            .filter(|(path, _)| path.as_str() != "/")
            .flat_map(|(path, node)| {
                let mut offset = 0;
                let mut finished = false;
                std::iter::from_fn(move || {
                    if finished {
                        return None;
                    }
                    match node {
                        Node::Directory => {
                            finished = true;
                            Some(Record::Directory { path: path.clone() })
                        }
                        Node::File(data) => {
                            let end = (offset + MAX_IO).min(data.len());
                            let record = Record::File {
                                path: path.clone(),
                                size: data.len() as u64,
                                offset: offset as u64,
                                data: data[offset..end].to_vec(),
                            };
                            offset = end;
                            finished = end == data.len();
                            Some(record)
                        }
                    }
                })
            })
    }

    /// Consume a caller-owned vector without retaining its allocations.
    /// Validation failure discards the private construction in progress.
    pub fn import(records: Vec<Record>) -> Result<Self> {
        if records.len() > MAX_RECORDS {
            return Err(Error::InvalidRecord);
        }
        let mut builder = Import::new();
        for record in records {
            builder.push(record)?;
        }
        builder.finish()
    }
}

/// Streaming alternative for callers enforcing one record per transfer.
/// Failed pushes leave the builder unchanged. Only finish exposes the tree.
pub struct Import {
    fs: FileSystem,
    last: String,
    pending: Option<(usize, usize)>,
    count: usize,
}

impl Default for Import {
    fn default() -> Self {
        Self::new()
    }
}

impl Import {
    pub fn new() -> Self {
        Self {
            fs: FileSystem::new(),
            last: String::new(),
            pending: None,
            count: 0,
        }
    }

    pub fn push(&mut self, record: Record) -> Result<()> {
        if self.count >= MAX_RECORDS {
            return Err(Error::InvalidRecord);
        }
        let path = match &record {
            Record::Directory { path } | Record::File { path, .. } => path.as_str(),
        };
        validate_path(path)?;
        if path == "/" {
            return Err(Error::InvalidRecord);
        }

        if self.pending.is_none() && path <= self.last.as_str() {
            return Err(Error::InvalidRecord);
        }

        match &record {
            Record::Directory { .. } => {
                if self.pending.is_some() {
                    return Err(Error::InvalidRecord);
                }
                self.fs.create_directory(path)?;
                self.last = path.into();
            }
            Record::File {
                size, offset, data, ..
            } => {
                if data.len() > MAX_IO {
                    return Err(Error::TransferTooLarge);
                }
                if *size > MAX_DATA as u64 || *offset > *size {
                    return Err(Error::InvalidRecord);
                }
                let total = *size as usize;
                let start = *offset as usize;
                let expected = (total - start).min(MAX_IO);
                if expected != data.len() || (total != 0 && start == total) {
                    return Err(Error::InvalidRecord);
                }
                let end = start + expected;

                match self.pending {
                    Some((declared, next)) => {
                        if path != self.last || total != declared || start != next {
                            return Err(Error::InvalidRecord);
                        }
                        let Some(Node::File(bytes)) = self.fs.nodes.get_mut(path) else {
                            return Err(Error::InvalidRecord);
                        };
                        bytes.extend_from_slice(data);
                        self.fs.used += expected;
                    }
                    None => {
                        if start != 0 {
                            return Err(Error::InvalidRecord);
                        }
                        // Reserve the entire logical quota before accepting
                        // a first chunk. No other node can interleave chunks.
                        self.fs.check_create(path, total)?;
                        let mut bytes = Vec::with_capacity(total);
                        bytes.extend_from_slice(data);
                        self.fs.nodes.insert(path.into(), Node::File(bytes));
                        self.fs.used += expected;
                        self.last = path.into();
                    }
                }
                self.pending = (end < total).then_some((total, end));
            }
        }
        self.count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<FileSystem> {
        if self.pending.is_some() {
            return Err(Error::InvalidRecord);
        }
        self.fs.dirty = false;
        Ok(self.fs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_guest_codes() {
        let encoded = encode_path("/dir/file").unwrap();
        assert_eq!(encoded.len(), 769);
        assert_eq!(&encoded[..10], b"/dir/file\0");
        assert_eq!(decode_path(&encoded), Ok("/dir/file"));
        assert_eq!(validate_path("/"), Ok(()));
        for path in [
            "",
            "a",
            "//server/x",
            "C:/x",
            "/C:/x",
            "/a//b",
            "/a/",
            "/./a",
            "/a/../b",
            "/a\\b",
            "/a\0b",
            "/a.",
            "/a ",
            "/CON.txt",
            "/Lpt9",
            "/a:b",
            "/%2e%2e",
            "/a\nb",
            "/é",
            "/a/*",
            "/~",
        ] {
            assert_eq!(validate_path(path), Err(Error::InvalidInput));
        }
        let mut bad = encoded;
        bad[20] = 1;
        assert_eq!(decode_path(&bad), Err(Error::InvalidInput));
        assert_eq!(decode_path(&[b'a'; PATH_BYTES]), Err(Error::InvalidInput));
        assert_eq!(Error::NotFound.known_guest_code(), Some(514));
        assert_eq!(Error::AlreadyExists.known_guest_code(), Some(1026));
        assert_eq!(Error::InUse.known_guest_code(), Some(3586));
        assert_eq!(Error::InvalidInput.known_guest_code(), Some(3_072_514));
        assert_eq!(Error::Unsupported.known_guest_code(), None);
    }

    #[test]
    fn positional_io_permissions_and_atomic_errors() {
        let mut fs = FileSystem::new();
        fs.create_file("/a", 4, 0).unwrap();
        let rw = fs.open_file("/a", FileMode::ReadWrite).unwrap();
        let ro = fs.open_file("/a", FileMode::Read).unwrap();
        let ext = fs.open_file("/a", FileMode::ReadWriteAppend).unwrap();
        fs.write(rw, 1, &[7, 8], 0).unwrap();
        assert_eq!(fs.read(ro, 0, 9, 0).unwrap(), [0, 7, 8, 0]);
        fs.commit();
        assert_eq!(fs.write(rw, 4, &[1], 0), Err(Error::PermissionDenied));
        assert_eq!(fs.write(ro, 0, &[1], 0), Err(Error::PermissionDenied));
        assert_eq!(fs.set_size(ro, 1), Err(Error::PermissionDenied));
        assert_eq!(fs.read(ro, -1, 1, 0), Err(Error::InvalidInput));
        assert_eq!(fs.read(ro, 0, -1, 0), Err(Error::InvalidInput));
        assert_eq!(fs.read(ro, i64::MAX, 1, 0), Err(Error::InvalidInput));
        assert_eq!(fs.write(ext, i64::MAX, &[1], 0), Err(Error::InvalidInput));
        assert_eq!(fs.write(ext, -1, &[], 0), Err(Error::InvalidInput));
        assert_eq!(fs.write(ext, 0, &[1], 7), Err(Error::Unsupported));
        assert_eq!(fs.read(ro, 0, 1_048_577, 0), Err(Error::TransferTooLarge));
        assert_eq!(fs.set_size(rw, -1), Err(Error::InvalidInput));
        assert!(!fs.is_dirty());
        fs.write(ext, 6, &[9, 10], 0).unwrap();
        assert_eq!(fs.read(ro, 0, 8, 0).unwrap(), [0, 7, 8, 0, 0, 0, 9, 10]);
        assert_eq!(fs.read(ro, 7, 4, 0).unwrap(), [10]);
        assert!(fs.read(ro, 8, 1, 0).unwrap().is_empty());
        fs.set_size(rw, 2).unwrap();
        fs.set_size(rw, 5).unwrap();
        assert_eq!(fs.read(ro, 0, 5, 0).unwrap(), [0, 7, 0, 0, 0]);
        assert_eq!(fs.free_space("/").unwrap(), 33_554_427);
        fs.flush(rw).unwrap();
        assert!(fs.is_dirty());
        fs.close_file(rw).unwrap();
        assert_eq!(fs.close_file(rw), Err(Error::BadHandle));
        assert_eq!(fs.get_size(ro), Ok(5));
        let next = fs.open_file("/a", FileMode::Read).unwrap();
        assert_ne!(next, rw);
        assert_ne!(next, ro);
    }

    #[test]
    fn snapshot_and_tree_mutations() {
        let mut fs = FileSystem::new();
        fs.create_directory("/d").unwrap();
        fs.create_directory("/d/b").unwrap();
        fs.create_file("/d/a", 3, 0).unwrap();
        fs.create_file("/d/b/x", 8, 0).unwrap();
        fs.create_file("/dd", 1, 0).unwrap();
        assert_eq!(fs.create_directory("/d/a"), Err(Error::AlreadyExists));
        assert_eq!(fs.create_file("/d/a/x", 0, 0), Err(Error::NotDirectory));
        assert_eq!(fs.delete_directory("/d"), Err(Error::NotEmpty));
        let d = fs.open_directory("/d", DirectoryFilter::All).unwrap();
        assert_eq!(fs.entry_count(d), Ok(2));
        fs.delete_file("/d/a").unwrap();
        fs.create_file("/d/c", 9, 0).unwrap();
        assert!(matches!(fs.read_directory(d, -1), Err(Error::InvalidInput)));
        assert_eq!(fs.remaining(d), Ok(2));
        let a = fs.read_directory(d, 1).unwrap();
        assert_eq!(a[0].name, "a");
        assert!(!a[0].is_directory);
        assert_eq!(a[0].size, 3);
        assert_eq!(fs.remaining(d), Ok(1));
        let b = fs.read_directory(d, 9).unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].name, "b");
        assert!(b[0].is_directory);
        assert_eq!(b[0].size, 0);
        assert_eq!(fs.remaining(d), Ok(0));
        assert_eq!(fs.rename_directory("/d", "/e"), Err(Error::InUse));
        fs.close_directory(d).unwrap();
        assert_eq!(fs.remaining(d), Err(Error::BadHandle));
        assert_eq!(
            fs.rename_directory("/d", "/d/b/y"),
            Err(Error::InvalidInput)
        );
        fs.rename_directory("/d", "/e").unwrap();
        assert_eq!(fs.entry_type("/e/b/x"), Ok(EntryType::File));
        assert_eq!(fs.entry_type("/d/b/x"), Err(Error::NotFound));
        let f = fs.open_file("/e/b/x", FileMode::Read).unwrap();
        fs.commit();
        assert_eq!(fs.clean_directory_recursively("/e"), Err(Error::InUse));
        assert_eq!(fs.entry_type("/e/c"), Ok(EntryType::File));
        assert!(!fs.is_dirty());
        fs.close_file(f).unwrap();
        fs.clean_directory_recursively("/e").unwrap();
        assert_eq!(fs.entry_type("/e"), Ok(EntryType::Directory));
        assert_eq!(fs.entry_type("/dd"), Ok(EntryType::File));
        assert_eq!(fs.free_space("/"), Ok(33_554_431));
        fs.delete_directory_recursively("/e").unwrap();
        assert_eq!(
            fs.delete_directory_recursively("/"),
            Err(Error::InvalidInput)
        );
    }

    #[test]
    fn quotas_and_handle_exhaustion() {
        let mut fs = FileSystem::new();
        fs.create_file("/full", MAX_DATA as i64, 0).unwrap();
        fs.create_file("/empty", 0, 0).unwrap();
        let f = fs.open_file("/empty", FileMode::WriteAppend).unwrap();
        fs.commit();
        assert_eq!(fs.free_space("/"), Ok(0));
        assert_eq!(fs.create_file("/x", 1, 0), Err(Error::NoSpace));
        assert_eq!(fs.write(f, 0, &[1], 0), Err(Error::NoSpace));
        assert_eq!(fs.set_size(f, 1), Err(Error::NoSpace));
        assert_eq!(fs.get_size(f), Ok(0));
        assert!(!fs.is_dirty());
        for _ in 1..MAX_HANDLES {
            fs.open_file("/empty", FileMode::Read).unwrap();
        }
        assert_eq!(fs.handle_count(), 256);
        assert_eq!(
            fs.open_directory("/", DirectoryFilter::All),
            Err(Error::TooManyHandles)
        );
        fs.close_file(f).unwrap();
        fs.open_directory("/", DirectoryFilter::All).unwrap();
        assert_eq!(fs.handle_count(), 256);
    }

    #[test]
    fn node_limit_counts_root() {
        let mut fs = FileSystem::new();
        for i in 1..MAX_NODES {
            fs.create_directory(&format!("/n{i}")).unwrap();
        }
        fs.commit();
        assert_eq!(fs.node_count(), 4096);
        assert_eq!(fs.create_file("/extra", 0, 0), Err(Error::TooManyNodes));
        assert!(!fs.is_dirty());
    }

    #[test]
    fn rename_checks_descendants_before_mutation() {
        let mut fs = FileSystem::new();
        let long = "a".repeat(255);
        let first = format!("/s/{long}");
        let second = format!("{first}/{long}");
        let leaf = format!("{second}/{}", "b".repeat(253));
        fs.create_directory("/s").unwrap();
        fs.create_directory(&first).unwrap();
        fs.create_directory(&second).unwrap();
        fs.create_file(&leaf, 2, 0).unwrap();
        assert_eq!(leaf.len(), 768);
        fs.commit();
        assert_eq!(
            fs.rename_directory("/s", "/longer"),
            Err(Error::InvalidInput)
        );
        assert_eq!(fs.entry_type(&leaf), Ok(EntryType::File));
        assert_eq!(fs.entry_type("/longer"), Err(Error::NotFound));
        assert!(!fs.is_dirty());
    }

    #[test]
    fn deterministic_round_trip_and_chunk_boundaries() {
        let mut fs = FileSystem::new();
        fs.create_directory("/z").unwrap();
        fs.create_directory("/a").unwrap();
        fs.create_file("/a/f", 1_048_578, 0).unwrap();
        fs.create_file("/empty", 0, 0).unwrap();
        let f = fs.open_file("/a/f", FileMode::Write).unwrap();
        fs.write(f, 1_048_575, &[3, 4, 5], 0).unwrap();
        let records: Vec<_> = fs.export().collect();
        assert_eq!(records.len(), 5);
        assert!(matches!(&records[0], Record::Directory { path } if path == "/a"));
        assert!(matches!(&records[1], Record::File { offset: 0, data, .. }
            if data.len() == MAX_IO && data[MAX_IO - 1] == 3));
        assert!(
            matches!(&records[2], Record::File { offset: 1_048_576, data, .. }
            if data.as_slice() == [4, 5])
        );
        let restored = FileSystem::import(records.clone()).unwrap();
        assert!(!restored.is_dirty());
        assert_eq!(restored.handle_count(), 0);
        assert_eq!(restored.free_space("/"), Ok(32_505_854));
        assert!(restored.export().eq(records));
    }

    #[test]
    fn malformed_import_is_rejected_atomically() {
        let dir = |p: &str| Record::Directory { path: p.into() };
        let file = |p: &str, size, offset, data| Record::File {
            path: p.into(),
            size,
            offset,
            data,
        };
        for records in [
            vec![dir("/")],
            vec![dir("/x"), dir("/x")],
            vec![dir("/b"), dir("/a")],
            vec![dir("/missing/x")],
            vec![dir("/../x")],
            vec![file("/a", 0, 0, vec![]), dir("/a/x")],
            vec![file("/a", 3, 0, vec![1, 2])],
            vec![file("/a", 1, 1, vec![])],
            vec![file("/a", u64::MAX, 0, vec![])],
            vec![file("/a", 1, u64::MAX, vec![1])],
            vec![file("/a", 1_048_577, 0, vec![0; MAX_IO])],
        ] {
            assert!(FileSystem::import(records).is_err());
        }

        let mut builder = Import::new();
        builder.push(dir("/a")).unwrap();
        assert_eq!(
            builder.push(file("/a/f", 2, 0, vec![1])),
            Err(Error::InvalidRecord)
        );
        builder.push(file("/a/f", 2, 0, vec![1, 2])).unwrap();
        let mut fs = builder.finish().unwrap();
        let f = fs.open_file("/a/f", FileMode::Read).unwrap();
        assert_eq!(fs.read(f, 0, 2, 0).unwrap(), [1, 2]);
    }
}
