//! Scheduler adapter for KAddressArbiter. Guest waits never block a host thread.
use super::*;
use ryubing_arbiter::{self as arb, KernelResult, Resolution, Timeout};
use ryubing_cpu::Memory;

fn result(result: KernelResult) -> u64 {
    let code = match result {
        KernelResult::Success => return 0,
        KernelResult::ThreadTerminating => 59,
        KernelResult::InvalidMemState => 106,
        KernelResult::InvalidHandle => 114,
        KernelResult::TimedOut => 117,
        KernelResult::Cancelled => 118,
        KernelResult::InvalidState => 125,
    };
    (code << 9) | 1
}

fn deadline(now: u64, value: u64) -> Timeout {
    match value as i64 {
        0 => Timeout::Immediate,
        negative if negative < 0 => Timeout::Infinite,
        _ => {
            // KTimeManager.DefaultTimeIncrementNanoseconds is two guest ticks.
            let padded = u128::from(value) + 2_000_000_000 / u128::from(COUNTER_HZ);
            let ticks = (padded * u128::from(COUNTER_HZ)).div_ceil(1_000_000_000);
            Timeout::At(now.saturating_add(ticks as u64))
        }
    }
}

impl arb::GuestMemory for AddressSpace {
    fn read_u32(&self, address: u64) -> Option<u32> {
        self.bytes::<4>(address).ok().map(u32::from_le_bytes)
    }
    fn writable_u32(&self, address: u64) -> bool {
        address.is_multiple_of(4) && self.check(address, 4, Permissions::ReadWrite).is_ok()
    }
    fn write_checked(&mut self, writes: &[arb::Write]) -> bool {
        // Resolve every permission and possible page-limit fault first.
        if writes.iter().any(|w| !self.writable_u32(w.address))
            || writes
                .iter()
                .any(|w| self.reserve_output(w.address, 4).is_err())
        {
            return false;
        }
        writes
            .iter()
            .all(|w| self.write(w.address, &w.value.to_le_bytes()).is_ok())
    }
}

impl Process {
    pub(super) fn effective_priority(&self, id: usize) -> u8 {
        self.arbiter
            .priority(id)
            .unwrap_or(self.threads[id].priority)
    }
    pub(super) fn update_priority(&mut self, id: usize, priority: u8) -> bool {
        if self.arbiter.set_priority(id, priority).is_err() {
            return false;
        }
        self.threads[id].priority = priority;
        true
    }
    pub(super) fn deliver_completions(&mut self) {
        for event in self.arbiter.drain_completions() {
            let thread = &mut self.threads[event.slot];
            if thread.life == Life::Arbitration {
                thread.cpu.x[0] = result(event.result);
                thread.life = Life::Ready;
            }
        }
    }
    pub(super) fn arbitrate(&mut self, id: usize, svc: u16) -> u64 {
        const INVALID_ENUM: u64 = (120 << 9) | 1;
        const INVALID_ADDRESS: u64 = (102 << 9) | 1;
        let x = &self.threads[id].cpu.x;
        let address = x[usize::from(svc == 0x1a)];
        if !address.is_multiple_of(4) {
            return INVALID_ADDRESS;
        }
        let resolve = |h: u32| match self.objects.get(h) {
            Some(Object::Thread(slot)) if self.threads[*slot].life != Life::Dead => {
                Resolution::Thread(*slot)
            }
            _ => Resolution::Invalid,
        };
        if matches!(svc, 0x1a | 0x1c) && resolve(x[2] as u32) != Resolution::Thread(id) {
            return result(KernelResult::InvalidHandle);
        }
        let operation = match svc {
            0x1a => self.arbiter.arbitrate_lock(
                &self.memory,
                id,
                x[0] as u32,
                x[1],
                x[2] as u32,
                resolve,
            ),
            0x1b => self.arbiter.arbitrate_unlock(&mut self.memory, id, x[0]),
            0x1c => self.arbiter.wait_process_wide_key_atomic(
                &mut self.memory,
                id,
                x[0],
                x[1],
                x[2] as u32,
                deadline(self.counter, x[3]),
            ),
            0x1d => self
                .arbiter
                .signal_process_wide_key(&mut self.memory, x[0], x[1] as i32, resolve)
                .map(|_| arb::Outcome::Complete(KernelResult::Success)),
            0x34 => {
                let Ok(kind) = arb::ArbitrationType::try_from(x[1] as u32) else {
                    return INVALID_ENUM;
                };
                self.arbiter.wait_for_address(
                    &mut self.memory,
                    id,
                    x[0],
                    kind,
                    x[2] as i32,
                    deadline(self.counter, x[3]),
                )
            }
            0x35 => {
                let Ok(kind) = arb::SignalType::try_from(x[1] as u32) else {
                    return INVALID_ENUM;
                };
                self.arbiter.signal_to_address(
                    &mut self.memory,
                    x[0],
                    kind,
                    x[2] as i32,
                    x[3] as i32,
                )
            }
            _ => return INVALID_ENUM,
        };
        let code = match operation {
            Ok(arb::Outcome::Complete(r)) => result(r),
            Ok(arb::Outcome::Blocked) => {
                self.threads[id].life = Life::Arbitration;
                0
            }
            Err(arb::Error::KeyMemory(_) | arb::Error::ReacquireMemory(_)) => {
                result(KernelResult::InvalidMemState)
            }
            Err(arb::Error::InvalidMutexHandle | arb::Error::InvalidResolution) => {
                result(KernelResult::InvalidHandle)
            }
            Err(_) => result(KernelResult::InvalidState),
        };
        self.deliver_completions();
        code
    }
}
