//! Import only known content IDs. Never unpack any path supplied by the archive.
use crate::{
    Result, SetupError,
    files::{Dir, invalid, selected},
};
use rustix::fs::{self, FileType};
use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    path::Path,
};
use zip::{
    ZipReadOptions,
    read::{ArchiveOffset, Config},
    unstable::read::ZipIterable,
};

const MAX_ENTRIES: usize = 8192;
const MAX_TOTAL: u64 = 4 * 1024 * 1024 * 1024;
const MAX_FILE: u64 = 1024 * 1024 * 1024;
const MIN_FILE: u64 = 3072;
const MAX_ZIP: u64 = MAX_TOTAL + 64 * 1024 * 1024;

fn id(name: &str) -> Option<&str> {
    let value = name.strip_suffix(".nca")?;
    (value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())).then_some(value)
}

fn content_name(path: &str, directory: bool) -> Result<Option<String>> {
    let path = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    if path.len() > 4096
        || path.contains(['\\', ':', '\0'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(SetupError::Firmware);
    }
    if directory || path.starts_with("__MACOSX/") {
        return Ok(None);
    }
    let (part, split) = match path.strip_suffix("/00") {
        Some(name) => (name, true),
        None => (path, false),
    };
    let leaf = part
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !leaf.contains(".nca") {
        if split || path.to_ascii_lowercase().contains(".nca/") {
            return Err(SetupError::Firmware);
        }
        return Ok(None);
    }
    let name = match leaf.strip_suffix(".cnmt.nca") {
        Some(prefix) => format!("{prefix}.nca"),
        None => leaf,
    };
    id(&name).ok_or(SetupError::Firmware)?;
    Ok(Some(name))
}

/// Check the archive structure and the data and checksums of imported entries.
/// Run this on a worker thread. Import repeats these checks while writing its copy.
pub fn check_firmware_zip(path: &Path) -> Result<()> {
    process(path, None)
}

pub(crate) fn process(path: &Path, stage: Option<&Dir>) -> Result<()> {
    use SetupError::{Firmware, FirmwareSize};
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
    {
        return Err(Firmware);
    }
    let source = selected(path).map_err(|_| Firmware)?;
    let length = source.metadata().map_err(|_| Firmware)?.len();
    if length > MAX_ZIP {
        return Err(FirmwareSize);
    }
    let mut archive = ZipIterable::try_new(
        source,
        Config {
            archive_offset: ArchiveOffset::Known(0),
        },
    )
    .map_err(|_| Firmware)?
    .enforce_header_consistency(true);
    if archive.len() > MAX_ENTRIES {
        return Err(FirmwareSize);
    }
    let mut names = BTreeSet::new();
    let mut ranges = std::collections::BTreeMap::<u64, u64>::new();
    let mut total = 0u64;
    let mut compressed = 0u64;
    let mut buffer = vec![0; 64 * 1024];
    let entries = archive.files().map_err(|_| Firmware)?;
    let mut directory = None;
    // A lending reader over one open file. Each iteration seeks back to the
    // central directory and keeps only the current entry's metadata in memory.
    while let Some(entry) = entries.next() {
        let entry = entry.map_err(|_| Firmware)?;
        let body_limit = *directory.get_or_insert(entry.central_header_start());
        let kind = entry.unix_mode().unwrap_or(0) & 0o170000;
        if entry.encrypted()
            || entry.is_symlink()
            || !matches!(
                (kind, entry.is_dir()),
                (0, _) | (0o100000, false) | (0o040000, true)
            )
        {
            return Err(Firmware);
        }
        let Some(name) = content_name(&entry.name().map_err(|_| Firmware)?, entry.is_dir())? else {
            continue;
        };
        if !names.insert(name.clone()) {
            return Err(Firmware);
        }
        let size = entry.size();
        if size < MIN_FILE {
            return Err(Firmware);
        }
        total = total.checked_add(size).ok_or(FirmwareSize)?;
        compressed = compressed
            .checked_add(entry.compressed_size())
            .ok_or(FirmwareSize)?;
        if size > MAX_FILE || total > MAX_TOTAL || compressed > length {
            return Err(FirmwareSize);
        }
        let start = entry.header_start();
        let mut reader = entry
            .with_reader(entries.reader_mut(), ZipReadOptions::default())
            .map_err(|_| Firmware)?;
        let end = reader
            .data_start()
            .and_then(|v| v.checked_add(reader.compressed_size()))
            .ok_or(Firmware)?;
        if end > body_limit
            || end <= start
            || ranges
                .range(..end)
                .next_back()
                .is_some_and(|(_, v)| *v > start)
        {
            return Err(Firmware);
        }
        ranges.insert(start, end);
        let folder = stage.map(|parent| parent.create_dir(&name)).transpose()?;
        let mut file = folder
            .as_ref()
            .map(|dir| dir.create_file("00"))
            .transpose()?;
        let mut written = 0u64;
        loop {
            let count = reader.read(&mut buffer).map_err(|_| Firmware)?;
            if count == 0 {
                break;
            }
            written += count as u64;
            if written > size {
                return Err(Firmware);
            }
            if let Some(file) = file.as_mut() {
                file.write_all(&buffer[..count])?;
            }
        }
        if written != size {
            return Err(Firmware);
        }
        if let Some(file) = file {
            fs::fsync(&file).map_err(io::Error::from)?;
        }
        if let Some(dir) = folder {
            dir.sync()?;
        }
    }
    if names.len() < 2 {
        return Err(Firmware);
    }
    if let Some(dir) = stage {
        validate(dir).map_err(|_| Firmware)?;
    }
    Ok(())
}

/// Limit both the number and size of files when reopening the private copy.
pub(crate) fn validate(dir: &Dir) -> io::Result<()> {
    let mut total = 0;
    let mut count = 0;
    dir.visit(|name, kind| {
        count += 1;
        if count > MAX_ENTRIES || kind != FileType::Directory || id(name).is_none() {
            return Err(invalid());
        }
        let item = dir.child(name)?;
        item.visit(|part, kind| {
            if part != "00" || kind != FileType::RegularFile {
                return Err(invalid());
            }
            Ok(())
        })?;
        let len = item.file("00")?.metadata()?.len();
        if !(MIN_FILE..=MAX_FILE).contains(&len) {
            return Err(invalid());
        }
        total += len;
        if total > MAX_TOTAL {
            return Err(invalid());
        }
        Ok(())
    })?;
    if count < 2 {
        return Err(invalid());
    }
    Ok(())
}

/// Remove only the exact generated shape, including a partly written last item.
/// Unexpected files, links and folders are left in place for manual recovery.
pub(crate) fn stage_items(dir: &Dir) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    dir.visit(|name, kind| {
        if names.len() == MAX_ENTRIES || kind != FileType::Directory || id(name).is_none() {
            return Err(invalid());
        }
        let item = dir.child(name)?;
        item.visit(|part, kind| {
            if part != "00" || kind != FileType::RegularFile {
                return Err(invalid());
            }
            Ok(())
        })?;
        names.push(name.to_owned());
        Ok(())
    })?;
    Ok(names)
}

pub(crate) fn clean_stage(dir: &Dir) -> io::Result<()> {
    for name in stage_items(dir)? {
        let item = dir.child(&name)?;
        if item.id("00", FileType::RegularFile)?.is_some() {
            item.unlink("00", false)?;
        }
        dir.unlink(&name, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_content_ids_can_become_output_names() {
        let id = "0123456789abcdef0123456789abcdef";
        for good in [
            format!("{id}.nca"),
            format!("a/b/{id}.cnmt.nca"),
            format!("dir/{id}.NCA/00"),
        ] {
            assert_eq!(
                content_name(&good, false).unwrap(),
                Some(format!("{id}.nca"))
            );
        }
        for prefix in ["../", "a/../../", "/", "C:/", "a\\", "a//", "a\0/"] {
            assert!(content_name(&format!("{prefix}{id}.nca"), false).is_err());
        }
        for bad in [
            "bad.nca",
            "abc.nca/00",
            "dir.nca/file",
            "dir/00",
            "fake.nca.1",
        ] {
            assert!(content_name(bad, false).is_err());
        }
        assert_eq!(content_name("__MACOSX/._file", false).unwrap(), None);
    }
}
