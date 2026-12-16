#![forbid(unsafe_code)]

//! AArch64 scalar and Advanced SIMD floating-point interpreter.
//!
//! Ported from the Ryujinx ARMeilleure extract.
//! Copyright (c) Ryujinx Team and Contributors, MIT license.
//!
//! Floating-point arithmetic assumes IEEE binary32/binary64 host arithmetic,
//! round-to-nearest ties-to-even, and gradual host underflow. No host
//! floating-point control or exception registers are accessed.
//!
//! Unsupported instructions and FPCR modes leave all guest state unchanged.

const IOC: u32 = 1 << 0;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;

// AHP and FZ16 do not affect the supported S/D operations.
// Reject other controls, including exception enables, alternative handling,
// non-default rounding modes and reserved bits.
const SUPPORTED_FPCR: u32 = FZ | DN | (1 << 26) | (1 << 19);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arithmetic {
    Abs,
    Neg,
    Sqrt,
    Add,
    Sub,
    Abd,
    Mul,
    NegMul,
    Div,
    Max,
    Min,
    MaxNum,
    MinNum,
    Madd,
    Msub,
    Nmadd,
    Nmsub,
    RoundAway,
    RoundEven,
    RoundFloor,
    RoundCeil,
    RoundZero,
}

impl Arithmetic {
    fn fused(self) -> bool {
        matches!(self, Self::Madd | Self::Msub | Self::Nmadd | Self::Nmsub)
    }

    fn unary(self) -> bool {
        matches!(
            self,
            Self::Abs
                | Self::Neg
                | Self::Sqrt
                | Self::RoundAway
                | Self::RoundEven
                | Self::RoundFloor
                | Self::RoundCeil
                | Self::RoundZero
        )
    }
}

#[derive(Clone, Copy)]
enum Form {
    Scalar,
    ScalarPair,
    ScalarElement(usize),
    ScalarFused(usize),
    Vector(usize),
    VectorPair(usize),
    VectorElement(usize, usize),
}

#[derive(Clone, Copy)]
enum Instruction {
    ToGp,
    FromGp,
    HighToGp,
    HighFromGp,
    Move,
    Immediate(u8, usize),
    Compare { signal: bool, zero: bool },
    ConditionalCompare { signal: bool },
    Select,
    Calculate(Arithmetic, Form),
}

#[derive(Clone, Copy)]
struct Decoded {
    instruction: Instruction,
    double: bool,
}

/// Decode only the SetA64 instruction patterns.
///
/// The paired `>` and `<` fields permit 2S, 4S and 2D, excluding 1D.
/// All register fields are five bits. Register 31 remains a normal SIMD
/// register and denotes the zero register only for GP operands.
fn decode(op: u32) -> Option<Decoded> {
    use Arithmetic::*;
    use Form::*;
    use Instruction::*;

    let double = op & (1 << 22) != 0;
    let q = op & (1 << 30) != 0;

    let scalar = |instruction| {
        Some(Decoded {
            instruction,
            double,
        })
    };

    let calculate = |kind, form| scalar(Calculate(kind, form));

    // GP transfers have fixed precision and sf fields.
    match op & 0xffff_fc00 {
        0x1e26_0000 | 0x9e66_0000 => return scalar(ToGp),
        0x1e27_0000 | 0x9e67_0000 => return scalar(FromGp),
        0x9eae_0000 => return scalar(HighToGp),
        0x9eaf_0000 => return scalar(HighFromGp),
        _ => {}
    }

    // Scalar FMOV immediate has imm8 in bits 20:13.
    if op & 0xffa0_1fe0 == 0x1e20_1000 {
        return scalar(Immediate(((op >> 13) & 0xff) as u8, 1));
    }

    // SIMD modified immediate has imm8 split across 18:16 and 9:5.
    // Its precision comes from bit 29, independently of bit 22.
    let vector_immediate = op & 0xbff8_fc00;
    if vector_immediate == 0x0f00_f400 || (op & 0xfff8_fc00 == 0x6f00_f400) {
        let double = op & (1 << 29) != 0;
        let imm = (((op >> 11) & 0xe0) | ((op >> 5) & 0x1f)) as u8;
        let lanes = if double {
            2
        } else if q {
            4
        } else {
            2
        };

        return Some(Decoded {
            instruction: Immediate(imm, lanes),
            double,
        });
    }

    // Scalar unary operations. Only the precision and register fields vary.
    match op & 0xffbf_fc00 {
        0x1e20_4000 => return scalar(Move),
        0x1e20_c000 => return calculate(Abs, Scalar),
        0x1e21_4000 => return calculate(Neg, Scalar),
        0x1e21_c000 => return calculate(Sqrt, Scalar),
        0x1e24_4000 => return calculate(RoundEven, Scalar),
        0x1e24_c000 => return calculate(RoundCeil, Scalar),
        0x1e25_4000 => return calculate(RoundFloor, Scalar),
        0x1e25_c000 => return calculate(RoundZero, Scalar),
        0x1e26_4000 => return calculate(RoundAway, Scalar),
        0x7e30_d800 => return calculate(Add, ScalarPair),
        _ => {}
    }

    // Scalar arithmetic with Rm, Rn and Rd.
    match op & 0xffa0_fc00 {
        0x1e20_0800 => return calculate(Mul, Scalar),
        0x1e20_1800 => return calculate(Div, Scalar),
        0x1e20_2800 => return calculate(Add, Scalar),
        0x1e20_3800 => return calculate(Sub, Scalar),
        0x1e20_4800 => return calculate(Max, Scalar),
        0x1e20_5800 => return calculate(Min, Scalar),
        0x1e20_6800 => return calculate(MaxNum, Scalar),
        0x1e20_7800 => return calculate(MinNum, Scalar),
        0x1e20_8800 => return calculate(NegMul, Scalar),
        0x7ea0_d400 => return calculate(Abd, Scalar),
        _ => {}
    }

    // FCMP(E) uses bit 3 for the zero operand and bit 4 for signaling.
    // The supplied SetA64 pattern leaves Rm variable in both forms.
    if op & 0xffa0_fc07 == 0x1e20_2000 {
        return scalar(Compare {
            signal: op & 0x10 != 0,
            zero: op & 8 != 0,
        });
    }

    match op & 0xffa0_0c00 {
        0x1e20_0400 => {
            return scalar(ConditionalCompare {
                signal: op & 0x10 != 0,
            });
        }
        0x1e20_0c00 => return scalar(Select),
        _ => {}
    }

    // Scalar fused operations use Ra in bits 14:10.
    let ra = ((op >> 10) & 31) as usize;
    match op & 0xffa0_8000 {
        0x1f00_0000 => return calculate(Madd, ScalarFused(ra)),
        0x1f00_8000 => return calculate(Msub, ScalarFused(ra)),
        0x1f20_0000 => return calculate(Nmadd, ScalarFused(ra)),
        0x1f20_8000 => return calculate(Nmsub, ScalarFused(ra)),
        _ => {}
    }

    // Indexed scalar operations. S uses H:L, D uses H with L reserved.
    let element = || {
        let h = ((op >> 11) & 1) as usize;
        let l = ((op >> 21) & 1) as usize;
        if double {
            (l == 0).then_some(h)
        } else {
            Some((h << 1) | l)
        }
    };

    let indexed_scalar = match op & 0xff80_f400 {
        0x5f80_1000 => Some(Madd),
        0x5f80_5000 => Some(Msub),
        0x5f80_9000 => Some(Mul),
        _ => None,
    };

    if let Some(kind) = indexed_scalar {
        return calculate(kind, ScalarElement(element()?));
    }

    // All remaining forms have the paired Q/size restriction.
    if double && !q {
        return None;
    }

    let lanes = if double {
        2
    } else if q {
        4
    } else {
        2
    };

    match op & 0xbfbf_fc00 {
        0x0ea0_f800 => return calculate(Abs, Vector(lanes)),
        0x2ea0_f800 => return calculate(Neg, Vector(lanes)),
        0x2ea1_f800 => return calculate(Sqrt, Vector(lanes)),
        0x0e21_8800 => return calculate(RoundEven, Vector(lanes)),
        0x0ea1_8800 => return calculate(RoundCeil, Vector(lanes)),
        0x0e21_9800 => return calculate(RoundFloor, Vector(lanes)),
        0x0ea1_9800 => return calculate(RoundZero, Vector(lanes)),
        0x2e21_8800 => return calculate(RoundAway, Vector(lanes)),
        _ => {}
    }

    match op & 0xbfa0_fc00 {
        0x0e20_d400 => return calculate(Add, Vector(lanes)),
        0x0ea0_d400 => return calculate(Sub, Vector(lanes)),
        0x2ea0_d400 => return calculate(Abd, Vector(lanes)),
        0x2e20_dc00 => return calculate(Mul, Vector(lanes)),
        0x2e20_fc00 => return calculate(Div, Vector(lanes)),
        0x0e20_f400 => return calculate(Max, Vector(lanes)),
        0x0ea0_f400 => return calculate(Min, Vector(lanes)),
        0x0e20_c400 => return calculate(MaxNum, Vector(lanes)),
        0x0ea0_c400 => return calculate(MinNum, Vector(lanes)),
        0x0e20_cc00 => return calculate(Madd, Vector(lanes)),
        0x0ea0_cc00 => return calculate(Msub, Vector(lanes)),
        0x2e20_d400 => return calculate(Add, VectorPair(lanes)),
        _ => {}
    }

    let kind = match op & 0xbf80_f400 {
        0x0f80_1000 => Madd,
        0x0f80_5000 => Msub,
        0x0f80_9000 => Mul,
        _ => return None,
    };

    calculate(kind, VectorElement(lanes, element()?))
}

fn condition_holds(cond: u8, nzcv: u8) -> bool {
    let n = nzcv & 8 != 0;
    let z = nzcv & 4 != 0;
    let c = nzcv & 2 != 0;
    let v = nzcv & 1 != 0;

    match cond {
        0 => z,
        1 => !z,
        2 => c,
        3 => !c,
        4 => n,
        5 => !n,
        6 => v,
        7 => !v,
        8 => c && !z,
        9 => !c || z,
        10 => n == v,
        11 => n != v,
        12 => !z && n == v,
        13 => z || n != v,
        14 | 15 => true,
        _ => false,
    }
}

fn expand_immediate(imm: u8, double: bool) -> u64 {
    let sign = u64::from(imm >> 7);
    let b = u64::from((imm >> 6) & 1);
    let tail = u64::from(imm & 0x3f);

    if double {
        (sign << 63) | ((b ^ 1) << 62) | ((b * 0xff) << 54) | (tail << 48)
    } else {
        (sign << 31) | ((b ^ 1) << 30) | ((b * 0x1f) << 25) | (tail << 19)
    }
}

fn lane(value: u128, index: usize, double: bool) -> u64 {
    // All indices originate from validated forms or bounded lane loops.
    if double {
        (value >> (index * 64)) as u64
    } else {
        u64::from((value >> (index * 32)) as u32)
    }
}

/// An exact finite dyadic value, coefficient * 2^exponent.
///
/// Normalization makes any nonzero coefficient odd. A binary64 product
/// needs at most 106 coefficient bits, which fits comfortably in i128.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Dyadic {
    coefficient: i128,
    exponent: i32,
}

impl Dyadic {
    fn new(coefficient: i128, exponent: i32) -> Self {
        if coefficient == 0 {
            return Self {
                coefficient: 0,
                exponent: 0,
            };
        }

        let shift = coefficient.trailing_zeros();

        Self {
            coefficient: coefficient >> shift,
            exponent: exponent + shift as i32,
        }
    }

    fn from_bits(bits: u64, double: bool) -> Self {
        let (fraction_bits, bias, exponent_mask, sign_bit) = if double {
            (52, 1023, 0x7ff_u64, 63)
        } else {
            (23, 127, 0xff_u64, 31)
        };

        let hidden = 1_u64 << fraction_bits;
        let encoded = ((bits >> fraction_bits) & exponent_mask) as i32;
        let fraction = bits & (hidden - 1);
        let significand = if encoded == 0 {
            fraction
        } else {
            hidden | fraction
        };

        let coefficient = if bits & (1_u64 << sign_bit) != 0 {
            -i128::from(significand)
        } else {
            i128::from(significand)
        };

        Self::new(coefficient, encoded.max(1) - bias - fraction_bits)
    }

    fn neg(self) -> Self {
        Self {
            coefficient: -self.coefficient,
            exponent: self.exponent,
        }
    }

    fn mul(self, other: Self) -> Self {
        Self::new(
            self.coefficient * other.coefficient,
            self.exponent + other.exponent,
        )
    }

    /// Test a + b == result exactly, without aligning distant exponents.
    ///
    /// For three nonzero normalized terms summing to zero, the smallest
    /// exponent must occur at least twice. Otherwise the sum has an odd
    /// coefficient at that exponent and cannot vanish.
    fn sum_equals(a: Self, b: Self, result: Self) -> bool {
        if a.coefficient == 0 {
            return b == result;
        }
        if b.coefficient == 0 {
            return a == result;
        }
        if result.coefficient == 0 {
            return a == b.neg();
        }

        let mut terms = [a, b, result.neg()];
        terms.sort_unstable_by_key(|term| term.exponent);
        let [first, second, third] = terms;

        if first.exponent != second.exponent {
            return false;
        }

        Self::new(first.coefficient + second.coefficient, first.exponent) == third.neg()
    }
}

/// All arguments must be finite. Fused operand signs have already been
/// applied. Division by zero is handled before reaching this function.
fn exact_result(kind: Arithmetic, a: u64, b: u64, addend: u64, result: u64, double: bool) -> bool {
    use Arithmetic::*;

    let x = Dyadic::from_bits(a, double);
    let y = Dyadic::from_bits(b, double);
    let z = Dyadic::from_bits(addend, double);
    let r = Dyadic::from_bits(result, double);

    match kind {
        Add => Dyadic::sum_equals(x, y, r),
        Sub | Abd => Dyadic::sum_equals(x, y.neg(), r),
        Mul | NegMul => x.mul(y) == r,
        Div => r.mul(y) == x,
        Sqrt => r.mul(r) == x,
        Madd | Msub | Nmadd | Nmsub => Dyadic::sum_equals(x.mul(y), z, r),
        _ => true,
    }
}

// Generate equivalent implementations using the native precision of each
// operation. In particular, S arithmetic never passes through f64.
macro_rules! float_format {
    (
        $module:ident, $float:ty, $bits:ty, $double:expr,
        $sign:expr, $infinity:expr, $quiet:expr, $minimum:expr
    ) => {
        mod $module {
            use super::*;

            const SIGN: $bits = $sign;
            const INF: $bits = $infinity;
            const QUIET: $bits = $quiet;
            const MIN_NORMAL: $bits = $minimum;
            const DEFAULT_NAN: $bits = INF | QUIET;

            fn magnitude(bits: $bits) -> $bits {
                bits & !SIGN
            }

            fn nan(bits: $bits) -> bool {
                magnitude(bits) > INF
            }

            fn signaling(bits: $bits) -> bool {
                nan(bits) && bits & QUIET == 0
            }

            fn input(bits: $bits, fpcr: u32, status: &mut u32) -> $bits {
                let abs = magnitude(bits);

                if fpcr & FZ != 0 && abs != 0 && abs < MIN_NORMAL {
                    *status |= IDC;
                    bits & SIGN
                } else {
                    bits
                }
            }

            fn propagate_nan(operands: &[$bits], fpcr: u32, status: &mut u32) -> Option<$bits> {
                let selected =
                    if let Some(&value) = operands.iter().find(|&&value| signaling(value)) {
                        *status |= IOC;
                        value
                    } else {
                        *operands.iter().find(|&&value| nan(value))?
                    };

                Some(if fpcr & DN != 0 {
                    DEFAULT_NAN
                } else {
                    selected | QUIET
                })
            }

            pub(super) fn compare(a: u64, b: u64, signal: bool, fpcr: u32, status: &mut u32) -> u8 {
                let a = input(a as $bits, fpcr, status);
                let b = input(b as $bits, fpcr, status);

                if nan(a) || nan(b) {
                    if signal || signaling(a) || signaling(b) {
                        *status |= IOC;
                    }
                    return 0b0011;
                }

                let x = <$float>::from_bits(a);
                let y = <$float>::from_bits(b);

                if x == y {
                    0b0110
                } else if x < y {
                    0b1000
                } else {
                    0b0010
                }
            }

            fn min_max(kind: Arithmetic, a: $bits, b: $bits, fpcr: u32, status: &mut u32) -> $bits {
                use Arithmetic::*;

                let maximum = matches!(kind, Max | MaxNum);
                let numeric = matches!(kind, MaxNum | MinNum);

                // A single quiet NaN is ignored by the numeric forms.
                // A signaling NaN still takes precedence and raises IOC.
                if numeric && !signaling(a) && !signaling(b) {
                    if nan(a) && !nan(b) {
                        return b;
                    }
                    if nan(b) && !nan(a) {
                        return a;
                    }
                }

                if let Some(value) = propagate_nan(&[a, b], fpcr, status) {
                    return value;
                }

                if magnitude(a) == 0 && magnitude(b) == 0 {
                    return if maximum { a & b } else { a | b };
                }

                let x = <$float>::from_bits(a);
                let y = <$float>::from_bits(b);

                if (maximum && x > y) || (!maximum && x < y) {
                    a
                } else {
                    b
                }
            }

            pub(super) fn calculate(
                kind: Arithmetic,
                a: u64,
                b: u64,
                addend: u64,
                fpcr: u32,
                status: &mut u32,
            ) -> u64 {
                use Arithmetic::*;

                let a = a as $bits;

                // These operations manipulate the sign bit directly,
                // including for signaling NaNs and subnormals.
                match kind {
                    Abs => return magnitude(a) as u64,
                    Neg => return (a ^ SIGN) as u64,
                    _ => {}
                }

                let mut a = input(a, fpcr, status);
                let b = if kind.unary() {
                    0
                } else {
                    input(b as $bits, fpcr, status)
                };

                let mut addend = if kind.fused() {
                    input(addend as $bits, fpcr, status)
                } else {
                    0
                };

                if matches!(kind, Max | Min | MaxNum | MinNum) {
                    return min_max(kind, a, b, fpcr, status) as u64;
                }

                // Apply fused signs before NaN processing and rounding.
                //
                // FMADD  =  Ra + Rn * Rm
                // FMSUB  =  Ra - Rn * Rm
                // FNMADD = -Ra - Rn * Rm
                // FNMSUB = -Ra + Rn * Rm
                if matches!(kind, Msub | Nmadd) {
                    a ^= SIGN;
                }
                if matches!(kind, Nmadd | Nmsub) {
                    addend ^= SIGN;
                }

                let finish = |bits: $bits| -> u64 {
                    match kind {
                        Abd => magnitude(bits) as u64,
                        NegMul => (bits ^ SIGN) as u64,
                        _ => bits as u64,
                    }
                };

                let abs_a = magnitude(a);
                let abs_b = magnitude(b);

                let invalid_product = (abs_a == INF && abs_b == 0) || (abs_a == 0 && abs_b == INF);

                // A quiet NaN addend does not suppress an invalid 0*Inf
                // product in a fused operation.
                if kind.fused() && invalid_product && nan(addend) && !signaling(addend) {
                    *status |= IOC;
                    return DEFAULT_NAN as u64;
                }

                let propagated = if kind.fused() {
                    propagate_nan(&[addend, a, b], fpcr, status)
                } else if kind.unary() {
                    propagate_nan(&[a], fpcr, status)
                } else {
                    propagate_nan(&[a, b], fpcr, status)
                };

                if let Some(value) = propagated {
                    return finish(value);
                }

                let x = <$float>::from_bits(a);
                let y = <$float>::from_bits(b);
                let z = <$float>::from_bits(addend);

                // FRINTA/N/M/P/Z have fixed rounding behavior and do not
                // request an inexact exception.
                let rounded = match kind {
                    RoundAway => Some(x.round()),
                    RoundEven => Some(x.round_ties_even()),
                    RoundFloor => Some(x.floor()),
                    RoundCeil => Some(x.ceil()),
                    RoundZero => Some(x.trunc()),
                    _ => None,
                };

                if let Some(value) = rounded {
                    return value.to_bits() as u64;
                }

                let sign_difference = (a ^ b) & SIGN != 0;

                let invalid = match kind {
                    Add => abs_a == INF && abs_b == INF && sign_difference,
                    Sub | Abd => abs_a == INF && abs_b == INF && !sign_difference,
                    Mul | NegMul => invalid_product,
                    Div => (abs_a == 0 && abs_b == 0) || (abs_a == INF && abs_b == INF),
                    Sqrt => a & SIGN != 0 && abs_a != 0,
                    Madd | Msub | Nmadd | Nmsub => {
                        invalid_product
                            || ((abs_a == INF || abs_b == INF)
                                && magnitude(addend) == INF
                                && (a ^ b ^ addend) & SIGN != 0)
                    }
                    _ => false,
                };

                if invalid {
                    *status |= IOC;
                    return finish(DEFAULT_NAN);
                }

                if kind == Div && abs_b == 0 {
                    if abs_a != INF {
                        *status |= DZC;
                    }
                    return (INF | ((a ^ b) & SIGN)) as u64;
                }

                let result = match kind {
                    Add => x + y,
                    Sub | Abd => x - y,
                    Mul | NegMul => x * y,
                    Div => x / y,
                    Sqrt => x.sqrt(),
                    Madd | Msub | Nmadd | Nmsub => x.mul_add(y, z),
                    // All other variants returned above.
                    _ => unreachable!(),
                };

                let bits = result.to_bits();
                let abs_result = magnitude(bits);

                let finite_inputs = abs_a < INF && abs_b < INF && magnitude(addend) < INF;

                if !finite_inputs {
                    return finish(bits);
                }

                if abs_result == INF {
                    *status |= OFC | IXC;
                    return finish(bits);
                }

                let exact = exact_result(
                    kind,
                    a as u64,
                    b as u64,
                    addend as u64,
                    bits as u64,
                    $double,
                );

                // Use tininess after rounding. A tiny nonzero exact result
                // can also round all the way to signed zero.
                let tiny = abs_result < MIN_NORMAL && (abs_result != 0 || !exact);

                if tiny && fpcr & FZ != 0 {
                    *status |= UFC;
                    return finish(bits & SIGN);
                }

                if !exact {
                    *status |= IXC;
                    if tiny {
                        *status |= UFC;
                    }
                }

                finish(bits)
            }
        }
    };
}

float_format!(
    single,
    f32,
    u32,
    false,
    0x8000_0000,
    0x7f80_0000,
    0x0040_0000,
    0x0080_0000
);

float_format!(
    double,
    f64,
    u64,
    true,
    0x8000_0000_0000_0000,
    0x7ff0_0000_0000_0000,
    0x0008_0000_0000_0000,
    0x0010_0000_0000_0000
);

/// Execute one supported AArch64 floating-point instruction.
///
/// `nzcv` stores N, Z, C and V in bits 3, 2, 1 and 0 respectively.
/// Arithmetic accumulates exception flags in `fpsr`.
///
/// Returns false without modifying any guest state when the instruction
/// or FPCR mode is unsupported. GP register 31 reads as zero and discards
/// writes. No instruction in this implementation accesses SP.
pub fn execute(
    op: u32,
    x: &mut [u64; 31],
    v: &mut [u128; 32],
    nzcv: &mut u8,
    fpcr: u32,
    fpsr: &mut u32,
) -> bool {
    use Form::*;
    use Instruction::*;

    if fpcr & !SUPPORTED_FPCR != 0 {
        return false;
    }

    let Some(decoded) = decode(op) else {
        return false;
    };

    let rd = (op & 31) as usize;
    let rn = ((op >> 5) & 31) as usize;
    let rm = ((op >> 16) & 31) as usize;
    let cond = ((op >> 12) & 15) as u8;

    let double = decoded.double;
    let width = if double { 64 } else { 32 };
    let low = |value| lane(value, 0, double);

    // Snapshot inputs before any write, including the accumulator.
    let n = v[rn];
    let m = v[rm];
    let d = v[rd];

    let mut status = *fpsr;

    let compare = if double {
        double::compare
    } else {
        single::compare
    };

    let calculate = if double {
        double::calculate
    } else {
        single::calculate
    };

    match decoded.instruction {
        ToGp => {
            if let Some(dest) = x.get_mut(rd) {
                *dest = low(n);
            }
        }
        FromGp => {
            let source = x.get(rn).copied().unwrap_or(0);
            v[rd] = if double {
                u128::from(source)
            } else {
                u128::from(source as u32)
            };
        }
        HighToGp => {
            if let Some(dest) = x.get_mut(rd) {
                *dest = (n >> 64) as u64;
            }
        }
        HighFromGp => {
            let source = x.get(rn).copied().unwrap_or(0);
            v[rd] = u128::from(d as u64) | (u128::from(source) << 64);
        }
        Move => {
            v[rd] = u128::from(low(n));
        }
        Immediate(imm, lanes) => {
            let value = u128::from(expand_immediate(imm, double));
            let mut result = 0_u128;

            for index in 0..lanes {
                result |= value << (index * width);
            }

            v[rd] = result;
        }
        Compare { signal, zero } => {
            let right = if zero { 0 } else { low(m) };
            *nzcv = compare(low(n), right, signal, fpcr, &mut status);
        }
        ConditionalCompare { signal } => {
            *nzcv = if condition_holds(cond, *nzcv) {
                compare(low(n), low(m), signal, fpcr, &mut status)
            } else {
                // A failed condition performs no floating-point operation.
                (op & 15) as u8
            };
        }
        Select => {
            let selected = if condition_holds(cond, *nzcv) { n } else { m };

            v[rd] = u128::from(low(selected));
        }
        Calculate(kind, form) => {
            let lanes = match form {
                Scalar | ScalarPair | ScalarFused(_) | ScalarElement(_) => 1,
                Vector(count) | VectorPair(count) | VectorElement(count, _) => count,
            };

            let mut result = 0_u128;

            for index in 0..lanes {
                let (left, right, addend) = match form {
                    Scalar => (low(n), low(m), 0),
                    ScalarPair => (low(n), lane(n, 1, double), 0),
                    ScalarFused(ra) => (low(n), low(m), low(v[ra])),
                    ScalarElement(element) => (low(n), lane(m, element, double), low(d)),
                    Vector(_) => (
                        lane(n, index, double),
                        lane(m, index, double),
                        lane(d, index, double),
                    ),
                    VectorElement(_, element) => (
                        lane(n, index, double),
                        lane(m, element, double),
                        lane(d, index, double),
                    ),
                    VectorPair(count) => {
                        let half = count / 2;
                        let source = if index < half { n } else { m };
                        let first = (index % half) * 2;

                        (
                            lane(source, first, double),
                            lane(source, first + 1, double),
                            0,
                        )
                    }
                };

                let value = calculate(kind, left, right, addend, fpcr, &mut status);

                result |= u128::from(value) << (index * width);
            }

            // Scalar and 64-bit SIMD destinations clear unused upper bits.
            v[rd] = result;
        }
    }

    *fpsr = status;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Cpu {
        x: [u64; 31],
        v: [u128; 32],
        nzcv: u8,
        fpsr: u32,
    }

    impl Cpu {
        fn new() -> Self {
            Self {
                x: [0; 31],
                v: [0; 32],
                nzcv: 0,
                fpsr: 0,
            }
        }

        fn run(&mut self, op: u32, fpcr: u32) -> bool {
            execute(
                op,
                &mut self.x,
                &mut self.v,
                &mut self.nzcv,
                fpcr,
                &mut self.fpsr,
            )
        }

        fn reject(&mut self, op: u32, fpcr: u32) {
            let before = self.clone();
            assert!(!self.run(op, fpcr), "accepted {op:#010x}");
            assert_eq!(*self, before);
        }
    }

    fn s(value: f32) -> u128 {
        u128::from(value.to_bits())
    }

    fn d(value: f64) -> u128 {
        u128::from(value.to_bits())
    }

    fn four(values: [f32; 4]) -> u128 {
        s(values[0]) | (s(values[1]) << 32) | (s(values[2]) << 64) | (s(values[3]) << 96)
    }

    #[test]
    fn scalar_arithmetic_and_upper_clear() {
        let mut cpu = Cpu::new();
        cpu.v[1] = s(6.0);
        cpu.v[2] = s(2.0);

        for (op, expected) in [
            (0x1e22_2820, 8.0),
            (0x1e22_3820, 4.0),
            (0x1e22_0820, 12.0),
            (0x1e22_1820, 3.0),
            (0x1e22_8820, -12.0),
            (0x1e22_4820, 6.0),
            (0x1e22_5820, 2.0),
            (0x7ea2_d420, 4.0),
        ] {
            cpu.v[0] = u128::MAX;
            assert!(cpu.run(op, 0));
            assert_eq!(cpu.v[0], s(expected));
        }

        cpu.v[1] = d(9.0);
        cpu.v[2] = d(3.0);
        assert!(cpu.run(0x1e62_1820, 0));
        assert_eq!(cpu.v[0], d(3.0));
        assert!(cpu.run(0x1e61_c020, 0));
        assert_eq!(cpu.v[0], d(3.0));
        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn gp_transfers_are_raw_and_respect_zr() {
        let mut cpu = Cpu::new();
        cpu.x[1] = 0xffff_ffff_7f80_0123;
        cpu.v[0] = u128::MAX;

        assert!(cpu.run(0x1e27_0020, DN | FZ));
        assert_eq!(cpu.v[0], 0x7f80_0123);

        assert!(cpu.run(0x1e26_0002, 0));
        assert_eq!(cpu.x[2], 0x7f80_0123);

        assert!(cpu.run(0x9e67_0020, 0));
        assert_eq!(cpu.v[0], u128::from(cpu.x[1]));

        assert!(cpu.run(0x9e66_0003, 0));
        assert_eq!(cpu.x[3], cpu.x[1]);

        let saved = cpu.x;
        assert!(cpu.run(0x9e66_001f, 0));
        assert_eq!(cpu.x, saved);

        assert!(cpu.run(0x9e67_03ff, 0));
        assert_eq!(cpu.v[31], 0);
        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn gp_high_half_preserves_low_half() {
        let mut cpu = Cpu::new();
        cpu.v[0] = 0x1122_3344_5566_7788;
        cpu.x[1] = 0xdead_beef_cafe_babe;

        assert!(cpu.run(0x9eaf_0020, 0));
        assert_eq!(cpu.v[0], 0xdead_beef_cafe_babe_1122_3344_5566_7788);

        assert!(cpu.run(0x9eae_0002, 0));
        assert_eq!(cpu.x[2], 0xdead_beef_cafe_babe);

        assert!(cpu.run(0x9eaf_03e0, 0));
        assert_eq!(cpu.v[0], 0x1122_3344_5566_7788);
    }

    #[test]
    fn immediate_expansion_and_register_moves() {
        let mut cpu = Cpu::new();

        assert!(cpu.run(0x1e2e_1000, 0));
        assert_eq!(cpu.v[0], 0x3f80_0000);

        assert!(cpu.run(0x1e70_1000, 0));
        assert_eq!(cpu.v[0], 0xc000_0000_0000_0000);

        assert!(cpu.run(0x4f03_f600, 0));
        assert_eq!(cpu.v[0], four([1.0; 4]));

        assert!(cpu.run(0x0f03_f600, 0));
        assert_eq!(cpu.v[0], 0x3f80_0000_3f80_0000);

        assert!(cpu.run(0x6f03_f600, 0));
        assert_eq!(cpu.v[0], 0x3ff0_0000_0000_0000_3ff0_0000_0000_0000);

        cpu.v[1] = u128::MAX;
        assert!(cpu.run(0x1e20_4020, DN));
        assert_eq!(cpu.v[0], 0xffff_ffff);
        assert!(cpu.run(0x1e60_4020, DN));
        assert_eq!(cpu.v[0], u128::from(u64::MAX));
        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn sign_operations_preserve_nan_payloads() {
        let mut cpu = Cpu::new();
        cpu.v[1] = 0xff80_0042;

        assert!(cpu.run(0x1e20_c020, DN | FZ));
        assert_eq!(cpu.v[0], 0x7f80_0042);

        assert!(cpu.run(0x1e21_4020, DN | FZ));
        assert_eq!(cpu.v[0], 0x7f80_0042);
        assert_eq!(cpu.fpsr, 0);

        cpu.v[1] = d(-0.0);
        assert!(cpu.run(0x1e61_c020, 0));
        assert_eq!(cpu.v[0], d(-0.0));
    }

    #[test]
    fn signed_zero_min_max_and_numeric_nan() {
        let mut cpu = Cpu::new();
        cpu.v[1] = s(-0.0);
        cpu.v[2] = s(0.0);

        assert!(cpu.run(0x1e22_4820, 0));
        assert_eq!(cpu.v[0], s(0.0));
        assert!(cpu.run(0x1e22_5820, 0));
        assert_eq!(cpu.v[0], s(-0.0));

        cpu.v[1] = 0x7fc0_0042;
        cpu.v[2] = s(5.0);

        assert!(cpu.run(0x1e22_6820, 0));
        assert_eq!(cpu.v[0], s(5.0));
        assert_eq!(cpu.fpsr, 0);

        assert!(cpu.run(0x1e22_4820, 0));
        assert_eq!(cpu.v[0], 0x7fc0_0042);

        cpu.v[1] = 0x7f80_0042;
        assert!(cpu.run(0x1e22_7820, 0));
        assert_eq!(cpu.v[0], 0x7fc0_0042);
        assert_eq!(cpu.fpsr, IOC);

        assert!(cpu.run(0x1e22_2820, DN));
        assert_eq!(cpu.v[0], 0x7fc0_0000);
    }

    #[test]
    fn compare_results_and_signaling() {
        let mut cpu = Cpu::new();
        cpu.v[2] = d(2.0);

        for (value, expected) in [(1.0, 0b1000), (2.0, 0b0110), (3.0, 0b0010)] {
            cpu.v[1] = d(value);
            assert!(cpu.run(0x1e62_2020, 0));
            assert_eq!(cpu.nzcv, expected);
        }

        cpu.v[1] = d(-0.0);
        assert!(cpu.run(0x1e60_2028, 0));
        assert_eq!(cpu.nzcv, 0b0110);

        cpu.v[1] = 0x7ff8_0000_0000_0042;
        assert!(cpu.run(0x1e62_2020, 0));
        assert_eq!(cpu.nzcv, 0b0011);
        assert_eq!(cpu.fpsr, 0);

        assert!(cpu.run(0x1e62_2030, 0));
        assert_eq!(cpu.nzcv, 0b0011);
        assert_eq!(cpu.fpsr, IOC);

        cpu.fpsr = 0;
        cpu.v[1] = 0x7ff0_0000_0000_0001;
        assert!(cpu.run(0x1e62_2020, 0));
        assert_eq!(cpu.fpsr, IOC);
    }

    #[test]
    fn conditional_compare_skips_operand_processing() {
        let mut cpu = Cpu::new();
        cpu.v[1] = 0x7f80_0001;
        cpu.v[2] = 1;
        cpu.nzcv = 0;

        // FCCMPE S1, S2, #10, EQ with a false condition.
        assert!(cpu.run(0x1e22_043a, FZ));
        assert_eq!(cpu.nzcv, 10);
        assert_eq!(cpu.fpsr, 0);

        cpu.nzcv = 4;
        assert!(cpu.run(0x1e22_043a, FZ));
        assert_eq!(cpu.nzcv, 3);
        assert_eq!(cpu.fpsr, IOC | IDC);
    }

    #[test]
    fn conditional_select_is_a_bitwise_move() {
        let mut cpu = Cpu::new();
        cpu.v[1] = 0x7f80_0001;
        cpu.v[2] = 0x8000_0000;
        cpu.nzcv = 4;

        assert!(cpu.run(0x1e22_0c20, DN));
        assert_eq!(cpu.v[0], 0x7f80_0001);

        assert!(cpu.run(0x1e22_1c20, DN));
        assert_eq!(cpu.v[0], 0x8000_0000);
        assert_eq!(cpu.nzcv, 4);
        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn fused_operand_order_and_signs() {
        let mut cpu = Cpu::new();
        cpu.v[1] = d(2.0);
        cpu.v[2] = d(3.0);
        cpu.v[3] = d(10.0);

        for (op, expected) in [
            (0x1f42_0c20, 16.0),
            (0x1f42_8c20, 4.0),
            (0x1f62_0c20, -16.0),
            (0x1f62_8c20, -4.0),
        ] {
            assert!(cpu.run(op, 0));
            assert_eq!(cpu.v[0], d(expected));
        }

        // (1 + 2^-23) * (1 - 2^-23) - 1 = -2^-46.
        // A separately rounded multiply would lose the residual.
        cpu.v[1] = 0x3f80_0001;
        cpu.v[2] = 0x3f7f_fffe;
        cpu.v[3] = s(-1.0);
        assert!(cpu.run(0x1f02_0c20, 0));
        assert_eq!(cpu.v[0], 0xa880_0000);
        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn exception_flags_accumulate() {
        let mut cpu = Cpu::new();
        cpu.fpsr = 1 << 27;
        cpu.v[1] = s(1.0);
        cpu.v[2] = s(-0.0);

        assert!(cpu.run(0x1e22_1820, 0));
        assert_eq!(cpu.v[0], 0xff80_0000);
        assert_eq!(cpu.fpsr, (1 << 27) | DZC);

        cpu.v[1] = s(0.0);
        assert!(cpu.run(0x1e22_1820, 0));
        assert_eq!(cpu.v[0], 0x7fc0_0000);
        assert_eq!(cpu.fpsr, (1 << 27) | DZC | IOC);

        cpu.v[1] = 0x7f7f_ffff;
        cpu.v[2] = s(2.0);
        assert!(cpu.run(0x1e22_0820, 0));
        assert_eq!(cpu.v[0], 0x7f80_0000);
        assert_eq!(cpu.fpsr, (1 << 27) | DZC | IOC | OFC | IXC);
    }

    #[test]
    fn inexact_and_underflow() {
        let mut cpu = Cpu::new();
        cpu.v[1] = d(1.0);
        cpu.v[2] = d(3.0);

        assert!(cpu.run(0x1e62_1820, 0));
        assert_eq!(cpu.v[0], 0x3fd5_5555_5555_5555);
        assert_eq!(cpu.fpsr, IXC);

        cpu.fpsr = 0;
        cpu.v[1] = 0x0080_0000;
        cpu.v[2] = s(2.0);
        assert!(cpu.run(0x1e22_1820, 0));
        assert_eq!(cpu.v[0], 0x0040_0000);
        assert_eq!(cpu.fpsr, 0);

        assert!(cpu.run(0x1e22_1820, FZ));
        assert_eq!(cpu.v[0], 0);
        assert_eq!(cpu.fpsr, UFC);

        cpu.fpsr = 0;
        cpu.v[1] = 1;
        assert!(cpu.run(0x1e22_1820, 0));
        assert_eq!(cpu.v[0], 0);
        assert_eq!(cpu.fpsr, UFC | IXC);

        cpu.fpsr = 0;
        cpu.v[1] = 0x8000_0001;
        assert!(cpu.run(0x1e22_0820, FZ));
        assert_eq!(cpu.v[0], 0x8000_0000);
        assert_eq!(cpu.fpsr, IDC);
    }

    #[test]
    fn vector_aliasing_pairwise_and_indexed_operations() {
        let mut cpu = Cpu::new();
        cpu.v[1] = four([1.0, 2.0, 3.0, 4.0]);
        cpu.v[2] = four([5.0, 6.0, 7.0, 8.0]);

        // FADDP V1.4S, V1.4S, V2.4S.
        assert!(cpu.run(0x6e22_d421, 0));
        assert_eq!(cpu.v[1], four([3.0, 7.0, 11.0, 15.0]));

        // FADD V0.2S, V1.2S, V2.2S clears the upper 64 bits.
        cpu.v[0] = u128::MAX;
        assert!(cpu.run(0x0e22_d420, 0));
        assert_eq!(cpu.v[0], four([8.0, 13.0, 0.0, 0.0]));

        // FMUL V0.4S, V1.4S, V2.S[3].
        assert!(cpu.run(0x4fa2_9820, 0));
        assert_eq!(cpu.v[0], four([24.0, 56.0, 88.0, 120.0]));

        // FMLA V0.4S, V1.4S, V2.4S.
        assert!(cpu.run(0x4e22_cc20, 0));
        assert_eq!(cpu.v[0], four([39.0, 98.0, 165.0, 240.0]));

        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn vector_status_combines_all_active_lanes() {
        let mut cpu = Cpu::new();
        cpu.v[1] = four([1.0, 0.0, 4.0, 1.0]);
        cpu.v[2] = four([0.0, 0.0, 2.0, 3.0]);

        assert!(cpu.run(0x6e22_fc20, 0));
        assert_eq!(lane(cpu.v[0], 0, false), 0x7f80_0000);
        assert_eq!(lane(cpu.v[0], 1, false), 0x7fc0_0000);
        assert_eq!(lane(cpu.v[0], 2, false), 0x4000_0000);
        assert_eq!(lane(cpu.v[0], 3, false), 0x3eaa_aaab);
        assert_eq!(cpu.fpsr, IOC | DZC | IXC);
    }

    #[test]
    fn fixed_rounding_operations() {
        let mut cpu = Cpu::new();
        cpu.v[1] = s(-2.5);

        for (op, expected) in [
            (0x1e24_4020, -2.0),
            (0x1e24_c020, -2.0),
            (0x1e25_4020, -3.0),
            (0x1e25_c020, -2.0),
            (0x1e26_4020, -3.0),
        ] {
            assert!(cpu.run(op, 0));
            assert_eq!(cpu.v[0], s(expected));
        }

        assert_eq!(cpu.fpsr, 0);
    }

    #[test]
    fn malformed_and_unsupported_instructions_are_atomic() {
        let mut cpu = Cpu::new();
        cpu.x.fill(0x1234_5678_9abc_def0);
        cpu.v.fill(0xdead_beef_0000_0001);
        cpu.nzcv = 0b1010;
        cpu.fpsr = 0x0800_0081;

        for op in [
            0,
            u32::MAX,
            0x1ea2_2820, // Unsupported scalar precision.
            0x1ee2_2820, // Half precision.
            0x0e62_d420, // Reserved 1D vector arrangement.
            0x2e62_fc20, // Reserved 1D division.
            0x0ee0_f820, // Reserved 1D absolute value.
            0x1e22_2021, // FCMP reserved low bit.
            0x1e22_2024, // FCMP reserved low bit.
            0x1e2e_1020, // Scalar immediate reserved bit.
            0x1e20_4020 ^ (1 << 16) ^ (1 << 17),
            0x9e26_0020, // Invalid GP width/precision pairing.
            0x1e66_0020, // Invalid GP width/precision pairing.
            0x1e22_0020, // Integer-to-FP conversion.
            0x1e38_0020, // FP-to-integer conversion.
            0x2f03_f600, // Invalid 64-bit D immediate arrangement.
            0x5fe2_9020, // Indexed D with reserved L bit.
            0x4fe2_9020, // Indexed vector D with reserved L bit.
            0x4fa2_9c20, // Indexed operation with fixed bit 10 set.
        ] {
            cpu.reject(op, 0);
        }

        for fpcr in [
            1,
            2,
            4,
            1 << 8,
            1 << 9,
            1 << 10,
            1 << 11,
            1 << 12,
            1 << 15,
            1 << 22,
            1 << 23,
            3 << 22,
            1 << 31,
            u32::MAX,
        ] {
            cpu.reject(0x1e22_2820, fpcr);
        }
    }
}
