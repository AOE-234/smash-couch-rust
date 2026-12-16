#![forbid(unsafe_code)]

//! AArch64 Advanced SIMD saturating and rounding shifts.
//!
//! Ported from ARMeilleure, Smash Couch 59.0.0.
//! Copyright (c) Ryujinx Team and Contributors. MIT licensed.
//!
//! References:
//! - Decoders/OpCodeTable.cs
//! - Decoders/OpCodeSimdShImm.cs
//! - Decoders/OpCodeSimdReg.cs
//! - Instructions/InstEmitSimdShift.cs
//!
//! Intended for dispatch after ryubing_cpu_packed::execute.
//! Lane zero occupies the least significant bits of each register.

const Q: u32 = 0x4000_0000;
const U: u32 = 0x2000_0000;
const SCALAR: u32 = 0x1000_0000;
const QC: u32 = 1 << 27;
const LOW64: u128 = u64::MAX as u128;

/// Executes one supported AArch64 SIMD shift instruction.
///
/// Returns `false` without modifying registers or FPSR for unsupported
/// instructions and reserved encodings.
///
/// Successful saturating operations set FPSR.QC if any lane saturates.
/// Previously set FPSR bits are preserved.
pub fn execute(op: u32, v: &mut [u128; 32], fpsr: &mut u32) -> bool {
    let rd = (op & 31) as usize;
    let rn = ((op >> 5) & 31) as usize;

    // Snapshot operands before any destination write, including narrow
    // instructions whose source and destination registers can coincide.
    let d = v[rd];
    let n = v[rn];

    let result = match op & 0x9f00_0000 {
        // Advanced SIMD three-register vector instructions.
        // Bit 21 is fixed. Bits 23:22 encode the element size.
        0x0e00_0000 if op & 0x0020_0000 != 0 => {
            let rm = ((op >> 16) & 31) as usize;
            register_shift(op, n, v[rm])
        }

        // Advanced SIMD shift by immediate, vector or scalar.
        // Bit 23 is zero and bit 10 is one.
        0x0f00_0000 | 0x1f00_0000 if op & 0x0080_0400 == 0x0000_0400 => immediate_shift(op, d, n),

        _ => None,
    };

    let Some((value, saturated)) = result else {
        return false;
    };

    v[rd] = value;

    if saturated {
        *fpsr |= QC;
    }

    true
}

// All element widths passed to these helpers are 8, 16, 32 or 64.
// Narrowing instructions have a source width at most 64.
fn mask(width: u32) -> u128 {
    (1u128 << width) - 1
}

fn lane(reg: u128, index: u32, width: u32, signed: bool) -> i128 {
    let raw = (reg >> (index * width)) & mask(width);

    if signed {
        let sign = 1u128 << (width - 1);
        ((raw ^ sign) as i128) - sign as i128
    } else {
        raw as i128
    }
}

// Pack independently truncated lanes and combine their saturation flags.
// The validated register arrangements contain at most sixteen lanes.
fn pack(bits: u32, width: u32, mut compute: impl FnMut(u32) -> (i128, bool)) -> (u128, bool) {
    let mut result = 0u128;
    let mut saturated = false;
    let lane_mask = mask(width);

    for index in 0..bits / width {
        let (value, clipped) = compute(index);

        result |= ((value as u128) & lane_mask) << (index * width);
        saturated |= clipped;
    }

    (result, saturated)
}

fn saturate(value: i128, width: u32, signed: bool) -> (i128, bool) {
    let (min, max) = if signed {
        let bound = 1i128 << (width - 1);
        (-bound, bound - 1)
    } else {
        (0, (1i128 << width) - 1)
    };

    let result = value.clamp(min, max);
    (result, result != value)
}

// The widened sum retains the carry from rounding a 64-bit unsigned
// input and the positive overflow bit of a 64-bit signed input.
//
// An arithmetic right shift rounds negative values toward minus infinity.
// Adding half the divisor first implements rounding ties toward positive
// infinity, including negative ties.
fn shift_right(value: i128, amount: u32, width: u32, round: bool) -> i128 {
    if amount == 0 {
        return value;
    }

    if amount > width {
        return if !round && value < 0 { -1 } else { 0 };
    }

    if round {
        let bias = 1i128 << (amount - 1);
        (value + bias) >> amount
    } else {
        value >> amount
    }
}

// For an oversized saturating left shift, every nonzero input exceeds
// the destination range. A zero input remains exact and leaves QC alone.
//
// For smaller shifts, even (2^64 - 1) << 63 fits in i128.
fn shift_left(
    value: i128,
    amount: u32,
    width: u32,
    signed: bool,
    saturating: bool,
) -> (i128, bool) {
    if amount == 0 || value == 0 {
        return (value, false);
    }

    if amount >= width {
        if !saturating {
            return (0, false);
        }

        // A bounded representative outside the destination range avoids
        // shifting by a potentially oversized guest count.
        return saturate(value.signum() << width, width, signed);
    }

    let shifted = value << amount;

    if saturating {
        saturate(shifted, width, signed)
    } else {
        (shifted, false)
    }
}

// SetA64 vector patterns using 0>...<< exclude Q=0 with size=3.
// The scalar-immediate class requires Q=1.
fn active_bits(op: u32, width: u32, scalar_all_sizes: bool) -> Option<u32> {
    match (op & (Q | SCALAR), width) {
        (0, 8 | 16 | 32) => Some(64),
        (Q, 8 | 16 | 32 | 64) => Some(128),
        (0x5000_0000, 64) => Some(64),
        (0x5000_0000, 8 | 16 | 32) if scalar_all_sizes => Some(width),
        _ => None,
    }
}

// Corresponds to EmitShlRegOp, EmitShlReg and EmitShlRegSatQ.
//
// The supplied SetA64 table registers these six vector forms. Plain
// SSHL and USHL are handled by the packed integer decoder.
fn register_shift(op: u32, n: u128, m: u128) -> Option<(u128, bool)> {
    let width = 8u32 << ((op >> 22) & 3);
    let bits = active_bits(op, width, false)?;
    let signed = op & U == 0;

    let (round, saturating) = match op & 0xfc00 {
        0x4c00 => (false, true), // SQSHL, UQSHL
        0x5400 => (true, false), // SRSHL, URSHL
        0x5c00 => (true, true),  // SQRSHL, UQRSHL
        _ => return None,
    };

    Some(pack(bits, width, |index| {
        let value = lane(n, index, width, signed);

        // Rm supplies a signed byte at the low end of each element.
        // unsigned_abs also handles the encoding 0x80 (-128).
        let count = (m >> (index * width)) as u8 as i8;
        let amount = u32::from(count.unsigned_abs());

        if count < 0 {
            (shift_right(value, amount, width, round), false)
        } else {
            shift_left(value, amount, width, signed, saturating)
        }
    }))
}

#[derive(Clone, Copy)]
enum NarrowKind {
    // RSHRN and RSHRN2 truncate without saturation.
    Round,
    // SQSHRN and SQRSHRN.
    Signed,
    // UQSHRN and UQRSHRN.
    Unsigned,
    // SQSHRUN and SQRSHRUN.
    SignedToUnsigned,
}

// Corresponds to EmitVectorShrImmNarrowOpZx and
// EmitShrImmSaturatingNarrowOp.
//
// The immediate encodes the destination width. The input elements have
// twice that width. Vector forms always consume the complete 128-bit
// source, producing exactly 64 bits of narrowed elements.
fn narrow_shift(
    op: u32,
    d: u128,
    n: u128,
    width: u32,
    amount: u32,
    kind: NarrowKind,
    round: bool,
) -> Option<(u128, bool)> {
    if !matches!(width, 8 | 16 | 32) || amount == 0 || amount > width {
        return None;
    }

    let scalar = op & SCALAR != 0;
    let q = op & Q != 0;

    if scalar && (!q || matches!(kind, NarrowKind::Round)) {
        return None;
    }

    let source_width = width * 2;
    let signed_source = matches!(kind, NarrowKind::Signed | NarrowKind::SignedToUnsigned);
    let output_bits = if scalar { width } else { 64 };

    let (part, saturated) = pack(output_bits, width, |index| {
        let value = lane(n, index, source_width, signed_source);
        let shifted = shift_right(value, amount, source_width, round);

        match kind {
            NarrowKind::Round => (shifted, false),
            NarrowKind::Signed => saturate(shifted, width, true),
            NarrowKind::Unsigned | NarrowKind::SignedToUnsigned => saturate(shifted, width, false),
        }
    });

    let result = if !scalar && q {
        (d & LOW64) | (part << 64)
    } else {
        part
    };

    Some((result, saturated))
}

fn immediate_shift(op: u32, d: u128, n: u128) -> Option<(u128, bool)> {
    // OpCodeSimdShImm decodes immh:immb from bits 22:16.
    // immh=0000 is outside the shift-immediate instruction class.
    let imm = (op >> 16) & 0x7f;

    if imm < 8 {
        return None;
    }

    let width = 1u32 << imm.ilog2();
    let left = imm - width;
    let right = 2 * width - imm;
    let unsigned = op & U != 0;
    let scalar = op & SCALAR != 0;

    // Every scalar row in the table starts with 0101 or 0111.
    if scalar && op & Q == 0 {
        return None;
    }

    match op & 0xfc00 {
        // SQSHL immediate, scalar and vector.
        // The supplied SetA64 table has only the signed immediate form.
        0x7400 if !unsigned => {
            let bits = active_bits(op, width, true)?;

            Some(pack(bits, width, |index| {
                let value = lane(n, index, width, true);
                shift_left(value, left, width, true, true)
            }))
        }

        // SRSHR, URSHR, SRSRA and URSRA.
        // Scalar rounding right shifts are restricted to D elements.
        0x2400 | 0x3400 => {
            let bits = active_bits(op, width, false)?;
            let accumulate = op & 0x1000 != 0;

            Some(pack(bits, width, |index| {
                let value = lane(n, index, width, !unsigned);
                let shifted = shift_right(value, right, width, true);

                let result = if accumulate {
                    // The final lane mask implements modular addition.
                    lane(d, index, width, false) + shifted
                } else {
                    shifted
                };

                (result, false)
            }))
        }

        // RSHRN and RSHRN2. Plain SHRN belongs to the packed decoder.
        0x8c00 if !unsigned && !scalar => {
            narrow_shift(op, d, n, width, right, NarrowKind::Round, true)
        }

        // SQSHRUN, SQSHRUN2, SQRSHRUN and SQRSHRUN2.
        // U selects a signed source and an unsigned destination here.
        0x8400 | 0x8c00 if unsigned => narrow_shift(
            op,
            d,
            n,
            width,
            right,
            NarrowKind::SignedToUnsigned,
            op & 0x0800 != 0,
        ),

        // SQSHRN, UQSHRN, SQRSHRN, UQRSHRN and their upper-half forms.
        0x9400 | 0x9c00 => {
            let kind = if unsigned {
                NarrowKind::Unsigned
            } else {
                NarrowKind::Signed
            };

            narrow_shift(op, d, n, width, right, kind, op & 0x0800 != 0)
        }

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Literal instruction words and expected lane values are independent
    // of the production decoder and arithmetic helpers.
    fn run(op: u32, d: u128, n: u128, m: u128, initial_fpsr: u32) -> (u128, u32) {
        let mut v = [0u128; 32];
        v[0] = d;
        v[1] = n;
        v[2] = m;

        let before = v;
        let mut fpsr = initial_fpsr;

        assert!(execute(op, &mut v, &mut fpsr), "opcode {op:#010x}");
        assert_eq!(&v[1..], &before[1..]);

        (v[0], fpsr)
    }

    #[test]
    fn signed_immediate_byte_saturation_and_high_zero() {
        // SQSHL V0.8B, V1.8B, #1
        // Low-to-high input: 63, 64, -64, -65, 0, -1, 127, -128.
        // Output: 126, 127, -128, -128, 0, -2, 127, -128.
        let n = 0xffff_ffff_ffff_ffff_807f_ff00_bfc0_403f;
        let (result, fpsr) = run(0x0f09_7420, u128::MAX, n, 0, 0x21);

        assert_eq!(result, 0x807f_fe00_8080_7f7e);
        assert_eq!(fpsr, 0x0800_0021);
    }

    #[test]
    fn immediate_signed_exact_limits_and_zero_shift() {
        // SQSHL V0.8B, V1.8B, #1
        // -64 * 2 is exactly representable.
        let (result, fpsr) = run(0x0f09_7420, 0, 0xc03f, 0, 0x41);

        assert_eq!(result, 0x807e);
        assert_eq!(fpsr, 0x41);

        // SQSHL V0.16B, V1.16B, #0
        let n = 0x807f_0102_0304_0506_0708_090a_0b0c_0d0e;
        let (result, fpsr) = run(0x4f08_7420, 0, n, 0, 0);

        assert_eq!(result, n);
        assert_eq!(fpsr, 0);
    }

    #[test]
    fn scalar_signed_immediate_clears_inactive_bits() {
        // SQSHL B0, B1, #2
        let (result, fpsr) = run(0x5f0a_7420, u128::MAX, 0x20, 0, 0);
        assert_eq!((result, fpsr), (0x7f, 0x0800_0000));

        // SQSHL H0, H1, #1
        let (result, fpsr) = run(0x5f11_7420, u128::MAX, 0xc000, 0, 0);
        assert_eq!((result, fpsr), (0x8000, 0));

        // SQSHL S0, S1, #1
        let (result, fpsr) = run(0x5f21_7420, u128::MAX, 0x4000_0000, 0, 0);
        assert_eq!((result, fpsr), (0x7fff_ffff, 0x0800_0000));

        // SQSHL D0, D1, #63
        let (result, fpsr) = run(0x5f7f_7420, u128::MAX, u128::MAX, 0, 0);
        assert_eq!((result, fpsr), (0x8000_0000_0000_0000, 0));

        let (result, fpsr) = run(0x5f7f_7420, 0, 1, 0, 0);
        assert_eq!((result, fpsr), (0x7fff_ffff_ffff_ffff, 0x0800_0000));
    }

    #[test]
    fn signed_register_counts_and_sticky_qc() {
        // SQSHL V0.8B, V1.8B, V2.8B
        // Inputs: 64, -65, -3, -128, 1, 0, -1, 7.
        // Counts: 1, 1, -1, -8, 8, 127, -128, 0.
        let n = 0x07ff_0001_80fd_bf40;
        let m = 0x0080_7f08_f8ff_0101;

        let (result, fpsr) = run(0x0e22_4c20, u128::MAX, n, m, 0x402);
        assert_eq!(result, 0x07ff_007f_fffe_807f);
        assert_eq!(fpsr, 0x0800_0402);

        // A later exact instruction preserves cumulative saturation.
        let (result, fpsr) = run(0x0e22_4c20, 0, 3, 1, fpsr);
        assert_eq!((result, fpsr), (6, 0x0800_0402));
    }

    #[test]
    fn unsigned_register_saturation_and_oversized_zero() {
        // UQSHL V0.8B, V1.8B, V2.8B
        // Inputs: 127, 128, 255, 1, 0, 255, 1, 128.
        // Counts: 1, 1, -1, 8, 127, -8, -128, 0.
        let n = 0x8001_ff00_01ff_807f;
        let m = 0x0080_f87f_08ff_0101;

        let (result, fpsr) = run(0x2e22_4c20, u128::MAX, n, m, 0);
        assert_eq!(result, 0x8000_0000_ff7f_fffe);
        assert_eq!(fpsr, 0x0800_0000);

        // Large counts applied to zero are exact.
        let (result, fpsr) = run(0x2e22_4c20, u128::MAX, 0, 0x7f7f, 0x11);
        assert_eq!((result, fpsr), (0, 0x11));
    }

    #[test]
    fn register_count_uses_only_low_byte_per_element() {
        // SQSHL V0.4H, V1.4H, V2.4H
        // Inputs: -3, 3, -1, 1.
        // Counts: -1, 1, -128, 15, with unrelated upper bytes.
        let n = 0x0001_ffff_0003_fffd;
        let m = 0x550f_3380_aa01_7fff;

        let (result, fpsr) = run(0x0e62_4c20, 0, n, m, 0);
        assert_eq!(result, 0x7fff_ffff_0006_fffe);
        assert_eq!(fpsr, 0x0800_0000);
    }

    #[test]
    fn signed_rounding_register_negative_ties() {
        // SRSHL V0.8B, V1.8B, V2.8B
        // Inputs: -3, -1, -5, 3, 127, -128, 1, -1.
        // Counts: -1, -1, -1, -1, -8, -8, 8, -128.
        let n = 0xff01_807f_03fb_fffd;
        let m = 0x8008_f8f8_ffff_ffff;

        let (result, fpsr) = run(0x0e22_5420, u128::MAX, n, m, 0x10);
        assert_eq!(result, 0x0000_0000_02fe_00ff);
        assert_eq!(fpsr, 0x10);
    }

    #[test]
    fn unsigned_rounding_register_width_boundary() {
        // URSHL V0.8B, V1.8B, V2.8B
        // Inputs: 127, 128, 255, 255, 3, 255, 128, 1.
        // Counts: -8, -8, -8, -9, -1, 1, -128, 127.
        let n = 0x0180_ff03_ffff_807f;
        let m = 0x7f80_01ff_f7f8_f8f8;

        let (result, fpsr) = run(0x2e22_5420, 0, n, m, 0);
        assert_eq!(result, 0x0000_fe02_0001_0100);
        assert_eq!(fpsr, 0);
    }

    #[test]
    fn saturating_rounding_register_both_directions() {
        // SQRSHL V0.8B, V1.8B, V2.8B
        // -3 rounded right by one gives -1.
        // 64 shifted left by one saturates to 127.
        let (result, fpsr) = run(0x0e22_5c20, 0, 0x40fd, 0x01ff, 0);
        assert_eq!((result, fpsr), (0x7fff, 0x0800_0000));

        // UQRSHL V0.8B, V1.8B, V2.8B
        // 255 rounded right by eight gives 1.
        // 128 shifted left by one saturates to 255.
        let (result, fpsr) = run(0x2e22_5c20, 0, 0x80ff, 0x01f8, 0);
        assert_eq!((result, fpsr), (0xff01, 0x0800_0000));
    }

    #[test]
    fn register_64_bit_rounding_carry_and_sign() {
        // URSHL V0.2D, V1.2D, V2.2D
        // UINT64_MAX rounded right by 1 and by 64.
        let m = 0x0000_0000_0000_00c0_0000_0000_0000_00ff;
        let (result, fpsr) = run(0x6ee2_5420, 0, u128::MAX, m, 0);

        assert_eq!(result, 0x0000_0000_0000_0001_8000_0000_0000_0000);
        assert_eq!(fpsr, 0);

        // SRSHL V0.2D, V1.2D, V2.2D
        // INT64_MAX rounded right by one and INT64_MIN by 64.
        let n = 0x8000_0000_0000_0000_7fff_ffff_ffff_ffff;
        let (result, fpsr) = run(0x4ee2_5420, 0, n, m, 0);

        assert_eq!(result, 0x4000_0000_0000_0000);
        assert_eq!(fpsr, 0);
    }

    #[test]
    fn register_64_bit_oversized_counts() {
        // SQSHL V0.2D, V1.2D, V2.2D
        // -1 >> 128 sign-fills. Positive 1 << 127 saturates.
        let n = 0x0000_0000_0000_0001_ffff_ffff_ffff_ffff;
        let m = 0x0000_0000_0000_007f_0000_0000_0000_0080;
        let (result, fpsr) = run(0x4ee2_4c20, 0, n, m, 0);

        assert_eq!(result, 0x7fff_ffff_ffff_ffff_ffff_ffff_ffff_ffff);
        assert_eq!(fpsr, 0x0800_0000);

        // UQSHL V0.2D, V1.2D, V2.2D
        // UINT64_MAX << 63 saturates. Zero << 64 remains zero.
        let n = 0x0000_0000_0000_0000_ffff_ffff_ffff_ffff;
        let m = 0x0000_0000_0000_0040_0000_0000_0000_003f;
        let (result, fpsr) = run(0x6ee2_4c20, 0, n, m, 0);

        assert_eq!(result, 0xffff_ffff_ffff_ffff);
        assert_eq!(fpsr, 0x0800_0000);

        // UQRSHL V0.2D, V1.2D, V2.2D
        // Both right shifts exceed the element width.
        let m = 0x0000_0000_0000_0080_0000_0000_0000_00bf;
        let (result, fpsr) = run(0x6ee2_5c20, 0, u128::MAX, m, 0);

        assert_eq!((result, fpsr), (0, 0));
    }

    #[test]
    fn immediate_rounding_and_accumulation() {
        // SRSHR V0.8B, V1.8B, #1
        // Inputs: -3, -1, 3, 127, -128.
        let n = 0x0000_0080_7f03_fffd;
        let (result, fpsr) = run(0x0f0f_2420, u128::MAX, n, 0, 0x45);

        assert_eq!(result, 0x0000_00c0_4002_00ff);
        assert_eq!(fpsr, 0x45);

        // SRSRA V0.8B, V1.8B, #1
        // Lane zero wraps 0 + (-1) to 255.
        // Lane one wraps 255 + 2 to 1.
        let (result, fpsr) = run(0x0f0f_3420, 0xff00, 0x03fd, 0, 0);
        assert_eq!((result, fpsr), (0x01ff, 0));

        // URSHR V0.8B, V1.8B, #8
        let (result, fpsr) = run(0x2f08_2420, u128::MAX, 0x00ff_807f, 0, 0);
        assert_eq!((result, fpsr), (0x0001_0100, 0));

        // URSRA V0.8B, V1.8B, #8
        let (result, fpsr) = run(0x2f08_3420, 0x12ff, 0x8080, 0, 0);
        assert_eq!((result, fpsr), (0x1300, 0));
    }

    #[test]
    fn scalar_rounding_64_bit_boundaries() {
        // URSHR D0, D1, #64
        let (result, fpsr) = run(0x7f40_2420, u128::MAX, u128::MAX, 0, 0);
        assert_eq!((result, fpsr), (1, 0));

        // SRSHR D0, D1, #64
        let (result, fpsr) = run(0x5f40_2420, u128::MAX, 0x8000_0000_0000_0000, 0, 0);
        assert_eq!((result, fpsr), (0, 0));

        // URSHR D0, D1, #1
        let (result, fpsr) = run(0x7f7f_2420, 0, u128::MAX, 0, 0);
        assert_eq!((result, fpsr), (0x8000_0000_0000_0000, 0));

        // URSRA D0, D1, #64
        let (result, fpsr) = run(0x7f40_3420, u128::MAX, u128::MAX, 0, 0x80);
        assert_eq!((result, fpsr), (0, 0x80));

        // SRSRA D0, D1, #1
        // 4 + round(-3 / 2) = 3.
        let (result, fpsr) = run(0x5f7f_3420, 4, 0xffff_ffff_ffff_fffd, 0, 0);
        assert_eq!((result, fpsr), (3, 0));
    }

    #[test]
    fn rounding_narrow_low_and_upper_halves() {
        // RSHRN V0.8B, V1.8H, #1
        // Halfwords: 1, 2, 3, 255, 256, 511, 512, 65535.
        // Rounded and truncated bytes: 1, 1, 2, 128, 128, 0, 0, 0.
        let n = 0xffff_0200_01ff_0100_00ff_0003_0002_0001;
        let (result, fpsr) = run(0x0f0f_8c20, u128::MAX, n, 0, 0x20);

        assert_eq!(result, 0x0000_0080_8002_0101);
        assert_eq!(fpsr, 0x20);

        // RSHRN2 V0.16B, V1.8H, #1
        let d = 0xffff_ffff_ffff_ffff_0123_4567_89ab_cdef;
        let (result, fpsr) = run(0x4f0f_8c20, d, n, 0, 0x20);

        assert_eq!(result, 0x0000_0080_8002_0101_0123_4567_89ab_cdef);
        assert_eq!(fpsr, 0x20);
    }

    #[test]
    fn signed_narrow_round_before_saturation() {
        // SQSHRN V0.8B, V1.8H, #1
        // Halfwords: 255, -257, -256, -3.
        let n = 0xfffd_ff00_feff_00ff;
        let (result, fpsr) = run(0x0f0f_9420, u128::MAX, n, 0, 0);

        assert_eq!(result, 0xfe80_807f);
        assert_eq!(fpsr, 0x0800_0000);

        // SQRSHRN V0.8B, V1.8H, #1
        // 255 rounds to 128 and saturates. -257 rounds to -128.
        let (result, fpsr) = run(0x0f0f_9c20, u128::MAX, n, 0, 0);

        assert_eq!(result, 0xff80_807f);
        assert_eq!(fpsr, 0x0800_0000);

        // An exact -128 after rounding must leave QC clear.
        let (result, fpsr) = run(0x0f0f_9c20, 0, 0xfeff, 0, 0);
        assert_eq!((result, fpsr), (0x80, 0));
    }

    #[test]
    fn signed_to_unsigned_narrow() {
        // SQSHRUN V0.8B, V1.8H, #1
        // Halfwords: -1, -3, 510, 512.
        let n = 0x0200_01fe_fffd_ffff;
        let (result, fpsr) = run(0x2f0f_8420, u128::MAX, n, 0, 0);

        assert_eq!(result, 0xffff_0000);
        assert_eq!(fpsr, 0x0800_0000);

        // SQRSHRUN V0.8B, V1.8H, #1
        // -1 rounds to zero without saturation.
        let (result, fpsr) = run(0x2f0f_8c20, u128::MAX, 0xffff, 0, 0);

        assert_eq!((result, fpsr), (0, 0));

        // SQRSHRUN2 V0.16B, V1.8H, #1
        // -3 rounds to -1 and then saturates to zero.
        let d = 0xaaaa_bbbb_cccc_dddd_1122_3344_5566_7788;
        let (result, fpsr) = run(0x6f0f_8c20, d, 0x0003_fffd, 0, 0x12);

        assert_eq!(result, 0x0000_0000_0000_0200_1122_3344_5566_7788);
        assert_eq!(fpsr, 0x0800_0012);
    }

    #[test]
    fn unsigned_narrow_with_and_without_rounding() {
        // UQSHRN V0.8B, V1.8H, #1
        // Halfwords: 511, 510, 3, 1.
        let n = 0x0001_0003_01fe_01ff;
        let (result, fpsr) = run(0x2f0f_9420, u128::MAX, n, 0, 0);

        assert_eq!(result, 0x0001_ffff);
        assert_eq!(fpsr, 0);

        // UQRSHRN V0.8B, V1.8H, #1
        // 511 rounds to 256 and saturates to 255.
        let (result, fpsr) = run(0x2f0f_9c20, u128::MAX, n, 0, 0);

        assert_eq!(result, 0x0102_ffff);
        assert_eq!(fpsr, 0x0800_0000);
    }

    #[test]
    fn narrow_64_bit_sources_keep_rounding_carry() {
        // UQRSHRN V0.2S, V1.2D, #32
        // UINT64_MAX rounds to 2^32 and saturates.
        // The upper source lane rounds to 1.
        let n = 0x0000_0000_8000_0000_ffff_ffff_ffff_ffff;
        let (result, fpsr) = run(0x2f20_9c20, u128::MAX, n, 0, 0);

        assert_eq!(result, 0x0000_0001_ffff_ffff);
        assert_eq!(fpsr, 0x0800_0000);

        // SQRSHRN2 V0.4S, V1.2D, #32
        // INT64_MAX rounds above INT32_MAX.
        // INT64_MIN shifts exactly to INT32_MIN.
        let n = 0x8000_0000_0000_0000_7fff_ffff_ffff_ffff;
        let d = 0x1234_5678_9abc_def0;
        let (result, fpsr) = run(0x4f20_9c20, d, n, 0, 0);

        assert_eq!(result, 0x8000_0000_7fff_ffff_1234_5678_9abc_def0);
        assert_eq!(fpsr, 0x0800_0000);

        // RSHRN V0.2S, V1.2D, #32
        // The rounded value 2^32 truncates to zero.
        let (result, fpsr) = run(0x0f20_8c20, u128::MAX, u128::MAX, 0, 0);
        assert_eq!((result, fpsr), (0, 0));
    }

    #[test]
    fn scalar_narrow_forms_clear_every_other_lane() {
        // SQSHRN B0, H1, #1
        let (result, fpsr) = run(0x5f0f_9420, u128::MAX, 0xfffd, 0, 0);
        assert_eq!((result, fpsr), (0xfe, 0));

        // SQRSHRN B0, H1, #1
        let (result, fpsr) = run(0x5f0f_9c20, u128::MAX, 0xfffd, 0, 0);
        assert_eq!((result, fpsr), (0xff, 0));

        // SQSHRUN B0, H1, #1
        let (result, fpsr) = run(0x7f0f_8420, u128::MAX, 0xffff, 0, 0);
        assert_eq!((result, fpsr), (0, 0x0800_0000));

        // SQRSHRUN B0, H1, #1
        let (result, fpsr) = run(0x7f0f_8c20, u128::MAX, 0xffff, 0, 0);
        assert_eq!((result, fpsr), (0, 0));

        // UQSHRN H0, S1, #16
        let (result, fpsr) = run(0x7f10_9420, u128::MAX, 0xffff_ffff, 0, 0);
        assert_eq!((result, fpsr), (0xffff, 0));

        // UQRSHRN S0, D1, #32
        let (result, fpsr) = run(0x7f20_9c20, u128::MAX, u128::MAX, 0, 0);
        assert_eq!((result, fpsr), (0xffff_ffff, 0x0800_0000));
    }

    #[test]
    fn destination_source_aliases_are_safe() {
        let mut v = [0u128; 32];
        let mut fpsr = 0;

        // SQRSHRN2 V0.16B, V0.8H, #1
        // Preserve the original low half while consuming all eight
        // original halfwords, including those in the destination half.
        v[0] = 0x0010_000e_000c_000a_0008_0006_0004_0002;

        assert!(execute(0x4f0f_9c00, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x0807_0605_0403_0201_0008_0006_0004_0002);
        assert_eq!(fpsr, 0);

        // SQSHL V0.8B, V1.8B, V0.8B, with Rd == Rm.
        v[0] = 0x01ff;
        v[1] = 0x4003;

        assert!(execute(0x0e20_4c20, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x7f01);
        assert_eq!(fpsr, 0x0800_0000);

        // URSRA V0.8B, V0.8B, #1, with Rd == Rn.
        v[0] = 0x03ff;

        assert!(execute(0x2f0f_3400, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x057f);
        assert_eq!(fpsr, 0x0800_0000);
    }

    #[test]
    fn highest_register_numbers_and_top_lane() {
        let mut v = [0u128; 32];
        let mut fpsr = 0x8000_0001;

        // SQSHL V31.16B, V30.16B, V29.16B
        v[30] = 0x4000_0000_0000_0000_0000_0000_0000_0003;
        v[29] = 0x0100_0000_0000_0000_0000_0000_0000_0001;

        assert!(execute(0x4e3d_4fdf, &mut v, &mut fpsr));

        assert_eq!(v[31], 0x7f00_0000_0000_0000_0000_0000_0000_0006);
        assert_eq!(fpsr, 0x8800_0001);
    }

    #[test]
    fn rejected_encodings_preserve_complete_state() {
        let mut v = [0u128; 32];

        for (index, reg) in v.iter_mut().enumerate() {
            *reg = 0xdead_beef_0123_4567_89ab_cdef_0000_0000 | index as u128;
        }

        let before = v;
        let mut fpsr = 0xa812_3456;

        let rejected = [
            0x0000_0000, // Unrelated encoding.
            0xffff_ffff, // Unrelated encoding.
            0x8f09_7420, // Bit 31 set.
            0x0f89_7420, // Immediate class bit 23 set.
            0x0f09_7020, // Immediate class bit 10 clear.
            0x0f00_7420, // immh=0000.
            0x4f07_2420, // immh=0000 with nonzero immb.
            0x0f40_7420, // Q=0 with 64-bit vector elements.
            0x0f40_2420, // Q=0 with 64-bit rounding elements.
            0x0ee2_4c20, // Q=0, size=3 register shift.
            0x2ee2_5c20, // Q=0, size=3 saturating rounding shift.
            0x0e02_4c20, // Register class bit 21 clear.
            0x1f09_7420, // Invalid scalar prefix, Q=0.
            0x5f0f_2420, // Scalar SRSHR requires a D element.
            0x7f1f_3420, // Scalar URSRA requires a D element.
            0x5f0f_8c20, // No scalar RSHRN.
            0x4f40_8c20, // Narrowing cannot have a 64-bit destination.
            0x6f40_9c20, // Would require a 128-bit source element.
            0x5f40_9420, // Invalid scalar narrowing width.
            0x7f40_8420, // Invalid scalar signed-to-unsigned width.
            0x2f09_7420, // UQSHL immediate absent from supplied SetA64.
            0x7f09_7420, // Scalar UQSHL immediate absent from SetA64.
            0x5ee2_4c20, // Scalar SQSHL register absent from SetA64.
            0x7ee2_5c20, // Scalar UQRSHL register absent from SetA64.
            0x0e22_4420, // Packed SSHL.
            0x2e22_4420, // Packed USHL.
            0x0f0f_0420, // Packed SSHR.
            0x2f0f_0420, // Packed USHR.
            0x0f09_5420, // Packed SHL.
            0x0f0f_8420, // Packed SHRN.
            0x4f0f_8420, // Packed SHRN2.
            0x0f09_a420, // Packed SSHLL.
            0x2f09_a420, // Packed USHLL.
            0x0e22_8420, // Packed ADD.
            0x0e21_2820, // Packed XTN.
            0x0e22_0c20, // SQADD belongs to another family.
            0x0f0f_1420, // Non-rounding SSRA.
            0x2f0f_4420, // SRI.
            0x2f09_5420, // SLI.
        ];

        for op in rejected {
            assert!(!execute(op, &mut v, &mut fpsr), "opcode {op:#010x}");
            assert_eq!(v, before, "register mutation for {op:#010x}");
            assert_eq!(fpsr, 0xa812_3456, "FPSR mutation for {op:#010x}");
        }
    }
}
