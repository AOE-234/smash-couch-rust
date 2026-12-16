#![forbid(unsafe_code)]

//! Portable AArch64 interpreter.
//!
//! Derived from the ARMeilleure source.
//! See README.md for the source mapping and supported subset.

mod alu;
mod memory;

#[cfg(test)]
mod tests;

pub use memory::Memory;
pub use ryubing_cpu_transfers::VecState;

/// Architectural condition flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nzcv {
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
}

impl Nzcv {
    /// Decode the low four bits in NZCV order.
    pub const fn from_bits(bits: u8) -> Self {
        Self {
            n: bits & 8 != 0,
            z: bits & 4 != 0,
            c: bits & 2 != 0,
            v: bits & 1 != 0,
        }
    }

    pub const fn bits(self) -> u8 {
        ((self.n as u8) << 3) | ((self.z as u8) << 2) | ((self.c as u8) << 1) | self.v as u8
    }

    // InstEmitFlowHelper.GetCondTrue, source lines 4248–4360.
    pub const fn condition(self, cond: u8) -> bool {
        match cond & 15 {
            0 => self.z,
            1 => !self.z,
            2 => self.c,
            3 => !self.c,
            4 => self.n,
            5 => !self.n,
            6 => self.v,
            7 => !self.v,
            8 => self.c && !self.z,
            9 => !self.c || self.z,
            10 => self.n == self.v,
            11 => self.n != self.v,
            12 => !self.z && self.n == self.v,
            13 => self.z || self.n != self.v,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Fetch,
    Read,
    Write,
}

/// The state reached by an interpreter operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome<E> {
    Continue,
    BudgetExhausted,
    Svc {
        pc: u64,
        immediate: u16,
    },
    Break {
        pc: u64,
        immediate: u16,
    },
    InvalidOpcode {
        pc: u64,
        opcode: u32,
    },
    AddressFault {
        address: u64,
        access: Access,
        size: usize,
    },
    MemoryError {
        address: u64,
        access: Access,
        size: usize,
        error: E,
    },
}

/// AArch64 register state. Register 31 is decoded as SP or ZR per opcode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub nzcv: Nzcv,
    pub vectors: VecState,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr2_el0: u64,
    pub fpcr: u32,
    pub fpsr: u32,
    pub counter: u64,
}

/// Sign-extend a field with a known width in 1..=64.
fn sext(value: u64, bits: u32) -> u64 {
    let shift = 64 - bits;
    (((value << shift) as i64) >> shift) as u64
}

fn mask(bits: u32) -> u64 {
    u64::MAX >> (64 - bits)
}

fn extend(value: u64, option: u32) -> u64 {
    let bits = 8u32 << (option & 3);
    if option & 4 != 0 {
        sext(value, bits)
    } else {
        value & mask(bits)
    }
}

fn width(op: u32) -> u32 {
    if op >> 31 != 0 { 64 } else { 32 }
}

impl Cpu {
    pub fn new() -> Self {
        Self::default()
    }

    // All architectural register fields are five bits.
    // An absent register is the zero register.
    fn zr(&self, reg: u32) -> u64 {
        self.x.get(reg as usize).copied().unwrap_or(0)
    }

    fn base(&self, reg: u32) -> u64 {
        if reg == 31 { self.sp } else { self.zr(reg) }
    }

    fn put(&mut self, reg: u32, value: u64, bits: u32) {
        if let Some(slot) = self.x.get_mut(reg as usize) {
            *slot = value & mask(bits);
        }
    }

    fn put_base(&mut self, reg: u32, value: u64, bits: u32) {
        if reg == 31 {
            self.sp = value & mask(bits);
        } else {
            self.put(reg, value, bits);
        }
    }

    // InstEmitSystem.cs. The kernel supplies the private TLS pointer and
    // 19.2 MHz clock. Neither the host clock nor host registers are exposed.
    fn system(&mut self, op: u32) -> bool {
        let rt = op & 31;
        let value = match op & !31 {
            0xd53b_d040 => self.tpidr_el0,
            0xd53b_d060 => self.tpidrro_el0,
            0xd53b_d0a0 => self.tpidr2_el0,
            0xd53b_e000 => 19_200_000,
            0xd53b_e020 | 0xd53b_e040 => self.counter,
            0xd53b_4200 => (self.nzcv.bits() as u64) << 28,
            0xd53b_4400 => self.fpcr as u64,
            0xd53b_4420 => self.fpsr as u64,
            0xd51b_d040 => {
                self.tpidr_el0 = self.zr(rt);
                return true;
            }
            0xd51b_d0a0 => {
                self.tpidr2_el0 = self.zr(rt);
                return true;
            }
            0xd51b_4200 => {
                self.nzcv = Nzcv::from_bits((self.zr(rt) >> 28) as u8);
                return true;
            }
            0xd51b_4400 => {
                self.fpcr = self.zr(rt) as u32;
                return true;
            }
            0xd51b_4420 => {
                self.fpsr = self.zr(rt) as u32;
                return true;
            }
            // Ordered interpreter loads/stores need no extra host barriers.
            _ if matches!(op & 0xffff_f0ff, 0xd503_309f | 0xd503_30bf) || op == 0xd503_3fdf => {
                return true;
            }
            _ => return false,
        };
        self.put(rt, value, 64);
        true
    }

    fn invalid<E>(&self, opcode: u32) -> Outcome<E> {
        Outcome::InvalidOpcode {
            pc: self.pc,
            opcode,
        }
    }

    /// Execute at most `budget` instructions.
    ///
    /// A zero budget performs no memory operations.
    pub fn run<M: Memory + ?Sized>(&mut self, memory: &mut M, budget: u64) -> Outcome<M::Error> {
        for _ in 0..budget {
            match self.step(memory) {
                Outcome::Continue => {}
                event => return event,
            }
        }

        Outcome::BudgetExhausted
    }

    /// Fetch and execute one little-endian AArch64 instruction.
    pub fn step<M: Memory + ?Sized>(&mut self, memory: &mut M) -> Outcome<M::Error> {
        let pc = self.pc;

        if pc & 3 != 0 {
            return Outcome::AddressFault {
                address: pc,
                access: Access::Fetch,
                size: 4,
            };
        }

        let mut bytes = [0u8; 4];

        if let Err(error) = memory::read(memory, pc, &mut bytes, Access::Fetch) {
            return error;
        }

        let op = u32::from_le_bytes(bytes);
        let next = pc.wrapping_add(4);

        // OpCodeException and InstEmitException, 779–794, 4052–4109.
        match op & 0xffe0_001f {
            0xd400_0001 => {
                self.pc = next;

                return Outcome::Svc {
                    pc,
                    immediate: ((op >> 5) & 0xffff) as u16,
                };
            }
            0xd420_0000 => {
                return Outcome::Break {
                    pc,
                    immediate: ((op >> 5) & 0xffff) as u16,
                };
            }
            _ => {}
        }

        if op == 0xd503_201f || self.system(op) {
            self.pc = next;
            return Outcome::Continue;
        }

        if let Some(target) = self.flow(op) {
            self.pc = target;
            return Outcome::Continue;
        }

        if self.alu(op)
            || ryubing_cpu_hash::execute(op, &mut self.x, &mut self.vectors.v)
            || ryubing_cpu_vector::execute(op, &mut self.x, &mut self.vectors.v)
            || ryubing_cpu_packed::execute(op, &mut self.vectors.v)
            || ryubing_cpu_saturate::execute(op, &mut self.vectors.v, &mut self.fpsr)
            || ryubing_cpu_limits::execute(op, &mut self.vectors.v, &mut self.fpsr)
            || ryubing_cpu_inverse::execute(op, &mut self.vectors.v, self.fpcr, &mut self.fpsr)
            || ryubing_cpu_convert::execute(
                op,
                &mut self.x,
                &mut self.vectors.v,
                self.fpcr,
                &mut self.fpsr,
            )
        {
            self.pc = next;
            return Outcome::Continue;
        }

        let mut condition = self.nzcv.bits();
        if ryubing_cpu_float::execute(
            op,
            &mut self.x,
            &mut self.vectors.v,
            &mut condition,
            self.fpcr,
            &mut self.fpsr,
        ) {
            self.nzcv = Nzcv::from_bits(condition);
            self.pc = next;
            return Outcome::Continue;
        }
        match self.transfer(memory, op) {
            Ok(true) => {
                self.pc = next;
                Outcome::Continue
            }
            Ok(false) => self.invalid(op),
            Err(error) => error,
        }
    }

    // DecoderHelper, OpCodeBImm*, InstEmitFlow.
    // The current PC supplies the branch base.
    fn flow(&mut self, op: u32) -> Option<u64> {
        let pc = self.pc;
        let next = pc.wrapping_add(4);
        let rn = (op >> 5) & 31;
        let rt = op & 31;

        // B and BL.
        if op & 0x7c00_0000 == 0x1400_0000 {
            let offset = sext(u64::from(op & 0x03ff_ffff), 26) << 2;

            if op >> 31 != 0 {
                self.x[30] = next;
            }

            return Some(pc.wrapping_add(offset));
        }

        // B.cond.
        if op & 0xff00_0010 == 0x5400_0000 {
            let offset = sext(u64::from((op >> 5) & 0x7ffff), 19) << 2;

            return Some(if self.nzcv.condition(op as u8) {
                pc.wrapping_add(offset)
            } else {
                next
            });
        }

        // CBZ and CBNZ.
        if op & 0x7e00_0000 == 0x3400_0000 {
            let offset = sext(u64::from((op >> 5) & 0x7ffff), 19) << 2;
            let nonzero = self.zr(rt) & mask(width(op)) != 0;
            let wanted = op & (1 << 24) != 0;

            return Some(if nonzero == wanted {
                pc.wrapping_add(offset)
            } else {
                next
            });
        }

        // TBZ and TBNZ.
        if op & 0x7e00_0000 == 0x3600_0000 {
            let offset = sext(u64::from((op >> 5) & 0x3fff), 14) << 2;
            let bit = ((op >> 19) & 31) | ((op >> 26) & 32);
            let set = self.zr(rt) & (1u64 << bit) != 0;
            let wanted = op & (1 << 24) != 0;

            return Some(if set == wanted {
                pc.wrapping_add(offset)
            } else {
                next
            });
        }

        // Read the destination before BLR overwrites X30.
        match op & 0xffff_fc1f {
            0xd61f_0000 | 0xd65f_0000 => Some(self.zr(rn)),
            0xd63f_0000 => {
                let target = self.zr(rn);
                self.x[30] = next;
                Some(target)
            }
            _ => None,
        }
    }
}
