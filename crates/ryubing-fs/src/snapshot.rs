//! Private save format for the Rust preview. No original Ryubing save is
//! imported. One checked snapshot stores the complete virtual directory.
//! Each commit must compare the previous image before replacement.
use super::{Error, FileSystem, Import, MAX_DATA, MAX_IO, MAX_PATH, MAX_RECORDS, Record, Result};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"SCFS\x01\0\0\0";
const PREFIX: usize = 8 + 8 + 16;
const HASH: usize = 32;
pub const MAX_BYTES: usize =
    PREFIX + MAX_DATA + MAX_RECORDS * (1 + 2 + MAX_PATH + 8 + 8 + 4) + HASH;
const BAD: Error = Error::InvalidRecord;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    title: u64,
    user: [u8; 16],
}
impl Location {
    /// A device save has an empty user field. User-specific saves must
    /// name the same account that the guest is already allowed to use.
    pub fn device(title: u64) -> Result<Self> {
        if title == 0 {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            title,
            user: [0; 16],
        })
    }
    pub fn account(title: u64, user: [u8; 16]) -> Result<Self> {
        if user == [0; 16] {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            user,
            ..Self::device(title)?
        })
    }
    /// A fixed ASCII file name. No component is accepted from a guest path.
    pub fn name(self) -> String {
        format!(
            "{:016x}-{:032x}.scsave",
            self.title,
            u128::from_le_bytes(self.user)
        )
    }
}

pub type Fingerprint = [u8; HASH];
/// Only a managed player can attach a persistent store. A failed write must
/// leave the pending guest transaction dirty and must never report success.
pub trait Store {
    fn read(&self, key: Location) -> std::io::Result<Option<Vec<u8>>>;
    fn replace(
        &mut self,
        key: Location,
        previous: Option<Fingerprint>,
        data: &[u8],
    ) -> std::io::Result<()>;
}

pub struct Volume {
    key: Location,
    previous: Option<Fingerprint>,
    pub fs: FileSystem,
}
impl Volume {
    pub fn open(key: Location, src: &dyn Store) -> Result<Self> {
        let Some(data) = src.read(key).map_err(|_| BAD)? else {
            return Ok(Self {
                key,
                previous: None,
                fs: FileSystem::new(),
            });
        };
        let fs = decode(key, &data)?;
        Ok(Self {
            key,
            fs,
            previous: Some(fingerprint(&data)),
        })
    }
    pub fn commit(&mut self, store: &mut dyn Store) -> Result<()> {
        if self.previous.is_some() && !self.fs.is_dirty() {
            return Ok(());
        }
        let data = encode(self.key, &self.fs)?;
        store
            .replace(self.key, self.previous, &data)
            .map_err(|_| BAD)?;
        self.previous = Some(fingerprint(&data));
        self.fs.commit();
        Ok(())
    }
}
pub fn fingerprint(data: &[u8]) -> Fingerprint {
    Sha256::digest(data).into()
}

fn encode(key: Location, fs: &FileSystem) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(PREFIX + HASH)
        .map_err(|_| Error::NoSpace)?;
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&key.title.to_le_bytes());
    out.extend_from_slice(&key.user);
    for record in fs.export() {
        let (path, body) = match record {
            Record::Directory { path } => (path, None),
            Record::File {
                path,
                size,
                offset,
                data,
            } => (path, Some((size, offset, data))),
        };
        let add = 3 + path.len() + body.as_ref().map_or(0, |(_, _, d)| 20 + d.len());
        if out.len() + add + HASH > MAX_BYTES {
            return Err(Error::NoSpace);
        }
        out.try_reserve(add + HASH).map_err(|_| Error::NoSpace)?;
        out.push(u8::from(body.is_some()));
        out.extend_from_slice(&(path.len() as u16).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        if let Some((size, offset, data)) = body {
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&data);
        }
    }
    let hash = fingerprint(&out);
    out.extend_from_slice(&hash);
    Ok(out)
}
fn take<'a>(src: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (chunk, rest) = src.split_at_checked(n).ok_or(BAD)?;
    *src = rest;
    Ok(chunk)
}
fn value<const N: usize>(src: &mut &[u8]) -> Result<[u8; N]> {
    take(src, N)?.try_into().map_err(|_| BAD)
}
fn decode(key: Location, data: &[u8]) -> Result<FileSystem> {
    if !(PREFIX + HASH..=MAX_BYTES).contains(&data.len()) {
        return Err(BAD);
    }
    let (mut src, hash) = data.split_at(data.len() - HASH);
    if fingerprint(src) != hash
        || take(&mut src, 8)? != MAGIC
        || u64::from_le_bytes(value(&mut src)?) != key.title
        || take(&mut src, 16)? != key.user
    {
        return Err(BAD);
    }
    let mut imported = Import::new();
    while !src.is_empty() {
        let [kind] = value(&mut src)?;
        let n = u16::from_le_bytes(value(&mut src)?) as usize;
        if n == 0 || n > MAX_PATH {
            return Err(BAD);
        }
        let path = std::str::from_utf8(take(&mut src, n)?)
            .map_err(|_| BAD)?
            .to_owned();
        let record = match kind {
            0 => Record::Directory { path },
            1 => {
                let size = u64::from_le_bytes(value(&mut src)?);
                let offset = u64::from_le_bytes(value(&mut src)?);
                let count = u32::from_le_bytes(value(&mut src)?) as usize;
                if count > MAX_IO || size > MAX_DATA as u64 {
                    return Err(BAD);
                }
                Record::File {
                    path,
                    size,
                    offset,
                    data: take(&mut src, count)?.to_vec(),
                }
            }
            _ => return Err(BAD),
        };
        imported.push(record)?;
    }
    imported.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileMode;

    #[derive(Default)]
    struct Memory(Option<Vec<u8>>);
    impl Store for Memory {
        fn read(&self, _: Location) -> std::io::Result<Option<Vec<u8>>> {
            Ok(self.0.clone())
        }
        fn replace(
            &mut self,
            _: Location,
            expected: Option<Fingerprint>,
            new: &[u8],
        ) -> std::io::Result<()> {
            if self.0.as_deref().map(fingerprint) != expected {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            self.0 = Some(new.to_vec());
            Ok(())
        }
    }
    #[test]
    fn a_stale_session_cannot_overwrite_a_newer_commit() {
        let mut store = Memory::default();
        let key = Location::device(17).unwrap();
        let mut one = Volume::open(key, &store).unwrap();
        one.fs.create_directory("/first").unwrap();
        one.commit(&mut store).unwrap();
        let mut old = Volume::open(key, &store).unwrap();
        one.fs.create_directory("/second").unwrap();
        one.commit(&mut store).unwrap();
        old.fs.create_directory("/stale").unwrap();
        assert!(old.commit(&mut store).is_err() && old.fs.is_dirty());
        let read = Volume::open(key, &store).unwrap();
        assert!(read.fs.entry_type("/second").is_ok());
        assert!(read.fs.entry_type("/stale").is_err());
    }
    #[test]
    fn ordered_chunks_and_identity_survive_round_trip() {
        let k = Location::account(99, [9; 16]).unwrap();
        let mut fs = FileSystem::new();
        fs.create_directory("/a").unwrap();
        fs.create_file("/a/progress", MAX_IO as i64 + 4, 0).unwrap();
        let f = fs.open_file("/a/progress", FileMode::ReadWrite).unwrap();
        fs.write(f, MAX_IO as i64 - 2, b"couch!", 0).unwrap();
        fs.close_file(f).unwrap();
        let mut data = encode(k, &fs).unwrap();
        let mut second = decode(k, &data).unwrap();
        assert!(!second.is_dirty());
        let f = second.open_file("/a/progress", FileMode::Read).unwrap();
        assert_eq!(second.read(f, MAX_IO as i64 - 2, 6, 0).unwrap(), b"couch!");
        assert_eq!(encode(k, &second).unwrap(), data);
        assert!(decode(Location::device(99).unwrap(), &data).is_err());
        assert!(decode(Location::account(98, [9; 16]).unwrap(), &data).is_err());
        data[PREFIX + 7] ^= 1;
        assert!(decode(k, &data).is_err());
        let mut malformed = data[..PREFIX + 4].to_vec();
        malformed[PREFIX + 1] = 255;
        malformed.extend_from_slice(&fingerprint(&malformed));
        assert!(decode(k, &malformed).is_err());
    }
}
