#![forbid(unsafe_code)]
// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors
// Ported from ARMeilleure, Smash Couch 59.0.0.

//! AArch64 floating-point reciprocal estimates and refinement steps.
//!
//! Register lane zero occupies the least significant bits of a u128.
//! Call after the existing arithmetic and conversion decoders.
//! Unsupported encodings and FPCR modes leave all guest state unchanged.

// FPCR controls.
const RMODE: u32 = 3 << 22;
const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;

// Cumulative FPSR exception flags.
const IOC: u32 = 1 << 0;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

// Instruction fields.
const Q: u32 = 1 << 30;
const SZ: u32 = 1 << 22;

// SoftFloat.BuildRecipEstimateTable.
// The integer division is part of the original table construction.
const RECIP: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < table.len() {
        let src = ((i as u32 + 256) << 1) + 1;
        let aux = (1u32 << 19) / src;
        let dst = (aux + 1) >> 1;
        table[i] = (dst - 256) as u8;
        i += 1;
    }
    table
};

// SoftFloat.BuildRecipSqrtEstimateTable.
const RSQRT: [u8; 384] = {
    let mut table = [0u8; 384];
    let mut i = 0;
    while i < table.len() {
        let mut src = i as u32 + 128;
        if src < 256 {
            src = (src << 1) + 1;
        } else {
            src = (src >> 1) << 1;
            src = (src + 1) << 1;
        }

        let mut aux = 512u32;
        while src * (aux + 1) * (aux + 1) < (1u32 << 28) {
            aux += 1;
        }

        let dst = (aux + 1) >> 1;
        table[i] = (dst - 256) as u8;
        i += 1;
    }
    table
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Frecpe,
    Frecps,
    Frecpx,
    Frsqrte,
    Frsqrts,
}

impl Op {
    fn is_step(self) -> bool {
        matches!(self, Self::Frecps | Self::Frsqrts)
    }
}

fn decode(op: u32) -> Option<Op> {
    // Unary encodings have fixed bits 20:16.
    // Binary encodings use those bits for Rm.
    let unary = op & !(SZ | 0x03ff);
    let binary = unary & !(0x1f << 16);

    match (unary, binary) {
        (0x5ea1_d800 | 0x0ea1_d800 | 0x4ea1_d800, _) => Some(Op::Frecpe),
        (0x5ea1_f800, _) => Some(Op::Frecpx),
        (0x7ea1_d800 | 0x2ea1_d800 | 0x6ea1_d800, _) => Some(Op::Frsqrte),
        (_, 0x5e20_fc00 | 0x0e20_fc00 | 0x4e20_fc00) => Some(Op::Frecps),
        (_, 0x5ea0_fc00 | 0x0ea0_fc00 | 0x4ea0_fc00) => Some(Op::Frsqrts),
        _ => None,
    }
}

/// Execute one supported AArch64 reciprocal instruction.
///
/// Supports scalar S and D, plus vector 2S, 4S and 2D where defined.
/// FRECPX is scalar only. Scalar and short-vector writes clear unused bits.
///
/// Returns false without mutation for unsupported encodings, trap enables,
/// unimplemented FPCR controls, or directed rounding on fused steps.
///
/// Exact examples with FPCR = 0 and initially clear FPSR:
///
/// - FRECPE S0, S1: 0x3f800000 -> 0x3f7f8000, FPSR = 0.
/// - FRSQRTE S0, S1: 0x40000000 -> 0x3f348000, FPSR = 0.
/// - FRECPX D0, D1: 0x8000000000000000 -> 0xffe0000000000000.
/// - FRECPE S0, S1: 0x80000000 -> 0xff800000, FPSR = 0x02.
pub fn execute(op: u32, v: &mut [u128; 32], fpcr: u32, fpsr: &mut u32) -> bool {
    let Some(kind) = decode(op) else {
        return false;
    };

    let scalar = op & (1 << 28) != 0;
    let double = op & SZ != 0;
    let q = op & Q != 0;

    // The vector decoder's paired Q/size restriction excludes 1D.
    if !scalar && !q && double {
        return false;
    }

    // Unsupported controls include every floating-point trap enable.
    if fpcr & !(RMODE | FZ | DN) != 0 {
        return false;
    }

    // Rust mul_add supplies round-to-nearest, ties-to-even.
    if kind.is_step() && fpcr & RMODE != 0 {
        return false;
    }

    let lanes: u32 = if scalar {
        1
    } else if q && !double {
        4
    } else {
        2
    };

    let rd = (op & 31) as usize;
    let rn = ((op >> 5) & 31) as usize;
    let rm = ((op >> 16) & 31) as usize;

    // Snapshot both sources before writing Rd, including aliased operands.
    let n = v[rn];
    let m = if kind.is_step() { v[rm] } else { 0 };

    let mut fp = Fp::new(double, fpcr);
    let mask = (1u128 << fp.width) - 1;
    let mut result = 0u128;

    // Validated arrangements limit offsets to 0, 32, 64 or 96.
    for lane in 0..lanes {
        let shift = lane * fp.width;
        let a = ((n >> shift) & mask) as u64;
        let b = ((m >> shift) & mask) as u64;
        let bits = fp.lane(kind, a, b);
        result |= u128::from(bits) << shift;
    }

    // Commit only after every lane has been evaluated.
    v[rd] = result;
    *fpsr |= fp.raised;
    true
}

// Both precisions use their native IEEE bit layout in the low bits of u64.
struct Fp {
    width: u32,
    frac: u32,
    sign: u64,
    inf: u64,
    fpcr: u32,
    raised: u32,
}

impl Fp {
    fn new(double: bool, fpcr: u32) -> Self {
        let (width, frac) = if double { (64, 52) } else { (32, 23) };
        let sign = 1u64 << (width - 1);

        Self {
            width,
            frac,
            sign,
            inf: sign - (1u64 << frac),
            fpcr,
            raised: 0,
        }
    }

    fn flush(&mut self, bits: u64, flag: u32) -> u64 {
        let magnitude = bits & !self.sign;

        if self.fpcr & FZ != 0 && magnitude != 0 && magnitude < (1u64 << self.frac) {
            self.raised |= flag;
            bits & self.sign
        } else {
            bits
        }
    }

    fn lane(&mut self, kind: Op, a: u64, b: u64) -> u64 {
        // The fused source negates the first operand before FPUnpack
        // and FPProcessNaNs, including its NaN sign bit.
        let a = if kind.is_step() { a ^ self.sign } else { a };
        let a = self.flush(a, IDC);
        let b = self.flush(b, IDC);

        let x = a & !self.sign;
        let y = b & !self.sign;
        let sign = a & self.sign;
        let quiet = 1u64 << (self.frac - 1);
        let default_nan = self.inf | quiet;

        if x > self.inf || y > self.inf {
            // Reconstructed FPProcessNaNs priority:
            // first signaling, second signaling, first quiet, second quiet.
            let snan_a = x > self.inf && x & quiet == 0;
            let snan_b = y > self.inf && y & quiet == 0;

            if snan_a || snan_b {
                self.raised |= IOC;
            }

            if self.fpcr & DN != 0 {
                return default_nan;
            }

            let chosen = if snan_a || (!snan_b && x > self.inf) {
                a
            } else {
                b
            };

            return chosen | quiet;
        }

        if kind.is_step() {
            let root = kind == Op::Frsqrts;

            // Includes either ordering of infinity times zero.
            // The encodings of 2.0 and 1.5 differ by the quiet-bit value.
            if x == 0 || y == 0 {
                let two = self.sign >> 1;
                return if root { two - quiet } else { two };
            }

            if x == self.inf || y == self.inf {
                return self.inf | ((a ^ b) & self.sign);
            }

            let result = self.fused_step(a, b, root);
            return self.flush(result, UFC);
        }

        if kind == Op::Frecpx {
            // FPRecpX complements the biased exponent, saturating the
            // complement of zero to the maximum finite exponent.
            let inverted = !x & self.inf;
            let maximum = self.inf - (1u64 << self.frac);
            return sign | inverted.min(maximum);
        }

        if x == 0 {
            self.raised |= DZC;
            return sign | self.inf;
        }

        let root = kind == Op::Frsqrte;

        // Negative zero was handled above. Negative infinity is invalid.
        if root && sign != 0 {
            self.raised |= IOC;
            return default_nan;
        }

        if x == self.inf {
            return sign;
        }

        self.estimate(x, sign, root)
    }

    // Receives finite, nonzero operands after classification and negation.
    fn fused_step(&self, a: u64, b: u64, root: bool) -> u64 {
        if self.width == 32 {
            let a = f32::from_bits(a as u32);
            let b = f32::from_bits(b as u32);

            let result = if root {
                a.mul_add(b, 3.0) * 0.5
            } else {
                a.mul_add(b, 2.0)
            };

            u64::from(result.to_bits())
        } else {
            let a = f64::from_bits(a);
            let b = f64::from_bits(b);

            let result = if root {
                a.mul_add(b, 3.0) * 0.5
            } else {
                a.mul_add(b, 2.0)
            };

            result.to_bits()
        }
    }

    // Receives a finite, nonzero magnitude. Root inputs are positive.
    fn estimate(&mut self, x: u64, sign: u64, root: bool) -> u64 {
        let unit = 1u64 << self.frac;

        // Magnitude thresholds are 2^-128 for S and 2^-1024 for D.
        if !root && x < (unit >> 2) {
            self.raised |= OFC | IXC;

            let to_inf = match (self.fpcr >> 22) & 3 {
                0 => true,
                1 => sign == 0,
                2 => sign != 0,
                _ => false,
            };

            let magnitude = if to_inf { self.inf } else { self.inf - 1 };
            return sign | magnitude;
        }

        // Normalize subnormals using signed exponents. This expresses
        // the source's unsigned exponent wraparound without overflow.
        let (exp, significand) = if x < unit {
            // x is nonzero, so shift is in 1..=frac.
            let shift = x.leading_zeros() - unit.leading_zeros();
            (1 - shift as i32, x << shift)
        } else {
            let exp = (x >> self.frac) as i32;
            (exp, unit | (x & (unit - 1)))
        };

        // The normalized significand has its leading one at bit frac.
        // Retaining that bit and eight fraction bits gives 256..=511.
        let offset = self.frac - 8;
        let top = (significand >> offset) as usize;

        if root {
            // Even exponents select 256..=511.
            // Odd exponents select 128..=255.
            let scaled = top >> (exp & 1);
            let estimate = u64::from(RSQRT[scaled - 128]);

            let base = if self.width == 32 { 380 } else { 3068 };
            let result_exp = (base - exp) >> 1;

            return ((result_exp as u64) << self.frac) | (estimate << offset);
        }

        let estimate = u64::from(RECIP[top - 256]);
        let fraction = estimate << offset;
        let base = if self.width == 32 { 253 } else { 2045 };
        let result_exp = base - exp;

        if result_exp > 0 {
            return sign | ((result_exp as u64) << self.frac) | fraction;
        }

        // Only result exponents 0 and -1 reach here. Restore the hidden
        // bit and shift by one or two places, exactly as in SoftFloat.
        let subnormal = (unit | fraction) >> (1 - result_exp);

        // SoftFloat sets UFC directly for flushed reciprocal outputs.
        self.flush(sign | subnormal, UFC)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // All ordinary cases use Rd=0, Rn=1 and binary Rm=2.
    // Sentinel bits verify that unrelated registers and FPSR survive.
    fn case(op: u32, n: u128, m: u128, control: u32, expected: u128, flags: u32) {
        let mut regs = [u128::MAX; 32];
        regs[1] = n;
        regs[2] = m;

        let mut wanted = regs;
        wanted[0] = expected;

        let initial = 0xa800_0040;
        let mut status = initial;

        assert!(execute(op, &mut regs, control, &mut status), "{op:08x}");
        assert_eq!(regs, wanted, "registers for {op:08x}");
        assert_eq!(status, initial | flags, "FPSR for {op:08x}");
    }

    #[test]
    fn table_landmarks() {
        assert_eq!([RECIP[0], RECIP[128], RECIP[255]], [255, 85, 0]);

        assert_eq!(
            [RSQRT[0], RSQRT[127], RSQRT[128], RSQRT[383]],
            [255, 106, 105, 0],
        );
    }

    #[test]
    fn original_tables_match_independent_integer_estimates() {
        // FNV-1a across all entries. The square root calculation here uses
        // the strict original bound rather than the iterative lookup builder.
        let checksum = |values: &[u8]| {
            values.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, value| {
                (h ^ u64::from(*value)).wrapping_mul(0x100_0000_01b3)
            })
        };
        assert_eq!(checksum(&RECIP), 0x106f_b18c_0438_2c65);
        assert_eq!(checksum(&RSQRT), 0xa9d2_301a_621d_ca1e);
        for (i, value) in RSQRT.into_iter().enumerate() {
            let x = i + 128;
            let bound = if x < 256 { 2 * x + 1 } else { 4 * (x / 2) + 2 };
            let estimate = (((1usize << 28) - 1) / bound).isqrt().div_ceil(2);
            assert_eq!(usize::from(value) + 256, estimate);
        }
    }

    #[test]
    fn all_twenty_two_arrangements() {
        let one_s = 0x3f80_0000u128;
        let one_d = 0x3ff0_0000_0000_0000u128;
        let est_s = 0x3f7f_8000u128;
        let est_d = 0x3fef_f000_0000_0000u128;

        let twice_s = |x: u128| x | (x << 32);
        let twice_d = |x: u128| x | (x << 64);

        let s = twice_d(twice_s(one_s));
        let d = twice_d(one_d);

        for (scalar, vector, out_s, out_d) in [
            (0x5ea1_d820, 0x0ea1_d820, est_s, est_d),
            (0x5e22_fc20, 0x0e22_fc20, one_s, one_d),
            (0x7ea1_d820, 0x2ea1_d820, est_s, est_d),
            (0x5ea2_fc20, 0x0ea2_fc20, one_s, one_d),
        ] {
            case(scalar, s, s, 0, out_s, 0);
            case(scalar | SZ, d, d, 0, out_d, 0);
            case(vector, s, s, 0, twice_s(out_s), 0);
            case(vector | Q, s, s, 0, twice_d(twice_s(out_s)), 0);
            case(vector | Q | SZ, d, d, 0, twice_d(out_d), 0);
        }

        case(0x5ea1_f820, s, 0, 0, 0x4000_0000, 0);
        case(0x5ee1_f820, d, 0, 0, 0x4000_0000_0000_0000, 0);
    }

    #[test]
    fn reciprocal_normalization_and_underflow() {
        // FRECPE of 1.5 and exactly 2^-128.
        case(
            0x0ea1_d820,
            0x0020_0000_3fc0_0000,
            0,
            0,
            0x7f7f_8000_3f2a_8000,
            0,
        );

        // Reciprocal result exponents 0 and -1.
        let large = 0xff00_0000_7e80_0000;
        case(0x0ea1_d820, large, 0, 0, 0x803f_e000_007f_c000, 0);
        case(0x0ea1_d820, large, 0, FZ, 0x8000_0000_0000_0000, 0x08);

        case(
            0x5ee1_d820,
            0x0004_0000_0000_0000,
            0,
            0,
            0x7fef_f000_0000_0000,
            0,
        );

        case(
            0x5ee1_d820,
            0xffe0_0000_0000_0000,
            0,
            0,
            0x8007_fc00_0000_0000,
            0,
        );
    }

    #[test]
    fn reciprocal_overflow_rounding() {
        // Low lane is the smallest positive subnormal.
        // High lane is its negative counterpart.
        let input = 0x8000_0001_0000_0001;

        for (mode, expected) in [
            (0, 0xff80_0000_7f80_0000),
            (1, 0xff7f_ffff_7f80_0000),
            (2, 0xff80_0000_7f7f_ffff),
            (3, 0xff7f_ffff_7f7f_ffff),
        ] {
            case(0x0ea1_d820, input, 0, mode << 22, expected, 0x14);
        }

        // FZ converts the inputs to signed zeros before estimation.
        case(0x0ea1_d820, input, 0, FZ, 0xff80_0000_7f80_0000, 0x82);
    }

    #[test]
    fn reciprocal_square_root_and_special_values() {
        case(0x7ea1_d820, 0x4000_0000, 0, 0, 0x3f34_8000, 0);
        case(0x7ea1_d820, 1, 0, 0, 0x64b4_8000, 0);
        case(0x7ee1_d820, 1, 0, 0, 0x617f_f000_0000_0000, 0);

        // Lanes are 1.0, -0.0, -infinity, +infinity.
        case(
            0x6ea1_d820,
            0x7f80_0000_ff80_0000_8000_0000_3f80_0000,
            0,
            0,
            0x0000_0000_7fc0_0000_ff80_0000_3f7f_8000,
            0x03,
        );

        case(
            0x7ee1_d820,
            0x8000_0000_0000_0001,
            0,
            FZ,
            0xfff0_0000_0000_0000,
            0x82,
        );

        case(0x5ea1_d820, 0xff80_0000, 0, 0, 0x8000_0000, 0);
        case(0x5ea1_d820, 0x8000_0000, 0, 0, 0xff80_0000, 0x02);
    }

    #[test]
    fn reciprocal_exponent() {
        case(0x5ea1_f820, 0x3fc0_0000, 0, 0, 0x4000_0000, 0);
        case(0x5ea1_f820, 0x8000_0000, 0, 0, 0xff00_0000, 0);
        case(0x5ea1_f820, 1, 0, FZ, 0x7f00_0000, 0x80);

        case(
            0x5ee1_f820,
            0xfff0_0000_0000_0000,
            0,
            0,
            0x8000_0000_0000_0000,
            0,
        );

        case(
            0x5ee1_f820,
            0x8000_0000_0000_0000,
            0,
            0,
            0xffe0_0000_0000_0000,
            0,
        );
    }

    #[test]
    fn nan_payloads_and_priority() {
        case(0x5ea1_d820, 0xff80_1234, 0, 0, 0xffc0_1234, 0x01);
        case(0x5ea1_f820, 0xff80_1234, 0, DN, 0x7fc0_0000, 0x01);
        case(0x7ea1_d820, 0xffc0_1234, 0, 0, 0xffc0_1234, 0);

        // First operand is negated before NaN propagation.
        case(0x5e22_fc20, 0x7fc0_0042, 0x3f80_0000, 0, 0xffc0_0042, 0);

        // Second signaling NaN takes priority over first quiet NaN.
        case(0x5e22_fc20, 0x7fc0_0042, 0x7f80_0012, 0, 0x7fc0_0012, 0x01);

        // Both operands are unpacked even when the first is a NaN.
        case(
            0x5ee2_fc20,
            0x7ff8_0000_0000_0042,
            1,
            FZ,
            0xfff8_0000_0000_0042,
            0x80,
        );
    }

    #[test]
    fn fused_steps_and_infinities() {
        // 2 - (1 + 2^-23)(2 - 2^-22) = 2^-45.
        case(0x5e22_fc20, 0x3f80_0001, 0x3fff_fffe, 0, 0x2900_0000, 0);

        // The analogous binary64 residual is 2^-103.
        case(
            0x5e62_fc20,
            0x3ff0_0000_0000_0001,
            0x3fff_ffff_ffff_fffe,
            0,
            0x3980_0000_0000_0000,
            0,
        );

        // (3 - (1 + 2^-22)(3 - 3*2^-22)) / 2 = 3*2^-45.
        case(0x5ea2_fc20, 0x3f80_0002, 0x403f_fffd, 0, 0x29c0_0000, 0);

        // Infinity times zero returns the positive step constant.
        case(0x5e22_fc20, 0x7f80_0000, 0, 0, 0x4000_0000, 0);
        case(0x5ea2_fc20, 0, 0xff80_0000, 0, 0x3fc0_0000, 0);
        case(0x5ea2_fc20, 1, 0xff80_0000, FZ, 0x3fc0_0000, 0x80);

        case(
            0x5ee2_fc20,
            0x7ff0_0000_0000_0000,
            0x4000_0000_0000_0000,
            0,
            0xfff0_0000_0000_0000,
            0,
        );

        // The extracted fused implementation rounds before halving.
        case(
            0x5ee2_fc20,
            0x7fef_ffff_ffff_ffff,
            0x4000_0000_0000_0000,
            0,
            0xfff0_0000_0000_0000,
            0,
        );
    }

    #[test]
    fn aliasing_inactive_lanes_and_sticky_flags() {
        let mut regs = [0u128; 32];
        regs[0] = 0x3f80_0000_3f80_0000;
        regs[31] = 0x7f80_0001_7f80_0001_4000_0000_3f80_0000;
        let mut status = 0xa800_0014;

        // FRECPS V31.2S, V0.2S, V31.2S.
        // Inactive signaling NaNs must neither propagate nor raise IOC.
        assert!(execute(0x0e3f_fc1f, &mut regs, 0, &mut status));
        assert_eq!(regs[31], 0x3f80_0000);
        assert_eq!(status, 0xa800_0014);

        // FRECPE S31, S31.
        assert!(execute(0x5ea1_dbff, &mut regs, 0, &mut status));
        assert_eq!(regs[31], 0x3f7f_8000);
        assert_eq!(status, 0xa800_0014);
    }

    #[test]
    fn unsupported_inputs_are_transactional() {
        let mut regs = [0x8000_0000u128; 32];
        regs[0] = u128::MAX;
        let original = regs;
        let mut status = 0xa800_0010;

        for (op, control) in [
            (0, 0),
            (u32::MAX, 0),
            (0x0ee1_d820, 0),      // Reserved 1D FRECPE.
            (0x0e62_fc20, 0),      // Reserved 1D FRECPS.
            (0x2ee1_d820, 0),      // Reserved 1D FRSQRTE.
            (0x0ee2_fc20, 0),      // Reserved 1D FRSQRTS.
            (0x4ea1_f820, 0),      // Vector FRECPX.
            (0x1ea1_d820, 0),      // Invalid scalar prefix.
            (0x5ea0_d820, 0),      // Corrupt fixed unary field.
            (0x5e22_f820, 0),      // Corrupt binary opcode.
            (0x5ea1_d820, 1 << 8), // Invalid-operation trap.
            (0x5ea1_d820, 1 << 9), // Divide-by-zero trap.
            (0x4ea1_d820, 1 << 15),
            (0x5e22_fc20, 1 << 22),
            (0x5ea2_fc20, 2 << 22),
            (0x5ea1_d820, 1),
            (0x5ea1_d820, u32::MAX),
        ] {
            assert!(!execute(op, &mut regs, control, &mut status));
            assert_eq!(regs, original);
            assert_eq!(status, 0xa800_0010);
        }
    }
}
