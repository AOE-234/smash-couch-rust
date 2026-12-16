#![forbid(unsafe_code)]

//! A64 floating-point conversions for S, D, W and X registers.
//! Decoding follows the ARMeilleure SetA64 entries.
//! All numerical conversions use integer arithmetic.

const IOC: u32 = 1 << 0;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const TOP: u64 = 1 << 63;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    bits: u32,
    frac: u32,
    bias: i32,
}

const S: Size = Size {
    bits: 32,
    frac: 23,
    bias: 127,
};

const D: Size = Size {
    bits: 64,
    frac: 52,
    bias: 1023,
};

impl Size {
    fn sign(self) -> u64 {
        1u64 << (self.bits - 1)
    }

    fn mask(self) -> u64 {
        u64::MAX >> (64 - self.bits)
    }
}

#[derive(Clone, Copy)]
enum Round {
    Even,
    Away,
    Plus,
    Minus,
    Zero,
}

impl Round {
    fn outward(self, negative: bool) -> bool {
        matches!((self, negative), (Self::Plus, false) | (Self::Minus, true))
    }
}

#[derive(Clone, Copy)]
enum Kind {
    FromInt,
    ToInt(Round),
    Precision,
}

struct Plan {
    kind: Kind,
    src: Size,
    dst: Size,
    lanes: u32,
    gp: bool,
    upper: bool,
    unsigned: bool,
    fbits: u32,
}

fn decode(op: u32) -> Option<Plan> {
    use Kind::*;
    use Round::*;

    let q = op & (1 << 30) != 0;
    let fp = if op & (1 << 22) == 0 { S } else { D };

    let mut p = Plan {
        kind: Precision,
        src: fp,
        dst: fp,
        lanes: 1,
        gp: false,
        upper: false,
        unsigned: false,
        fbits: 0,
    };

    match op & 0xffff_fc00 {
        // FCVT Dd, Sn and FCVT Sd, Dn.
        0x1e22_c000 => p.dst = D,
        0x1e62_4000 => p.dst = S,

        // FCVTL and FCVTL2, single to double.
        0x0e61_7800 | 0x4e61_7800 => {
            p.src = S;
            p.lanes = 2;
            p.upper = q;
        }

        // FCVTN and FCVTN2, double to single.
        0x0e61_6800 | 0x4e61_6800 => {
            p.dst = S;
            p.lanes = 2;
            p.upper = q;
        }

        // General-purpose register conversions.
        _ if op & 0x7f80_0000 == 0x1e00_0000 => {
            let int = if op & (1 << 31) == 0 { S } else { D };
            let code = (op >> 16) & 0x3f;
            let scale = (op >> 10) & 63;

            p.gp = true;
            p.unsigned = code & 1 != 0;

            if code & 0x20 == 0 {
                p.fbits = 64 - scale;
                if p.fbits > int.bits {
                    return None;
                }
            } else if scale != 0 {
                return None;
            }

            p.kind = match code {
                0x02 | 0x03 | 0x22 | 0x23 => FromInt,
                0x18 | 0x19 | 0x38 | 0x39 => ToInt(Zero),
                0x20 => ToInt(Even),
                0x24 | 0x25 => ToInt(Away),
                0x28 | 0x29 => ToInt(Plus),
                0x30 | 0x31 => ToInt(Minus),
                _ => return None,
            };

            if matches!(p.kind, FromInt) {
                p.src = int;
            } else {
                p.dst = int;
            }
        }

        // Advanced SIMD scalar and vector conversions.
        _ => {
            let scalar = op & (1 << 28) != 0;
            p.unsigned = op & (1 << 29) != 0;
            let mut size = fp;

            // Remove Q, U, scalar, size and register fields.
            p.kind = match op & 0x8fbf_fc00 {
                0x0e21_c800 => ToInt(Away),
                0x0e21_a800 => ToInt(Even),
                0x0e21_b800 if !scalar && !p.unsigned => ToInt(Minus),
                0x0ea1_b800 => ToInt(Zero),
                0x0e21_d800 => FromInt,

                _ => {
                    // Fixed-point forms encode immh:immb.
                    let imm = (op >> 16) & 127;
                    size = match imm {
                        32..=63 => S,
                        64..=127 => D,
                        _ => return None,
                    };
                    p.fbits = 2 * size.bits - imm;

                    match op & 0x8f80_fc00 {
                        0x0f00_e400 => FromInt,
                        0x0f00_fc00 if !scalar => ToInt(Zero),
                        _ => return None,
                    }
                }
            };

            // Scalar encodings require Q=1. A one-lane D vector
            // is reserved for these instruction families.
            if !q && (scalar || size == D) {
                return None;
            }

            p.src = size;
            p.dst = size;
            if !scalar {
                p.lanes = (if q { 128 } else { 64 }) / size.bits;
            }
        }
    }

    Some(p)
}

// Finite values have a normalized 64-bit significand.
// Their magnitude is sig * 2^(exp - 63).
enum Magnitude {
    Zero,
    Finite(u64, i32),
    Infinity,
    Nan(u64),
}

fn normalize(n: u64, power: i32) -> Magnitude {
    if n == 0 {
        return Magnitude::Zero;
    }

    let shift = n.leading_zeros();
    Magnitude::Finite(n << shift, power + 63 - shift as i32)
}

fn unpack(raw: u64, p: &Plan) -> (bool, Magnitude) {
    let size = p.src;
    let raw = raw & size.mask();
    let sign = raw & size.sign() != 0;

    if matches!(p.kind, Kind::FromInt) {
        let negative = sign && !p.unsigned;
        let magnitude = if negative {
            raw.wrapping_neg() & size.mask()
        } else {
            raw
        };
        return (negative, normalize(magnitude, -(p.fbits as i32)));
    }

    let hidden = 1u64 << size.frac;
    let fraction = raw & (hidden - 1);
    let exponent = ((raw & (size.sign() - 1)) >> size.frac) as i32;

    let magnitude = if exponent == 2 * size.bias + 1 {
        if fraction == 0 {
            Magnitude::Infinity
        } else {
            // Align the NaN quiet bit with bit 63.
            Magnitude::Nan(fraction << (64 - size.frac))
        }
    } else {
        let sig = if exponent == 0 {
            fraction
        } else {
            hidden | fraction
        };

        let power = exponent.max(1) - size.bias - size.frac as i32;
        normalize(sig, power + p.fbits as i32)
    };

    (sign, magnitude)
}

// Round sig / 2^shift. The discarded fraction is aligned so
// TOP represents exactly one half. Preserve a sticky bit even
// when the shift exceeds the entire significand.
fn round_shift(sig: u64, shift: u32, negative: bool, mode: Round) -> (u64, bool) {
    let (whole, tail) = match shift {
        0 => return (sig, false),
        1..=63 => (sig >> shift, sig << (64 - shift)),
        64 => (0, sig),
        _ => (0, (sig != 0) as u64),
    };

    if tail == 0 {
        return (whole, false);
    }

    let increment = match mode {
        Round::Even => tail > TOP || (tail == TOP && whole & 1 != 0),
        Round::Away => tail >= TOP,
        _ => mode.outward(negative),
    };

    (whole + increment as u64, true)
}

fn to_int(negative: bool, magnitude: Magnitude, p: &Plan, mode: Round, flags: &mut u32) -> u64 {
    let size = p.dst;

    let limit = match (p.unsigned, negative) {
        (true, true) => 0,
        (true, false) => size.mask(),
        (false, true) => size.sign(),
        (false, false) => size.sign() - 1,
    };

    let encode = |value: u64| {
        if negative {
            value.wrapping_neg() & size.mask()
        } else {
            value
        }
    };

    match magnitude {
        Magnitude::Zero => return 0,
        Magnitude::Nan(_) => {
            *flags |= IOC;
            return 0;
        }
        Magnitude::Finite(sig, exp) if exp < 64 => {
            let (value, inexact) = round_shift(sig, (63 - exp) as u32, negative, mode);

            if value <= limit {
                if inexact {
                    *flags |= IXC;
                }
                return encode(value);
            }
        }
        Magnitude::Finite(_, _) | Magnitude::Infinity => {}
    }

    // Saturation raises invalid. A saturated conversion does
    // not additionally raise inexact.
    *flags |= IOC;
    encode(limit)
}

fn to_float(negative: bool, magnitude: Magnitude, size: Size, mode: Round, flags: &mut u32) -> u64 {
    let sign = if negative { size.sign() } else { 0 };
    let hidden = 1u64 << size.frac;
    let infinity = size.sign() - hidden;

    let (sig, exp) = match magnitude {
        Magnitude::Zero => return sign,
        Magnitude::Infinity => return sign | infinity,
        Magnitude::Nan(payload) => {
            if payload & TOP == 0 {
                *flags |= IOC;
            }

            // Preserve the sign and leading payload bits.
            let fraction = payload >> (64 - size.frac);
            return sign | infinity | (hidden >> 1) | fraction;
        }
        Magnitude::Finite(sig, exp) => (sig, exp),
    };

    let biased = exp + size.bias;
    let tiny = biased < 1;
    let shift = 63 - size.frac + (1 - biased).max(0) as u32;
    let (rounded, inexact) = round_shift(sig, shift, negative, mode);

    // Include the hidden bit in the addition. This also handles
    // rounding carries and subnormal-to-normal transitions.
    let base = ((biased - 1).max(0) as u64) << size.frac;
    let body = base + rounded;

    if body >= infinity {
        *flags |= OFC | IXC;

        let to_infinity = matches!(mode, Round::Even | Round::Away) || mode.outward(negative);

        return sign | if to_infinity { infinity } else { infinity - 1 };
    }

    if inexact {
        *flags |= IXC;
        if tiny {
            *flags |= UFC;
        }
    }

    sign | body
}

/// Execute one supported A64 conversion.
///
/// Returns false without changing architectural state for an
/// unsupported encoding or FPCR setting. Only FPCR.RMode is accepted.
///
/// X31/W31 reads as zero and discards writes. Scalar SIMD writes
/// clear the unused upper bits. FPSR exception flags accumulate.
pub fn execute(op: u32, x: &mut [u64; 31], v: &mut [u128; 32], fpcr: u32, fpsr: &mut u32) -> bool {
    let rounding = match fpcr {
        0x0000_0000 => Round::Even,
        0x0040_0000 => Round::Plus,
        0x0080_0000 => Round::Minus,
        0x00c0_0000 => Round::Zero,
        _ => return false,
    };

    let Some(p) = decode(op) else {
        return false;
    };

    let rn = ((op >> 5) & 31) as usize;
    let rd = (op & 31) as usize;

    // Snapshot the input before any destination write.
    let mut source = if p.gp && matches!(p.kind, Kind::FromInt) {
        u128::from(x.get(rn).copied().unwrap_or(0))
    } else {
        v[rn]
    };

    if p.upper && p.src == S {
        source >>= 64;
    }

    let mut result = 0u128;
    let mut flags = 0u32;

    // Validated layouts have at most four lanes and occupy
    // at most 128 bits in either register.
    for lane in 0..p.lanes {
        let raw = (source >> (lane * p.src.bits)) as u64;
        let (negative, magnitude) = unpack(raw, &p);

        let value = match p.kind {
            Kind::ToInt(mode) => to_int(negative, magnitude, &p, mode, &mut flags),
            Kind::FromInt | Kind::Precision => {
                to_float(negative, magnitude, p.dst, rounding, &mut flags)
            }
        };

        result |= u128::from(value) << (lane * p.dst.bits);
    }

    if p.gp && matches!(p.kind, Kind::ToInt(_)) {
        if let Some(dest) = x.get_mut(rd) {
            *dest = result as u64;
        }
    } else if p.upper && p.dst == S {
        // FCVTN2 preserves the original lower doubleword.
        v[rd] = (v[rd] & u128::from(u64::MAX)) | (result << 64);
    } else {
        v[rd] = result;
    }

    *fpsr |= flags;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    // All instructions passed here have Rn=1 and Rd=0.
    fn run(op: u32, input: u128, fpcr: u32) -> (u64, u128, u32) {
        let mut x = [u64::MAX; 31];
        let mut v = [u128::MAX; 32];
        let mut fpsr = 0;
        x[1] = input as u64;
        v[1] = input;

        assert!(
            execute(op, &mut x, &mut v, fpcr, &mut fpsr),
            "rejected {op:08x}"
        );

        (x[0], v[0], fpsr)
    }

    fn gp(op: u32, input: u64, expected: u64, flags: u32) {
        // FPCR toward zero must not override FCVT's rounding field.
        assert_eq!(
            run(op, input as u128, 3 << 22),
            (expected, u128::MAX, flags),
            "{op:08x}"
        );
    }

    fn vec(op: u32, input: u128, rm: u32, expected: u128, flags: u32) {
        assert_eq!(
            run(op, input, rm << 22),
            (u64::MAX, expected, flags),
            "{op:08x}"
        );
    }

    #[test]
    fn independent_integer_rounding_and_writes() {
        // S1 contains +2.5 or -2.5.
        gp(0x1e20_0020, 0x4020_0000, 2, IXC); // FCVTNS
        gp(0x1e24_0020, 0x4020_0000, 3, IXC); // FCVTAS
        gp(0x1e25_0020, 0x4020_0000, 3, IXC); // FCVTAU
        gp(0x1e28_0020, 0x4020_0000, 3, IXC); // FCVTPS
        gp(0x1e29_0020, 0x4020_0000, 3, IXC); // FCVTPU
        gp(0x1e30_0020, 0xc020_0000, 0xffff_fffd, IXC);
        gp(0x1e31_0020, 0x4020_0000, 2, IXC);
        gp(0x1e38_0020, 0xc020_0000, 0xffff_fffe, IXC);
        gp(0x1e39_0020, 0xbe80_0000, 0, IXC); // -0.25
        gp(0x1e39_0020, 0xbf80_0000, 0, IOC); // -1
        gp(0x1e28_0020, 1, 1, IXC); // smallest positive subnormal
        gp(0x1e38_0020, 0x8000_0000, 0, 0); // negative zero
    }

    #[test]
    fn integer_boundaries_and_special_values() {
        gp(0x1e38_0020, 0x7fc0_0001, 0, IOC);
        gp(0x1e38_0020, 0x7f80_0001, 0, IOC);
        gp(0x1e38_0020, 0x7f80_0000, 0x7fff_ffff, IOC);
        gp(0x1e38_0020, 0xff80_0000, 0x8000_0000, IOC);
        gp(0x1e39_0020, 0x7f80_0000, 0xffff_ffff, IOC);
        gp(0x1e39_0020, 0xff80_0000, 0, IOC);

        gp(0x9e78_0020, 0xc3e0_0000_0000_0000, TOP, 0);
        gp(0x9e78_0020, 0x43e0_0000_0000_0000, TOP - 1, IOC);
        gp(0x9e79_0020, 0x43f0_0000_0000_0000, u64::MAX, IOC);
        gp(0x9e79_0020, 0x43ef_ffff_ffff_ffff, 0xffff_ffff_ffff_f800, 0);
    }

    #[test]
    fn exact_integer_to_float_rounding() {
        // 2^63 + 2^39 + 1 lies just above an S midpoint.
        // Converting through D first would lose the final bit.
        vec(0x9e23_0020, 0x8000_0080_0000_0001, 0, 0x5f00_0001, IXC);
        vec(0x9e23_0020, 0x8000_0080_0000_0000, 0, 0x5f00_0000, IXC);

        vec(0x1e23_0020, 0x0100_0001, 1, 0x4b80_0001, IXC);
        vec(0x1e22_0020, 0xfeff_ffff, 2, 0xcb80_0001, IXC);
        vec(0x1e22_0020, 0xfeff_ffff, 1, 0xcb80_0000, IXC);

        vec(0x9e63_0020, u64::MAX as u128, 0, 0x43f0_0000_0000_0000, IXC);
        vec(0x9e63_0020, u64::MAX as u128, 3, 0x43ef_ffff_ffff_ffff, IXC);
        vec(0x9e62_0020, TOP as u128, 0, 0xc3e0_0000_0000_0000, 0);

        // W sources ignore all high X bits.
        vec(
            0x1e62_0020,
            0x1234_5678_ffff_ffff,
            0,
            0xbff0_0000_0000_0000,
            0,
        );
        vec(
            0x1e63_0020,
            0xffff_ffff_0000_0001,
            0,
            0x3ff0_0000_0000_0000,
            0,
        );
    }

    #[test]
    fn general_register_fixed_point() {
        // -24 / 16 = -1.5.
        vec(0x1e02_f020, 0xffff_ffe8, 0, 0xbfc0_0000, 0);
        gp(0x1e18_f020, 0xbfc0_0000, 0xffff_ffe8, 0);

        // Maximum legal W and X fractional widths.
        vec(0x1e03_8020, 0x8000_0000, 0, 0x3f00_0000, 0);
        gp(0x1e19_8020, 0x3f00_0000, 0x8000_0000, 0);
        vec(0x9e43_0020, 1, 0, 0x3bf0_0000_0000_0000, 0);
        gp(0x9e59_0020, 0x3bf0_0000_0000_0000, 1, 0);
        gp(0x9e58_0020, 0xbfe0_0000_0000_0000, TOP, 0);

        // 1.75 * 2 truncates to 3.
        gp(0x1e59_fc20, 0x3ffc_0000_0000_0000, 3, IXC);
        gp(0x9e18_0020, 0x3f00_0000, TOP - 1, IOC);
    }

    #[test]
    fn simd_scalar_vector_and_fixed_point() {
        vec(0x5e21_c820, 0xc020_0000, 0, 0xffff_fffd, IXC);
        vec(0x7e61_a820, 0x4004_0000_0000_0000, 0, 2, IXC);
        vec(0x5ea1_b820, 0xbfc0_0000, 0, 0xffff_ffff, IXC);
        vec(0x7e21_d820, 3, 0, 0x4040_0000, 0);

        vec(
            0x0e21_b820,
            0x4020_0000_c020_0000,
            0,
            0x0000_0002_ffff_fffd,
            IXC,
        );

        // Per-lane invalid and inexact exceptions accumulate.
        vec(
            0x6ea1_b820,
            0x7f80_0000_7fc0_0000_3f00_0000_bf80_0000,
            0,
            0xffff_ffff_0000_0000_0000_0000_0000_0000,
            IOC | IXC,
        );

        vec(
            0x4e61_d820,
            0x0000_0000_0000_0002_ffff_ffff_ffff_ffff,
            0,
            0x4000_0000_0000_0000_bff0_0000_0000_0000,
            0,
        );

        vec(0x5f3c_e420, 0xffff_ffe8, 0, 0xbfc0_0000, 0);
        vec(0x7f40_e420, TOP as u128, 0, 0x3fe0_0000_0000_0000, 0);

        vec(
            0x0f3c_fc20,
            0x4020_0000_bfc0_0000,
            0,
            0x0000_0028_ffff_ffe8,
            0,
        );
        vec(
            0x0f3c_e420,
            0x0000_0028_ffff_ffe8,
            0,
            0x4020_0000_bfc0_0000,
            0,
        );
        vec(
            0x6f40_fc20,
            0x3ff0_0000_0000_0000_3fe0_0000_0000_0000,
            0,
            0xffff_ffff_ffff_ffff_8000_0000_0000_0000,
            IOC,
        );
    }

    #[test]
    fn precision_rounding_and_nan_payloads() {
        vec(0x1e22_c020, 0x8000_0000, 0, TOP as u128, 0);
        vec(0x1e22_c020, 1, 0, 0x36a0_0000_0000_0000, 0);
        vec(0x1e22_c020, 0x7fc0_0001, 0, 0x7ff8_0000_2000_0000, 0);
        vec(0x1e62_4020, 0xfff0_0000_0000_0001, 0, 0xffc0_0000, IOC);
        vec(0x1e62_4020, 0xfff0_0000_0000_0000, 0, 0xff80_0000, 0);

        // 1 + 2^-24 is exactly halfway between two singles.
        vec(0x1e62_4020, 0x3ff0_0000_1000_0000, 0, 0x3f80_0000, IXC);
        vec(0x1e62_4020, 0x3ff0_0000_1000_0000, 1, 0x3f80_0001, IXC);
        vec(0x1e62_4020, 0x3ff0_0000_1000_0001, 0, 0x3f80_0001, IXC);

        // Exact subnormal, half-minimum subnormal and overflow.
        vec(0x1e62_4020, 0x36a0_0000_0000_0000, 0, 1, 0);
        vec(0x1e62_4020, 0x3690_0000_0000_0000, 0, 0, UFC | IXC);
        vec(0x1e62_4020, 0x3690_0000_0000_0000, 1, 1, UFC | IXC);
        vec(
            0x1e62_4020,
            0x47f0_0000_0000_0000,
            0,
            0x7f80_0000,
            OFC | IXC,
        );
        vec(
            0x1e62_4020,
            0x47f0_0000_0000_0000,
            3,
            0x7f7f_ffff,
            OFC | IXC,
        );
        vec(
            0x1e62_4020,
            0xc7f0_0000_0000_0000,
            1,
            0xff7f_ffff,
            OFC | IXC,
        );
    }

    #[test]
    fn precision_vector_aliasing() {
        let mut x = [0; 31];
        let mut v = [0; 32];
        let mut fpsr = 0;
        let original = 0xc000_0000_0000_0000_3ff0_0000_0000_0000u128;
        v[1] = original;

        // FCVTN2 V1.4S, V1.2D.
        assert!(execute(0x4e61_6821, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(v[1], 0xc000_0000_3f80_0000_3ff0_0000_0000_0000);

        // FCVTL2 V1.2D, V1.4S.
        assert!(execute(0x4e61_7821, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(v[1], original);

        assert!(execute(0x0e61_6821, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(v[1], 0xc000_0000_3f80_0000);

        assert!(execute(0x0e61_7821, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(v[1], original);
        assert_eq!(fpsr, 0);
    }

    #[test]
    fn zero_register_and_sticky_flags() {
        let mut x = [9; 31];
        let mut v = [u128::MAX; 32];
        let mut fpsr = 0x0800_0002;

        // SCVTF D31, XZR.
        assert!(execute(0x9e62_03ff, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(v[31], 0);

        // FCVTZS XZR, D31 still raises invalid for NaN.
        v[31] = 0x7ff8_0000_0000_0001;
        assert!(execute(0x9e78_03ff, &mut x, &mut v, 0, &mut fpsr));
        assert_eq!(x, [9; 31]);
        assert_eq!(fpsr, 0x0800_0003);
    }

    #[test]
    fn rejection_is_transactional() {
        fn reject(op: u32, fpcr: u32) {
            let mut x = [0x1234_5678_9abc_def0; 31];
            let mut v = [0xfeed_face_dead_beef_0123_4567_89ab_cdef; 32];
            let mut fpsr = 0x0800_0010;
            let before = (x, v, fpsr);

            assert!(
                !execute(op, &mut x, &mut v, fpcr, &mut fpsr),
                "accepted {op:08x} with FPCR {fpcr:08x}"
            );
            assert_eq!((x, v, fpsr), before);
        }

        for op in [
            0x0000_0000,
            0xffff_ffff,
            0x1e26_0020, // FMOV
            0x1e22_2820, // FADD
            0xbd40_0020, // LDR S
            0x1e22_0420, // nonzero reserved scale
            0x1e22_4020, // same-precision FCVT
            0x1e23_c020, // half destination
            0x1ee2_4020, // half source
            0x1ea2_0020, // reserved floating type
            0x1e02_7c20, // W with 33 fractional bits
            0x1e18_0020, // W with 64 fractional bits
            0x0e61_d820, // reserved one-lane D vector
            0x0f40_e420, // fixed one-lane D vector
            0x5f1f_e420, // unsupported narrow fixed width
            0x0e21_7820, // half widening
            0x4e21_6820, // half narrowing
            0x1e21_0020, // GP FCVTNU absent from supplied table
            0x5e21_b820, // scalar FCVTMS absent from supplied table
            0x5f3f_fc20, // scalar fixed FCVTZS absent from supplied table
        ] {
            reject(op, 0);
        }

        for bit in 0..32 {
            if bit != 22 && bit != 23 {
                reject(0x1e22_0020, 1u32 << bit);
            }
        }
    }
}
