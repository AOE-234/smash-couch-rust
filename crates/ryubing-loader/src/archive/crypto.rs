//! Storage transformations from LibHac 0.19.0 (Alex Barney, MIT).
//! Only accepts supplied bytes. No embedded keys, key discovery, or output.
use super::*;
use aes::Aes128;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use zeroize::Zeroize;

/// Parse recognized material once, without retaining the input or copying
/// unrelated lines. No key or ticket type implements Debug or Display.
pub(super) struct Keys {
    headers: Option<(Aes128, Aes128)>,
    areas: std::collections::BTreeMap<(u8, u8), Aes128>,
    titles: std::collections::BTreeMap<u8, Aes128>,
    tickets: std::collections::BTreeMap<[u8; 16], Zeroizing<[u8; 16]>>,
}

fn fixed<const N: usize>(value: &str) -> Result<Zeroizing<[u8; N]>> {
    if value.len() != 2 * N || !value.is_ascii() {
        return Err(Error::KeyFile);
    }
    let mut key = Zeroizing::new([0u8; N]);
    for (b, pair) in key.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
        let nibble = |n: u8| {
            (n as char)
                .to_digit(16)
                .map(|x| x as u8)
                .ok_or(Error::KeyFile)
        };
        *b = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    if key.iter().all(|v| *v == 0) {
        return Err(Error::KeyFile);
    }
    Ok(key)
}
fn cipher(key: &[u8]) -> Result<Aes128> {
    Aes128::new_from_slice(key).map_err(|_| Error::KeyFile)
}
impl Keys {
    pub(super) fn new(file: &[u8]) -> Result<Self> {
        if file.len() > 4 * 1024 * 1024 || file.contains(&0) {
            return Err(Error::KeyFile);
        }
        let text = std::str::from_utf8(file).map_err(|_| Error::KeyFile)?;
        let mut keys = Self {
            headers: None,
            areas: Default::default(),
            titles: Default::default(),
            tickets: Default::default(),
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let name = key.trim();
            if name.len() > 40 || !name.is_ascii() {
                continue;
            }
            if name.eq_ignore_ascii_case("header_key") {
                if keys.headers.is_some() {
                    return Err(Error::KeyFile);
                }
                let key = fixed::<32>(value.trim())?;
                keys.headers = Some((cipher(&key[..16])?, cipher(&key[16..])?));
                continue;
            }
            let Some((kind, revision)) = name.rsplit_once('_') else {
                continue;
            };
            if revision.len() != 2 {
                continue;
            }
            let Ok(revision) = u8::from_str_radix(revision, 16) else {
                continue;
            };
            let slot = match kind.to_ascii_lowercase().as_str() {
                "key_area_key_application" => 0,
                "key_area_key_ocean" => 1,
                "key_area_key_system" => 2,
                "titlekek" => 3,
                _ => continue,
            };
            // A key file can leave unused generations blank or zeroed.
            // They cannot authorize a read and must not break other titles.
            if value.trim().is_empty() || value.trim().bytes().all(|v| v == b'0') {
                continue;
            }
            let key = fixed::<16>(value.trim())?;
            let value = cipher(&key[..])?;
            let old = if slot == 3 {
                keys.titles.insert(revision, value)
            } else {
                keys.areas.insert((slot, revision), value)
            };
            if old.is_some() {
                return Err(Error::KeyFile);
            }
        }
        Ok(keys)
    }
    pub(super) fn ticket(&mut self, ticket: &[u8]) -> Result<()> {
        // LibHac Ticket.Read, offsets relative to the body after signature padding.
        let base = match u32le(ticket, 0)? {
            0x10000 | 0x10003 => 0x240,
            0x10001 | 0x10004 => 0x140,
            0x10002 | 0x10005 => 0x80,
            _ => return Err(Error::UnsupportedArchive),
        };
        let body = span(ticket, base, 0x180)?;
        if body[0x141] != 0 {
            return Err(Error::UnsupportedArchive);
        }
        let rights = bytes(body, 0x160)?;
        if rights == [0; 16]
            || self
                .tickets
                .insert(rights, Zeroizing::new(bytes(body, 0x40)?))
                .is_some()
        {
            return Err(Error::Invalid("game ticket"));
        }
        Ok(())
    }
    pub(super) fn header(&self, bytes: &mut [u8; HEADER]) -> Result<()> {
        if &bytes[0x200..0x204] == b"NCA3" {
            return Ok(());
        }
        if &bytes[0x200..0x203] == b"NCA" {
            return Err(Error::UnsupportedArchive);
        }
        let (data, tweak) = self.headers.as_ref().ok_or(Error::KeyFile)?;
        for (i, chunk) in bytes.as_chunks_mut::<512>().0.iter_mut().enumerate() {
            xts_sector(chunk, i as u64, data, tweak);
        }
        match &bytes[0x200..0x204] {
            b"NCA3" => Ok(()),
            b"NCA0" | b"NCA2" => Err(Error::UnsupportedArchive),
            _ => Err(Error::KeyFile),
        }
    }
    fn content(&self, h: &[u8; HEADER], index: usize) -> Result<Aes128> {
        let revision = h[0x206].max(h[0x220]).saturating_sub(1);
        let rights: [u8; 16] = bytes(h, 0x230)?;
        let (key, wrapped): (&Aes128, &[u8]) = if rights == [0; 16] {
            (
                self.areas.get(&(h[0x207], revision)).ok_or(Error::Access)?,
                span(h, 0x300 + index * 16, 16)?,
            )
        } else {
            if index != 2 {
                return Err(Error::UnsupportedArchive);
            }
            (
                self.titles.get(&revision).ok_or(Error::Access)?,
                self.tickets.get(&rights).ok_or(Error::Access)?.as_slice(),
            )
        };
        let mut block = Array::from(<[u8; 16]>::try_from(wrapped).map_err(|_| Error::Access)?);
        key.decrypt_block(&mut block);
        let result = cipher(block.as_slice());
        block.as_mut_slice().zeroize();
        result
    }
    pub(super) fn section(&self, header: &[u8; HEADER], fs: &[u8]) -> Result<Transform> {
        Ok(match fs[4] {
            1 => Transform::Plain,
            2 => Transform::Sector(Box::new((
                self.content(header, 0)?,
                self.content(header, 1)?,
            ))),
            3 => Transform::Counter(Box::new(self.content(header, 2)?), u64le(fs, 0x140)?),
            _ => return Err(Error::UnsupportedArchive),
        })
    }
}

fn xts_sector(chunk: &mut [u8], index: u64, data: &Aes128, tweak: &Aes128) {
    // LibHac counts sectors in big endian. Its GF(2^128) tweak is little endian.
    let mut block = Array::from(u128::from(index).to_be_bytes());
    tweak.encrypt_block(&mut block);
    let mut mask = u128::from_le_bytes(block.into());
    for slice in chunk.as_chunks_mut::<16>().0 {
        let x = mask.to_le_bytes();
        for (byte, (&a, b)) in block.iter_mut().zip(slice.iter().zip(x)) {
            *byte = a ^ b;
        }
        data.decrypt_block(&mut block);
        for (a, (&b, c)) in slice.iter_mut().zip(block.iter().zip(x)) {
            *a = b ^ c;
        }
        mask = (mask << 1) ^ (0x87 & 0u128.wrapping_sub(mask >> 127));
    }
    block.as_mut_slice().zeroize();
    mask.zeroize();
}
pub(super) enum Transform {
    Plain,
    Sector(Box<(Aes128, Aes128)>),
    Counter(Box<Aes128>, u64),
}
impl Transform {
    pub(super) fn apply(&self, absolute: u64, relative: u64, data: &mut [u8]) -> Result<()> {
        match self {
            Self::Plain => {}
            Self::Sector(pair) => {
                if !relative.is_multiple_of(512) || !data.len().is_multiple_of(512) {
                    return Err(Error::UnsupportedArchive);
                }
                for (i, sector) in data.as_chunks_mut::<512>().0.iter_mut().enumerate() {
                    xts_sector(sector, relative / 512 + i as u64, &pair.0, &pair.1);
                }
            }
            Self::Counter(cipher, hi) => {
                let mut cursor = absolute;
                let mut remaining = data;
                while !remaining.is_empty() {
                    let mut stream = Array::from(
                        (u128::from(*hi) << 64 | u128::from(cursor / 16)).to_be_bytes(),
                    );
                    cipher.encrypt_block(&mut stream);
                    let skip = (cursor % 16) as usize;
                    let take = remaining.len().min(16 - skip);
                    for (b, &k) in remaining[..take].iter_mut().zip(&stream[skip..]) {
                        *b ^= k;
                    }
                    stream.as_mut_slice().zeroize();
                    remaining = &mut remaining[take..];
                    cursor = cursor.checked_add(take as u64).ok_or(LIMIT)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Independent OpenSSL test vectors, generated with the counting bytes
    // 1..=32 as input keys. Neither vector comes from a console or a game.
    #[test]
    fn xts_tweak_matches_a_nonzero_sector_and_three_successive_blocks() {
        let keys: Vec<_> = (1..=32u8).collect();
        let mut data=fixed::<48>("991f948eac4de91d78fc49df7dc0624dc67f357b36b08ab82fa0e63e872b0a7b32ae6ce79ccb17ed9fa051b5957fed86").unwrap();
        xts_sector(
            &mut data[..],
            5,
            &cipher(&keys[..16]).unwrap(),
            &cipher(&keys[16..]).unwrap(),
        );
        assert_eq!(data[..], (0..48).collect::<Vec<u8>>());
    }
    #[test]
    fn unaligned_partial_ctr_window_matches_an_independent_reference() {
        let keys: Vec<_> = (1..=16u8).collect();
        let mut data=fixed::<64>("3a4c27dcd12e7e8a8466982c81873f8c4d355dd24909b52950ab1d6b33a4a1efeeb5a1b3b248a78fb8f53f6dae8bfd17b301740c8cab8ae4a68324cd7be48471").unwrap();
        let c = Transform::Counter(Box::new(cipher(&keys).unwrap()), 0x123456789);
        c.apply(0x60d, 13, &mut data[13..61]).unwrap();
        assert_eq!(data[13..61], (13..61).collect::<Vec<u8>>());
        assert_eq!(data[0], 0x3a);
        assert_eq!(data[63], 0x71);
    }
}
