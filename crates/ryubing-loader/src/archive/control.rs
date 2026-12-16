//! Read the root control.nacp entry from a verified RomFS view. This uses
//! the RomfsHeader, RomEntryKey and RomFsDictionary layouts from LibHac.
//! No guest names are ever used as paths on the Mac.

use super::{Error, Result, Section, reserve, span, u32le, u64le};
use crate::Control;
use std::{
    collections::BTreeSet,
    io::{Read, Seek},
    ops::Range,
};

const BAD: Error = Error::Invalid("game information folder");
const FILE: &[u8] = b"control.nacp";
const END: u32 = u32::MAX;
const TABLE_LIMIT: u64 = 1024 * 1024;
const CONTROL_SIZE: usize = 0x4000;

fn region(offset: u64, size: u64, limit: u64) -> Result<Range<u64>> {
    let end = offset
        .checked_add(size)
        .filter(|&end| end <= limit)
        .ok_or(BAD)?;
    Ok(offset..end)
}
fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}
fn hash(parent: u32, name: &[u8]) -> u32 {
    name.iter().fold(0x075b_cd15 ^ parent, |v, &ch| {
        v.rotate_right(5) ^ u32::from(ch)
    })
}

pub(super) fn open(section: Section, stream: &mut (impl Read + Seek)) -> Result<Control> {
    let mut fs = section.bind(stream);
    let data = read_root(fs.len(), |at, buf| fs.read_exact_at(at, buf))?;
    Control::parse(&data)
}

fn read_root(size: u64, mut read: impl FnMut(u64, &mut [u8]) -> Result<()>) -> Result<Vec<u8>> {
    let mut header = [0_u8; 0x50];
    read(0, &mut header)?;
    let stride = match u32le(&header, 0)? {
        0x28 => 4,
        0x50 if u64le(&header, 0)? == 0x50 => 8,
        _ => return Err(BAD),
    };
    let get = |i: usize| {
        if stride == 4 {
            u32le(&header, i * 4).map(u64::from)
        } else {
            u64le(&header, i * 8)
        }
    };
    let minimum = get(0)?;
    let mut tables = Vec::with_capacity(4);
    for i in [1, 3, 5, 7] {
        let offset = get(i)?;
        let bytes = get(i + 1)?;
        if offset < minimum || bytes == 0 || bytes > TABLE_LIMIT || !bytes.is_multiple_of(4) {
            return Err(BAD);
        }
        let table = region(offset, bytes, size)?;
        if tables.iter().any(|other| overlaps(&table, other)) {
            return Err(BAD);
        }
        tables.push(table);
    }
    let data_start = get(9)?;
    if data_start < minimum
        || data_start >= size
        || tables.iter().any(|t| t.contains(&data_start))
        || get(4)? < 24
        || get(8)? < 32
    {
        return Err(BAD);
    }
    let mut root = [0_u8; 24];
    read(tables[1].start, &mut root)?;
    if u32le(&root, 0)? != 0 || u32le(&root, 20)? != 0 {
        return Err(BAD);
    }
    let buckets = (get(6)? / 4) as u32;
    let bucket = hash(0, FILE) % buckets;
    let mut raw = [0_u8; 4];
    read(tables[2].start + 4 * u64::from(bucket), &mut raw)?;
    let mut next = u32::from_le_bytes(raw);
    let mut table = reserve(get(8)? as usize)?;
    read(tables[3].start, &mut table)?;
    let mut visited = BTreeSet::new();
    let mut result = None;
    while next != END {
        if !next.is_multiple_of(4) || !visited.insert(next) || visited.len() > 1024 {
            return Err(BAD);
        }
        let pos = next as usize;
        let entry = span(&table, pos, 32)?;
        let parent = u32le(entry, 0)?;
        let name_len = u32le(entry, 28)? as usize;
        if name_len == 0 || name_len > 0x300 {
            return Err(BAD);
        }
        let name = span(&table, pos + 32, name_len)?;
        if name.contains(&0) || hash(parent, name) % buckets != bucket {
            return Err(BAD);
        }
        next = u32le(entry, 24)?;
        if parent != 0 || name != FILE {
            continue;
        }
        let offset = data_start.checked_add(u64le(entry, 8)?).ok_or(BAD)?;
        let length = u64le(entry, 16)?;
        if length != CONTROL_SIZE as u64 || result.is_some() {
            return Err(BAD);
        }
        let data = region(offset, length, size)?;
        if tables.iter().any(|t| overlaps(t, &data)) {
            return Err(BAD);
        }
        result = Some(data.start);
    }
    let mut bytes = reserve(CONTROL_SIZE)?;
    read(
        result.ok_or(Error::Invalid("game information file"))?,
        &mut bytes,
    )?;
    Ok(bytes)
}

#[cfg(test)]
mod tests;
