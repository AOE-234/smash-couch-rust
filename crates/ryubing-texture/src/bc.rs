//! One 2D image from Ryubing's BCnDecoder. Input is the ordered 4 by 4
//! blocks for one level after pitch removal or block-linear conversion.
//! Keep all row padding zero and honor the caller's allocation budget.
use super::{Error, Result, align, mul, require, zeros};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bc {
    Bc1,
    Bc2,
    Bc3,
    Bc4,
    Bc4Signed,
    Bc5,
    Bc5Signed,
}

impl Bc {
    pub const fn block_bytes(self) -> usize {
        match self {
            Self::Bc1 | Self::Bc4 | Self::Bc4Signed => 8,
            _ => 16,
        }
    }
    pub const fn channels(self) -> usize {
        match self {
            Self::Bc4 | Self::Bc4Signed => 1,
            Self::Bc5 | Self::Bc5Signed => 2,
            _ => 4,
        }
    }
    pub fn stride(self, width: usize) -> Result<usize> {
        align(mul(width, self.channels())?, 4)
    }
    pub fn decoded_len(self, width: usize, height: usize) -> Result<usize> {
        if width == 0 || height == 0 {
            return Err(Error::Invalid);
        }
        mul(self.stride(width)?, height)
    }

    pub fn decode(
        self,
        data: &[u8],
        width: usize,
        height: usize,
        budget: usize,
    ) -> Result<Vec<u8>> {
        let len = self.decoded_len(width, height)?;
        if len > budget {
            return Err(Error::Allocation);
        }
        let columns = width.div_ceil(4);
        let row_bytes = mul(columns, self.block_bytes())?;
        let need = mul(row_bytes, height.div_ceil(4))?;
        require(data.len(), need)?;
        if data.len() != need {
            return Err(Error::Bounds);
        }
        let mut result = zeros(len)?;
        let channels = self.channels();
        let stride = self.stride(width)?;
        for (by, row) in data.chunks(row_bytes).enumerate() {
            let rows = (height - by * 4).min(4);
            for (bx, input) in row.chunks(self.block_bytes()).enumerate() {
                let start = by * 4 * stride + bx * 4 * channels;
                let bytes = (width - bx * 4).min(4) * channels;
                let tile = self.tile(input)?;
                for y in 0..rows {
                    let to = start + y * stride;
                    let from = y * 4 * channels;
                    result[to..to + bytes].copy_from_slice(&tile[from..from + bytes]);
                }
            }
        }
        Ok(result)
    }

    fn tile(self, input: &[u8]) -> Result<[u8; 64]> {
        let mut result = [0; 64];
        let first = input.first_chunk::<8>().ok_or(Error::Bounds)?;
        let second = || {
            input
                .get(8..)
                .and_then(|v| v.first_chunk::<8>())
                .ok_or(Error::Bounds)
        };
        match self {
            Self::Bc1 | Self::Bc2 | Self::Bc3 => {
                let bc1 = self == Self::Bc1;
                let block = if bc1 { first } else { second()? };
                let palette = colors(block, bc1);
                let bits = u64::from_le_bytes(*block) >> 32;
                let alpha = match self {
                    Self::Bc2 => {
                        let n = u64::from_le_bytes(*first);
                        std::array::from_fn(|i| ((n >> (4 * i)) as u8 & 15) * 17)
                    }
                    Self::Bc3 => channel(first, false),
                    _ => [255; 16],
                };
                for (i, a) in alpha.iter().enumerate() {
                    let value = palette[((bits >> (2 * i)) & 3) as usize];
                    result[i * 4..i * 4 + 4].copy_from_slice(&value);
                    if !bc1 {
                        result[i * 4 + 3] = *a;
                    }
                }
            }
            Self::Bc4 | Self::Bc4Signed => {
                result[..16].copy_from_slice(&channel(first, self == Self::Bc4Signed));
            }
            Self::Bc5 | Self::Bc5Signed => {
                let signed = self == Self::Bc5Signed;
                let left = channel(first, signed);
                let right = channel(second()?, signed);
                for i in 0..16 {
                    result[i * 2] = left[i];
                    result[i * 2 + 1] = right[i];
                }
            }
        }
        Ok(result)
    }
}

fn rgb565(value: u16) -> [u8; 4] {
    let r = (value >> 11) as u8;
    let g = ((value >> 5) & 63) as u8;
    let b = (value & 31) as u8;
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
        255,
    ]
}

fn colors(b: &[u8; 8], bc1: bool) -> [[u8; 4]; 4] {
    let a = u16::from_le_bytes([b[0], b[1]]);
    let z = u16::from_le_bytes([b[2], b[3]]);
    let x = rgb565(a);
    let y = rgb565(z);
    let mix = |l: u16, r: u16| {
        std::array::from_fn(|i| ((l * u16::from(x[i]) + r * u16::from(y[i])) / (l + r)) as u8)
    };
    if bc1 && a <= z {
        [x, y, mix(1, 1), [0; 4]]
    } else {
        [x, y, mix(2, 1), mix(1, 2)]
    }
}

fn channel(block: &[u8; 8], signed: bool) -> [u8; 16] {
    let channel = |b: u8| {
        if signed {
            i16::from(b as i8)
        } else {
            i16::from(b)
        }
    };
    let a = channel(block[0]);
    let b = channel(block[1]);
    let mut table = [block[0], block[1], 0, 0, 0, 0, 0, 255];
    let n = if a > b { 7_i16 } else { 5 };
    if n == 5 && signed {
        table[6] = 0x80;
        table[7] = 0x7f;
    }
    // The signed version truncates toward zero before storing the low byte.
    for i in 1..n {
        table[i as usize + 1] = (((n - i) * a + i * b) / n) as u8;
    }
    let bits = u64::from_le_bytes(*block) >> 16;
    std::array::from_fn(|i| table[((bits >> (3 * i)) & 7) as usize])
}

#[cfg(test)]
mod tests;
