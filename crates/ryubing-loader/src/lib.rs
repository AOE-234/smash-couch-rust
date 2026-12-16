//! Read-only file loading. No paths from a guest are opened on the host.
#![forbid(unsafe_code)]

mod archive;
pub use archive::{ArchiveSet, GameInfo, ProgramData};
mod assets;
pub use assets::{Assets, Control};
mod executable;
mod partition;
mod process;

pub use executable::{Executable, Kind, KipInfo, Segment};
pub use partition::{Container, FileEntry, Partition};
pub use process::{EXEFS_ORDER, ProcessImage, ProcessMetadata};

use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("The selected file could not be read. Check that the drive is connected.")]
    File(#[source] io::Error),
    #[error("The file is incomplete or has an invalid {0}.")]
    Invalid(&'static str),
    #[error("The {0} is too large for this preview.")]
    Limit(&'static str),
    #[error("The {0} does not match its stored checksum.")]
    Integrity(&'static str),
    #[error("The game needs keys from your own Switch. Please check the file you selected.")]
    KeyFile,
    #[error("This game needs a matching ticket or a different key from your own Switch.")]
    Access,
    #[error("This preview needs a single base game without updates or add-ons.")]
    GameArchives,
    #[error("This preview cannot open that kind of game archive yet.")]
    UnsupportedArchive,
    #[error("This file type is not supported by this build.")]
    Unsupported,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        // Preserve the integrity failure across the verified Read adapter.
        // Report a disconnected drive only for an underlying I/O failure.
        error.downcast::<Error>().unwrap_or_else(Error::File)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
const FORMAT: Error = Error::Invalid("file layout");
const LIMIT: Error = Error::Limit("file layout");

fn span(data: &[u8], offset: usize, size: usize) -> Result<&[u8]> {
    data.get(offset..offset.checked_add(size).ok_or(LIMIT)?)
        .ok_or(FORMAT)
}
fn bytes<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    span(data, offset, N)?.try_into().map_err(|_| FORMAT)
}
fn u32le(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(data, offset)?))
}
fn u64le(data: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(data, offset)?))
}
fn field(data: &[u8]) -> Result<&str> {
    let n = data.iter().position(|&x| x == 0).unwrap_or(data.len());
    std::str::from_utf8(&data[..n]).map_err(|_| Error::Invalid("name"))
}
fn reserve(size: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(size).map_err(|_| LIMIT)?;
    v.resize(size, 0);
    Ok(v)
}
