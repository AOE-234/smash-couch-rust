#![forbid(unsafe_code)]
// Copyright (c) Ryujinx Team and Contributors
// SPDX-License-Identifier: MIT

//! Synchronous Maxwell GPFIFO register service.
//!
//! Keep one State per channel and share Syncpoints across channels.
//! All register offsets are bytes. Guest addresses are 40-bit GPU VAs.
//! A blocked command must be retried before consuming subsequent commands.

use ryubing_dma::{Access, GuestMemory};

pub const REGISTER_BYTES: u32 = 0x128;
pub const MAX_SYNCPOINTS: usize = 192;
const VA_END: u64 = 1 << 40;

pub mod reg {
    pub const SET_OBJECT: u32 = 0x00;
    pub const NOP: u32 = 0x08;
    pub const SEMAPHORE_A: u32 = 0x10;
    pub const SEMAPHORE_B: u32 = 0x14;
    pub const SEMAPHORE_C: u32 = 0x18;
    pub const SEMAPHORE_D: u32 = 0x1c;
    pub const NON_STALL_INTERRUPT: u32 = 0x20;
    pub const FB_FLUSH: u32 = 0x24;
    pub const MEM_OP_C: u32 = 0x30;
    pub const MEM_OP_D: u32 = 0x34;
    pub const SET_REFERENCE: u32 = 0x50;
    pub const SYNCPOINT_A: u32 = 0x70;
    pub const SYNCPOINT_B: u32 = 0x74;
    pub const WFI: u32 = 0x78;
    pub const CRC_CHECK: u32 = 0x7c;
    pub const YIELD: u32 = 0x80;
    pub const NO_OPERATION: u32 = 0x100;
    pub const SET_NOTIFY_A: u32 = 0x104;
    pub const SET_NOTIFY_B: u32 = 0x108;
    pub const NOTIFY: u32 = 0x10c;
    pub const WAIT_FOR_IDLE: u32 = 0x110;
    pub const SHADOW_RAM_CONTROL: u32 = 0x124;
}

pub mod semaphore {
    pub const ACQUIRE: u32 = 1;
    pub const RELEASE: u32 = 2;
    pub const ACQ_GEQ: u32 = 4;
    pub const ACQ_AND: u32 = 8;
    pub const REDUCTION: u32 = 16;
    pub const ACQUIRE_SWITCH: u32 = 1 << 12;
    pub const RELEASE_WFI_DISABLE: u32 = 1 << 20;
    pub const FOUR_BYTES: u32 = 1 << 24;
    pub const UNSIGNED: u32 = 1 << 31;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wait {
    Semaphore {
        address: u64,
        operation: u32,
        payload: u32,
        observed: u32,
    },
    Syncpoint {
        id: u32,
        threshold: u32,
        observed: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Register(u32),
    Flags { offset: u32, value: u32 },
    Address,
    Syncpoint(u32),
    AmbiguousFence { value: u32, threshold: u32 },
    WouldBlock(Wait),
    Unsupported { offset: u32, value: u32 },
    Memory(ryubing_dma::Error),
    Host(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<ryubing_dma::Error> for Error {
    fn from(error: ryubing_dma::Error) -> Self {
        Self::Memory(error)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostSync {
    None,
    Strict,
    StrictSyncpoint,
}

/// Commands must complete synchronously, in issuance order.
/// An implementation may elide work already guaranteed by its backend.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    PerformDeferredDraws,
    Barrier,
    CommandBufferBarrier,
    RefreshModifiedTextures,
    CreateHostSyncIfNeeded(HostSync),
    SetShadowRamControl(u32),
}

pub trait Host {
    fn command(&mut self, command: Command) -> Result<()>;
}

impl<F: FnMut(Command) -> Result<()>> Host for F {
    fn command(&mut self, command: Command) -> Result<()> {
        self(command)
    }
}

/// Wrap-aware CPU/display fence comparison from Syncpoint.RegisterCpuCallback.
pub fn cpu_reached(value: u32, threshold: u32) -> Result<bool> {
    let distance = value.wrapping_sub(threshold);
    if distance == 0x8000_0000 {
        return Err(Error::AmbiguousFence { value, threshold });
    }
    Ok((distance as i32) >= 0)
}

/// Shared GM20B hardware counters. The caller serializes access.
pub struct Syncpoints {
    values: [u32; MAX_SYNCPOINTS],
}

impl Default for Syncpoints {
    fn default() -> Self {
        Self::new()
    }
}

impl Syncpoints {
    pub const fn new() -> Self {
        Self {
            values: [0; MAX_SYNCPOINTS],
        }
    }

    fn index(id: u32) -> Result<usize> {
        if id >= MAX_SYNCPOINTS as u32 {
            return Err(Error::Syncpoint(id));
        }
        Ok(id as usize)
    }

    pub fn value(&self, id: u32) -> Result<u32> {
        Ok(self.values[Self::index(id)?])
    }

    pub fn increment(&mut self, id: u32) -> Result<u32> {
        let counter = &mut self.values[Self::index(id)?];
        *counter = counter.wrapping_add(1);
        Ok(*counter)
    }

    /// Legacy GPU wait comparison, deliberately unsigned.
    pub fn gpu_reached(&self, id: u32, threshold: u32) -> Result<bool> {
        Ok(self.value(id)? >= threshold)
    }

    /// CPU/display fence comparison, including half-range rejection.
    pub fn reached(&self, id: u32, threshold: u32) -> Result<bool> {
        cpu_reached(self.value(id)?, threshold)
    }
}

pub struct State {
    regs: [u32; REGISTER_BYTES as usize / 4],
    create_sync_pending: bool,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub const fn new() -> Self {
        Self {
            regs: [0; REGISTER_BYTES as usize / 4],
            create_sync_pending: false,
        }
    }

    fn index(offset: u32) -> Result<usize> {
        if offset & 3 != 0 || offset >= REGISTER_BYTES {
            return Err(Error::Register(offset));
        }
        Ok((offset / 4) as usize)
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        Ok(self.regs[Self::index(offset)?])
    }

    // Internal constants only.
    fn get(&self, offset: u32) -> u32 {
        self.regs[(offset / 4) as usize]
    }

    pub fn has_pending_sync(&self) -> bool {
        self.create_sync_pending
    }

    /// Drain coalesced WaitForIdle sync requests at the host's sync boundary.
    pub fn create_pending_syncs(&mut self, host: &mut dyn Host) -> Result<()> {
        if self.create_sync_pending {
            host.command(Command::CreateHostSyncIfNeeded(HostSync::None))?;
            self.create_sync_pending = false;
        }
        Ok(())
    }

    /// Successful writes persist across packets, including repeated triggers.
    /// Failed or blocked triggers leave their previous register value intact.
    pub fn write(
        &mut self,
        offset: u32,
        value: u32,
        mem: &mut dyn GuestMemory,
        syncpoints: &mut Syncpoints,
        host: &mut dyn Host,
    ) -> Result<()> {
        use reg::*;

        let index = Self::index(offset)?;
        let invalid = Error::Flags { offset, value };
        let unsupported = Error::Unsupported { offset, value };

        match offset {
            SET_OBJECT if value & !0x001f_ffff != 0 => return Err(invalid),
            SEMAPHORE_A if value > 0xff => return Err(Error::Address),
            SEMAPHORE_B if value & 3 != 0 => return Err(Error::Address),
            SEMAPHORE_D => self.semaphore(value, mem)?,
            SYNCPOINT_B => self.syncpoint(value, mem, syncpoints, host)?,

            WAIT_FOR_IDLE => {
                host.command(Command::PerformDeferredDraws)?;
                host.command(Command::Barrier)?;
                self.create_sync_pending = true;
            }
            SET_REFERENCE => {
                host.command(Command::CommandBufferBarrier)?;
                host.command(Command::CreateHostSyncIfNeeded(HostSync::Strict))?;
            }
            SHADOW_RAM_CONTROL => {
                host.command(Command::SetShadowRamControl(value))?;
            }

            // These fields have no callbacks in GPFifoClass.
            WFI if value & !1 != 0 => return Err(invalid),
            YIELD if value & !3 != 0 => return Err(invalid),
            MEM_OP_D => {
                if value & !0xf800_00ff != 0 {
                    return Err(invalid);
                }
                match value >> 27 {
                    5 | 9 | 13 | 14 | 15 | 16 => {}
                    _ => return Err(unsupported),
                }
            }
            SET_OBJECT | NOP | SEMAPHORE_A | SEMAPHORE_B | SEMAPHORE_C | NON_STALL_INTERRUPT
            | FB_FLUSH | MEM_OP_C | SYNCPOINT_A | WFI | CRC_CHECK | YIELD | NO_OPERATION
            | SET_NOTIFY_A | SET_NOTIFY_B | NOTIFY => {}

            // Illegal, reserved and parent-owned MME upload methods.
            _ => return Err(unsupported),
        }

        self.regs[index] = value;
        Ok(())
    }

    fn syncpoint(
        &self,
        flags: u32,
        mem: &mut dyn GuestMemory,
        points: &mut Syncpoints,
        host: &mut dyn Host,
    ) -> Result<()> {
        if flags & !0x000f_ff11 != 0 {
            return Err(Error::Flags {
                offset: reg::SYNCPOINT_B,
                value: flags,
            });
        }

        let id = (flags >> 8) & 0xfff;
        let observed = points.value(id)?;

        if flags & 1 == 0 {
            let threshold = self.get(reg::SYNCPOINT_A);
            if observed < threshold {
                return Err(Error::WouldBlock(Wait::Syncpoint {
                    id,
                    threshold,
                    observed,
                }));
            }
        } else {
            host.command(Command::RefreshModifiedTextures)?;
            host.command(Command::CreateHostSyncIfNeeded(HostSync::StrictSyncpoint))?;
            points.increment(id)?;
        }

        mem.advance_sequence();
        Ok(())
    }

    fn semaphore(&self, flags: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        use semaphore::*;

        const REDUCTION_MASK: u32 = 0xf << 27;
        const ALLOWED: u32 =
            0x1f | ACQUIRE_SWITCH | RELEASE_WFI_DISABLE | FOUR_BYTES | REDUCTION_MASK | UNSIGNED;

        let invalid = Error::Flags {
            offset: reg::SEMAPHORE_D,
            value: flags,
        };
        let unsupported = Error::Unsupported {
            offset: reg::SEMAPHORE_D,
            value: flags,
        };

        if flags & !ALLOWED != 0 {
            return Err(invalid);
        }

        let operation = flags & 0x1f;
        let reduction = (flags >> 27) & 0xf;
        let acquire = matches!(operation, ACQUIRE | ACQ_GEQ | ACQ_AND);

        match operation {
            ACQUIRE | ACQ_GEQ | ACQ_AND | RELEASE => {
                if flags & (REDUCTION_MASK | UNSIGNED) != 0 {
                    return Err(invalid);
                }
            }
            REDUCTION if reduction <= 7 => {}
            _ => return Err(unsupported),
        }

        if (acquire && flags & RELEASE_WFI_DISABLE != 0)
            || (!acquire && flags & ACQUIRE_SWITCH != 0)
        {
            return Err(invalid);
        }

        let upper = self.get(reg::SEMAPHORE_A);
        let lower = self.get(reg::SEMAPHORE_B);
        let payload = self.get(reg::SEMAPHORE_C);
        let address = (u64::from(upper) << 32) | u64::from(lower);
        let wide = flags & FOUR_BYTES == 0;

        // Acquires are read-only in this synchronous implementation.
        let size = if wide && !acquire { 16 } else { 4 };
        if address.checked_add(size).is_none_or(|end| end > VA_END) {
            return Err(Error::Address);
        }

        // Preflight every required permission before reading or publishing.
        if acquire || operation == REDUCTION {
            mem.check(address, 4, Access::Read)?;
        }
        if !acquire {
            mem.check(address, size as usize, Access::Write)?;
        }

        let mut value = payload;
        if acquire || operation == REDUCTION {
            let mut bytes = [0u8; 4];
            mem.read(address, &mut bytes)?;
            let observed = u32::from_le_bytes(bytes);

            if acquire {
                // Explicit synchronous extension of the source's acquire TODO.
                let ready = match operation {
                    ACQUIRE => observed == payload,
                    ACQ_GEQ => observed >= payload,
                    ACQ_AND => observed & payload != 0,
                    _ => return Err(unsupported),
                };

                return if ready {
                    Ok(())
                } else {
                    Err(Error::WouldBlock(Wait::Semaphore {
                        address,
                        operation,
                        payload,
                        observed,
                    }))
                };
            }

            value = reduce(observed, payload, reduction, flags & UNSIGNED != 0)?;
        }

        if wide {
            // Publish the completion word last.
            mem.write_tracked(address + 4, &0u32.to_le_bytes())?;
            let ticks = mem.timestamp();
            mem.write_tracked(address + 8, &ticks.to_le_bytes())?;
        }
        mem.write_tracked(address, &value.to_le_bytes())?;
        Ok(())
    }
}

fn reduce(old: u32, payload: u32, op: u32, unsigned: bool) -> Result<u32> {
    Ok(match op {
        0 if unsigned => old.min(payload),
        0 => (old as i32).min(payload as i32) as u32,
        1 if unsigned => old.max(payload),
        1 => (old as i32).max(payload as i32) as u32,
        2 => old ^ payload,
        3 => old & payload,
        4 => old | payload,
        5 => old.wrapping_add(payload),
        6 => {
            if old < payload {
                old + 1
            } else {
                0
            }
        }
        7 => {
            if old > 0 && old <= payload {
                old - 1
            } else {
                payload
            }
        }
        _ => {
            return Err(Error::Unsupported {
                offset: reg::SEMAPHORE_D,
                value: op,
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reg::*;
    use ryubing_dma::{Error as DmaError, Kind, Result as DmaResult};
    use semaphore::*;

    #[derive(Default)]
    struct Memory {
        data: [u8; 32],
        reads: usize,
        writes: usize,
        timestamps: usize,
        sequences: usize,
        deny_write: bool,
    }

    impl GuestMemory for Memory {
        fn check(&self, address: u64, len: usize, access: Access) -> DmaResult<()> {
            let start = usize::try_from(address).map_err(|_| DmaError::Bounds)?;
            if start.checked_add(len).is_none_or(|n| n > self.data.len())
                || (access == Access::Write && self.deny_write)
            {
                return Err(DmaError::Memory { address, access });
            }
            Ok(())
        }

        fn read(&mut self, address: u64, out: &mut [u8]) -> DmaResult<()> {
            self.check(address, out.len(), Access::Read)?;
            let start = address as usize;
            out.copy_from_slice(&self.data[start..start + out.len()]);
            self.reads += 1;
            Ok(())
        }

        fn write(&mut self, address: u64, data: &[u8]) -> DmaResult<()> {
            self.check(address, data.len(), Access::Write)?;
            let start = address as usize;
            self.data[start..start + data.len()].copy_from_slice(data);
            self.writes += 1;
            Ok(())
        }

        fn kind(&self, _: u64) -> DmaResult<Kind> {
            Ok(Kind::Pitch)
        }

        fn timestamp(&mut self) -> u64 {
            self.timestamps += 1;
            0x1122_3344_5566_7788
        }

        fn advance_sequence(&mut self) {
            self.sequences += 1;
        }
    }

    #[derive(Default)]
    struct Rig {
        state: State,
        mem: Memory,
        points: Syncpoints,
        commands: Vec<Command>,
    }

    impl Rig {
        fn write(&mut self, offset: u32, value: u32) -> Result<()> {
            let commands = &mut self.commands;
            self.state.write(
                offset,
                value,
                &mut self.mem,
                &mut self.points,
                &mut |command| {
                    commands.push(command);
                    Ok(())
                },
            )
        }

        fn drain(&mut self) -> Result<()> {
            let commands = &mut self.commands;
            self.state.create_pending_syncs(&mut |command| {
                commands.push(command);
                Ok(())
            })
        }
    }

    #[test]
    fn release_and_persistent_registers() -> Result<()> {
        let mut r = Rig::default();
        r.mem.data.fill(0xaa);
        r.write(SEMAPHORE_B, 8)?;
        r.write(SEMAPHORE_C, 0x89ab_cdef)?;
        r.write(SEMAPHORE_D, RELEASE)?;

        assert_eq!(
            &r.mem.data[8..24],
            &[
                0xef, 0xcd, 0xab, 0x89, 0, 0, 0, 0, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
            ]
        );
        assert_eq!(r.mem.data[7], 0xaa);
        assert_eq!(r.mem.data[24], 0xaa);

        r.write(SEMAPHORE_C, 42)?;
        r.write(SEMAPHORE_D, RELEASE | FOUR_BYTES)?;
        assert_eq!(&r.mem.data[8..12], &[42, 0, 0, 0]);
        assert_eq!(r.state.read(SEMAPHORE_B)?, 8);
        assert_eq!(r.mem.timestamps, 1);
        assert_eq!(r.mem.writes, 4);
        assert_eq!(r.mem.sequences, 0);
        Ok(())
    }

    #[test]
    fn reduction_vectors() -> Result<()> {
        let max = u32::MAX;
        for (old, payload, op, unsigned, expected) in [
            (max, 3, 0, false, max),
            (max, 3, 0, true, 3),
            (max, 3, 1, false, 3),
            (max, 3, 1, true, max),
            (0x5a, 0x3c, 2, false, 0x66),
            (0x5a, 0x3c, 3, false, 0x18),
            (0x5a, 0x3c, 4, false, 0x7e),
            (max, 2, 5, false, 1),
            (4, 5, 6, false, 5),
            (5, 5, 6, false, 0),
            (7, 5, 6, false, 0),
            (5, 5, 7, false, 4),
            (0, 5, 7, false, 5),
            (6, 5, 7, false, 5),
        ] {
            assert_eq!(reduce(old, payload, op, unsigned)?, expected);
        }

        let mut r = Rig::default();
        r.mem.data[..4].copy_from_slice(&max.to_le_bytes());
        r.write(SEMAPHORE_C, 2)?;
        r.write(SEMAPHORE_D, REDUCTION | FOUR_BYTES | (5 << 27))?;
        assert_eq!(&r.mem.data[..4], &[1, 0, 0, 0]);
        assert_eq!((r.mem.reads, r.mem.writes), (1, 1));
        Ok(())
    }

    #[test]
    fn acquire_blocks_without_publishing() -> Result<()> {
        let mut r = Rig::default();
        r.mem.data[0] = 6;
        r.mem.deny_write = true;
        r.write(SEMAPHORE_C, 7)?;

        assert!(matches!(
            r.write(SEMAPHORE_D, ACQUIRE),
            Err(Error::WouldBlock(Wait::Semaphore {
                observed: 6,
                payload: 7,
                ..
            }))
        ));
        assert_eq!(r.state.read(SEMAPHORE_D)?, 0);

        r.mem.data[0] = 7;
        r.write(SEMAPHORE_D, ACQUIRE)?;
        r.write(SEMAPHORE_C, 6)?;
        r.write(SEMAPHORE_D, ACQ_GEQ)?;
        r.write(SEMAPHORE_C, 4)?;
        r.write(SEMAPHORE_D, ACQ_AND)?;
        r.write(SEMAPHORE_C, 8)?;
        assert!(matches!(
            r.write(SEMAPHORE_D, ACQ_AND),
            Err(Error::WouldBlock(_))
        ));
        assert_eq!((r.mem.writes, r.mem.timestamps), (0, 0));
        Ok(())
    }

    #[test]
    fn syncpoint_wait_increment_and_wrap() -> Result<()> {
        let mut r = Rig::default();
        r.write(SYNCPOINT_A, 1)?;
        assert!(matches!(
            r.write(SYNCPOINT_B, 3 << 8),
            Err(Error::WouldBlock(Wait::Syncpoint {
                id: 3,
                threshold: 1,
                observed: 0,
            }))
        ));
        assert_eq!(r.mem.sequences, 0);

        r.write(SYNCPOINT_B, (3 << 8) | 1)?;
        r.write(SYNCPOINT_B, 3 << 8)?;
        assert_eq!(r.points.value(3)?, 1);
        assert_eq!(r.mem.sequences, 2);
        assert_eq!(
            r.commands,
            [
                Command::RefreshModifiedTextures,
                Command::CreateHostSyncIfNeeded(HostSync::StrictSyncpoint),
            ]
        );

        r.points.values[3] = u32::MAX;
        assert_eq!(r.points.increment(3)?, 0);
        assert!(r.points.reached(3, u32::MAX)?);
        assert!(!r.points.gpu_reached(3, u32::MAX)?);
        assert!(!cpu_reached(u32::MAX, 0)?);
        assert!(matches!(
            cpu_reached(0, 0x8000_0000),
            Err(Error::AmbiguousFence { .. })
        ));
        assert_eq!(r.points.value(192), Err(Error::Syncpoint(192)));
        Ok(())
    }

    #[test]
    fn barriers_and_coalesced_pending_sync() -> Result<()> {
        let mut r = Rig::default();
        r.write(WAIT_FOR_IDLE, 0)?;
        r.write(WAIT_FOR_IDLE, 0)?;
        r.write(SET_REFERENCE, 123)?;
        assert!(r.state.has_pending_sync());
        r.drain()?;
        r.drain()?;
        assert!(!r.state.has_pending_sync());
        assert_eq!(r.state.read(SET_REFERENCE)?, 123);
        assert_eq!(
            r.commands,
            [
                Command::PerformDeferredDraws,
                Command::Barrier,
                Command::PerformDeferredDraws,
                Command::Barrier,
                Command::CommandBufferBarrier,
                Command::CreateHostSyncIfNeeded(HostSync::Strict),
                Command::CreateHostSyncIfNeeded(HostSync::None),
            ]
        );
        Ok(())
    }

    #[test]
    fn malformed_actions_have_no_external_effects() -> Result<()> {
        let mut r = Rig::default();
        for (offset, value) in [
            (3, 0),
            (REGISTER_BYTES, 0),
            (0x114, 0),
            (SEMAPHORE_A, 256),
            (SEMAPHORE_B, 3),
            (SEMAPHORE_D, 3),
            (SEMAPHORE_D, RELEASE | (1 << 6)),
            (SEMAPHORE_D, REDUCTION | (8 << 27)),
            (SEMAPHORE_D, RELEASE | ACQUIRE_SWITCH),
            (SYNCPOINT_B, (192 << 8) | 1),
            (SYNCPOINT_B, 2),
            (MEM_OP_D, 31 << 27),
        ] {
            assert!(r.write(offset, value).is_err());
        }

        r.write(SEMAPHORE_A, 0xff)?;
        r.write(SEMAPHORE_B, 0xffff_fffc)?;
        assert_eq!(r.write(SEMAPHORE_D, RELEASE), Err(Error::Address));

        r.write(SEMAPHORE_A, 0)?;
        r.write(SEMAPHORE_B, 24)?;
        assert!(matches!(
            r.write(SEMAPHORE_D, RELEASE),
            Err(Error::Memory(_))
        ));

        r.write(SEMAPHORE_B, 0)?;
        r.mem.deny_write = true;
        assert!(matches!(
            r.write(SEMAPHORE_D, REDUCTION),
            Err(Error::Memory(_))
        ));

        assert_eq!(r.mem.data, [0; 32]);
        assert_eq!((r.mem.reads, r.mem.writes, r.mem.timestamps), (0, 0, 0));
        assert_eq!(r.mem.sequences, 0);
        assert!(r.commands.is_empty());
        Ok(())
    }
}
