#![forbid(unsafe_code)]
// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors
//
// Based on the ARMeilleure AArch64 decoder and SIMD emitters.

//! Register-only AArch64 SIMD moves, logical operations, integer comparisons
//! and permutations. Lane zero occupies the least significant bits.
//!
//! Only X0-X30 and V0-V31 are represented. General register 31 is ZR.
//! Instructions requiring flags, floating-point status, memory or other
//! architectural state are outside this implementation.

const LOW32: u128 = u32::MAX as u128;
const LOW64: u128 = u64::MAX as u128;

enum Write {
    X(u64),
    V(u128),
}

use Write::{V, X};

/// Executes one supported AArch64 instruction.
///
/// Returns false without changing either register bank for unsupported or
/// invalid encodings. All operands are read before the destination is written.
/// A valid write to WZR or XZR succeeds and discards its result.
pub fn execute(op: u32, x: &mut [u64; 31], v: &mut [u128; 32]) -> bool {
    let Some(write) = evaluate(op, x, v) else {
        return false;
    };

    let rd = (op & 31) as usize;
    match write {
        V(value) => v[rd] = value,
        X(value) => {
            if let Some(reg) = x.get_mut(rd) {
                *reg = value;
            }
        }
    }

    true
}

// Internal widths are validated powers of two from 8 through 128.
fn mask(bits: u32) -> u128 {
    u128::MAX >> (128 - bits)
}

fn lane(value: u128, index: u32, width: u32) -> u128 {
    (value >> (index * width)) & mask(width)
}

fn signed(value: u128, width: u32) -> i128 {
    let shift = 128 - width;
    ((value << shift) as i128) >> shift
}

fn insert(old: u128, value: u128, index: u32, width: u32) -> u128 {
    let shift = index * width;
    let field = mask(width);
    (old & !(field << shift)) | ((value & field) << shift)
}

fn splat(value: u128, mut width: u32) -> u128 {
    let mut result = value & mask(width);
    while width < 128 {
        result |= result << width;
        width *= 2;
    }
    result
}

fn assemble(total: u32, width: u32, element: impl Fn(u32) -> u128) -> u128 {
    let mut result = 0;
    let field = mask(width);

    for i in 0..total / width {
        result |= (element(i) & field) << (i * width);
    }

    result
}

fn evaluate(op: u32, x: &[u64; 31], v: &[u128; 32]) -> Option<Write> {
    let rd = (op & 31) as usize;
    let rn = ((op >> 5) & 31) as usize;
    let rm = ((op >> 16) & 31) as usize;

    let old = v[rd];
    let a = v[rn];
    let b = v[rm];
    let gp = x.get(rn).copied().unwrap_or(0) as u128;

    let q = op & (1 << 30) != 0;
    let total = if q { 128 } else { 64 };
    let width = 8u32 << ((op >> 22) & 3);

    // The primary opcode and fixed bits come from OpCodeTable.SetA64.
    match op >> 24 {
        0x1e | 0x9e => return fmov(op, old, a, gp),

        // Modified immediate with immh = 0000 and o2 = 0.
        0x0f | 0x2f | 0x4f | 0x6f if op & 0x00f8_0c00 == 0x0000_0400 => {
            let result = modified_immediate(op, old, q)?;
            return Some(V(result & mask(total)));
        }

        // Copy group, including scalar DUP and vector INS.
        0x0e | 0x4e | 0x5e | 0x6e if op & 0x00e0_8400 == 0x0000_0400 => {
            return copy_element(op, old, a, gp, total);
        }

        // Integer scalar comparisons are D-register operations.
        0x5e | 0x7e if width == 64 => {
            return compare(op, a, b, 64, 64).map(V);
        }

        0x0e | 0x2e | 0x4e | 0x6e => {}
        _ => return None,
    }

    // Three-register logical operations use bits 23:22 as opcode bits.
    let result = match op & 0xbfe0_fc00 {
        0x0e20_1c00 => a & b,                  // AND
        0x0e60_1c00 => a & !b,                 // BIC
        0x0ea0_1c00 => a | b,                  // ORR / MOV
        0x0ee0_1c00 => a | !b,                 // ORN
        0x2e20_1c00 => a ^ b,                  // EOR
        0x2e60_1c00 => b ^ ((a ^ b) & old),    // BSL
        0x2ea0_1c00 => old ^ ((old ^ a) & b),  // BIT
        0x2ee0_1c00 => old ^ ((old ^ a) & !b), // BIF

        _ if op & 0xbfe0_8400 == 0x2e00_0000 => extract(op, a, b, total)?,

        _ if op & 0xbfe0_8c00 == 0x0e00_0000 => table_lookup(op, v, rn, b, old, total),

        _ if op & (1 << 21) == 0 => permute(op, a, b, total, width)?,

        // Two-register operations retain the fixed bits in the Rm field.
        _ => match op & 0xbf3f_fc00 {
            0x2e20_5800 if width == 8 => !a, // NOT / MVN

            // Reverse bits independently inside each byte.
            0x2e20_5800 if width == 16 => {
                a.reverse_bits().swap_bytes() // RBIT
            }

            0x0e20_1800 if width == 8 => reverse_groups(a, total, width, 16),
            0x2e20_0800 if width < 32 => reverse_groups(a, total, width, 32),
            0x0e20_0800 if width < 64 => reverse_groups(a, total, width, 64),

            // XTN and XTN2 narrow a full 128-bit source into 64 bits.
            0x0e21_2800 if width < 64 => {
                let packed = assemble(64, width, |i| lane(a, i, width * 2));
                if q {
                    (old & LOW64) | (packed << 64)
                } else {
                    packed
                }
            }

            // A 64-bit vector cannot contain a single D comparison lane.
            _ if width < total => compare(op, a, b, total, width)?,
            _ => return None,
        },
    };

    Some(V(result & mask(total)))
}

// Raw bit transfers from InstEmitSimdMove.Fmov_*.
// Scalar writes clear every bit above the scalar except the D[1] insertion.
fn fmov(op: u32, old: u128, a: u128, gp: u128) -> Option<Write> {
    let result = match op & 0xffff_fc00 {
        0x1e20_4000 => V(a & LOW32),          // FMOV Sd, Sn
        0x1e60_4000 => V(a & LOW64),          // FMOV Dd, Dn
        0x1e26_0000 => X((a & LOW32) as u64), // FMOV Wd, Sn
        0x9e66_0000 => X(a as u64),           // FMOV Xd, Dn
        0x1e27_0000 => V(gp & LOW32),         // FMOV Sd, Wn
        0x9e67_0000 => V(gp),                 // FMOV Dd, Xn
        0x9eae_0000 => X((a >> 64) as u64),   // FMOV Xd, Vn.D[1]
        0x9eaf_0000 => V((old & LOW64) | (gp << 64)),

        // Only the FP32 and FP64 scalar immediate encodings.
        _ if op & 0xffa0_1fe0 == 0x1e20_1000 => {
            let imm = ((op >> 13) & 0xff) as u128;
            V(fp_immediate(imm, op & (1 << 22) != 0))
        }

        _ => return None,
    };

    Some(result)
}

// Equivalent to DecoderHelper.ExpandImm8ToFP32 and ExpandImm8ToFP64.
// Construct IEEE bit patterns directly without floating-point evaluation.
fn fp_immediate(imm: u128, double: bool) -> u128 {
    let b = imm & 0x40 != 0;

    if double {
        let exponent: u128 = if b {
            0x3fc0_0000_0000_0000
        } else {
            0x4000_0000_0000_0000
        };
        ((imm & 0x80) << 56) | exponent | ((imm & 0x3f) << 48)
    } else {
        let exponent: u128 = if b { 0x3e00_0000 } else { 0x4000_0000 };
        ((imm & 0x80) << 24) | exponent | ((imm & 0x3f) << 19)
    }
}

// OpCodeSimdImm expansion and the corresponding move/logical emitters.
// The caller masks the completed result to the active vector width.
fn modified_immediate(op: u32, old: u128, q: bool) -> Option<u128> {
    let imm = (((op >> 5) & 31) | ((op >> 11) & 0xe0)) as u128;
    let cmode = (op >> 12) & 15;
    let u = op & (1 << 29) != 0;

    let expanded = match cmode {
        // Shifted 32-bit elements.
        0..=7 => splat(imm << ((cmode >> 1) * 8), 32),

        // Shifted 16-bit elements.
        8..=11 => splat(imm << (((cmode >> 1) & 1) * 8), 16),

        // MSL #8 and MSL #16 fill the vacated low bits with ones.
        12 | 13 => {
            let shift = 8u32 << (cmode & 1);
            splat((imm << shift) | mask(shift), 32)
        }

        // MOVI with replicated bytes.
        14 if !u => return Some(splat(imm, 8)),

        // MOVI Dd or Vd.2D. Each immediate bit expands to one byte.
        14 => {
            let word = assemble(64, 8, |i| if imm & (1u128 << i) != 0 { 0xff } else { 0 });
            return Some(splat(word, 64));
        }

        // FMOV Vd.2S, Vd.4S or Vd.2D.
        15 if !u || q => {
            let width = if u { 64 } else { 32 };
            return Some(splat(fp_immediate(imm, u), width));
        }

        _ => return None,
    };

    let combine = cmode < 12 && cmode & 1 != 0;
    Some(match (combine, u) {
        (false, false) => expanded,      // MOVI
        (false, true) => !expanded,      // MVNI
        (true, false) => old | expanded, // ORR immediate
        (true, true) => old & !expanded, // BIC immediate
    })
}

// OpCodeSimdIns derives the size from the least significant set imm5 bit.
// Higher imm5 bits select a lane for element operations. General DUP
// ignores those higher bits. INS uses imm4 shifted right by the size.
fn copy_element(op: u32, old: u128, a: u128, gp: u128, total: u32) -> Option<Write> {
    let imm5 = (op >> 16) & 31;
    let imm4 = (op >> 11) & 15;
    let size = imm5.trailing_zeros();

    // Reject zero and the unsupported 128-bit element selector.
    if size > 3 {
        return None;
    }

    let width = 8u32 << size;
    let index = imm5 >> (size + 1);
    let element = lane(a, index, width);

    let result = match (op >> 24, imm4) {
        // Scalar DUP, also encoded as MOV from a vector element.
        (0x5e, 0) => V(element),

        // Vector DUP from an element or a general register.
        (0x0e | 0x4e, 0 | 1) if width < total => {
            let value = if imm4 == 0 { element } else { gp };
            V(splat(value, width) & mask(total))
        }

        // INS from a general register.
        (0x4e, 3) => V(insert(old, gp, index, width)),

        // INS from a vector element. Both indices address a full V register.
        (0x6e, _) => {
            let source_index = imm4 >> size;
            let value = lane(a, source_index, width);
            V(insert(old, value, index, width))
        }

        // SMOV Wd accepts B/H. SMOV Xd accepts B/H/S.
        (0x0e, 5) if width <= 16 => X(signed(element, width) as u32 as u64),
        (0x4e, 5) if width <= 32 => X(signed(element, width) as u64),

        // UMOV Wd accepts B/H/S. UMOV Xd accepts D.
        (0x0e, 7) if width <= 32 => X(element as u64),
        (0x4e, 7) if width == 64 => X(element as u64),

        _ => return None,
    };

    Some(result)
}

// EXT extracts a vector-sized window from the concatenation of the
// active parts of Rn followed by Rm.
fn extract(op: u32, a: u128, b: u128, total: u32) -> Option<u128> {
    let shift = ((op >> 11) & 15) * 8;
    if shift >= total {
        return None;
    }

    let first = a & mask(total);
    if shift == 0 {
        return Some(first);
    }

    Some((first >> shift) | (b << (total - shift)))
}

// TBL and TBX always use full 16-byte table registers, even for an
// eight-byte result. Consecutive table register numbers wrap after V31.
fn table_lookup(op: u32, v: &[u128; 32], rn: usize, indices: u128, old: u128, total: u32) -> u128 {
    let count = ((op >> 13) & 3) + 1;
    let preserve = op & (1 << 12) != 0;

    assemble(total, 8, |i| {
        let index = lane(indices, i, 8) as u32;

        if index < count * 16 {
            let reg = (rn + (index / 16) as usize) & 31;
            lane(v[reg], index % 16, 8)
        } else if preserve {
            lane(old, i, 8)
        } else {
            0
        }
    })
}

// REV16, REV32 and REV64 reverse the element order inside each container.
fn reverse_groups(a: u128, total: u32, width: u32, container: u32) -> u128 {
    let index_mask = container / width - 1;
    assemble(total, width, |i| lane(a, i ^ index_mask, width))
}

// InstEmitSimdMove.EmitVectorZip, EmitVectorUnzip and EmitVectorTranspose.
fn permute(op: u32, a: u128, b: u128, total: u32, width: u32) -> Option<u128> {
    let pairs = total / (2 * width);
    if pairs == 0 {
        return None;
    }

    let part = (op >> 14) & 1;
    let key = op & 0xbf20_bc00;
    let mut result = 0;

    for i in 0..pairs {
        let (source, first, second) = match key {
            // ZIP1 / ZIP2
            0x0e00_3800 => (part * pairs + i, 2 * i, 2 * i + 1),

            // TRN1 / TRN2
            0x0e00_2800 => (2 * i + part, 2 * i, 2 * i + 1),

            // UZP1 / UZP2
            0x0e00_1800 => (2 * i + part, i, pairs + i),

            _ => return None,
        };

        result |= lane(a, source, width) << (first * width);
        result |= lane(b, source, width) << (second * width);
    }

    Some(result)
}

// Integer comparisons from InstEmitSimdCmp.EmitCmpOp and EmitCmtstOp.
// The caller has already validated the scalar or vector primary opcode
// and its legal element width. Zero comparisons require the fixed Rm = 0.
fn compare(op: u32, a: u128, b: u128, total: u32, width: u32) -> Option<u128> {
    if op & (1 << 21) == 0 {
        return None;
    }

    let u = (op >> 29) & 1;
    let code = (op >> 10) & 63;
    let rm = (op >> 16) & 31;
    let ones = mask(width);
    let mut result = 0;

    for i in 0..total / width {
        let left = lane(a, i, width);
        let right = lane(b, i, width);
        let sl = signed(left, width);
        let sr = signed(right, width);

        let yes = match (u, code, rm) {
            (0, 0b001101, _) => sl > sr,           // CMGT
            (0, 0b001111, _) => sl >= sr,          // CMGE
            (1, 0b001101, _) => left > right,      // CMHI
            (1, 0b001111, _) => left >= right,     // CMHS
            (1, 0b100011, _) => left == right,     // CMEQ
            (0, 0b100011, _) => left & right != 0, // CMTST

            (0, 0b100010, 0) => sl > 0,    // CMGT #0
            (1, 0b100010, 0) => sl >= 0,   // CMGE #0
            (0, 0b100110, 0) => left == 0, // CMEQ #0
            (1, 0b100110, 0) => sl <= 0,   // CMLE #0
            (0, 0b101010, 0) => sl < 0,    // CMLT #0

            _ => return None,
        };

        if yes {
            result |= ones << (i * width);
        }
    }

    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u128 = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;
    const B: u128 = 0x1f1e_1d1c_1b1a_1918_1716_1514_1312_1110;
    const GPRS: [u64; 31] = [u64::MAX; 31];

    fn vectors() -> [u128; 32] {
        let mut v = [u128::MAX; 32];
        v[1] = A;
        v[2] = B;
        v
    }

    // Check the complete register banks, including untouched registers.
    fn check(op: u32, mut x: [u64; 31], mut v: [u128; 32], expected: Write) {
        let rd = (op & 31) as usize;
        let mut want_x = x;
        let mut want_v = v;

        match expected {
            V(value) => want_v[rd] = value,
            X(value) if rd < 31 => want_x[rd] = value,
            X(_) => {}
        }

        assert!(execute(op, &mut x, &mut v), "{op:08x}");
        assert_eq!(x, want_x, "X bank for {op:08x}");
        assert_eq!(v, want_v, "V bank for {op:08x}");
    }

    #[test]
    fn zero_and_modified_immediates() {
        let v = vectors();

        check(0x4f00_e400, GPRS, v, V(0)); // MOVI V0.16B, #0
        check(0x6e20_1c00, GPRS, v, V(0)); // EOR V0.16B, V0.16B, V0.16B

        let mut empty = v;
        empty[0] = 0;
        check(0x4f07_e7e0, GPRS, empty, V(u128::MAX));

        check(0x0f05_e4a0, GPRS, v, V(0xa5a5_a5a5_a5a5_a5a5));
        check(0x2f00_e440, GPRS, v, V(0xff00));
        check(
            0x6f04_e420,
            GPRS,
            v,
            V(0xff00_0000_0000_00ff_ff00_0000_0000_00ff),
        );
        check(
            0x4f00_4640,
            GPRS,
            v,
            V(0x0012_0000_0012_0000_0012_0000_0012_0000),
        );
        check(0x0f00_a640, GPRS, v, V(0x1200_1200_1200_1200));
        check(0x0f00_c640, GPRS, v, V(0x0000_12ff_0000_12ff));
        check(0x2f00_d640, GPRS, v, V(0xffed_0000_ffed_0000));
        check(0x2f00_b640, GPRS, v, V(0xedff_edff_edff_edff));

        let mut old = v;
        old[0] = 0xffff_ffff_ffff_ffff_0000_0001_0000_0001;
        check(0x0f00_3640, GPRS, old, V(0x0000_1201_0000_1201));
    }

    #[test]
    fn floating_moves_preserve_bits_and_clear_scalar_upper_bits() {
        let mut x = GPRS;
        x[1] = 0xdead_beef_8123_4567;
        let mut v = vectors();
        v[0] = A;

        check(0x1e20_4020, x, v, V(0x0302_0100));
        check(0x1e60_4021, x, v, V(0x0706_0504_0302_0100));
        check(0x1e26_0020, x, v, X(0x0302_0100));
        check(0x9e66_0020, x, v, X(0x0706_0504_0302_0100));
        check(0x9eae_0020, x, v, X(0x0f0e_0d0c_0b0a_0908));
        check(0x1e27_0020, x, v, V(0x8123_4567));
        check(0x9e67_0020, x, v, V(0xdead_beef_8123_4567));
        check(
            0x9eaf_0020,
            x,
            v,
            V(0xdead_beef_8123_4567_0706_0504_0302_0100),
        );

        // Scalar 1.0f and -2.0, followed by vector 1.0 fills.
        check(0x1e2e_1000, x, v, V(0x3f80_0000));
        check(0x1e70_1000, x, v, V(0xc000_0000_0000_0000));
        check(0x0f03_f600, x, v, V(0x3f80_0000_3f80_0000));
        check(
            0x6f03_f600,
            x,
            v,
            V(0x3ff0_0000_0000_0000_3ff0_0000_0000_0000),
        );

        // A signaling-NaN payload is copied without FP evaluation.
        v[1] = 0xffff_ffff_7f80_1234;
        check(0x1e20_4020, x, v, V(0x7f80_1234));
    }

    #[test]
    fn duplicate_and_insert_with_aliases() {
        let mut x = GPRS;
        x[1] = 0xdead_beef_8123_4567;
        let mut v = vectors();
        v[0] = A;

        check(0x0e01_0c20, x, v, V(0x6767_6767_6767_6767));
        check(
            0x4e08_0c20,
            x,
            v,
            V(0xdead_beef_8123_4567_dead_beef_8123_4567),
        );

        // A half-width DUP can select a lane from the source's upper half.
        check(0x0e1e_0421, x, v, V(0x0f0e_0f0e_0f0e_0f0e));
        check(0x5e18_0421, x, v, V(0x0f0e_0d0c_0b0a_0908));
        check(0x5e1f_0421, x, v, V(0x0f));

        check(
            0x4e14_1c20,
            x,
            v,
            V(0x0f0e_0d0c_8123_4567_0706_0504_0302_0100),
        );
        check(
            0x6e02_7421,
            x,
            v,
            V(0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0f0e),
        );
        check(
            0x6e18_0421,
            x,
            v,
            V(0x0706_0504_0302_0100_0706_0504_0302_0100),
        );
    }

    #[test]
    fn general_register_extension_and_zero_register() {
        let mut v = vectors();
        v[1] = 0x8001_00fe_0000_0000_0000_0000_0000_0000;

        check(0x0e1f_2c20, GPRS, v, X(0xffff_ff80));
        check(0x4e1c_2c20, GPRS, v, X(0xffff_ffff_8001_00fe));
        check(0x0e1e_3c20, GPRS, v, X(0x8001));
        check(0x4e18_3c20, GPRS, v, X(0x8001_00fe_0000_0000));

        check(0x9e67_03ff, GPRS, v, V(0)); // FMOV D31, XZR
        check(0x9e66_003f, GPRS, v, X(0)); // FMOV XZR, D1
        check(0x4e01_0fe0, GPRS, v, V(0)); // DUP V0.16B, WZR
        check(0x0e1e_3c3f, GPRS, v, X(0)); // UMOV WZR, V1.H[7]
    }

    #[test]
    fn logical_select_and_insert() {
        let mut v = vectors();
        v[0] = 0xffff_ffff_ffff_ffff_0000_0000_0000_003c;
        v[1] = 0xa5;
        v[2] = 0x0f;

        check(0x0e22_1c20, GPRS, v, V(0x05)); // AND
        check(0x0e62_1c20, GPRS, v, V(0xa0)); // BIC
        check(0x0ea2_1c20, GPRS, v, V(0xaf)); // ORR
        check(0x0ee2_1c20, GPRS, v, V(0xffff_ffff_ffff_fff5));
        check(0x2e22_1c20, GPRS, v, V(0xaa)); // EOR
        check(0x2e62_1c20, GPRS, v, V(0x27)); // BSL
        check(0x2ea2_1c20, GPRS, v, V(0x35)); // BIT
        check(0x2ee2_1c20, GPRS, v, V(0xac)); // BIF
        check(0x2e20_5820, GPRS, v, V(0xffff_ffff_ffff_ff5a));

        // ORR with identical sources aliases a vector MOV.
        check(0x4ea1_1c20, GPRS, vectors(), V(A));
        check(0x0ea1_1c21, GPRS, vectors(), V(0x0706_0504_0302_0100));
    }

    #[test]
    fn reverse_and_extract() {
        let v = vectors();

        check(0x2e60_5820, GPRS, v, V(0xe060_a020_c040_8000));
        check(0x0e20_1820, GPRS, v, V(0x0607_0405_0203_0001));
        check(0x2e60_0820, GPRS, v, V(0x0504_0706_0100_0302));
        check(0x0ea0_0820, GPRS, v, V(0x0302_0100_0706_0504));

        check(0x6e02_0020, GPRS, v, V(A)); // EXT #0
        check(0x2e02_3821, GPRS, v, V(0x1615_1413_1211_1007));
        check(
            0x6e02_7822,
            GPRS,
            v,
            V(0x1e1d_1c1b_1a19_1817_1615_1413_1211_100f),
        );
    }

    #[test]
    fn interleave_transpose_unzip_and_narrow() {
        let v = vectors();

        // The destination aliases the first source in these six cases.
        check(0x0e02_3821, GPRS, v, V(0x1303_1202_1101_1000));
        check(0x0e02_7821, GPRS, v, V(0x1707_1606_1505_1404));
        check(0x0e02_2821, GPRS, v, V(0x1606_1404_1202_1000));
        check(0x0e02_6821, GPRS, v, V(0x1707_1505_1303_1101));
        check(0x0e02_1821, GPRS, v, V(0x1614_1210_0604_0200));
        check(0x0e02_5821, GPRS, v, V(0x1715_1311_0705_0301));

        check(
            0x4ec2_7822,
            GPRS,
            v,
            V(0x1f1e_1d1c_1b1a_1918_0f0e_0d0c_0b0a_0908),
        );

        check(0x0e21_2821, GPRS, v, V(0x0e0c_0a08_0604_0200));
        check(
            0x4e61_2821,
            GPRS,
            v,
            V(0x0d0c_0908_0504_0100_0706_0504_0302_0100),
        );
    }

    #[test]
    fn table_wrap_and_out_of_range_indices() {
        let mut v = vectors();
        v[31] = A;
        v[0] = B;
        v[2] = 0xff20_1f10_0f01_8000;

        // Table list {V31, V0}, with V0 also serving as destination.
        check(0x0e02_23e0, GPRS, v, V(0x0000_1f10_0f01_0000));
        check(0x0e02_33e0, GPRS, v, V(0x1716_1f10_0f01_1100));
    }

    #[test]
    fn integer_comparison_masks() {
        let mut v = vectors();
        v[1] = 0xffff_ffff_ffff_ffff_80ff_007f_0100_02fe;
        v[2] = 0x7fff_0100_0200_0101;

        check(0x0e22_3420, GPRS, v, V(0x0000_00ff_0000_ff00));
        check(0x0e22_3c20, GPRS, v, V(0x00ff_00ff_00ff_ff00));
        check(0x2e22_3420, GPRS, v, V(0xff00_00ff_0000_ffff));
        check(0x2e22_3c20, GPRS, v, V(0xffff_00ff_00ff_ffff));
        check(0x2e22_8c20, GPRS, v, V(0x00ff_0000_00ff_0000));
        check(0x0e22_8c20, GPRS, v, V(0x00ff_0000_0000_0000));

        check(0x0e20_8820, GPRS, v, V(0x0000_00ff_ff00_ff00));
        check(0x2e20_8820, GPRS, v, V(0x0000_ffff_ffff_ff00));
        check(0x0e20_9820, GPRS, v, V(0x0000_ff00_00ff_0000));
        check(0x2e20_9820, GPRS, v, V(0xffff_ff00_00ff_00ff));
        check(0x0e20_a820, GPRS, v, V(0xffff_0000_0000_00ff));

        // Scalar D comparisons must clear the upper 64 bits.
        check(0x5ee0_a821, GPRS, v, V(LOW64));
        check(0x5ee2_3420, GPRS, v, V(0));
        check(0x7ee2_3420, GPRS, v, V(LOW64));
        check(0x7ee1_8c21, GPRS, v, V(LOW64));

        // Full-width CMEQ with all operands aliased.
        check(0x6ee1_8c21, GPRS, v, V(u128::MAX));
    }

    #[test]
    fn rejection_never_mutates_registers() {
        let mut x = GPRS;
        x[0] = 0x0123_4567_89ab_cdef;
        let mut v = vectors();
        let saved_x = x;
        let saved_v = v;

        for op in [
            0x0000_0000,
            0xffff_ffff,
            0x4e00_0420, // DUP with zero imm5
            0x5e10_0420, // Scalar DUP with reserved size
            0x6e00_0420, // INS with zero imm5
            0x0e08_0420, // DUP .1D from element
            0x0e18_0c20, // DUP .1D from GP
            0x0e01_1c20, // INS GP with Q clear
            0x0e04_2c20, // SMOV W from S
            0x4e08_2c20, // SMOV X from D
            0x0e08_3c20, // UMOV W from D
            0x4e04_3c20, // UMOV X from S
            0x2e02_4020, // EXT .8B with offset 8
            0x0ec2_3820, // ZIP1 .1D
            0x0ee2_8c20, // CMTST .1D
            0x5ea2_3420, // Scalar CMGT with 32-bit elements
            0x0e21_9820, // CMEQ #0 with nonzero fixed field
            0x0ee1_2820, // XTN with reserved size
            0x2ea0_0820, // REV32 with 32-bit elements
            0x2f00_f400, // Vector FP64 immediate with Q clear
            0x4f00_ec00, // Modified immediate with o2 set
            0x1ea0_1000, // Unsupported scalar FP type
            0x1e20_1020, // Scalar immediate with nonzero fixed field
            0x9e26_0020, // Invalid GP/FP transfer size combination
            0x1e20_2000, // FCMP writes NZCV
            0x1e22_0420, // FCCMP reads and writes flags
            0x1e22_0c20, // FCSEL reads flags
            0x4e22_e420, // FP comparison requires FP state
            0x0e21_4820, // SQXTN can update QC
            0x4e22_8420, // ADD
            0x3dc0_0020, // LDR Q
            0xd503_201f, // NOP outside this subset
            0x1400_0000, // Branch
        ] {
            assert!(!execute(op, &mut x, &mut v), "{op:08x}");
            assert_eq!(x, saved_x, "X bank changed for {op:08x}");
            assert_eq!(v, saved_v, "V bank changed for {op:08x}");
        }
    }
}
