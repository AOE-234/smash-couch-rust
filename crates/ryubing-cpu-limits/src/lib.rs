#![forbid(unsafe_code)]

//! Register-only AArch64 SIMD saturating arithmetic and narrowing.
//! Lane zero occupies the least significant bits of each register.
//!
//! Ported from the Ryujinx ARMeilleure extract.
//! Copyright (c) Ryujinx Team and Contributors. MIT license.

const QC: u32 = 1 << 27;

#[derive(Clone, Copy)]
enum Kind {
    Sqabs,
    Sqneg,
    Sqadd,
    Sqsub,
    Uqadd,
    Uqsub,
    Suqadd,
    Usqadd,
    Sqdmulh,
    Sqrdmulh,
    Sqxtn,
    Sqxtun,
    Uqxtn,
}

struct Decoded {
    kind: Kind,
    scalar: bool,
    q: bool,
    bits: u32,
    rd: usize,
    rn: usize,
    rm: usize,
    index: Option<u32>,
}

fn decode(op: u32) -> Option<Decoded> {
    use Kind::*;

    // The high byte fixes the instruction class, U, Q and scalar form.
    let (scalar, indexed) = match op >> 24 {
        0x0e | 0x4e | 0x2e | 0x6e => (false, false),
        0x5e | 0x7e => (true, false),
        0x0f | 0x4f => (false, true),
        _ => return None,
    };

    let q = op & (1 << 30) != 0;
    let u = op & (1 << 29) != 0;
    let size = (op >> 22) & 3;
    let mut rm = ((op >> 16) & 31) as usize;
    let mut index = None;

    let kind = if indexed {
        // H:L:M selects a halfword. H:L selects a word, leaving M
        // available as the high register-number bit.
        index = Some(match size {
            1 => {
                rm &= 15;
                ((op >> 20) & 3) | ((op >> 9) & 4)
            }
            2 => ((op >> 21) & 1) | ((op >> 10) & 2),
            _ => return None,
        });

        // Bit 11 belongs to the element index. Bit 10 must be zero.
        match op & 0x0000_f400 {
            0xc000 => Sqdmulh,
            0xd000 => Sqrdmulh,
            _ => return None,
        }
    } else {
        // All ordinary forms in this subset require bit 21.
        if op & (1 << 21) == 0 {
            return None;
        }

        let kind = match (u, op & 0xfc00) {
            (false, 0x7800) if rm == 0 => Sqabs,
            (true, 0x7800) if rm == 0 => Sqneg,
            (false, 0x3800) if rm == 0 => Suqadd,
            (true, 0x3800) if rm == 0 => Usqadd,

            (false, 0x0c00) => Sqadd,
            (true, 0x0c00) => Uqadd,
            (false, 0x2c00) => Sqsub,
            (true, 0x2c00) => Uqsub,

            (false, 0xb400) if matches!(size, 1 | 2) => Sqdmulh,
            (true, 0xb400) if matches!(size, 1 | 2) => Sqrdmulh,

            (false, 0x4800) if rm == 1 && size < 3 => Sqxtn,
            (true, 0x4800) if rm == 1 && size < 3 => Uqxtn,
            (true, 0x2800) if rm == 1 && size < 3 => Sqxtun,
            _ => return None,
        };

        // The vector 1D arrangement is reserved.
        if !scalar && !q && size == 3 {
            return None;
        }

        kind
    };

    Some(Decoded {
        kind,
        scalar,
        q,
        bits: 8 << size,
        rd: (op & 31) as usize,
        rn: ((op >> 5) & 31) as usize,
        rm,
        index,
    })
}

// Decoding and lane counts guarantee 8..=64 bits and an extraction
// wholly contained in the 128-bit source register.
fn lane(reg: u128, index: u32, bits: u32) -> i128 {
    ((reg >> (index * bits)) & ((1u128 << bits) - 1)) as i128
}

fn signed(value: i128, bits: u32) -> i128 {
    let sign = 1i128 << (bits - 1);
    (value ^ sign) - sign
}

/// Executes a supported saturating instruction.
///
/// Returns `false` without modifying any state for other encodings.
/// Saturation sets FPSR.QC without disturbing existing FPSR bits.
///
/// Examples with hand-computed results:
///
/// - `0x5e22_0c20` (SQADD B0, B1, B2) with B1 = 120 and B2 = 20
///   writes 127 to V0 and sets QC.
/// - `0x0e21_4820` (SQXTN V0.8B, V1.8H) with H[0] = -129
///   writes 0x80 to B[0], clears V0's upper half and sets QC.
/// - `0x4e21_4820` (SQXTN2 V0.16B, V1.8H) preserves V0's lower
///   half and places the eight narrowed values in its upper half.
pub fn execute(op: u32, v: &mut [u128; 32], fpsr: &mut u32) -> bool {
    use Kind::*;

    let Some(d) = decode(op) else {
        return false;
    };

    let narrow = matches!(d.kind, Sqxtn | Sqxtun | Uqxtn);
    let unsigned_dst = matches!(d.kind, Uqadd | Uqsub | Usqadd | Sqxtun | Uqxtn);

    let bits = d.bits;
    let src_bits = if narrow { bits * 2 } else { bits };
    let count = if d.scalar {
        1
    } else if narrow || !d.q {
        64 / bits
    } else {
        128 / bits
    };

    // Snapshot all operands before constructing the result. This also
    // handles Rd == Rn for both narrowing halves and Rd == Rm by element.
    let old = v[d.rd];
    let n = v[d.rn];
    let m = v[d.rm];

    let upper = narrow && !d.scalar && d.q;
    let base = if upper { 64 } else { 0 };
    let mut result = if upper { old & u64::MAX as u128 } else { 0 };

    // i128 accommodates every 64-bit sum, difference and absolute value,
    // as well as the doubled products of the permitted 16/32-bit inputs.
    let mask = (1u128 << bits) - 1;
    let limit = 1i128 << (bits - 1);
    let (min, max) = if unsigned_dst {
        (0, mask as i128)
    } else {
        (-limit, limit - 1)
    };

    let mut saturated = false;

    for i in 0..count {
        let a = lane(n, i, src_bits);

        let value = match d.kind {
            Sqabs => signed(a, bits).abs(),
            Sqneg => -signed(a, bits),

            Sqadd => signed(a, bits) + signed(lane(m, i, bits), bits),
            Sqsub => signed(a, bits) - signed(lane(m, i, bits), bits),
            Uqadd => a + lane(m, i, bits),
            Uqsub => a - lane(m, i, bits),

            // The old destination and source have opposite signedness.
            Suqadd => signed(lane(old, i, bits), bits) + a,
            Usqadd => lane(old, i, bits) + signed(a, bits),

            Sqdmulh | Sqrdmulh => {
                let b = lane(m, d.index.unwrap_or(i), bits);
                let product = 2 * signed(a, bits) * signed(b, bits);
                let bias = if matches!(d.kind, Sqrdmulh) { limit } else { 0 };
                (product + bias) >> bits
            }

            Sqxtn | Sqxtun => signed(a, src_bits),
            Uqxtn => a,
        };

        let clipped = value.clamp(min, max);
        saturated |= clipped != value;
        result |= ((clipped as u128) & mask) << (base + i * bits);
    }

    v[d.rd] = result;
    if saturated {
        *fpsr |= QC;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::execute;

    const QC: u32 = 0x0800_0000;

    // Literal instruction words and expected results are independent
    // of the production decoder and arithmetic helpers.
    fn check(op: u32, old: u128, n: u128, m: u128, expected: u128, sat: bool) {
        let mut v = [0u128; 32];
        v[0] = old;
        v[1] = n;
        v[2] = m;
        let mut expected_v = v;
        expected_v[0] = expected;
        let mut fpsr = 0x15;

        assert!(execute(op, &mut v, &mut fpsr), "{op:08x}");
        assert_eq!(v, expected_v, "{op:08x}");
        assert_eq!(fpsr, 0x15 | if sat { QC } else { 0 }, "{op:08x}");
    }

    #[test]
    fn scalar_arithmetic_and_zeroing() {
        // SQABS B0, B1 and SQNEG H0, H1 at signed minimum.
        check(0x5e20_7820, u128::MAX, 0x80, 0, 0x7f, true);
        check(0x7e60_7820, u128::MAX, 0x8000, 0, 0x7fff, true);

        // Signed byte overflow and underflow.
        check(0x5e22_0c20, 0, 120, 20, 127, true);
        check(0x5e22_2c20, 0, 0x88, 20, 0x80, true);

        // Unsigned byte overflow and underflow.
        check(0x7e22_0c20, 0, 250, 6, 255, true);
        check(0x7e22_2c20, 0, 3, 5, 0, true);

        // Exact endpoints must leave QC clear.
        check(0x5e22_0c20, u128::MAX, 126, 1, 127, false);
        check(0x7e22_2c20, u128::MAX, 5, 5, 0, false);
    }

    #[test]
    fn full_width_arithmetic() {
        let min = 0x8000_0000_0000_0000u128;
        let max = 0x7fff_ffff_ffff_ffffu128;
        let umax = 0xffff_ffff_ffff_ffffu128;

        check(0x5ee0_7820, 0, min, 0, max, true);
        check(0x7ee0_7820, 0, min, 0, max, true);
        check(0x5ee2_0c20, 0, max, 1, max, true);
        check(0x5ee2_2c20, 0, min, 1, min, true);
        check(0x7ee2_0c20, 0, umax, 1, umax, true);
        check(0x7ee2_2c20, 0, 0, umax, 0, true);

        // Signed -2^63 plus unsigned 2^64-1 is exactly 2^63-1.
        check(0x5ee0_3820, min, umax, 0, max, false);
        check(0x5ee0_3820, 0, umax, 0, max, true);

        // Unsigned 2^64-1 plus signed -2^63 is exactly 2^63-1.
        check(0x7ee0_3820, umax, min, 0, max, false);
        check(0x7ee0_3820, 1, min, 0, 0, true);
    }

    #[test]
    fn vector_lanes_and_mixed_accumulation() {
        // SQABS V0.8B, V1.8B ignores the inactive high half.
        check(
            0x0e20_7820,
            u128::MAX,
            0x8080_8080_8080_8080_0000_0000_0000_fffe,
            0,
            0x0102,
            false,
        );

        // Only the highest byte overflows.
        check(
            0x4e22_0c20,
            0,
            (127u128 << 120) | 5,
            (1u128 << 120) | 3,
            (127u128 << 120) | 8,
            true,
        );

        // SUQADD: signed -128 + unsigned 255 = 127.
        // Signed 100 + unsigned 40 saturates to 127.
        check(0x0e20_3820, 0x6480, 0x28ff, 0, 0x7f7f, true);

        // USQADD: unsigned 10 + signed -20 saturates to zero.
        // Unsigned 200 + signed -1 = 199.
        check(0x2e20_3820, 0xc80a, 0xffec, 0, 0xc700, true);

        // SQNEG V0.2D, V1.2D, including the most negative lane.
        check(
            0x6ee0_7820,
            0,
            0x8000_0000_0000_0000_ffff_ffff_ffff_ffff,
            0,
            0x7fff_ffff_ffff_ffff_0000_0000_0000_0001,
            true,
        );
    }

    #[test]
    fn multiply_high_and_rounding() {
        // -1 * 16384 / 32768 = -0.5. The unrounded result is -1,
        // and rounding with a positive half-unit bias yields zero.
        check(0x5e62_b420, 0, 0xffff, 0x4000, 0xffff, false);
        check(0x7e62_b420, 0, 0xffff, 0x4000, 0, false);

        // Positive half-unit rounds to one.
        check(0x7e62_b420, 0, 1, 0x4000, 1, false);

        // Minimum times minimum is the overflowing doubling product.
        check(0x5ea2_b420, 0, 0x8000_0000, 0x8000_0000, 0x7fff_ffff, true);
        check(0x7ea2_b420, 0, 0x8000_0000, 0x8000_0000, 0x7fff_ffff, true);

        // SQDMULH V0.4H, V1.4H, V2.4H.
        check(
            0x0e62_b420,
            u128::MAX,
            0x8000_4000_c000_2000,
            0x8000_4000_4000_4000,
            0x7fff_2000_e000_1000,
            true,
        );

        // SQRDMULH V0.4S, V1.4S, V2.4S.
        check(
            0x6ea2_b420,
            0,
            (3u128 << 96) | 1,
            (0x4000_0000u128 << 96) | 0x4000_0000,
            (2u128 << 96) | 1,
            false,
        );
    }

    #[test]
    fn indexed_multiply_and_aliasing() {
        let mut v = [0u128; 32];
        let mut fpsr = 0;

        // SQDMULH V0.4H, V1.4H, V3.H[7].
        // Bit 20 selects the element, so the register is V3, not V19.
        v[1] = 0x4000_c000_0002_0001;
        v[3] = 0x4000u128 << 112;
        v[19] = u128::MAX;
        assert!(execute(0x0f73_c820, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x2000_e000_0001_0000);
        assert_eq!(fpsr, 0);

        // SQRDMULH V0.4S, V1.4S, V18.S[3].
        // The word form retains bit 20 as part of Rm.
        v[1] = (3u128 << 96) | 1;
        v[18] = 0x4000_0000u128 << 96;
        assert!(execute(0x4fb2_d820, &mut v, &mut fpsr));
        assert_eq!(v[0], (2u128 << 96) | 1);
        assert_eq!(fpsr, 0);

        // SQDMULH V0.8H, V1.8H, V0.H[0].
        // Every lane uses the original destination's first halfword.
        v[0] = 0x4000;
        v[1] = 0x4000_4000_4000_4000_4000_4000_4000_4000;
        assert!(execute(0x4f40_c020, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x2000_2000_2000_2000_2000_2000_2000_2000);
        assert_eq!(fpsr, 0);
    }

    #[test]
    fn scalar_and_vector_narrowing() {
        // SQXTN B0, H1: -129 becomes -128.
        check(0x5e21_4820, u128::MAX, 0xff7f, 0, 0x80, true);

        // SQXTUN H0, S1: a negative input becomes zero.
        check(0x7e61_2820, u128::MAX, 0xffff_ffff, 0, 0, true);

        // UQXTN S0, D1: unsigned 2^64-1 becomes 2^32-1.
        check(
            0x7ea1_4820,
            u128::MAX,
            0xffff_ffff_ffff_ffff,
            0,
            0xffff_ffff,
            true,
        );

        // SQXTN V0.8B, V1.8H, including both signed boundaries.
        check(
            0x0e21_4820,
            u128::MAX,
            0x0007_0006_0005_0004_0080_007f_ff80_ff7f,
            0,
            0x0706_0504_7f7f_8080,
            true,
        );

        // SQXTUN2 V0.8H, V1.4S preserves the low 64 bits.
        check(
            0x6e61_2820,
            0xaaaa_bbbb_cccc_dddd_1122_3344_5566_7788,
            0x0000_0007_0001_0000_0000_ffff_ffff_ffff,
            0,
            0x0007_ffff_ffff_0000_1122_3344_5566_7788,
            true,
        );

        // UQXTN V0.2S, V1.2D at the exact unsigned maximum.
        check(
            0x2ea1_4820,
            u128::MAX,
            0x0000_0000_ffff_ffff_0000_0000_0000_0001,
            0,
            0xffff_ffff_0000_0001,
            false,
        );
    }

    #[test]
    fn narrowing_in_place() {
        let mut v = [0u128; 32];
        let mut fpsr = 0;
        let input = 0x0008_0007_0006_0005_0004_0003_0002_0001;

        // SQXTN2 V0.16B, V0.8H reads all eight original halfwords.
        v[0] = input;
        assert!(execute(0x4e21_4800, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x0807_0605_0403_0201_0004_0003_0002_0001);

        // SQXTN V0.8B, V0.8H clears the inactive upper half.
        v[0] = input;
        assert!(execute(0x0e21_4800, &mut v, &mut fpsr));
        assert_eq!(v[0], 0x0807_0605_0403_0201);
        assert_eq!(fpsr, 0);

        // UQXTN2 V0.4S, V0.2D with saturation in the second lane.
        v[0] = 0xffff_ffff_ffff_ffff_0000_0000_0000_0009;
        assert!(execute(0x6ea1_4800, &mut v, &mut fpsr));
        assert_eq!(v[0], 0xffff_ffff_0000_0009_0000_0000_0000_0009);
        assert_eq!(fpsr, QC);
    }

    #[test]
    fn qc_is_sticky_and_other_flags_survive() {
        let mut v = [0u128; 32];
        let mut fpsr = 0x8000_0015;

        v[1] = 0x80;
        assert!(execute(0x5e20_7820, &mut v, &mut fpsr));
        assert_eq!(fpsr, 0x8800_0015);

        v[1] = 3;
        assert!(execute(0x5e20_7820, &mut v, &mut fpsr));
        assert_eq!(v[0], 3);
        assert_eq!(fpsr, 0x8800_0015);
    }

    #[test]
    fn unsupported_encodings_are_transactional() {
        let original = core::array::from_fn(|i| u128::MAX - i as u128);

        for op in [
            0x0000_0000,
            0xffff_ffff,
            0x0ee2_0c20, // Reserved vector 1D SQADD.
            0x2ee0_7820, // Reserved vector 1D SQNEG.
            0x4ee1_4820, // SQXTN2 with size 3.
            0x7ee1_2820, // Scalar SQXTUN with size 3.
            0x2ee1_4820, // UQXTN with size 3.
            0x5e22_b420, // Byte SQDMULH.
            0x6ee2_b420, // Doubleword SQRDMULH.
            0x0f03_c820, // Indexed multiply with size 0.
            0x4fc3_d820, // Indexed multiply with size 3.
            0x5f43_c820, // Scalar indexed form absent from the table.
            0x2f43_c820, // Indexed form with U set.
            0x0f43_cc20, // Indexed form with bit 10 set.
            0x0e02_0c20, // Required bit 21 clear.
            0x0e21_7820, // Nonzero fixed unary register field.
            0x0e20_4820, // Incorrect fixed narrowing register field.
            0x0e21_2820, // Unlisted signed narrowing opcode.
            0x4e22_8420, // Ordinary packed ADD.
            0x9e22_0c20, // Invalid instruction class.
        ] {
            let mut v = original;
            let mut fpsr = 0xa500_001f;
            assert!(!execute(op, &mut v, &mut fpsr), "{op:08x}");
            assert_eq!(v, original, "{op:08x}");
            assert_eq!(fpsr, 0xa500_001f, "{op:08x}");
        }
    }
}
