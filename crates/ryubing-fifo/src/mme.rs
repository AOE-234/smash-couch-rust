// Copyright (c) Ryujinx Team and Contributors
// SPDX-License-Identifier: MIT

use std::collections::VecDeque;

use crate::{
    Bus, CODE_WORDS, Engine, Error, MACRO_COUNT, MAX_MACRO_STEPS, MAX_QUEUED_ARGUMENTS, Result,
};

#[derive(Clone, Copy, Debug)]
struct FifoWord {
    // Retained to preserve the submitted argument's provenance.
    // The interpreter consumes only the word.
    _gpu_va: u64,
    word: u32,
}

#[derive(Default)]
struct MacroSlot {
    position: usize,
    initialized: bool,
    pending: Option<u32>,
    fifo: VecDeque<FifoWord>,
    ignore_exit: bool,
}

pub(crate) struct MacroEngine {
    code: Vec<u32>,
    slots: Vec<MacroSlot>,
    code_pointer: u32,
    entry_pointer: u32,
    queued: usize,
}

impl MacroEngine {
    pub(crate) fn new() -> Result<Self> {
        let mut code = Vec::new();

        code.try_reserve_exact(CODE_WORDS)
            .map_err(|_| Error::AllocationFailed)?;

        code.resize(CODE_WORDS, 0);

        let mut slots = Vec::new();

        slots
            .try_reserve_exact(MACRO_COUNT)
            .map_err(|_| Error::AllocationFailed)?;

        slots.resize_with(MACRO_COUNT, MacroSlot::default);

        Ok(Self {
            code,
            slots,
            code_pointer: 0,
            entry_pointer: 0,
            queued: 0,
        })
    }

    pub(crate) fn queued_arguments(&self) -> usize {
        self.queued
    }

    pub(crate) fn reset_stream(&mut self) {
        for slot in &mut self.slots {
            slot.pending = None;
            slot.fifo.clear();
            slot.ignore_exit = false;
        }

        self.queued = 0;
    }

    pub(crate) fn set_code_pointer(&mut self, value: u32) -> Result<()> {
        if value >= CODE_WORDS as u32 {
            return Err(Error::InvalidCodePointer(value));
        }

        self.code_pointer = value;
        Ok(())
    }

    pub(crate) fn upload_code(&mut self, value: u32) -> Result<()> {
        let index = usize::try_from(self.code_pointer)
            .map_err(|_| Error::InvalidCodePointer(self.code_pointer))?;

        let destination = self
            .code
            .get_mut(index)
            .ok_or(Error::InvalidCodePointer(self.code_pointer))?;

        *destination = value;

        self.code_pointer = self
            .code_pointer
            .checked_add(1)
            .ok_or(Error::InvalidCodePointer(self.code_pointer))?;

        Ok(())
    }

    pub(crate) fn set_entry_pointer(&mut self, value: u32) -> Result<()> {
        if value >= MACRO_COUNT as u32 {
            return Err(Error::InvalidEntryPointer(value));
        }

        self.entry_pointer = value;
        Ok(())
    }

    pub(crate) fn upload_entry(&mut self, value: u32) -> Result<()> {
        if value >= CODE_WORDS as u32 {
            return Err(Error::InvalidEntryAddress(value));
        }

        let index = usize::try_from(self.entry_pointer)
            .map_err(|_| Error::InvalidEntryPointer(self.entry_pointer))?;

        let slot = self
            .slots
            .get_mut(index)
            .ok_or(Error::InvalidEntryPointer(self.entry_pointer))?;

        self.queued = self
            .queued
            .checked_sub(slot.fifo.len())
            .ok_or(Error::ArgumentUnderflow)?;

        // Equivalent to replacing the C# Macro struct.
        *slot = MacroSlot {
            position: value as usize,
            ..MacroSlot::default()
        };

        self.entry_pointer = self
            .entry_pointer
            .checked_add(1)
            .ok_or(Error::InvalidEntryPointer(self.entry_pointer))?;

        Ok(())
    }

    pub(crate) fn start(&mut self, index: usize, argument: u32) -> Result<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or(Error::InvalidEntryPointer(index as u32))?;

        slot.initialized = true;
        slot.pending = Some(argument);

        Ok(())
    }

    pub(crate) fn push(&mut self, index: usize, gpu_va: u64, argument: u32) -> Result<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or(Error::InvalidEntryPointer(index as u32))?;

        // PushArgument is a no-op until StartExecution creates
        // an execution engine for this macro.
        if !slot.initialized {
            return Ok(());
        }

        if self.queued >= MAX_QUEUED_ARGUMENTS {
            return Err(Error::ArgumentOverflow);
        }

        slot.fifo
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;

        slot.fifo.push_back(FifoWord {
            _gpu_va: gpu_va,
            word: argument,
        });

        self.queued = self.queued.checked_add(1).ok_or(Error::ArgumentOverflow)?;

        Ok(())
    }

    pub(crate) fn execute<B: Bus>(
        &mut self,
        index: usize,
        engine: Engine,
        bus: &mut B,
        budget: &mut usize,
    ) -> Result<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or(Error::InvalidEntryPointer(index as u32))?;

        let Some(argument) = slot.pending.take() else {
            return Ok(());
        };

        let code = self
            .code
            .get(slot.position..)
            .ok_or(Error::InvalidEntryAddress(slot.position as u32))?;

        let mut interpreter = Interpreter {
            registers: [0; 8],
            method: 0,
            increment: 0,
            carry: false,
            opcode: 0,
            pipeline: 0,
            ignore_exit: slot.ignore_exit,
            pc: 0,
            steps: 0,
        };

        interpreter.registers[1] = argument;

        let mut context = Context {
            code,
            fifo: &mut slot.fifo,
            queued: &mut self.queued,
            engine,
            bus,
            budget,
        };

        let result = interpreter.run(&mut context);

        slot.ignore_exit = interpreter.ignore_exit;

        result
    }
}

struct Context<'a, B: Bus> {
    code: &'a [u32],
    fifo: &'a mut VecDeque<FifoWord>,
    queued: &'a mut usize,
    engine: Engine,
    bus: &'a mut B,
    budget: &'a mut usize,
}

impl<B: Bus> Context<'_, B> {
    fn parameter(&mut self) -> Result<u32> {
        let argument = self.fifo.pop_front().ok_or(Error::ArgumentUnderflow)?;

        *self.queued = self.queued.checked_sub(1).ok_or(Error::ArgumentUnderflow)?;

        Ok(argument.word)
    }
}

#[derive(Default)]
struct Interpreter {
    registers: [u32; 8],
    method: u32,
    increment: u32,
    carry: bool,
    opcode: u32,
    pipeline: u32,
    ignore_exit: bool,
    pc: i64,
    steps: usize,
}

impl Interpreter {
    fn run<B: Bus>(&mut self, ctx: &mut Context<'_, B>) -> Result<()> {
        self.fetch(ctx.code)?;

        while self.step(ctx)? {}

        // Execute exactly one additional instruction after exit.
        self.step(ctx)?;

        Ok(())
    }

    fn fetch(&mut self, code: &[u32]) -> Result<()> {
        let index = usize::try_from(self.pc).map_err(|_| Error::InvalidProgramCounter(self.pc))?;

        let next = *code
            .get(index)
            .ok_or(Error::InvalidProgramCounter(self.pc))?;

        self.opcode = self.pipeline;
        self.pipeline = next;

        self.pc = self
            .pc
            .checked_add(1)
            .ok_or(Error::InvalidProgramCounter(self.pc))?;

        Ok(())
    }

    fn step<B: Bus>(&mut self, ctx: &mut Context<'_, B>) -> Result<bool> {
        if self.steps >= MAX_MACRO_STEPS || *ctx.budget == 0 {
            return Err(Error::InstructionLimit);
        }

        self.steps = self.steps.checked_add(1).ok_or(Error::InstructionLimit)?;

        *ctx.budget = ctx.budget.checked_sub(1).ok_or(Error::InstructionLimit)?;

        let base = self
            .pc
            .checked_sub(1)
            .ok_or(Error::InvalidProgramCounter(self.pc))?;

        self.fetch(ctx.code)?;

        if self.opcode & 7 != 7 {
            let result = self.alu(ctx)?;
            self.assign(ctx, result)?;
        } else {
            let on_nonzero = self.opcode & 0x10 != 0;

            let taken = if on_nonzero {
                self.a() != 0
            } else {
                self.a() == 0
            };

            if taken {
                self.pc = base
                    .checked_add(i64::from(self.immediate()))
                    .ok_or(Error::InvalidProgramCounter(base))?;

                if self.opcode & 0x20 != 0 {
                    // Discard the already-prefetched instruction.
                    self.fetch(ctx.code)?;
                } else {
                    // The prefetched delay instruction still executes,
                    // but its exit flag must be suppressed.
                    self.ignore_exit = true;
                }

                return Ok(true);
            }
        }

        let exit = self.opcode & 0x80 != 0 && !self.ignore_exit;
        self.ignore_exit = false;

        Ok(!exit)
    }

    fn register(&self, index: usize) -> u32 {
        if index == 0 { 0 } else { self.registers[index] }
    }

    fn a(&self) -> u32 {
        self.register(((self.opcode >> 11) & 7) as usize)
    }

    fn b(&self) -> u32 {
        self.register(((self.opcode >> 14) & 7) as usize)
    }

    fn destination(&mut self, value: u32) {
        let index = ((self.opcode >> 8) & 7) as usize;
        self.registers[index] = value;
    }

    fn immediate(&self) -> i32 {
        (self.opcode as i32) >> 14
    }

    fn set_method(&mut self, value: u32) {
        self.method = value & 0xfff;
        self.increment = (value >> 12) & 0x3f;
    }

    fn send<B: Bus>(&mut self, ctx: &mut Context<'_, B>, value: u32) -> Result<()> {
        let offset = self.method.checked_mul(4).ok_or(Error::AddressOverflow)?;

        ctx.bus.write(ctx.engine, offset, value)?;

        self.method = self
            .method
            .checked_add(self.increment)
            .ok_or(Error::MethodOverflow)?;

        Ok(())
    }

    fn assign<B: Bus>(&mut self, ctx: &mut Context<'_, B>, result: u32) -> Result<()> {
        match (self.opcode >> 4) & 7 {
            0 => {
                let parameter = ctx.parameter()?;
                self.destination(parameter);
            }
            1 => {
                self.destination(result);
            }
            2 => {
                self.destination(result);
                self.set_method(result);
            }
            3 => {
                let parameter = ctx.parameter()?;
                self.destination(parameter);
                self.send(ctx, result)?;
            }
            4 => {
                self.destination(result);
                self.send(ctx, result)?;
            }
            5 => {
                let parameter = ctx.parameter()?;
                self.destination(parameter);
                self.set_method(result);
            }
            6 => {
                self.destination(result);
                self.set_method(result);
                let parameter = ctx.parameter()?;
                self.send(ctx, parameter)?;
            }
            7 => {
                self.destination(result);
                self.set_method(result);
                self.send(ctx, (result >> 12) & 0x3f)?;
            }
            _ => return Err(Error::InvalidInstruction(self.opcode)),
        }

        Ok(())
    }

    fn alu<B: Bus>(&mut self, ctx: &mut Context<'_, B>) -> Result<u32> {
        let a = self.a();
        let b = self.b();

        match self.opcode & 7 {
            0 => self.register_alu(a, b),
            1 => Ok(a.wrapping_add(self.immediate() as u32)),
            operation @ (2 | 3 | 4) => {
                let source_bit = (self.opcode >> 17) & 31;
                let size = (self.opcode >> 22) & 31;
                let destination_bit = (self.opcode >> 27) & 31;

                let mask = (1u32 << size).wrapping_sub(1);

                let result = match operation {
                    2 => {
                        let source = (b >> source_bit) & mask;
                        let cleared = a & !(mask << destination_bit);
                        cleared | (source << destination_bit)
                    }
                    3 => {
                        let source = (b >> (a & 31)) & mask;
                        source << destination_bit
                    }
                    4 => {
                        let source = (b >> source_bit) & mask;
                        source << (a & 31)
                    }
                    _ => {
                        return Err(Error::InvalidInstruction(self.opcode));
                    }
                };

                Ok(result)
            }
            5 => {
                // Preserve the original 32-bit register arithmetic.
                let register = a.wrapping_add(self.immediate() as u32);
                let offset = register.wrapping_mul(4);

                ctx.bus.read(ctx.engine, offset)
            }
            _ => Err(Error::InvalidInstruction(self.opcode)),
        }
    }

    fn register_alu(&mut self, a: u32, b: u32) -> Result<u32> {
        let operation = (self.opcode >> 17) & 31;

        // The C# interpreter casts signed int operands
        // directly to ulong in unchecked arithmetic.
        //
        // Sign-extend to 64 bits before treating them as unsigned.
        // Zero-extending the original u32 values changes carry.
        let wide_a = (a as i32 as i64) as u64;
        let wide_b = (b as i32 as i64) as u64;

        match operation {
            0 | 1 => {
                let carry_in = u64::from(operation == 1 && self.carry);

                let result = wide_a.wrapping_add(wide_b).wrapping_add(carry_in);

                self.carry = result > 0xffff_ffff;

                Ok(result as u32)
            }
            2 | 3 => {
                let borrow = u64::from(operation == 3 && !self.carry);

                let result = wide_a.wrapping_sub(wide_b).wrapping_sub(borrow);

                self.carry = result < 0x1_0000_0000;

                Ok(result as u32)
            }
            8 => Ok(a ^ b),
            9 => Ok(a | b),
            10 => Ok(a & b),
            11 => Ok(a & !b),
            12 => Ok(!(a & b)),
            _ => Err(Error::InvalidRegisterOperation(self.opcode)),
        }
    }
}

#[cfg(test)]
mod arithmetic_tests {
    use super::*;

    fn calculate(operation: u32, a: u32, b: u32, carry: bool) -> Result<(u32, bool)> {
        let mut cpu = Interpreter {
            opcode: operation << 17,
            carry,
            ..Interpreter::default()
        };

        let result = cpu.register_alu(a, b)?;

        Ok((result, cpu.carry))
    }

    #[test]
    fn signed_to_unsigned_carry_conversion() {
        assert_eq!(calculate(0, 0xffff_ffff, 0, false), Ok((0xffff_ffff, true)));

        assert_eq!(calculate(0, 0xffff_ffff, 1, false), Ok((0, false)));

        assert_eq!(calculate(0, 0x8000_0000, 0, false), Ok((0x8000_0000, true)));
    }

    #[test]
    fn carry_and_borrow_chaining() {
        assert_eq!(calculate(1, 4, 5, true), Ok((10, false)));
        assert_eq!(calculate(2, 3, 4, false), Ok((u32::MAX, false)));
        assert_eq!(calculate(3, 8, 3, false), Ok((4, true)));
        assert_eq!(calculate(3, 8, 3, true), Ok((5, true)));
    }

    #[test]
    fn bitwise_operations_preserve_carry() {
        assert_eq!(calculate(8, 12, 10, true), Ok((6, true)));
        assert_eq!(calculate(9, 12, 10, true), Ok((14, true)));
        assert_eq!(calculate(10, 12, 10, true), Ok((8, true)));
        assert_eq!(calculate(11, 12, 10, true), Ok((4, true)));
        assert_eq!(calculate(12, 12, 10, true), Ok((!8u32, true)));
    }

    #[test]
    fn invalid_register_operation_is_fallible() {
        assert!(matches!(
            calculate(31, 0, 0, false),
            Err(Error::InvalidRegisterOperation(_))
        ));
    }

    #[test]
    fn immediate_is_signed_eighteen_bits() {
        let mut cpu = Interpreter {
            opcode: 0x3ffff << 14,
            ..Interpreter::default()
        };

        assert_eq!(cpu.immediate(), -1);

        cpu.opcode = 0x20000 << 14;
        assert_eq!(cpu.immediate(), -131072);
    }

    #[test]
    fn register_zero_always_reads_zero() {
        let mut cpu = Interpreter::default();

        cpu.destination(0xdead_beef);

        assert_eq!(cpu.register(0), 0);
    }
}
