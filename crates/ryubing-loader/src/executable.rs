//! Port of Ryubing's NroExecutable, NsoExecutable and KipExecutable.
//! Each segment is owned independently so virtual gaps cost no host storage.
use crate::{
    Error, FORMAT, LIMIT, Result, bytes, field, partition::MAX_MODULE, reserve, span, u32le, u64le,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Nro,
    Nso,
    Kip,
}
#[derive(Debug)]
pub struct Segment {
    pub offset: u32,
    pub data: Vec<u8>,
}
impl Segment {
    pub fn end(&self) -> u64 {
        self.offset as u64 + self.data.len() as u64
    }
}
#[derive(Debug)]
pub struct KipInfo {
    pub name: String,
    pub program_id: u64,
    pub version: u32,
    pub priority: u8,
    pub core: u8,
    pub flags: u8,
    pub stack_size: u32,
    pub capabilities: [u32; 32],
}
#[derive(Debug)]
pub struct Executable {
    pub kind: Kind,
    pub text: Segment,
    pub ro: Segment,
    pub data: Segment,
    pub bss_offset: u32,
    pub bss_size: u32,
    pub build_id: [u8; 32],
    pub mod0_offset: Option<u32>,
    pub kip: Option<KipInfo>,
}
/// Read the three NSO descriptors without decompressing program data.
/// The startup check and the full reader use the same offsets and flags.
#[derive(Clone, Copy)]
struct NsoSection {
    file: usize,
    memory: u32,
    size: u32,
    encoded: u32,
}

fn nso_section(header: &[u8], i: usize) -> Result<NsoSection> {
    let row = 0x10 + i * 16;
    let size = u32le(header, row + 8)?;
    let encoded = if u32le(header, 0xc)? & (1 << i) != 0 {
        u32le(header, 0x60 + i * 4)?
    } else {
        size
    };
    Ok(NsoSection {
        file: u32le(header, row)? as usize,
        memory: u32le(header, row + 4)?,
        size,
        encoded,
    })
}

pub(crate) fn inspect_nso(header: &[u8; 256], length: u64) -> Result<()> {
    if &header[..4] != b"NSO0" || length < 256 {
        return Err(Error::Invalid("program header"));
    }
    let module_name_size = u32le(header, 0x2c)?;
    if module_name_size != 0 {
        let name = u32le(header, 0x1c)?;
        if name < 256 || u64::from(name) + u64::from(module_name_size) > length {
            return Err(Error::Invalid("module name offset"));
        }
    }
    let mut ranges = [0..0, 0..0, 0..0];
    let mut memory_end = 0;
    for i in 0..3 {
        let part = nso_section(header, i)?;
        if part.size == 0 {
            if i == 0 || part.encoded != 0 {
                return Err(Error::Invalid("program section"));
            }
            continue;
        }
        let file = part.file as u64;
        let end = file + u64::from(part.encoded);
        if file < 256 || part.encoded == 0 || end > length || part.memory < memory_end {
            return Err(Error::Invalid("program section"));
        }
        memory_end = part.memory.checked_add(part.size).ok_or(FORMAT)?;
        if ranges[..i].iter().any(|r| r.start < end && file < r.end) {
            return Err(Error::Invalid("overlapping segments"));
        }
        ranges[i] = file..end;
    }
    Ok(())
}

impl Executable {
    pub fn parse(data: &[u8]) -> Result<Self> {
        Self::parse_limited(data, MAX_MODULE)
    }
    pub(crate) fn parse_limited(data: &[u8], limit: u64) -> Result<Self> {
        let kind = match data.get(..4) {
            Some(b"NSO0") => Kind::Nso,
            Some(b"KIP1") => Kind::Kip,
            _ if data.get(16..20) == Some(b"NRO0") => Kind::Nro,
            _ => return Err(Error::Unsupported),
        };
        let header = if kind == Kind::Nro { 0x80 } else { 0x100 };
        span(data, 0, header)?;
        let data = if kind == Kind::Nro {
            let size = u32le(data, 0x18)? as usize;
            if size < header {
                return Err(FORMAT);
            }
            span(data, 0, size)?
        } else {
            data
        };
        if kind == Kind::Nso {
            let name_len = u32le(data, 0x2c)? as usize;
            if name_len != 0 {
                let offset = u32le(data, 0x1c)? as usize;
                if offset < header {
                    return Err(Error::Invalid("module name offset"));
                }
                span(data, offset, name_len)?;
            }
        }
        let flags = match kind {
            Kind::Nro => 0,
            Kind::Nso => u32le(data, 0xc)?,
            Kind::Kip => data[0x1f] as u32,
        };
        let mut next = header;
        let mut budget = limit.min(MAX_MODULE);
        let mut prev_end = 0;
        let mut ranges = Vec::new();
        let mut read = |i: usize| -> Result<Segment> {
            let compressed = flags & (1 << i) != 0;
            let (file_at, mem_at, sz, stored) = match kind {
                Kind::Nro => {
                    let r = 0x20 + i * 8;
                    let p = u32le(data, r)?;
                    let n = u32le(data, r + 4)?;
                    (p as usize, p, n, n)
                }
                Kind::Nso => {
                    let part = nso_section(data, i)?;
                    (part.file, part.memory, part.size, part.encoded)
                }
                Kind::Kip => {
                    let r = 0x20 + i * 16;
                    let m = u32le(data, r + 8)?;
                    let p = next;
                    next = next.checked_add(m as usize).ok_or(LIMIT)?;
                    (p, u32le(data, r)?, u32le(data, r + 4)?, m)
                }
            };
            let end = mem_at as u64 + sz as u64;
            if sz > 0 {
                if (mem_at as u64) < prev_end
                    || end > u32::MAX as u64
                    || (kind != Kind::Nro && file_at < header)
                {
                    return Err(FORMAT);
                }
                prev_end = end;
                let file_end = file_at.checked_add(stored as usize).ok_or(LIMIT)?;
                if ranges.iter().any(|&(lo, hi)| file_at < hi && lo < file_end) {
                    return Err(Error::Invalid("overlapping segments"));
                }
                ranges.push((file_at, file_end));
            }
            budget = budget
                .checked_sub(sz as u64)
                .ok_or(Error::Limit("program"))?;
            let encoded = span(data, file_at, stored as usize)?;
            let mut buf = reserve(sz as usize)?;
            if compressed && sz > 0 {
                if kind == Kind::Kip {
                    unpack_blz(encoded, &mut buf)?
                } else if lz4_flex::block::decompress_into(encoded, &mut buf)
                    .map_err(|_| Error::Invalid("compressed section"))?
                    != buf.len()
                {
                    return Err(FORMAT);
                }
            } else {
                if stored != sz {
                    return Err(FORMAT);
                }
                buf.copy_from_slice(encoded);
            }
            if kind == Kind::Nso
                && flags & (1 << (i + 3)) != 0
                && <[u8; 32]>::from(Sha256::digest(&buf)) != bytes::<32>(data, 0xa0 + i * 32)?
            {
                return Err(Error::Integrity("program section"));
            }
            Ok(Segment {
                offset: mem_at,
                data: buf,
            })
        };
        let text = read(0)?;
        let ro = read(1)?;
        let writable = read(2)?;
        if text.data.is_empty() || text.offset % 4 != 0 || text.data.len() % 4 != 0 {
            return Err(Error::Invalid("code section"));
        }
        let (bss_offset, bss_size) = match kind {
            Kind::Nro => (writable.end() as u32, u32le(data, 0x38)?),
            Kind::Nso => (writable.end() as u32, u32le(data, 0x3c)?),
            Kind::Kip => (u32le(data, 0x50)?, u32le(data, 0x54)?),
        };
        if bss_size != 0
            && ((bss_offset as u64) < prev_end || bss_offset.checked_add(bss_size).is_none())
        {
            return Err(Error::Invalid("zero-filled section"));
        }
        let kip = if kind == Kind::Kip {
            let mut capabilities = [0; 32];
            for (i, word) in capabilities.iter_mut().enumerate() {
                *word = u32le(data, 0x80 + i * 4)?;
            }
            Some(KipInfo {
                name: field(&data[4..16])?.into(),
                program_id: u64le(data, 16)?,
                version: u32le(data, 24)?,
                priority: data[0x1c],
                core: data[0x1d],
                flags: flags as u8,
                stack_size: u32le(data, 0x3c)?,
                capabilities,
            })
        } else {
            None
        };
        let build_id = if kind == Kind::Kip {
            [0; 32]
        } else {
            bytes(data, 0x40)?
        };
        let mod0_offset = if kind == Kind::Nro {
            match u32le(data, 4)? {
                0 => None,
                offset => {
                    let m = span(data, offset as usize, 0x1c)?;
                    if !offset.is_multiple_of(4) || &m[..4] != b"MOD0" {
                        return Err(Error::Invalid("module header"));
                    }
                    let mapped_end = (data.len() as u64)
                        .checked_add(bss_size as u64)
                        .ok_or(LIMIT)?;
                    for p in (4..0x1c).step_by(4) {
                        let delta = u32le(m, p)? as i32;
                        let target = offset as i64 + delta as i64;
                        if target < 0 || target as u64 > mapped_end {
                            return Err(Error::Invalid("module reference"));
                        }
                    }
                    Some(offset)
                }
            }
        } else {
            None
        };
        Ok(Self {
            kind,
            text,
            ro,
            data: writable,
            bss_offset,
            bss_size,
            build_id,
            mod0_offset,
            kip,
        })
    }
    pub fn footprint(&self) -> u64 {
        [
            self.text.end(),
            self.ro.end(),
            self.data.end(),
            self.bss_offset as u64 + self.bss_size as u64,
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }
    pub fn storage_bytes(&self) -> u64 {
        (self.text.data.len() + self.ro.data.len() + self.data.data.len()) as u64
    }
}

// KIP BLZ reads a compressed suffix backwards. Reach only bytes already
// emitted. Do not permit the encoded stream to overwrite unconsumed input.
fn unpack_blz(src: &[u8], out: &mut [u8]) -> Result<()> {
    let footer = src.len().checked_sub(12).ok_or(FORMAT)?;
    let compressed = u32le(src, footer)? as usize;
    let skip = u32le(src, footer + 4)? as usize;
    let extra = u32le(src, footer + 8)? as usize;
    if skip < 12
        || skip > compressed
        || compressed > src.len()
        || src.len().checked_add(extra) != Some(out.len())
    {
        return Err(FORMAT);
    }
    let prefix = src.len() - compressed;
    out[..prefix].copy_from_slice(&src[..prefix]);
    let mut input = src.len() - skip;
    let mut end = out.len();
    let mut pop = || -> Result<u8> {
        if input <= prefix {
            return Err(FORMAT);
        }
        input -= 1;
        Ok(src[input])
    };
    while end > prefix {
        let flags = pop()?;
        for bit in (0..8).rev() {
            if end == prefix {
                break;
            }
            if flags & (1 << bit) == 0 {
                end -= 1;
                out[end] = pop()?;
            } else {
                let hi = pop()?;
                let lo = pop()?;
                let cmd = u16::from_le_bytes([lo, hi]) as usize;
                let distance = 3 + (cmd & 0xfff);
                let count = (3 + (cmd >> 12)).min(end - prefix);
                if end.checked_add(distance).ok_or(LIMIT)? > out.len() {
                    return Err(Error::Invalid("back reference"));
                }
                for _ in 0..count {
                    end -= 1;
                    out[end] = out[end + distance];
                }
            }
        }
    }
    Ok(())
}
