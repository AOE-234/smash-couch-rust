#![forbid(unsafe_code)]

//! Register-only AArch64 Advanced SIMD integer instructions.
//! Ported from the ARMeilleure extract, Smash Couch 59.0.0.
//! Copyright (c) Ryujinx Team and Contributors. MIT licensed.

const Q: u32 = 0x4000_0000;
const U: u32 = 0x2000_0000;
const SCALAR: u32 = 0x1000_0000;
const LOW64: u128 = u64::MAX as u128;

/// Executes one supported instruction. Lane zero occupies the least significant
/// bits. Returns false without changing any register on decode failure.
pub fn execute(op: u32, v: &mut [u128; 32]) -> bool {
    let rd = (op & 31) as usize;
    let d = v[rd];
    let n = v[((op >> 5) & 31) as usize];

    // Keep bit 31 and the complete SIMD class distinct from GP encodings.
    let result = match op & 0x9f00_0000 {
        0x0e00_0000 | 0x1e00_0000 if op & 0x0020_0000 != 0 => {
            let m = v[((op >> 16) & 31) as usize];
            registers(op, d, n, m)
        }
        0x0f00_0000 if op & 0x0400 == 0 => indexed(op, d, n, v),
        0x0f00_0000 | 0x1f00_0000 if op & 0x0080_0400 == 0x0400 => immediate(op, d, n),
        _ => None,
    };

    let Some(value) = result else {
        return false;
    };
    v[rd] = value;
    true
}

// Validate Q, scalar class and element width together.
// Scalar integer forms in this extract operate on D registers only.
fn active_bits(op: u32, w: u32) -> Option<u32> {
    match (op & (Q | SCALAR), w) {
        (0, 8 | 16 | 32) | (0x5000_0000, 64) => Some(64),
        (Q, 8 | 16 | 32 | 64) => Some(128),
        _ => None,
    }
}

// All callers have validated widths of 8, 16, 32 or 64 bits.
// Widened intermediates fit i128, including signed minima and 32x32 products.
fn mask(w: u32) -> u128 {
    (1u128 << w) - 1
}

fn lane(reg: u128, i: u32, w: u32, signed: bool) -> i128 {
    let x = reg >> (i * w);
    if signed {
        let shift = 128 - w;
        ((x << shift) as i128) >> shift
    } else {
        (x & mask(w)) as i128
    }
}

// Truncate independently per lane and clear all inactive destination bits.
fn pack(bits: u32, w: u32, f: impl Fn(u32) -> i128) -> u128 {
    let mut result = 0;
    for i in 0..bits / w {
        result |= ((f(i) as u128) & mask(w)) << (i * w);
    }
    result
}

// Long instructions select the lower or upper 64 bits of narrow sources.
fn first_lane(op: u32, w: u32) -> u32 {
    if op & Q == 0 { 0 } else { 64 / w }
}

fn narrow(op: u32, d: u128, n: u128, w: u32, shift: u32) -> u128 {
    let part = pack(64, w, |i| lane(n, i, 2 * w, false) >> shift);
    if op & Q != 0 {
        (d & LOW64) | (part << 64)
    } else {
        part
    }
}

fn register_shift(x: i128, count: i128, w: u32) -> i128 {
    // Only the signed low byte of the shift operand participates.
    let s = count as i8;
    let amount = u32::from(s.unsigned_abs());
    if s < 0 {
        x >> amount.min(w)
    } else if amount >= w {
        0
    } else {
        x << amount
    }
}

fn registers(op: u32, d: u128, n: u128, m: u128) -> Option<u128> {
    let w = 8 << ((op >> 22) & 3);
    let bits = active_bits(op, w)?;
    let count = bits / w;
    let scalar = op & SCALAR != 0;
    let u = op & U != 0;
    let start = first_lane(op, w);

    let a = |i| lane(n, i, w, !u);
    let b = |i| lane(m, i, w, !u);
    let acc = |i| lane(d, i, w, false);
    let add_sub = |x: i128, y: i128| if u { x - y } else { x + y };

    let pairwise = |combine: fn(i128, i128) -> i128| {
        let input = |i| if i < count { a(i) } else { b(i - count) };
        pack(bits, w, |i| combine(input(2 * i), input(2 * i + 1)))
    };
    let sum = || (0..count).map(a).sum::<i128>() as u128;

    // Two-register forms fix bits 20:16 instead of encoding Rm.
    // Retain those bits so neighboring instructions cannot alias them.
    let key = if op & 0x0c00 == 0x0800 {
        op & 0x003f_fc00
    } else {
        op & 0xfc00
    };

    Some(match key {
        // Forms supporting 64-bit elements.
        0x8400 => pack(bits, w, |i| add_sub(a(i), b(i))), // ADD, SUB
        0x20_b800 => pack(bits, w, |i| if u { -a(i) } else { a(i).abs() }), // NEG, ABS
        0x4400 => pack(bits, w, |i| register_shift(a(i), b(i), w)),
        0x31_b800 if scalar && !u => (a(0) + a(1)) as u128 & LOW64,
        0xbc00 if !scalar && !u => pairwise(|x, y| x + y), // ADDP

        // All remaining register forms require vector B, H or S elements.
        _ if w == 64 => return None,

        // Halving arithmetic and absolute differences.
        0x0400 => pack(bits, w, |i| (a(i) + b(i)) >> 1), // HADD
        0x2400 => pack(bits, w, |i| (a(i) - b(i)) >> 1), // HSUB
        0x7400 => pack(bits, w, |i| (a(i) - b(i)).abs()), // ABD
        0x7c00 => pack(bits, w, |i| acc(i) + (a(i) - b(i)).abs()),

        // Signed and unsigned extrema.
        0x6400 => pack(bits, w, |i| a(i).max(b(i))),
        0x6c00 => pack(bits, w, |i| a(i).min(b(i))),
        0xa400 => pairwise(i128::max),
        0xac00 => pairwise(i128::min),

        // MUL, MLA and MLS. Only the low product bits survive.
        0x9c00 if !u => pack(bits, w, |i| a(i) * b(i)),
        0x9400 => pack(bits, w, |i| add_sub(acc(i), a(i) * b(i))),

        // Widen both sources, or just Rm for ADDW.
        0x0000 => pack(128, 2 * w, |i| a(start + i) + b(start + i)),
        0x1000 => pack(128, 2 * w, |i| lane(n, i, 2 * w, false) + b(start + i)),
        0x2000 => pack(128, 2 * w, |i| a(start + i) - b(start + i)),
        0xc000 => pack(128, 2 * w, |i| a(start + i) * b(start + i)),

        // ADDLP and XTN/XTN2.
        0x20_2800 => pack(bits, 2 * w, |i| a(2 * i) + a(2 * i + 1)),
        0x21_2800 if !u => narrow(op, d, n, w, 0),

        // CLS, CLZ and byte population count.
        0x20_4800 => pack(bits, w, |i| {
            let x = a(i);
            let leading = if x < 0 {
                x.leading_ones()
            } else {
                x.leading_zeros()
            };
            i128::from(leading) - i128::from(128 - w) - if u { 0 } else { 1 }
        }),
        0x20_5800 if !u && w == 8 => pack(bits, w, |i| i128::from((a(i) as u8).count_ones())),

        // Across-vector reductions exclude the 2S arrangement.
        _ if bits == 64 && w == 32 => return None,
        0x31_b800 if !u => sum() & mask(w), // ADDV
        0x30_3800 => sum() & mask(2 * w),   // SADDLV, UADDLV
        0x30_a800 => (0..count).map(a).max()? as u128 & mask(w),
        0x31_a800 => (0..count).map(a).min()? as u128 & mask(w),
        _ => return None,
    })
}

fn immediate(op: u32, d: u128, n: u128) -> Option<u128> {
    // immh:immb encodes the width in its highest set bit.
    let imm = (op >> 16) & 0x7f;
    if imm < 8 {
        return None;
    }
    let w = 1u32 << imm.ilog2();
    let bits = active_bits(op, w)?;
    let u = op & U != 0;
    let left = imm - w;
    let right = 2 * w - imm;
    let a = |i| lane(n, i, w, !u);

    Some(match op & 0xfc00 {
        0x0400 => pack(bits, w, |i| a(i) >> right), // SSHR, USHR
        0x5400 if !u => pack(bits, w, |i| a(i) << left), // SHL
        0x8400 if !u && w < 64 => narrow(op, d, n, w, right), // SHRN
        0xa400 if w < 64 => {
            let start = first_lane(op, w);
            pack(128, 2 * w, |i| a(start + i) << left) // SSHLL, USHLL
        }
        _ => return None,
    })
}

fn indexed(op: u32, d: u128, n: u128, v: &[u128; 32]) -> Option<u128> {
    let h = (op >> 11) & 1;
    // Halfwords use H:L:M as the index and four Rm bits.
    // Words use H:L as the index and five Rm bits.
    let (w, rm, index) = match (op >> 22) & 3 {
        1 => (16, (op >> 16) & 15, (h << 2) | ((op >> 20) & 3)),
        2 => (32, (op >> 16) & 31, (h << 1) | ((op >> 21) & 1)),
        _ => return None,
    };
    let bits = active_bits(op, w)?;
    let u = op & U != 0;
    let element = lane(v[rm as usize], index, w, !u);
    let product = |i| lane(n, i, w, !u) * element;
    let acc = |i| lane(d, i, w, false);

    Some(match op & 0xf000 {
        0x8000 if !u => pack(bits, w, product),                // MUL
        0x0000 if u => pack(bits, w, |i| acc(i) + product(i)), // MLA
        0x4000 if u => pack(bits, w, |i| acc(i) - product(i)), // MLS
        0xa000 => {
            let start = first_lane(op, w);
            pack(128, 2 * w, |i| product(start + i)) // SMULL, UMULL
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Literal instruction words use Rd=0, Rn=1 and normally Rm=2.
    // A dirty destination exposes missing zero-upper behavior.
    fn case(op: u32, n: u128, m: u128, expected: u128) {
        let mut v = [u128::MAX; 32];
        v[1] = n;
        v[2] = m;
        let mut want = v;
        want[0] = expected;
        assert!(execute(op, &mut v), "rejected {op:08x}");
        assert_eq!(v, want, "instruction {op:08x}");
    }

    #[test]
    fn wrapping_and_scalar() {
        case(0x0e22_8420, u128::MAX, 0x0201, 0xffff_ffff_ffff_0100);
        case(0x6ee2_8420, 0, (2 << 64) | 1, u128::MAX - (1 << 64));
        case(0x0e20_b820, 0x80ff_7f81, 0, 0x8001_7f7f);
        case(0x2e20_b820, 0x80ff_7f81, 0, 0x8001_817f);
        case(0x5ee2_8420, u128::MAX, 1, 0);
        case(0x7ee2_8420, 0, 1, LOW64);
        case(0x5ee0_b820, 1 << 63, 0, 1 << 63);
        case(0x7ee0_b820, u128::MAX, 0, 1);
        case(0x5ef1_b820, (5 << 64) | (LOW64 - 1), 0, 3);
    }

    #[test]
    fn signed_unsigned_and_halving() {
        case(0x0e22_6420, 0x7f80, 0x80ff, 0x7fff);
        case(0x0e22_6c20, 0x7f80, 0x80ff, 0x8080);
        case(0x2e22_6420, 0x7f80, 0x80ff, 0x80ff);
        case(0x2e22_6c20, 0x7f80, 0x80ff, 0x7f80);
        case(0x0e22_7420, 0x80, 0x7f, 0xff);
        case(0x2e22_7420, 0x80, 0x7f, 1);
        case(0x0e22_7c20, 0x80, 0x7f, LOW64 - 1);
        case(0x0e22_0420, 0xfd, 0, 0xfe);
        case(0x2e22_0420, 0xff, 0xfd, 0xfe);
        case(0x2e22_2420, 0, 3, 0xfe);
    }

    #[test]
    fn pairwise_and_reductions() {
        let n = 0x0004_0003_0002_0001;
        let m = 0x0008_0007_0006_0005;
        case(0x0e62_bc20, n, m, 0x000f_000b_0007_0003);
        case(0x0e62_a420, n, m, 0x0008_0006_0004_0002);
        case(0x2e62_ac20, n, m, 0x0007_0005_0003_0001);
        case(0x4ee2_bc20, (2 << 64) | 1, (4 << 64) | 3, (7 << 64) | 3);

        let bytes = 0xff01_7f01_8080_fffe;
        case(0x0e20_2820, bytes, 0, 0x0000_0080_ff00_fffd);
        case(0x2e20_2820, bytes, 0, 0x0100_0080_0100_01fd);
        case(0x0e31_b820, 0xfffe, 0, 0xfd);
        case(0x0e30_3820, 0xfffe, 0, 0xfffd);
        case(0x2e30_3820, 0xfffe, 0, 0x01fd);

        let words = 0xffff_ffff_0000_0003_0000_0002_8000_0000;
        case(0x4eb0_a820, words, 0, 3);
        case(0x4eb1_a820, words, 0, 0x8000_0000);
        case(0x6eb0_a820, words, 0, 0xffff_ffff);
        case(0x6eb1_a820, words, 0, 2);
    }

    #[test]
    fn multiply_widen_and_alias() {
        case(
            0x0ea2_9c20,
            0xffff_ffff_8000_0000,
            0xffff_ffff_0000_0003,
            0x0000_0001_8000_0000,
        );
        case(0x4e22_0020, 0x7fff << 64, 0x0102 << 64, 0x0080_0001);
        case(0x2e22_0020, 0xff, 1, 0x0100);
        case(0x4e22_1020, 0x0001_0000, 0xff << 64, 0x0001_ffff);
        case(0x2e22_2020, 0, 1, 0xffff);
        case(0x0ea2_c020, 0x8000_0000, 2, 0xffff_ffff_0000_0000);
        case(0x2ea2_c020, 0xffff_ffff, 0xffff_ffff, 0xffff_fffe_0000_0001);

        let mut v = [0; 32];
        v[1] = 0xff02;
        v[2] = 0x0203;
        assert!(execute(0x0e22_9421, &mut v)); // MLA V1, V1, V2
        assert_eq!(v[1], 0xfd08);
        v[1] = 0xff02;
        assert!(execute(0x2e22_9421, &mut v)); // MLS V1, V1, V2
        assert_eq!(v[1], 0x01fc);
    }

    #[test]
    fn indexed_multiply() {
        case(0x0f72_8820, 0x0003_0002, 5 << 112, 0x000f_000a);
        case(0x4f72_a820, 0xfffe << 64, 3 << 112, 0xffff_fffa);

        let mut v = [0; 32];
        v[0] = 3;
        v[1] = 2;
        v[18] = 5 << 96;
        assert!(execute(0x2fb2_0820, &mut v)); // MLA with V18.S[3]
        assert_eq!(v[0], 13);
        assert!(execute(0x2fb2_4820, &mut v)); // MLS with V18.S[3]
        assert_eq!(v[0], 3);
    }

    #[test]
    fn shifts_and_narrowing() {
        case(0x0f0f_5420, 0xff02, 0, 0x8000);
        case(0x0f08_0420, 0xff80, 0, 0xffff);
        case(0x2f08_0420, 0xff80, 0, 0);
        case(0x4f09_a420, 0x7f80 << 64, 0, 0x00fe_ff00);
        case(0x2f08_a420, 0xff, 0, 0xff);
        case(0x0f0f_8420, 0x01ff_0100, 0, 0xff80);
        case(0x0e21_2820, 0xff34_ee12, 0, 0x3412);
        case(0x4e21_2820, 0xff34_ee12, 0, (0x3412 << 64) | LOW64);

        case(0x0e22_4420, 0x8101_8081, 0xff08_8001, 0xc000_ff02);
        case(0x2e22_4420, 0x8101_8081, 0xff08_8001, 0x4000_0002);
        case(0x5ee2_4420, 1 << 63, 0x180, LOW64);
        case(0x7ee2_4420, 1 << 63, 0xff, 1 << 62);
        case(0x7ee2_4420, 1, 0x101, 2);
        case(0x5f7f_5420, 3, 0, 1 << 63);
        case(0x5f40_0420, 1 << 63, 0, LOW64);
        case(0x7f40_0420, 1 << 63, 0, 0);

        let mut v = [0; 32];
        v[31] = 0xabcd_1234;
        assert!(execute(0x4f08_87ff, &mut v)); // SHRN2 V31, V31, #8
        assert_eq!(v[31], (0xab12u128 << 64) | 0xabcd_1234);
    }

    #[test]
    fn counts() {
        case(0x0e20_4820, 0x80ff_0100, 0, 0x0707_0707_0007_0607);
        case(0x2e20_4820, 0x80ff_0100, 0, 0x0808_0808_0000_0708);
        case(0x0e20_5820, 0x80ff_0100, 0, 0x0108_0100);
    }

    #[test]
    fn rejected_words_preserve_every_register() {
        let original = std::array::from_fn(|i| (0x1234_5678_9abc_def0u128 << 64) | i as u128);

        for op in [
            0,
            0xffff_ffff,
            // GP arithmetic and GP CLZ.
            0x8b02_0020,
            0x9100_0420,
            0xdac0_1020,
            // Invalid classes, scalar sizes and vector arrangements.
            0xce22_8420,
            0x0e02_8420,
            0x1ee2_8420,
            0x5e22_8420,
            0x0ee2_8420,
            0x4ee2_6420,
            0x4ee2_9c20,
            0x5ee2_bc20,
            0x7ef1_b820,
            0x0eb1_b820,
            0x0eb0_3820,
            0x6e31_b820,
            // Reserved unary fields, invalid sizes and unsupported operations.
            0x0e21_b820,
            0x4e60_5820,
            0x4ee1_2820,
            0x2e21_2820,
            0x2e22_bc20,
            0x2e22_9c20,
            0x4e22_3420,
            0x4e22_d420,
            0x4e22_1c20,
            0x4e22_0c20,
            // Invalid immh, shift classes, widths and indexed sizes.
            0x0f07_0420,
            0x4f80_5420,
            0x0f40_5420,
            0x5f20_5420,
            0x4f40_a420,
            0x4f40_8420,
            0x2f08_5420,
            0x0f02_8020,
            0x0fc2_8020,
            0x5f42_8020,
        ] {
            let mut v = original;
            assert!(!execute(op, &mut v), "accepted {op:08x}");
            assert_eq!(v, original, "modified state for {op:08x}");
        }
    }
}
