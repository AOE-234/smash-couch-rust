//! Syscall.{SetThreadCoreMask,SetThreadActivity,GetThreadContext3} and
//! Threading/KThread.cs. The cores here belong to the guest scheduler.
use super::*;
const ALL_CORES: u64 = 15;

impl Process {
    pub(super) fn assign_cores(
        &mut self,
        caller: usize,
        handle: u32,
        mut preferred: i32,
        mut affinity: u64,
    ) -> u64 {
        if preferred == -2 {
            preferred = i32::from(self.default_core);
            affinity = 1 << preferred;
        } else {
            if affinity & !ALL_CORES != 0 {
                return INVALID_CORE;
            }
            if affinity == 0 {
                return INVALID_COMBINATION;
            }
            match preferred {
                -3 | -1 => (),
                0..=3 if affinity & (1 << preferred) == 0 => return INVALID_COMBINATION,
                0..=3 => (),
                _ => return INVALID_CORE,
            }
        }
        let Some(index) = thread_index(self, caller, handle) else {
            return INVALID_HANDLE;
        };
        let thread = &mut self.threads[index];
        if preferred == -3 {
            preferred = thread.preferred;
            // The original shifts by the current preference. A preference
            // of -1 tests bit 63, outside the console's four-core mask.
            if preferred < 0 || affinity & (1 << preferred) == 0 {
                return INVALID_COMBINATION;
            }
        }
        thread.preferred = preferred;
        thread.affinity = affinity;
        if affinity & (1 << thread.core) == 0 {
            thread.core = if preferred < 0 {
                affinity.ilog2() as u8
            } else {
                preferred as u8
            };
            // An exclusive reservation cannot follow a physical core change.
            thread.cpu.vectors.clear_exclusive();
        }
        0
    }

    // Both calls use GetObject<KThread>, which accepts actual table entries
    // only. GetThreadCoreMask, on the other hand, uses GetKThread.
    fn sibling(&self, caller: usize, handle: u32) -> std::result::Result<usize, u64> {
        match self.objects.get(handle) {
            Some(Object::Thread(t)) if *t == caller => Err(INVALID_THREAD),
            Some(Object::Thread(t)) => Ok(*t),
            _ => Err(INVALID_HANDLE),
        }
    }
    pub(super) fn set_activity(&mut self, caller: usize, handle: u32, pause: bool) -> u64 {
        let index = match self.sibling(caller, handle) {
            Ok(i) => i,
            Err(c) => return c,
        };
        let thread = &mut self.threads[index];
        if matches!(thread.life, Life::New | Life::Dead) || pause == thread.paused {
            return INVALID_STATE;
        }
        // Keep the pause flag independent of sleeping or waiting. Completion
        // can still deliver a result without scheduling the paused thread.
        thread.paused = pause;
        if pause {
            thread.cpu.vectors.clear_exclusive();
        }
        0
    }
    pub(super) fn read_thread_context(&mut self, caller: usize, handle: u32, to: u64) -> u64 {
        let index = match self.sibling(caller, handle) {
            Ok(i) => i,
            Err(c) => return c,
        };
        let thread = &self.threads[index];
        if !thread.paused {
            return INVALID_STATE;
        }
        // ThreadContext.cs, 64-bit. Store only guest registers, with zero
        // padding after Pstate. AddressSpace preflights the whole write.
        let cpu = &thread.cpu;
        let mut out = [0u8; 0x320];
        for (chunk, reg) in out[..0xf8].as_chunks_mut::<8>().0.iter_mut().zip(cpu.x) {
            chunk.copy_from_slice(&reg.to_le_bytes());
        }
        out[0xf8..0x100].copy_from_slice(&cpu.sp.to_le_bytes());
        out[0x100..0x108].copy_from_slice(&cpu.pc.to_le_bytes());
        out[0x108..0x10c].copy_from_slice(&(u32::from(cpu.nzcv.bits()) << 28).to_le_bytes());
        for (chunk, v) in out[0x110..0x310]
            .as_chunks_mut::<16>()
            .0
            .iter_mut()
            .zip(cpu.vectors.v)
        {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        out[0x310..0x314].copy_from_slice(&cpu.fpcr.to_le_bytes());
        out[0x314..0x318].copy_from_slice(&cpu.fpsr.to_le_bytes());
        out[0x318..0x320].copy_from_slice(&cpu.tpidrro_el0.to_le_bytes());
        if self.memory.write(to, &out).is_err() {
            INVALID_MEMORY
        } else {
            0
        }
    }
}
