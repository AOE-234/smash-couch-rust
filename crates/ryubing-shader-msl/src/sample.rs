// SPDX-License-Identifier: MIT
// Derived from Ryujinx.Graphics.Shader.
// Copyright (c) Ryujinx Team and Contributors

//! Pure Maxwell TEX/TEXS operand decoder for direct 2D float sampling.
//!
//! The caller validates fragment stage, texture and sampler state, and
//! constant-buffer bounds. No registers or guest memory are accessed.
//!
//! Bit ranges are inclusive, numbered from the least significant bit.
//!
//! Common fields:
//!   7:0   Dest       First destination register
//!  15:8   SrcA       First coordinate register
//!  18:16  Pred       PT (7)
//!  19     PredInv    0
//!  27:20  SrcB       TEXS second coordinate, unused by accepted TEX modes
//!  48:36  TidB       Texture handle offset in 32-bit words
//!  49     Nodep      0
//!
//! TEX:
//!  30:28  Dim        2 (2D)
//!  34:31  WMask      Nonzero RGBA bit mask, R is bit 0
//!  35     Ndv        0
//!  50     Dc         0
//!  53:51  DestPred   PT (7)
//!  54     Aoffi      0
//!  57:55  Lod        0 automatic, 1 explicit zero
//!  58     Lc         0
//!  63:59  Opcode     11000
//!
//! TEXS:
//!  35:28  Dest2      Second destination pair, or RZ for one pair
//!  52:50  WMask      Index into TEXS_MASKS
//!  56:53  Target     1 automatic 2D, 2 level-zero 2D
//!  63:57  Opcode     1101100 (32-bit lanes)

use std::fmt;

const PT: u64 = 7;
const RZ: u8 = 255;
const TEX: u64 = 0b11000;
const TEXS: u64 = 0b1101100;
const NODEP: u64 = 1 << 49;
const TEX_UNSUPPORTED: u64 = (1 << 35)  // Ndv
    | (1 << 50)                       // Dc
    | (1 << 54)                       // Aoffi
    | (1 << 58); // Lc

// InstEmitTexture._maskLut, indexed by (Dest2 != RZ, WMask).
// A zero entry is unsupported.
const TEXS_MASKS: [[u8; 8]; 2] = [
    [0x1, 0x2, 0x4, 0x8, 0x3, 0x9, 0xa, 0xc],
    [0x7, 0xb, 0xd, 0xe, 0xf, 0x0, 0x0, 0x0],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Auto,
    LevelZero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Coordinate registers in U, V order.
    pub coords: [u8; 2],
    pub mode: Mode,
    /// TidB in words in the currently selected texture constant buffer.
    pub handle_word_offset: u16,
    /// Destination GPR for each sampled component in R, G, B, A order.
    /// None means that component is not selected.
    pub rgba: [Option<u8>; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Opcode,
    Predicate,
    Modifier,
    Target,
    Lod,
    WriteMask,
    RegisterSpan,
    OverlappingDestinations,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Opcode => "unsupported texture opcode",
            Self::Predicate => "unsupported predicate encoding",
            Self::Modifier => "unsupported texture modifier",
            Self::Target => "unsupported texture target",
            Self::Lod => "unsupported LOD mode",
            Self::WriteMask => "invalid component selection",
            Self::RegisterSpan => "register span reaches or exceeds RZ",
            Self::OverlappingDestinations => "overlapping destination registers",
        })
    }
}

impl std::error::Error for Error {}

fn gpr(base: u8, lane: u8) -> Result<u8, Error> {
    base.checked_add(lane)
        .filter(|&reg| reg < RZ)
        .ok_or(Error::RegisterSpan)
}

/// Decode one complete instruction without consulting external state.
///
/// Only real coordinate and destination GPRs are accepted. TEXS permits
/// RZ in Dest2 as the encoding for a single destination pair.
///
/// # Errors
/// Returns an error for unsupported modes, empty selections, invalid
/// register spans, or overlapping destination lanes.
pub fn decode(raw: u64) -> Result<Sample, Error> {
    let tex = raw >> 59 == TEX;
    if !tex && raw >> 57 != TEXS {
        return Err(Error::Opcode);
    }

    // Include PredInv in the comparison against non-inverted PT.
    if (raw >> 16) & 0xf != PT || (tex && (raw >> 51) & 7 != PT) {
        return Err(Error::Predicate);
    }
    if raw & NODEP != 0 || (tex && raw & TEX_UNSUPPORTED != 0) {
        return Err(Error::Modifier);
    }

    let rd = raw as u8;
    let x = gpr((raw >> 8) as u8, 0)?;
    let handle_word_offset = ((raw >> 36) & 0x1fff) as u16;

    let (y, mode, mask, second) = if tex {
        if (raw >> 28) & 7 != 2 {
            return Err(Error::Target);
        }
        let mode = match (raw >> 55) & 7 {
            0 => Mode::Auto,
            1 => Mode::LevelZero,
            _ => return Err(Error::Lod),
        };
        // EmitTex consumes two consecutive Ra operands and no Rb.
        let mask = ((raw >> 31) & 0xf) as u8;
        (gpr(x, 1)?, mode, mask, None)
    } else {
        let mode = match (raw >> 53) & 0xf {
            1 => Mode::Auto,
            2 => Mode::LevelZero,
            _ => return Err(Error::Target),
        };
        let rd2 = (raw >> 28) as u8;
        let second = (rd2 != RZ).then_some(rd2);
        let index = ((raw >> 50) & 7) as usize;
        let mask = TEXS_MASKS[usize::from(second.is_some())][index];
        (gpr((raw >> 20) as u8, 0)?, mode, mask, second)
    };

    if mask == 0 {
        return Err(Error::WriteMask);
    }

    // Pack selected components in ascending RGBA order. TEXS switches
    // to Dest2 after two selected components, regardless of their colors.
    let mut rgba = [None; 4];
    let mut lane = 0;
    for component in 0..4 {
        if mask & (1 << component) == 0 {
            continue;
        }
        let reg = match second {
            Some(base) if lane >= 2 => gpr(base, lane - 2)?,
            _ => gpr(rd, lane)?,
        };
        if rgba.contains(&Some(reg)) {
            return Err(Error::OverlappingDestinations);
        }
        rgba[component] = Some(reg);
        lane += 1;
    }

    Ok(Sample {
        coords: [x, y],
        mode,
        handle_word_offset,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEX: opcode=11000, DestPred=7, Lod=0, TidB=0x123, WMask=15,
    // Dim=2, SrcB=255 (unused), Pred=7, SrcA=4, Dest=8.
    const TEX_RGBA: u64 = 0xc038_1237_aff7_0408;

    // TEXS: opcode=1101100, Target=2, WMask=4, TidB=0x123,
    // Dest2=20, SrcB=9, Pred=7, SrcA=4, Dest=8.
    const TEXS_RGBA: u64 = 0xd850_1231_4097_0408;

    fn field(raw: u64, shift: u32, mask: u64, value: u64) -> u64 {
        assert_eq!(value & !mask, 0);
        (raw & !(mask << shift)) | (value << shift)
    }

    #[test]
    fn complete_rgba_instructions() {
        assert_eq!(
            decode(TEX_RGBA),
            Ok(Sample {
                coords: [4, 5],
                mode: Mode::Auto,
                handle_word_offset: 0x123,
                rgba: [Some(8), Some(9), Some(10), Some(11)],
            })
        );
        assert_eq!(
            decode(TEXS_RGBA),
            Ok(Sample {
                coords: [4, 9],
                mode: Mode::LevelZero,
                handle_word_offset: 0x123,
                rgba: [Some(8), Some(9), Some(20), Some(21)],
            })
        );
    }

    #[test]
    fn sparse_tex_and_register_boundary() {
        // WMask=1010 selects G and A. SrcB=0 is unused.
        assert_eq!(
            decode(0xc0b8_0005_2007_fdfd),
            Ok(Sample {
                coords: [253, 254],
                mode: Mode::LevelZero,
                handle_word_offset: 0,
                rgba: [None, Some(253), None, Some(254)],
            })
        );
    }

    #[test]
    fn texs_single_pair_and_maximum_handle() {
        // Dest2=RZ, WMask=5 selects R and A.
        assert_eq!(
            decode(0xd835_ffff_ffe7_06fd),
            Ok(Sample {
                coords: [6, 254],
                mode: Mode::Auto,
                handle_word_offset: 8191,
                rgba: [Some(253), None, None, Some(254)],
            })
        );
    }

    #[test]
    fn texs_three_components_use_one_lane_of_second_pair() {
        // WMask=2 with Dest2=254 selects R, B, A.
        let sample = decode(0xd848_123f_e097_0408).unwrap();
        assert_eq!(sample.rgba, [Some(8), None, Some(9), Some(254)]);
    }

    #[test]
    fn reject_opcodes_predicates_and_modifiers() {
        for raw in [0, u64::MAX, 0xdeb8_1237_aff7_0408, 0xd050_1231_4097_0408] {
            assert_eq!(decode(raw), Err(Error::Opcode));
        }
        for raw in [TEX_RGBA, TEXS_RGBA] {
            for bit in [16, 17, 18, 19, 49] {
                assert!(decode(raw ^ (1 << bit)).is_err());
            }
        }
        for bit in [35, 50, 51, 52, 53, 54, 58] {
            assert!(decode(TEX_RGBA ^ (1 << bit)).is_err());
        }
    }

    #[test]
    fn reject_unsupported_modes_and_masks() {
        for n in 0..8 {
            assert_eq!(decode(field(TEX_RGBA, 28, 7, n)).is_ok(), n == 2);
            assert_eq!(decode(field(TEX_RGBA, 55, 7, n)).is_ok(), n <= 1);
            assert_eq!(decode(field(TEXS_RGBA, 50, 7, n)).is_ok(), n <= 4);
        }
        for target in 0..16 {
            assert_eq!(
                decode(field(TEXS_RGBA, 53, 15, target)).is_ok(),
                matches!(target, 1 | 2)
            );
        }
        assert_eq!(decode(field(TEX_RGBA, 31, 15, 0)), Err(Error::WriteMask));
    }

    #[test]
    fn reject_invalid_register_spans() {
        for raw in [
            field(TEX_RGBA, 8, 255, 254),
            field(TEX_RGBA, 8, 255, 255),
            field(TEX_RGBA, 0, 255, 252),
            field(TEXS_RGBA, 8, 255, 255),
            field(TEXS_RGBA, 20, 255, 255),
            field(TEXS_RGBA, 0, 255, 254),
            field(TEXS_RGBA, 0, 255, 255),
            field(TEXS_RGBA, 28, 255, 254),
        ] {
            assert_eq!(decode(raw), Err(Error::RegisterSpan));
        }
        for rd2 in [7, 8, 9] {
            assert_eq!(
                decode(field(TEXS_RGBA, 28, 255, rd2)),
                Err(Error::OverlappingDestinations)
            );
        }
    }
}
