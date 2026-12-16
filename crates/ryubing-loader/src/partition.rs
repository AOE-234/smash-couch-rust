//! Ryubing ProcessLoader's package and game-card selection, with bounded
//! directory reads. The original uses LibHac for the underlying file views.
use crate::{Error, FORMAT, LIMIT, Result, field, reserve, span, u32le, u64le};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
};

const MAX_HEADER: u64 = 16 * 1024 * 1024;
const MAX_ENTRIES: u32 = 65_536;
pub(crate) const MAX_MODULE: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Nsp,
    Xci,
    ExeFs,
}
#[derive(Debug, Clone)]
pub struct FileEntry {
    // Absolute offsets into the selected input, never host file names.
    offset: u64,
    size: u64,
    hash: Option<(u64, u64, [u8; 32])>,
}
impl FileEntry {
    pub fn offset(&self) -> u64 {
        self.offset
    }
    pub(crate) fn hashed_bytes(&self) -> u64 {
        self.hash.map_or(0, |(_, n, _)| n)
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn read_at(
        &self,
        stream: &mut (impl Read + Seek),
        start: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        if start.checked_add(buf.len() as u64).ok_or(LIMIT)? > self.size {
            return Err(FORMAT);
        }
        stream.seek(SeekFrom::Start(
            self.offset.checked_add(start).ok_or(LIMIT)?,
        ))?;
        stream.read_exact(buf)?;
        Ok(())
    }
    pub(crate) fn read_bounded(
        &self,
        stream: &mut (impl Read + Seek),
        cap: u64,
    ) -> Result<Vec<u8>> {
        if self.size > cap {
            return Err(Error::Limit("file"));
        }
        let mut buf = reserve(usize::try_from(self.size).map_err(|_| LIMIT)?)?;
        self.read_at(stream, 0, &mut buf)?;
        Ok(buf)
    }
    /// HFS stores a digest of a selected region, usually just the file header.
    /// This validates that region only, never the origin of the file.
    pub fn verify_region(&self, stream: &mut (impl Read + Seek)) -> Result<bool> {
        self.verify_digest(stream, false)
    }
    fn verify_digest(&self, stream: &mut (impl Read + Seek), card_root: bool) -> Result<bool> {
        let Some((start, len, expected)) = self.hash else {
            return Ok(false);
        };
        if len > MAX_HEADER {
            return Err(Error::Limit("hashed header"));
        }
        let mut hash = Sha256::new();
        let mut buf = [0u8; 16 * 1024];
        let mut done = 0;
        while done < len {
            let n = (len - done).min(buf.len() as u64) as usize;
            self.read_at(stream, start + done, &mut buf[..n])?;
            hash.update(&buf[..n]);
            done += n as u64;
        }
        if <[u8; 32]>::from(hash.clone().finalize()) != expected {
            // A regional card includes its one-byte compatibility type in
            // the root header digest. Nested HFS0 headers never use it.
            if card_root {
                hash.update([1]);
                if <[u8; 32]>::from(hash.finalize()) == expected {
                    return Ok(true);
                }
            }
            return Err(Error::Integrity("partition header"));
        }
        Ok(true)
    }
}
#[derive(Debug, Clone)]
pub struct Partition {
    pub kind: Container,
    files: BTreeMap<String, FileEntry>,
}
impl Partition {
    /// Recognize PFS0 packages, or select the secure partition of an XCI.
    pub fn open(stream: &mut (impl Read + Seek)) -> Result<Self> {
        let len = stream.seek(SeekFrom::End(0))?;
        let root = FileEntry {
            offset: 0,
            size: len,
            hash: None,
        };
        let mut magic = [0; 4];
        root.read_at(stream, 0, &mut magic)?;
        if &magic == b"PFS0" {
            return Self::directory(stream, &root, false);
        }
        let mut card = [0; 0x60];
        root.read_at(stream, 0x100, &mut card)?;
        if &card[..4] != b"HEAD" {
            return Err(Error::Unsupported);
        }
        let offset = u64le(&card, 0x30)?;
        let header_size = u64le(&card, 0x38)?;
        if offset < 0x200
            || !(16..=MAX_HEADER).contains(&header_size)
            || offset.checked_add(header_size).ok_or(LIMIT)? > len
        {
            return Err(FORMAT);
        }
        let root = FileEntry {
            offset,
            size: len - offset,
            hash: Some((0, header_size, crate::bytes(&card, 0x40)?)),
        };
        if !root.verify_digest(stream, true)? {
            return Err(Error::Integrity("card directory"));
        }
        let table = Self::directory(stream, &root, true)?;
        let secure = table
            .get("secure")
            .ok_or(Error::Invalid("secure partition"))?;
        if !secure.verify_region(stream)? {
            return Err(Error::Integrity("secure directory"));
        }
        Self::directory(stream, secure, true)
    }
    pub fn get(&self, name: &str) -> Option<&FileEntry> {
        self.files.get(name)
    }
    pub fn has_archives(&self) -> bool {
        self.entries().any(|(name, _)| {
            name.rsplit_once('.')
                .is_some_and(|(_, e)| e.eq_ignore_ascii_case("nca"))
        })
    }
    pub fn entries(&self) -> impl Iterator<Item = (&str, &FileEntry)> {
        self.files.iter().map(|(k, v)| (k.as_str(), v))
    }
    fn directory(stream: &mut (impl Read + Seek), view: &FileEntry, hfs: bool) -> Result<Self> {
        let mut header = [0; 16];
        view.read_at(stream, 0, &mut header)?;
        let (magic, entry_size) = if hfs {
            (b"HFS0", 0x40u64)
        } else {
            (b"PFS0", 0x18u64)
        };
        if &header[..4] != magic {
            return Err(Error::Invalid("partition signature"));
        }
        let count = u32le(&header, 4)?;
        if count == 0 || count > MAX_ENTRIES {
            return Err(Error::Invalid("file count"));
        }
        let names_len = u32le(&header, 8)? as u64;
        let table_len = entry_size * count as u64;
        let data_start = 16 + table_len + names_len;
        if data_start > MAX_HEADER
            || data_start > view.size
            || (hfs && !matches!(view.hash,Some((0,len,_)) if len>=data_start))
        {
            return Err(Error::Invalid("directory length"));
        }
        let mut data = reserve((data_start - 16) as usize)?;
        view.read_at(stream, 16, &mut data)?;
        let (rows, strings) = data.split_at(table_len as usize);
        let mut files = BTreeMap::new();
        let mut ranges = Vec::with_capacity(count as usize);
        for row in rows.chunks_exact(entry_size as usize) {
            let offset = u64le(row, 0)?.checked_add(data_start).ok_or(LIMIT)?;
            let size = u64le(row, 8)?;
            let end = offset.checked_add(size).ok_or(LIMIT)?;
            if end > view.size {
                return Err(Error::Invalid("partition entry"));
            }
            if size > 0 {
                ranges.push((offset, end));
            }
            let name_start = u32le(row, 16)? as usize;
            let tail = strings.get(name_start..).ok_or(FORMAT)?;
            let name = field(&tail[..tail.len().min(256)])?;
            if name.is_empty()
                || name.len() > 255
                || tail.len() == name.len()
                || name == "."
                || name == ".."
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err(Error::Invalid("file name"));
            }
            let hash = if hfs {
                let hash_size = u32le(row, 0x14)? as u64;
                let hash_offset = u64le(row, 0x18)?;
                if hash_offset.checked_add(hash_size).ok_or(LIMIT)? > size {
                    return Err(FORMAT);
                }
                (hash_size != 0).then_some((
                    hash_offset,
                    hash_size,
                    span(row, 0x20, 32)?.try_into().map_err(|_| FORMAT)?,
                ))
            } else {
                None
            };
            if files
                .insert(
                    name.to_owned(),
                    FileEntry {
                        offset: view.offset.checked_add(offset).ok_or(LIMIT)?,
                        size,
                        hash,
                    },
                )
                .is_some()
            {
                return Err(Error::Invalid("duplicate file name"));
            }
        }
        ranges.sort_unstable();
        if ranges.windows(2).any(|r| r[1].0 < r[0].1) {
            return Err(Error::Invalid("overlapping files"));
        }
        let kind = if hfs {
            Container::Xci
        } else if files.contains_key("main") && files.contains_key("main.npdm") {
            Container::ExeFs
        } else {
            Container::Nsp
        };
        Ok(Self { kind, files })
    }
}
