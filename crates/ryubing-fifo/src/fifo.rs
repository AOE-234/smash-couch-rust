// Copyright (c) Ryujinx Team and Contributors
// SPDX-License-Identifier: MIT

use crate::mme::MacroEngine;
use crate::{Bus, Engine, Error, MAX_BATCH_STEPS, MAX_BATCH_WORDS, Result};

const LOAD_INLINE_DATA: u32 = 0x6d;
const UNIFORM_BUFFER_UPDATE: u32 = 0x8e4;

const CODE_POINTER: u32 = 0x45;
const CODE_DATA: u32 = 0x46;
const ENTRY_POINTER: u32 = 0x47;
const ENTRY_DATA: u32 = 0x48;
const SHADOW_RAM_CONTROL: u32 = 0x49;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmaState {
    pub method: u32,
    pub subchannel: u8,
    pub remaining: u32,
    pub non_incrementing: bool,
    pub increment_once: bool,
}

impl DmaState {
    fn advance(&mut self) -> Result<()> {
        if !self.non_incrementing {
            self.method = self.method.checked_add(1).ok_or(Error::MethodOverflow)?;
        }

        if self.increment_once {
            self.non_incrementing = true;
        }

        self.remaining = self.remaining.checked_sub(1).ok_or(Error::MethodOverflow)?;

        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct Header {
    method: u32,
    subchannel: u8,
    count: u32,
    operation: u32,
}

impl Header {
    fn decode(word: u32) -> Self {
        Self {
            method: word & 0xfff,
            subchannel: ((word >> 13) & 7) as u8,
            count: (word >> 16) & 0x1fff,
            operation: word >> 29,
        }
    }
}

fn device(subchannel: u8) -> Option<Engine> {
    match subchannel {
        0 => Some(Engine::ThreeD),
        1 => Some(Engine::Compute),
        2 => Some(Engine::InlineToMemory),
        3 => Some(Engine::TwoD),
        4 => Some(Engine::Dma),
        _ => None,
    }
}

fn byte_offset(method: u32) -> Result<u32> {
    method.checked_mul(4).ok_or(Error::AddressOverflow)
}

/// Persistent command-stream and macro state.
///
/// Use one processor per independent GPU channel.
pub struct Processor {
    dma: DmaState,
    macros: MacroEngine,
}

impl Processor {
    pub fn new() -> Result<Self> {
        Ok(Self {
            dma: DmaState::default(),
            macros: MacroEngine::new()?,
        })
    }

    pub fn dma_state(&self) -> DmaState {
        self.dma
    }

    pub fn queued_arguments(&self) -> usize {
        self.macros.queued_arguments()
    }

    /// Discard an incomplete packet and outstanding macro calls.
    ///
    /// Uploaded instructions and entry positions are preserved.
    pub fn reset_stream(&mut self) {
        self.dma = DmaState::default();
        self.macros.reset_stream();
    }

    /// Process an already submitted sequence of command words.
    ///
    /// Incomplete packets remain active for the following call.
    /// Successful writes are not rolled back after a later error.
    pub fn process<B: Bus>(&mut self, bus: &mut B, base_gpu_va: u64, words: &[u32]) -> Result<()> {
        let mut steps = MAX_BATCH_STEPS;
        self.process_bounded(bus, base_gpu_va, words, &mut steps)
    }
    /// One ioctl can contain many command lists. Its caller shares this
    /// counter across all of them, including uploaded macro execution.
    pub fn process_bounded<B: Bus>(
        &mut self,
        bus: &mut B,
        base_gpu_va: u64,
        words: &[u32],
        budget: &mut usize,
    ) -> Result<()> {
        if words.len() > MAX_BATCH_WORDS {
            return Err(Error::BatchTooLarge);
        }

        if let Some(last) = words.len().checked_sub(1) {
            let offset = u64::try_from(last)
                .map_err(|_| Error::AddressOverflow)?
                .checked_mul(4)
                .ok_or(Error::AddressOverflow)?;

            base_gpu_va
                .checked_add(offset)
                .ok_or(Error::AddressOverflow)?;
        }

        let mut index = 0usize;
        *budget = budget
            .checked_sub(words.len())
            .ok_or(Error::InstructionLimit)?;

        while index < words.len() {
            let word = words[index];

            let gpu_va = base_gpu_va
                .checked_add(
                    u64::try_from(index)
                        .map_err(|_| Error::AddressOverflow)?
                        .checked_mul(4)
                        .ok_or(Error::AddressOverflow)?,
                )
                .ok_or(Error::AddressOverflow)?;

            if self.dma.remaining != 0 {
                if self.dma.method == LOAD_INLINE_DATA
                    && self.dma.non_incrementing
                    && self.dma.subchannel <= 2
                {
                    let available = words.len() - index;

                    let count = available.min(
                        usize::try_from(self.dma.remaining).map_err(|_| Error::MethodOverflow)?,
                    );

                    let end = index.checked_add(count).ok_or(Error::AddressOverflow)?;

                    let engine = device(self.dma.subchannel).ok_or(Error::MethodOverflow)?;

                    bus.inline_data(engine, &words[index..end])?;

                    self.dma.remaining = self
                        .dma
                        .remaining
                        .checked_sub(u32::try_from(count).map_err(|_| Error::MethodOverflow)?)
                        .ok_or(Error::MethodOverflow)?;

                    index = end;
                    continue;
                }

                self.send(
                    bus,
                    gpu_va,
                    self.dma.method,
                    word,
                    self.dma.subchannel,
                    self.dma.remaining == 1,
                    budget,
                )?;

                self.dma.advance()?;
            } else {
                let header = Header::decode(word);

                let count = usize::try_from(header.count).map_err(|_| Error::MethodOverflow)?;

                // Ryubing's complete-packet UBO fast path explicitly
                // targets the 3D engine.
                if header.method == UNIFORM_BUFFER_UPDATE
                    && header.operation == 3
                    && count < words.len() - index
                {
                    let start = index.checked_add(1).ok_or(Error::AddressOverflow)?;

                    let end = start.checked_add(count).ok_or(Error::AddressOverflow)?;

                    bus.uniform_data(&words[start..end])?;

                    index = end;
                    continue;
                }

                match header.operation {
                    1 | 3 | 5 => {
                        self.dma = DmaState {
                            method: header.method,
                            subchannel: header.subchannel,
                            remaining: header.count,
                            non_incrementing: header.operation == 3,
                            increment_once: header.operation == 5,
                        };
                    }
                    4 => {
                        self.send(
                            bus,
                            gpu_va,
                            header.method,
                            header.count,
                            header.subchannel,
                            true,
                            budget,
                        )?;
                    }
                    // The processor ignores secondary
                    // operations 0, 2, 6 and 7.
                    _ => {}
                }
            }

            index = index.checked_add(1).ok_or(Error::AddressOverflow)?;
        }

        bus.flush()
    }

    /// Direct device write, using byte offsets.
    ///
    /// FIFO writes share the same upload machinery as submitted words.
    pub fn write<B: Bus>(
        &mut self,
        bus: &mut B,
        engine: Engine,
        offset: u32,
        value: u32,
    ) -> Result<()> {
        if engine == Engine::Fifo {
            if offset & 3 != 0 {
                return Err(Error::Bus("unaligned FIFO offset"));
            }

            self.write_fifo(bus, offset >> 2, value)
        } else {
            bus.write(engine, offset, value)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send<B: Bus>(
        &mut self,
        bus: &mut B,
        gpu_va: u64,
        method: u32,
        value: u32,
        subchannel: u8,
        last: bool,
        budget: &mut usize,
    ) -> Result<()> {
        if method < 0x60 {
            return self.write_fifo(bus, method, value);
        }

        if method < 0xe00 {
            if let Some(engine) = device(subchannel) {
                bus.write(engine, byte_offset(method)?, value)?;
            }

            return Ok(());
        }

        let engine = match subchannel {
            0 => Engine::ThreeD,
            3 => Engine::TwoD,
            _ => return Ok(()),
        };

        let slot = ((method >> 1) & 0x7f) as usize;

        if method & 1 == 0 {
            self.macros.start(slot, value)?;
        } else {
            self.macros.push(slot, gpu_va, value)?;
        }

        if last {
            self.macros.execute(slot, engine, bus, budget)?;
            bus.deferred_draws()?;
        }

        Ok(())
    }

    fn write_fifo<B: Bus>(&mut self, bus: &mut B, method: u32, value: u32) -> Result<()> {
        match method {
            CODE_POINTER => self.macros.set_code_pointer(value),
            CODE_DATA => self.macros.upload_code(value),
            ENTRY_POINTER => self.macros.set_entry_pointer(value),
            ENTRY_DATA => self.macros.upload_entry(value),
            SHADOW_RAM_CONTROL => bus.write(Engine::Fifo, byte_offset(method)?, value),
            _ => bus.write(Engine::Fifo, byte_offset(method)?, value),
        }
    }
}
