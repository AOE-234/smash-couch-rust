//! Read-only equivalents of LibHac's PartitionFs SHA-256 and RomFS IVFC
//! storage. Each layer caches one checked block. A child is never returned
//! to the caller until its hash chain reaches the header's master hash.
use super::*;
use std::io::{self, SeekFrom};

struct Block {
    number: u64,
    bytes: Vec<u8>,
}
struct Level {
    offset: u64,
    length: u64,
    unit: u64,
    cached: Option<Block>,
}
impl Level {
    fn new(offset: u64, length: u64, unit: u64) -> Self {
        Self {
            offset,
            length,
            unit,
            cached: None,
        }
    }
}

pub(super) struct Section {
    file: FileEntry,
    start: u64,
    length: u64,
    crypto: crypto::Transform,
    master: [u8; 32],
    layers: Vec<Level>,
    padded: bool,
}
const MAX_BLOCK: u64 = 4 * 1024 * 1024;
pub(super) const INVALID: Error = Error::Invalid("game data layout");

impl Section {
    pub(super) fn parse(
        info: &Archive,
        index: usize,
        keys: &crypto::Keys,
        code: bool,
    ) -> Result<Self> {
        let (start, length) = info.ranges[index].ok_or(INVALID)?;
        let h = &*info.header;
        let fs = &h[1024 + 512 * index..1024 + 512 * (index + 1)];
        // Patch tables, sparse sections and compressed sections use different
        // physical offsets. Do not interpret them as ordinary linear storage.
        if fs[0x100..0x140].iter().any(|&x| x != 0)
            || fs[0x170..0x172] != [0, 0]
            || fs[0x178..0x188].iter().any(|&x| x != 0)
        {
            return Err(Error::UnsupportedArchive);
        }
        let data = &fs[8..0x100];
        let mut layers = Vec::new();
        let (master, padded) = match (code, fs[2], fs[3]) {
            (true, 1, 2) => {
                if u32le(data, 36)? != 2 {
                    return Err(Error::UnsupportedArchive);
                }
                let unit = u64::from(u32le(data, 32)?);
                if !unit.is_power_of_two() || unit < 512 {
                    return Err(INVALID);
                }
                let size = u64le(data, 48)?;
                layers.push(Level::new(u64le(data, 40)?, size, size));
                layers.push(Level::new(u64le(data, 56)?, u64le(data, 64)?, unit));
                (bytes(data, 0)?, false)
            }
            (false, 0, 3) => {
                if &data[..4] != b"IVFC" || u32le(data, 8)? != 32 {
                    return Err(INVALID);
                }
                let count = u32le(data, 12)?;
                if !(2..=7).contains(&count) {
                    return Err(INVALID);
                }
                for i in 0..count as usize - 1 {
                    let row = 16 + i * 24;
                    let shift = u32le(data, row + 16)?;
                    if !(9..=22).contains(&shift) {
                        return Err(INVALID);
                    }
                    layers.push(Level::new(
                        u64le(data, row)?,
                        u64le(data, row + 8)?,
                        1 << shift,
                    ));
                }
                (bytes(data, 192)?, true)
            }
            _ => return Err(Error::UnsupportedArchive),
        };
        let mut capacity = 32;
        let mut extents = Vec::new();
        for level in &layers {
            let end = level.offset.checked_add(level.length).ok_or(INVALID)?;
            if level.length == 0
                || level.unit == 0
                || level.unit > MAX_BLOCK
                || end > length
                || level.length.div_ceil(level.unit) > capacity / 32
                || extents.iter().any(|&(a, b)| a < end && level.offset < b)
            {
                return Err(INVALID);
            }
            capacity = level.length;
            extents.push((level.offset, end));
        }
        let crypto = keys.section(h, fs)?;
        Ok(Self {
            file: info.file.clone(),
            start,
            length,
            crypto,
            master,
            layers,
            padded,
        })
    }
    pub(super) fn bind<R: Read + Seek>(self, stream: R) -> Verified<R> {
        Verified {
            section: self,
            stream,
            position: 0,
        }
    }
    pub(super) fn size(&self) -> u64 {
        self.layers.last().map_or(0, |l| l.length)
    }
    fn fetch(&self, stream: &mut (impl Read + Seek), offset: u64, len: u64) -> Result<Vec<u8>> {
        // XTS needs complete sectors even when a directory ends midsector.
        let align = if matches!(&self.crypto, crypto::Transform::Sector(_)) {
            512
        } else {
            1
        };
        let start = offset / align * align;
        let end = offset
            .checked_add(len)
            .ok_or(INVALID)?
            .next_multiple_of(align);
        if end > self.length || end - start > MAX_BLOCK + 1024 {
            return Err(INVALID);
        }
        let mut buf = reserve((end - start) as usize)?;
        let absolute = self.start + start;
        self.file.read_at(stream, absolute, &mut buf)?;
        self.crypto.apply(absolute, start, &mut buf)?;
        if offset != start {
            buf.copy_within((offset - start) as usize.., 0);
        }
        buf.truncate(len as usize);
        Ok(buf)
    }
    fn block(
        &mut self,
        stream: &mut (impl Read + Seek),
        tier: usize,
        number: u64,
    ) -> Result<&[u8]> {
        let level = &self.layers[tier];
        if level.cached.as_ref().is_none_or(|p| p.number != number) {
            let at = number.checked_mul(level.unit).ok_or(INVALID)?;
            if at >= level.length {
                return Err(INVALID);
            }
            let size = level.unit.min(level.length - at);
            let unit = level.unit;
            let offset = level.offset + at;
            let expected = if tier == 0 {
                if number != 0 {
                    return Err(INVALID);
                }
                self.master
            } else {
                let pos = number.checked_mul(32).ok_or(INVALID)?;
                let step = self.layers[tier - 1].unit;
                let page = self.block(stream, tier - 1, pos / step)?;
                bytes(page, (pos % step) as usize)?
            };
            let mut buf = self.fetch(stream, offset, size)?;
            if self.padded && size < unit {
                buf.try_reserve_exact((unit - size) as usize)
                    .map_err(|_| LIMIT)?;
                buf.resize(unit as usize, 0);
            }
            if <[u8; 32]>::from(Sha256::digest(&buf)) != expected {
                return Err(Error::Integrity("game data block"));
            }
            buf.truncate(size as usize);
            self.layers[tier].cached = Some(Block { number, bytes: buf });
        }
        Ok(&self.layers[tier].cached.as_ref().ok_or(INVALID)?.bytes)
    }
    fn read_at(
        &mut self,
        stream: &mut (impl Read + Seek),
        mut pos: u64,
        mut buf: &mut [u8],
    ) -> Result<()> {
        if pos
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.size())
        {
            return Err(INVALID);
        }
        let leaf = self.layers.len() - 1;
        let step = self.layers[leaf].unit;
        while !buf.is_empty() {
            let page = self.block(stream, leaf, pos / step)?;
            let chunk = page.get((pos % step) as usize..).ok_or(INVALID)?;
            let count = chunk.len().min(buf.len());
            if count == 0 {
                return Err(INVALID);
            }
            buf[..count].copy_from_slice(&chunk[..count]);
            buf = &mut buf[count..];
            pos += count as u64;
        }
        Ok(())
    }
}

pub(super) struct Verified<R> {
    section: Section,
    stream: R,
    position: u64,
}
impl<R: Read + Seek> Verified<R> {
    pub(super) fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.section.read_at(&mut self.stream, offset, buf)
    }
    pub(super) fn len(&self) -> u64 {
        self.section.size()
    }
}
impl<R: Read + Seek> Read for Verified<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = (self.len() - self.position).min(buf.len() as u64) as usize;
        self.read_exact_at(self.position, &mut buf[..count])
            .map_err(io::Error::other)?;
        self.position += count as u64;
        Ok(count)
    }
}
impl<R: Read + Seek> Seek for Verified<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let new = match position {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
            SeekFrom::End(n) => self.len().checked_add_signed(n),
        };
        self.position = new
            .filter(|n| *n <= self.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.position)
    }
}
