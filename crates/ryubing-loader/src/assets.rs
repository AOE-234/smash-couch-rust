//! ProcessLoader.LoadNro and the optional NRO asset container. Offsets
//! inside ASET are relative to its own magic, never to the host filesystem.
use crate::{Error, FORMAT, LIMIT, Result, bytes, reserve, span, u32le, u64le};
use std::ops::Range;

#[derive(Debug, Default)]
pub struct Assets {
    pub control: Option<Control>,
    pub romfs: Option<crate::ProgramData>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    pub program_id: u64,
    pub display_version: [u8; 16],
    pub switch_locked: bool,
    pub supported_languages: u32,
}

impl Control {
    pub fn parse(nacp: &[u8]) -> Result<Self> {
        if nacp.len() != 0x4000 {
            return Err(Error::Invalid("application settings size"));
        }
        let presence = u64le(nacp, 0x3038)?;
        let owner = u64le(nacp, 0x3078)?;
        let add_on = u64le(nacp, 0x3070)?;
        let program_id = if presence != 0 {
            presence
        } else if owner != 0 {
            owner
        } else if add_on != 0 {
            add_on.checked_sub(0x1000).ok_or(FORMAT)?
        } else {
            0
        };
        Ok(Self {
            program_id,
            display_version: bytes(nacp, 0x3060)?,
            switch_locked: match nacp[0x3026] {
                0 => false,
                1 => true,
                _ => return Err(Error::Invalid("user switching setting")),
            },
            supported_languages: u32le(nacp, 0x302c)?,
        })
    }
}

impl Assets {
    pub(crate) fn nro(data: &[u8]) -> Result<Self> {
        let end = u32le(data, 0x18)? as usize;
        let suffix = data.get(end..).ok_or(FORMAT)?;
        if suffix.is_empty() || suffix.iter().all(|b| *b == 0) {
            return Ok(Self::default());
        }
        let header = span(suffix, 0, 0x38)?;
        if &header[..4] != b"ASET" || u32le(header, 4)? != 0 {
            return Err(Error::Invalid("program assets"));
        }
        let mut regions = Vec::<Range<usize>>::new();
        let mut result = Self::default();
        for (i, entry) in header[8..].as_chunks::<16>().0.iter().enumerate() {
            let size = usize::try_from(u64le(entry, 8)?).map_err(|_| LIMIT)?;
            if size == 0 {
                continue;
            }
            let start = usize::try_from(u64le(entry, 0)?).map_err(|_| LIMIT)?;
            let end = start.checked_add(size).ok_or(LIMIT)?;
            if start < header.len() || regions.iter().any(|r| r.start < end && start < r.end) {
                return Err(FORMAT);
            }
            let src = span(suffix, start, size)?;
            regions.push(start..end);
            match i {
                0 => {} // Icons are never executable or exposed as file paths.
                1 => result.control = Some(Control::parse(src)?),
                2 => {
                    if size > 128 * 1024 * 1024 {
                        return Err(Error::Limit("embedded program data"));
                    }
                    let mut data = reserve(size)?;
                    data.copy_from_slice(src);
                    result.romfs = Some(data.into_boxed_slice().into());
                }
                _ => return Err(FORMAT),
            }
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Vec<u8> {
        let mut n = vec![0; 0x80 + 0x38 + 0x4000 + 5];
        n[16..20].copy_from_slice(b"NRO0");
        n[24] = 0x80;
        n[0x24] = 0x80;
        n[0x30] = 0x80;
        let b = &mut n[0x80..];
        b[..4].copy_from_slice(b"ASET");
        b[24..32].copy_from_slice(&0x38u64.to_le_bytes());
        b[32..40].copy_from_slice(&0x4000u64.to_le_bytes());
        b[40..48].copy_from_slice(&0x4038u64.to_le_bytes());
        b[48..56].copy_from_slice(&5u64.to_le_bytes());
        let settings = &mut b[0x38..];
        settings[0x3060..0x3063].copy_from_slice(b"2.1");
        settings[0x3070..0x3078].copy_from_slice(&0x12345000u64.to_le_bytes());
        settings[0x3026] = 1;
        settings[0x4000..].copy_from_slice(b"hello");
        n
    }
    #[test]
    fn process_receives_only_the_data_partition_and_checked_control_fields() {
        let n = fixture();
        let image = crate::ProcessImage::standalone(&n).unwrap();
        let c = image.assets.control.unwrap();
        assert_eq!(c.program_id, 0x12344000);
        assert!(c.switch_locked);
        assert_eq!(&c.display_version[..4], b"2.1\0");
        assert_eq!(image.assets.romfs.unwrap().read_at(0, 5).unwrap(), b"hello");
        assert_eq!(image.modules[0].1.text.data.len(), 0x80);
    }
    #[test]
    fn rejects_aliases_wraparound_partial_data_and_unsupported_header_versions() {
        let n = fixture();
        for pos in [0, 55, 56, 0x4037, 0x4038, u64::MAX] {
            let mut bad = n.clone();
            bad[0xa8..0xb0].copy_from_slice(&pos.to_le_bytes());
            if pos == 0x4038 {
                bad.pop();
            }
            assert!(Assets::nro(&bad).is_err());
        }
        let mut bad = n;
        bad[0x84] = 1;
        assert!(Assets::nro(&bad).is_err());
    }
}
