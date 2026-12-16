//! Formats that the Metal backend can sample without first expanding a
//! picture on the CPU. Codes follow Graphics.Gpu/Image/FormatTable.cs.
use super::{Error, Format};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocks {
    Bc6Signed,
    Bc6Unsigned,
    Bc7,
    Etc2Rgb,
    Etc2RgbA1,
    Astc4x4,
    Astc5x4,
    Astc5x5,
    Astc6x5,
    Astc6x6,
    Astc8x5,
    Astc8x6,
    Astc8x8,
    Astc10x5,
    Astc10x6,
    Astc10x8,
    Astc10x10,
    Astc12x10,
    Astc12x12,
}
impl Blocks {
    pub(super) fn parse(code: u32, swizzle: [u32; 4]) -> Result<Format, Error> {
        use Blocks::*;
        let kind = match code {
            0x7ff90 => Bc6Signed,
            0x7ff91 => Bc6Unsigned,
            0x24917 => Bc7,
            0x24906 => Etc2Rgb,
            0x2490a => Etc2RgbA1,
            0x24940 => Astc4x4,
            0x24950 => Astc5x4,
            0x24941 => Astc5x5,
            0x24951 => Astc6x5,
            0x24942 => Astc6x6,
            0x24955 => Astc8x5,
            0x24952 => Astc8x6,
            0x24944 => Astc8x8,
            0x24956 => Astc10x5,
            0x24957 => Astc10x6,
            0x24953 => Astc10x8,
            0x24945 => Astc10x10,
            0x24954 => Astc12x10,
            0x24946 => Astc12x12,
            _ => return Err(Error::UnsupportedFormat(code)),
        };
        match swizzle {
            [2, 3, 4, 5] => Ok(Format::Native(kind)),
            [2, 3, 4, 7] if matches!(kind, Bc6Signed | Bc6Unsigned | Etc2Rgb) => {
                Ok(Format::Native(kind))
            }
            _ => Err(Error::UnsupportedSwizzle(swizzle)),
        }
    }

    /// Width and height in pixels, then bytes per block.
    pub fn geometry(self) -> [u32; 3] {
        use Blocks::*;
        match self {
            Bc6Signed | Bc6Unsigned | Bc7 | Astc4x4 => [4, 4, 16],
            Etc2Rgb | Etc2RgbA1 => [4, 4, 8],
            Astc5x4 => [5, 4, 16],
            Astc5x5 => [5, 5, 16],
            Astc6x5 => [6, 5, 16],
            Astc6x6 => [6, 6, 16],
            Astc8x5 => [8, 5, 16],
            Astc8x6 => [8, 6, 16],
            Astc8x8 => [8, 8, 16],
            Astc10x5 => [10, 5, 16],
            Astc10x6 => [10, 6, 16],
            Astc10x8 => [10, 8, 16],
            Astc10x10 => [10, 10, 16],
            Astc12x10 => [12, 10, 16],
            Astc12x12 => [12, 12, 16],
        }
    }
    pub fn srgb(self) -> bool {
        !matches!(self, Self::Bc6Signed | Self::Bc6Unsigned)
    }
    pub fn requires_bc(self) -> bool {
        matches!(self, Self::Bc6Signed | Self::Bc6Unsigned | Self::Bc7)
    }
}
