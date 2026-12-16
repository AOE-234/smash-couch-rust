//! Integer decoder and execution.
//!
//! Opcode masks consolidate OpCodeTable.cs.
//! Additional validation represents restrictions in the original
//! opcode constructors and excluded table patterns.

use super::{Cpu, Nzcv, extend, mask, sext, width};

fn ror(value: u64, amount: u32, bits: u32) -> u64 {
    let amount = amount & (bits - 1);
    let value = value & mask(bits);

    if amount == 0 {
        value
    } else {
        ((value >> amount) | (value << (bits - amount))) & mask(bits)
    }
}

fn shifted(value: u64, kind: u32, amount: u32, bits: u32) -> u64 {
    let value = value & mask(bits);
    let amount = amount & (bits - 1);

    let result = match kind {
        0 => value << amount,
        1 => value >> amount,
        2 => ((sext(value, bits) as i64) >> amount) as u64,
        _ => ror(value, amount, bits),
    };

    result & mask(bits)
}

// DecoderHelper.DecodeBitMask, lines 100–144.
fn bit_masks(op: u32, immediate: bool) -> Option<(u64, u64)> {
    let s = (op >> 10) & 63;
    let r = (op >> 16) & 63;
    let n = (op >> 22) & 1;
    let sf = op >> 31;

    let combined = ((!s) & 63) | (n << 6);

    if combined < 2 || (sf == 0 && n != 0) {
        return None;
    }

    let length = 31 - combined.leading_zeros();
    let size = 1u32 << length;
    let levels = size - 1;
    let s = s & levels;
    let r = r & levels;

    if immediate && s == levels {
        return None;
    }

    let element = ror(mask(s + 1), r, size);
    let top = mask((s.wrapping_sub(r) & levels) + 1);

    let mut wmask = 0u64;
    let mut tmask = 0u64;
    let mut offset = 0u32;

    while offset < 64 {
        wmask |= element << offset;
        tmask |= top << offset;
        offset += size;
    }

    Some((wmask, tmask))
}

// InstEmitAluHelper.Emit*Flags*, lines 3036–3104.
// A widened sum supplies carry without overflowing the host operation.
// Subtraction uses a + !b + carry, where C means no borrow.
fn add_with_carry(a: u64, b: u64, carry: bool, bits: u32) -> (u64, Nzcv) {
    let m = mask(bits);
    let a = a & m;
    let b = b & m;
    let sum = u128::from(a) + u128::from(b) + u128::from(carry);
    let result = (sum as u64) & m;
    let sign = 1u64 << (bits - 1);

    let flags = Nzcv {
        n: result & sign != 0,
        z: result == 0,
        c: (sum >> bits) != 0,
        v: (!(a ^ b) & (a ^ result) & sign) != 0,
    };

    (result, flags)
}

fn arithmetic(a: u64, b: u64, subtract: bool, carry: bool, bits: u32) -> (u64, Nzcv) {
    add_with_carry(a, if subtract { !b } else { b }, carry, bits)
}

impl Cpu {
    pub(super) fn alu(&mut self, op: u32) -> bool {
        let bits = width(op);
        let m = mask(bits);
        let rd = op & 31;
        let rn = (op >> 5) & 31;
        let rm = (op >> 16) & 31;
        let a = self.zr(rn) & m;
        let b = self.zr(rm) & m;
        let opc = (op >> 29) & 3;
        let subtract = op & (1 << 30) != 0;
        let set_flags = op & (1 << 29) != 0;
        let amount = (op >> 10) & 63;
        let kind = (op >> 22) & 3;

        // ADR / ADRP. OpCodeAdr.cs and InstEmitMemory.Adr*.
        if op & 0x1f00_0000 == 0x1000_0000 {
            let immediate = (u64::from((op >> 5) & 0x7ffff) << 2) | u64::from((op >> 29) & 3);
            let offset = sext(immediate, 21);

            let address = if op >> 31 != 0 {
                (self.pc & !0xfff).wrapping_add(offset << 12)
            } else {
                self.pc.wrapping_add(offset)
            };

            self.put(rd, address, 64);
            return true;
        }

        // ADD/SUB immediate, shifted register and extended register.
        let immediate = op & 0x1f80_0000 == 0x1100_0000;
        let shifted_reg = op & 0x1f20_0000 == 0x0b00_0000;
        let extended_reg = op & 0x1fe0_0000 == 0x0b20_0000;

        if immediate || shifted_reg || extended_reg {
            let lhs = if shifted_reg { a } else { self.base(rn) & m };

            let rhs = if immediate {
                let shift = ((op >> 22) & 1) * 12;
                u64::from((op >> 10) & 0xfff) << shift
            } else if shifted_reg {
                if kind == 3 || amount >= bits {
                    return false;
                }

                shifted(b, kind, amount, bits)
            } else {
                let shift = (op >> 10) & 7;

                if shift > 4 {
                    return false;
                }

                extend(self.zr(rm), (op >> 13) & 7) << shift
            };

            let (result, flags) = arithmetic(lhs, rhs, subtract, subtract, bits);

            if set_flags {
                self.nzcv = flags;
            }

            if set_flags || shifted_reg {
                self.put(rd, result, bits);
            } else {
                self.put_base(rd, result, bits);
            }

            return true;
        }

        // ADC, ADCS, SBC, SBCS.
        if op & 0x1fe0_fc00 == 0x1a00_0000 {
            let (result, flags) = arithmetic(a, b, subtract, self.nzcv.c, bits);

            if set_flags {
                self.nzcv = flags;
            }

            self.put(rd, result, bits);
            return true;
        }

        // Logical immediate and shifted-register forms.
        let logical_imm = op & 0x1f80_0000 == 0x1200_0000;
        let logical_reg = op & 0x1f00_0000 == 0x0a00_0000;

        if logical_imm || logical_reg {
            let rhs = if logical_imm {
                let Some((wmask, _)) = bit_masks(op, true) else {
                    return false;
                };

                wmask & m
            } else {
                if amount >= bits {
                    return false;
                }

                let value = shifted(b, kind, amount, bits);

                if op & (1 << 21) != 0 {
                    !value & m
                } else {
                    value
                }
            };

            let result = match opc {
                0 | 3 => a & rhs,
                1 => a | rhs,
                _ => a ^ rhs,
            };

            if opc == 3 {
                self.nzcv = Nzcv {
                    n: result & (1u64 << (bits - 1)) != 0,
                    z: result == 0,
                    c: false,
                    v: false,
                };
            }

            if logical_imm && opc != 3 {
                self.put_base(rd, result, bits);
            } else {
                self.put(rd, result, bits);
            }

            return true;
        }

        // MOVN, MOVZ, MOVK. OpCodeMov and InstEmitMove.
        if op & 0x1f80_0000 == 0x1280_0000 {
            let shift = ((op >> 21) & 3) * 16;

            if shift >= bits {
                return false;
            }

            let value = u64::from((op >> 5) & 0xffff) << shift;

            let result = match opc {
                0 => !value,
                2 => value,
                3 => {
                    let keep = self.zr(rd) & !(0xffffu64 << shift);
                    keep | value
                }
                _ => return false,
            };

            self.put(rd, result, bits);
            return true;
        }

        // SBFM, BFM and UBFM.
        // InstEmitBfm.cs.
        if op & 0x1f80_0000 == 0x1300_0000 {
            let n = (op >> 22) & 1;
            let r = (op >> 16) & 63;
            let s = (op >> 10) & 63;

            if n != op >> 31 || r >= bits || s >= bits || opc == 3 {
                return false;
            }

            let Some((wmask, tmask)) = bit_masks(op, false) else {
                return false;
            };

            let rotated = ror(a, r, bits);
            let old = self.zr(rd) & m;

            let result = match opc {
                0 => {
                    let sign = if a & (1u64 << s) != 0 { u64::MAX } else { 0 };

                    (sign & !tmask) | (rotated & wmask & tmask)
                }
                1 => {
                    let bottom = (old & !wmask) | (rotated & wmask);
                    (old & !tmask) | (bottom & tmask)
                }
                2 => rotated & wmask & tmask,
                _ => return false,
            };

            self.put(rd, result, bits);
            return true;
        }

        // EXTR. The low half comes from Rm.
        if op & 0x7fa0_0000 == 0x1380_0000 {
            if ((op >> 22) & 1) != op >> 31 || amount >= bits {
                return false;
            }

            let result = if amount == 0 {
                b
            } else {
                (b >> amount) | (a << (bits - amount))
            };

            self.put(rd, result, bits);
            return true;
        }

        // CSEL, CSINC, CSINV and CSNEG.
        if op & 0x3fe0_0800 == 0x1a80_0000 {
            let condition = ((op >> 12) & 15) as u8;
            let operation = ((op >> 29) & 2) | ((op >> 10) & 1);

            let result = if self.nzcv.condition(condition) {
                a
            } else {
                match operation {
                    0 => b,
                    1 => b.wrapping_add(1),
                    2 => !b,
                    _ => b.wrapping_neg(),
                }
            };

            self.put(rd, result, bits);
            return true;
        }

        // CCMP and CCMN, register and five-bit immediate.
        if op & 0x3fe0_0410 == 0x3a40_0000 {
            let condition = ((op >> 12) & 15) as u8;

            self.nzcv = if self.nzcv.condition(condition) {
                let rhs = if op & (1 << 11) != 0 {
                    u64::from(rm)
                } else {
                    b
                };

                arithmetic(a, rhs, subtract, subtract, bits).1
            } else {
                Nzcv::from_bits(op as u8)
            };

            return true;
        }

        // Two-source arithmetic and variable shifts.
        // InstEmitDiv.cs handles zero and signed MIN / -1 explicitly.
        if op & 0x7fe0_0000 == 0x1ac0_0000 {
            let operation = (op >> 10) & 63;

            let result = match operation {
                2 => a.checked_div(b).unwrap_or(0),
                3 => {
                    let lhs = sext(a, bits) as i64;
                    let rhs = sext(b, bits) as i64;

                    if rhs == 0 {
                        0
                    } else {
                        lhs.checked_div(rhs).unwrap_or(i64::MIN) as u64
                    }
                }
                8..=11 => {
                    let shift = (b & u64::from(bits - 1)) as u32;
                    shifted(a, operation - 8, shift, bits)
                }
                _ => return false,
            };

            self.put(rd, result, bits);
            return true;
        }

        // RBIT, REV16, REV32, REV64, CLZ, CLS.
        if op & 0x7fff_0000 == 0x5ac0_0000 {
            let operation = (op >> 10) & 63;

            let result = match operation {
                0 => a.reverse_bits() >> (64 - bits),
                1 => ((a & 0x00ff_00ff_00ff_00ff) << 8) | ((a & 0xff00_ff00_ff00_ff00) >> 8),
                2 => {
                    let lo = u64::from((a as u32).swap_bytes());
                    let hi = u64::from(((a >> 32) as u32).swap_bytes());
                    lo | (hi << 32)
                }
                3 if bits == 64 => a.swap_bytes(),
                4 => u64::from(a.leading_zeros() - (64 - bits)),
                5 => {
                    let high = a >> 1;
                    let low = a & (m >> 1);
                    let count = (high ^ low).leading_zeros();
                    u64::from(count - (64 - bits) - 1)
                }
                _ => return false,
            };

            self.put(rd, result, bits);
            return true;
        }

        // InstEmitMul.cs.
        if op & 0x7f00_0000 == 0x1b00_0000 {
            let operation = (op >> 21) & 7;
            let ra = (op >> 10) & 31;
            let accumulator = self.zr(ra);
            let subtract_product = op & (1 << 15) != 0;

            let product = match operation {
                0 => a.wrapping_mul(b),
                1 if bits == 64 => {
                    let x = sext(a, 32);
                    let y = sext(b, 32);
                    x.wrapping_mul(y)
                }
                5 if bits == 64 => (a & 0xffff_ffff).wrapping_mul(b & 0xffff_ffff),
                2 if bits == 64 && !subtract_product => {
                    let x = i128::from(a as i64);
                    let y = i128::from(b as i64);
                    self.put(rd, ((x * y) >> 64) as u64, 64);
                    return true;
                }
                6 if bits == 64 && !subtract_product => {
                    let x = u128::from(a);
                    let y = u128::from(b);
                    self.put(rd, ((x * y) >> 64) as u64, 64);
                    return true;
                }
                _ => return false,
            };

            let result = if subtract_product {
                accumulator.wrapping_sub(product)
            } else {
                accumulator.wrapping_add(product)
            };

            self.put(rd, result, bits);
            return true;
        }

        false
    }
}
