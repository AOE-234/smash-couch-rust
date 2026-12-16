#![forbid(unsafe_code)]
//! Standalone Maxwell compressed method processor and MME interpreter.
//!
//! Derived from the MIT-licensed Ryubing source.
//! Copyright (c) Ryujinx Team and Contributors.

mod fifo;
mod mme;

pub use fifo::{DmaState, Processor};

/// Device selected by a GPFIFO subchannel or a FIFO method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Fifo,
    ThreeD,
    Compute,
    InlineToMemory,
    TwoD,
    Dma,
}

/// Errors reported by the processor and interpreter.
///
/// Bus implementations can use `Bus` for rejected device accesses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Bus(&'static str),
    BatchTooLarge,
    AddressOverflow,
    MethodOverflow,
    InvalidCodePointer(u32),
    InvalidEntryPointer(u32),
    InvalidEntryAddress(u32),
    InvalidProgramCounter(i64),
    InvalidInstruction(u32),
    InvalidRegisterOperation(u32),
    ArgumentOverflow,
    ArgumentUnderflow,
    InstructionLimit,
    AllocationFailed,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;

/// Explicit interface replacing the renderer and device-state objects.
///
/// Offsets are byte offsets. Values preserve their original 32-bit
/// bit patterns. Implementations must validate their own device ranges.
pub trait Bus {
    fn read(&mut self, engine: Engine, offset: u32) -> Result<u32>;

    fn write(&mut self, engine: Engine, offset: u32, value: u32) -> Result<()>;

    /// Equivalent integration point for PerformDeferredDraws.
    fn deferred_draws(&mut self) -> Result<()> {
        Ok(())
    }

    /// Equivalent integration point for FlushUboDirty.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Override to implement an optimized inline-data transfer.
    fn inline_data(&mut self, engine: Engine, words: &[u32]) -> Result<()> {
        for &word in words {
            self.write(engine, 0x6d * 4, word)?;
        }
        Ok(())
    }

    /// Override to implement an optimized constant-buffer update.
    fn uniform_data(&mut self, words: &[u32]) -> Result<()> {
        for &word in words {
            self.write(Engine::ThreeD, 0x8e4 * 4, word)?;
        }
        Ok(())
    }
}

/// Hard limits applied to guest-controlled work.
pub const MAX_BATCH_WORDS: usize = 1_048_576;
pub const MAX_MACRO_STEPS: usize = 65_536;
pub const MAX_BATCH_STEPS: usize = 1_048_576;
pub const MAX_QUEUED_ARGUMENTS: usize = 8_192;

pub const MACRO_COUNT: usize = 128;
pub const CODE_WORDS: usize = 65_536;

#[cfg(test)]
mod tests;
