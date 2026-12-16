//! ProcessLoader.LoadNro and the optional NRO asset container. Offsets
//! inside ASET are relative to its own magic, never to the host filesystem.
use crate::{Error, FORMAT, LIMIT, Result, bytes, reserve, span, u32le, u64le};
use std::ops::Range;

#[derive(Debug, Default)]
pub struct Assets {
    pub control: Option<Control>,
    pub romfs: Option<crate::ProgramData>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    /// Only the American and British English entries are candidates.
    pub english_title: Option<String>,
    pub program_id: u64,
    pub display_version: [u8; 16],
    pub switch_locked: bool,
    pub supported_languages: u32,
}

fn display_name(table: &[u8]) -> Option<String> {
    for offset in [0, 0x300] {
        let Some(raw) = table.get(offset..offset + 0x200) else {
            continue;
        };
        let Ok(label) = crate::field(raw) else {
            continue;
        };
        let name = label.trim();
        if name.is_empty()
            || name.chars().count() > 128
            || !name.chars().all(|c| {
                c.is_ascii_graphic()
                    || c == ' '
                    || matches!(
                        c,
                        '™' | '®'
                            | '©'
                            | '’'
                            | '“'
                            | '”'
                            | '–'
                            | '—'
                            | '…'
                            | '·'
                            | 'é'
                            | 'É'
                    )
            })
        {
            continue;
        }
        return Some(name.to_owned());
    }
    None
}

fn english_title(nacp: &[u8]) -> Option<String> {
    use flate2::{Decompress, FlushDecompress, Status};
    match nacp[0x3215] {
        0 => display_name(&nacp[..0x3000]),
        1 => {
            // libnx NacpLanguageEntryData stores 32 raw DEFLATE entries.
            // One sentinel byte distinguishes a full table from overrun.
            let length = u16::from_le_bytes([nacp[0], nacp[1]]) as usize;
            let compressed = nacp[2..0x3000].get(..length)?;
            let mut table = vec![0; 0x6001];
            let mut reader = Decompress::new(false);
            let status = reader
                .decompress(compressed, &mut table, FlushDecompress::Finish)
                .ok()?;
            if status != Status::StreamEnd
                || reader.total_in() != length as u64
                || reader.total_out() != 0x6000
            {
                return None;
            }
            display_name(&table[..0x6000])
        }
        _ => None,
    }
}

impl Control {
    /// Keep the original version bytes for the emulated system. Display only
    /// a short version string that can safely fit on one line in the Mac UI.
    pub fn version_text(&self) -> Option<&str> {
        let version = crate::field(&self.display_version).ok()?.trim();
        (version.bytes().any(|b| b.is_ascii_digit())
            && version.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b' ')
            }))
        .then_some(version)
    }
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
            english_title: english_title(nacp),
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
    #[test]
    fn english_entries_have_precedence_and_stay_on_one_line() {
        let mut data = vec![0; 0x4000];
        data[0x300..0x309].copy_from_slice(b"Sea birds");
        data[0x600..0x608].copy_from_slice(b"Not used");
        assert_eq!(
            Control::parse(&data).unwrap().english_title.as_deref(),
            Some("Sea birds")
        );
        data[..9].copy_from_slice(b"Sun birds");
        assert_eq!(
            Control::parse(&data).unwrap().english_title.as_deref(),
            Some("Sun birds")
        );
        data[3] = b'\n';
        data[0x3060..0x3066].copy_from_slice(b"5.0\nhi");
        let fallback = Control::parse(&data).unwrap();
        assert_eq!(fallback.english_title.as_deref(), Some("Sea birds"));
        assert!(fallback.version_text().is_none());
        data[0x300] = 0xff;
        assert!(Control::parse(&data).unwrap().english_title.is_none());
    }
    #[test]
    fn newer_raw_deflate_titles_are_exactly_bounded() {
        // Independent zlib raw DEFLATE stream. The second English slot
        // contains "Sea Bird" in an otherwise blank 24,576-byte table.
        let raw = [
            237, 208, 49, 13, 0, 32, 12, 0, 176, 73, 65, 11, 22, 80, 64, 50, 142, 189, 248, 63, 16,
            193, 185, 86, 66, 35, 160, 175, 117, 246, 152, 117, 211, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 240, 235, 1,
        ];
        let mut data = vec![0; 0x4000];
        data[0x3215] = 1;
        data[0] = raw.len() as u8;
        data[2..2 + raw.len()].copy_from_slice(&raw);
        assert_eq!(
            Control::parse(&data).unwrap().english_title.as_deref(),
            Some("Sea Bird")
        );
        for len in [0, 1, 58, 60, 0x2fff, 0xffffu16] {
            data[..2].copy_from_slice(&len.to_le_bytes());
            assert!(Control::parse(&data).unwrap().english_title.is_none());
        }
        data[0x3215] = 2;
        assert!(Control::parse(&data).unwrap().english_title.is_none());
    }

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
