//! The base program path of Ryubing PartitionFileSystemExtensions and
//! NcaExtensions. Archive structures, tickets and storage follow LibHac
//! 0.19.0 (Alex Barney, MIT). No path in a package is opened on the host.
//! The stored hashes check consistency, not the publisher's identity.
use crate::{
    Error, FileEntry, LIMIT, Partition, ProcessImage, Result, bytes, reserve, span, u32le, u64le,
};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use zeroize::Zeroizing;

mod control;
mod crypto;
mod integrity;
use integrity::{INVALID, Section};
const HEADER: usize = 0xc00;
const MAX_ARCHIVES: usize = 128;
const MAX_TICKETS: usize = 64;

struct Archive {
    header: Zeroizing<[u8; HEADER]>,
    file: FileEntry,
    ranges: [Option<(u64, u64)>; 4],
}
impl Archive {
    fn parse(
        stream: &mut (impl Read + Seek),
        file: &FileEntry,
        keys: &crypto::Keys,
    ) -> Result<Self> {
        if file.size() < HEADER as u64 || !file.size().is_multiple_of(512) {
            return Err(INVALID);
        }
        file.verify_region(stream)?;
        let mut header = Zeroizing::new([0; HEADER]);
        file.read_at(stream, 0, &mut header[..])?;
        keys.header(&mut header)?;
        let h = &header[..];
        if u64le(h, 0x208)? != file.size() || h[0x205] > 5 || h[0x204] > 1 {
            return Err(INVALID);
        }
        let mut ranges = [None; 4];
        for index in 0..4 {
            let row = 0x240 + index * 16;
            let start = u64::from(u32le(h, row)?) * 512;
            let end = u64::from(u32le(h, row + 4)?) * 512;
            if start == 0 && end == 0 {
                continue;
            }
            if start < HEADER as u64
                || end <= start
                || end > file.size()
                || ranges
                    .iter()
                    .flatten()
                    .any(|&(a, n)| a < end && start < a + n)
            {
                return Err(INVALID);
            }
            let fs = span(h, 0x400 + index * 512, 512)?;
            if <[u8; 32]>::from(Sha256::digest(fs)) != bytes(h, 0x280 + index * 32)? {
                return Err(Error::Integrity("game section header"));
            }
            ranges[index] = Some((start, end - start));
        }
        Ok(Self {
            header,
            file: file.clone(),
            ranges,
        })
    }
}

/// A single base application. The file is held by the caller until the
/// program is loaded. The loader can also inspect a borrowed file in place.
pub struct ArchiveSet {
    code: Section,
    data: Option<Section>,
    control: Option<Section>,
    program_id: u64,
}
/// Read-only results from checking the startup files and matching game details.
#[derive(Debug)]
pub struct GameInfo {
    pub program: crate::ProcessMetadata,
    pub control: Option<crate::Control>,
}

impl ArchiveSet {
    pub fn open(
        stream: &mut (impl Read + Seek),
        partition: &Partition,
        materials: &[u8],
    ) -> Result<Self> {
        let mut keys = crypto::Keys::new(materials)?;
        let mut tickets = 0;
        let mut archives = Vec::new();
        let mut verified = 0u64;
        for (name, file) in partition.entries() {
            let Some((_, ext)) = name.rsplit_once('.') else {
                continue;
            };
            if ext.eq_ignore_ascii_case("tik") {
                tickets += 1;
                if tickets > MAX_TICKETS || file.size() > 64 * 1024 {
                    return Err(Error::Limit("ticket list"));
                }
                file.verify_region(stream)?;
                let mut contents = Zeroizing::new(reserve(file.size() as usize)?);
                file.read_at(stream, 0, contents.as_mut_slice())?;
                keys.ticket(&contents)?;
            } else if ext.eq_ignore_ascii_case("nca") {
                if archives.len() >= MAX_ARCHIVES {
                    return Err(Error::Limit("archive list"));
                }
                // Bound the total work requested by HFS0 regions as well as
                // the per-file cap enforced by FileEntry.
                verified = verified.checked_add(file.hashed_bytes()).ok_or(LIMIT)?;
                if verified > 32 * 1024 * 1024 {
                    return Err(Error::Limit("card checksums"));
                }
                archives.push(file);
            }
        }
        let mut program = None;
        let mut controls = Vec::new();
        for file in archives {
            let info = Archive::parse(stream, file, &keys)?;
            if info.header[0x205] == 2 {
                controls.push((u64le(&info.header[..], 0x210)?, info));
                continue;
            }
            if info.header[0x205] != 0 {
                continue;
            }
            if program.is_some() {
                return Err(Error::GameArchives);
            }
            let program_id = u64le(&info.header[..], 0x210)?;
            if program_id == 0 || program_id & 0xfff != 0 {
                return Err(Error::GameArchives);
            }
            let code = Section::parse(&info, 0, &keys, true)?;
            let data = info.ranges[1]
                .map(|_| Section::parse(&info, 1, &keys, false))
                .transpose()?;
            program = Some(Self {
                code,
                data,
                control: None,
                program_id,
            });
        }
        let mut program = program.ok_or(Error::GameArchives)?;
        // Match by title ID. Filesystem order and archive filenames do not
        // establish which application's settings are safe to display.
        for (id, info) in controls {
            if id != program.program_id {
                continue;
            }
            if program.control.is_some() {
                return Err(Error::GameArchives);
            }
            program.control = Some(Section::parse(&info, 0, &keys, false)?);
        }
        Ok(program)
    }

    /// Verify the program directory and initial process settings without
    /// reading the full game, installing firmware, or starting a session.
    pub fn inspect(self, stream: &mut (impl Read + Seek)) -> Result<crate::ProcessMetadata> {
        Ok(self.inspect_game(stream)?.program)
    }

    pub fn inspect_game(self, stream: &mut (impl Read + Seek)) -> Result<GameInfo> {
        let mut code = self.code.bind(&mut *stream);
        let dir = Partition::open(&mut code)?;
        if dir.get("main").is_none() {
            return Err(Error::Invalid("main program"));
        }
        let entry = dir
            .get("main.npdm")
            .ok_or(Error::Invalid("program settings"))?;
        let meta = crate::ProcessMetadata::parse(&entry.read_bounded(&mut code, 0x40000)?)?;
        if meta.title_id != self.program_id {
            return Err(Error::Invalid("program identity"));
        }
        if !meta.is_64_bit() {
            return Err(Error::Unsupported);
        }
        let control = self
            .control
            .map(|section| control::open(section, stream))
            .transpose()?;
        Ok(GameInfo {
            program: meta,
            control,
        })
    }
    pub fn load(self, mut stream: impl Read + Seek + Send + 'static) -> Result<ProcessImage> {
        let mut image = ProcessImage::package(&mut self.code.bind(&mut stream))?;
        if image.metadata.as_ref().map(|m| m.title_id) != Some(self.program_id) {
            return Err(Error::Invalid("program identity"));
        }
        if let Some(info) = self.control {
            image.assets.control = Some(control::open(info, &mut stream)?);
        }
        if let Some(data) = self.data {
            let length = data.size();
            let mut view = data.bind(stream);
            image.assets.romfs = Some(ProgramData {
                length,
                read: Box::new(move |offset, buf| view.read_exact_at(offset, buf)),
            });
        }
        Ok(image)
    }
}
impl ProcessImage {
    /// Packages with content archives use the caller's own key file bytes.
    /// Plain development packages keep the earlier key-free path.
    pub fn game(mut stream: impl Read + Seek + Send + 'static, materials: &[u8]) -> Result<Self> {
        let dir = Partition::open(&mut stream)?;
        if !dir.has_archives() {
            return Self::package(&mut stream);
        }
        ArchiveSet::open(&mut stream, &dir, materials)?.load(stream)
    }
}

type CopyData = dyn FnMut(u64, &mut [u8]) -> Result<()> + Send;
/// Read-only data from either an NRO asset or a lazy, verified archive.
/// The length is independent of host memory size.
pub struct ProgramData {
    length: u64,
    read: Box<CopyData>,
}
impl std::fmt::Debug for ProgramData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgramData")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}
impl From<Box<[u8]>> for ProgramData {
    fn from(data: Box<[u8]>) -> Self {
        Self {
            length: data.len() as u64,
            read: Box::new(move |offset, buf| {
                buf.copy_from_slice(span(
                    &data,
                    usize::try_from(offset).map_err(|_| LIMIT)?,
                    buf.len(),
                )?);
                Ok(())
            }),
        }
    }
}
impl ProgramData {
    pub fn len(&self) -> u64 {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    /// Only return bytes after every requested block has passed validation.
    pub fn read_at(&mut self, offset: u64, count: usize) -> Result<Vec<u8>> {
        if count > 16 * 1024 * 1024 {
            return Err(Error::Limit("game data request"));
        }
        if offset
            .checked_add(count as u64)
            .is_none_or(|end| end > self.length)
        {
            return Err(INVALID);
        }
        let mut data = reserve(count)?;
        (self.read)(offset, &mut data)?;
        Ok(data)
    }
}

#[cfg(test)]
mod tests;
