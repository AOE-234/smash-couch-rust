//! Little-endian packed input, four-byte row alignment.

use super::{Error, Result, align, mul, zeros};

fn convert(src: &[u8], width: usize, bytes: usize, expand: impl Fn(u32) -> u32) -> Result<Vec<u8>> {
    if width == 0 {
        return Err(Error::Invalid);
    }

    let row = mul(width, bytes)?;
    let pitch = align(row, 4)?;
    let out_pitch = align(mul(row, 2)?, 4)?;

    if !src.len().is_multiple_of(pitch) {
        return Err(Error::Invalid);
    }

    let mut out = zeros(mul(src.len(), 2)?)?;

    for (s, d) in src.chunks_exact(pitch).zip(out.chunks_exact_mut(out_pitch)) {
        for (p, q) in s[..row]
            .chunks_exact(bytes)
            .zip(d.chunks_exact_mut(bytes * 2))
        {
            let v = if bytes == 1 {
                p[0] as u32
            } else {
                u16::from_le_bytes([p[0], p[1]]) as u32
            };

            q.copy_from_slice(&expand(v).to_le_bytes()[..bytes * 2]);
        }
    }

    Ok(out)
}

pub fn r4g4_to_r4g4b4a4(src: &[u8], width: usize) -> Result<Vec<u8>> {
    convert(src, width, 1, |v| v)
}

pub fn r5g6b5_to_rgba8(src: &[u8], width: usize) -> Result<Vec<u8>> {
    convert(src, width, 2, |v| {
        let rb = (v << 3 & 0xf8) | (v << 8 & 0xf80000);

        0xff000000 | rb | (rb >> 5 & 0x070007) | (v << 5 & 0xfc00) | (v >> 1 & 0x300)
    })
}

pub fn r5g5b5_to_rgba8(src: &[u8], width: usize, force_alpha: bool) -> Result<Vec<u8>> {
    convert(src, width, 2, |v| {
        let a = if force_alpha { 1 } else { v >> 15 };

        let rgb = (v << 3 & 0xf8) | (v << 6 & 0xf800) | (v << 9 & 0xf80000);

        (a * 0xff000000) | rgb | (rgb >> 5 & 0x070707)
    })
}

pub fn a1b5g5r5_to_rgba8(src: &[u8], width: usize) -> Result<Vec<u8>> {
    convert(src, width, 2, |v| {
        let rgb = (v >> 8 & 0xf8) | (v << 5 & 0xf800) | (v << 18 & 0xf80000);

        ((v >> 15) * 0xff000000) | rgb | (rgb >> 5 & 0x070707)
    })
}

pub fn r4g4b4a4_to_rgba8(src: &[u8], width: usize) -> Result<Vec<u8>> {
    convert(src, width, 2, |v| {
        ((v & 15) | (v << 4 & 0xf00) | (v << 8 & 0xf0000) | (v << 12 & 0xf000000)) * 17
    })
}
