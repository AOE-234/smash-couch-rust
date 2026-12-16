//! AArch64 SVC register conventions from Syscall.cs and ISyscallApi.
//! Only a bounded subset is implemented. Unsupported calls stop the process.
mod threads;
use crate::{
    ALIAS_REGION, ALIAS_REGION_SIZE, COUNTER_HZ, EXCEPTION_CONTEXT, Error, HEAP, HEAP_SIZE, Life,
    MEMORY_BUDGET, Object, Process, Result, STACK_REGION, STACK_REGION_SIZE, STACK_TOP, Thread,
    handles::{CURRENT_PROCESS, CURRENT_THREAD},
    memory::{Fault, LIMIT, PAGE, PERMISSION_LOCKED, Permissions, State, UNCACHED},
    service::Service,
};
use ryubing_cpu::Memory;
use std::{cell::Cell, rc::Rc};

const fn kernel(description: u64) -> u64 {
    1 | (description << 9)
}
const INVALID_SIZE: u64 = kernel(101);
const INVALID_ADDRESS: u64 = kernel(102);
const OUT_OF_MEMORY: u64 = kernel(104);
const OUT_OF_RESOURCE: u64 = kernel(103);
const INVALID_MEM_RANGE: u64 = kernel(110);
const INVALID_COMBINATION: u64 = kernel(116);
const TABLE_FULL: u64 = kernel(105);
const INVALID_MEMORY: u64 = kernel(106);
const PERMISSION: u64 = kernel(108);
const INVALID_PRIORITY: u64 = kernel(112);
const INVALID_CORE: u64 = kernel(113);
const INVALID_HANDLE: u64 = kernel(114);
const TIMEOUT: u64 = kernel(117);
const CANCELLED: u64 = kernel(118);
const INVALID_ENUM: u64 = kernel(120);
const NOT_FOUND: u64 = kernel(121);
const INVALID_THREAD: u64 = kernel(122);
const INVALID_STATE: u64 = kernel(125);
const OVER_LIMIT: u64 = kernel(132);

fn memory_result(result: std::result::Result<(), Fault>) -> u64 {
    match result {
        Ok(()) => 0,
        Err(Fault::Capacity) => OUT_OF_RESOURCE,
        Err(_) => INVALID_MEMORY,
    }
}

fn thread_index(this: &Process, current: usize, h: u32) -> Option<usize> {
    if h == CURRENT_THREAD {
        return Some(current);
    }
    if let Some(Object::Thread(t)) = this.objects.get(h) {
        Some(*t)
    } else {
        None
    }
}
fn ticks(nanos: u64) -> u64 {
    ((nanos as u128 * COUNTER_HZ as u128).div_ceil(1_000_000_000)) as u64
}
fn ready(thread: &Thread) -> bool {
    thread.life == Life::Dead
}

impl Process {
    fn signaled_index(&self, objects: &[Object]) -> Option<u64> {
        objects
            .iter()
            .position(|object| match object {
                Object::Event {
                    flag,
                    writable: false,
                } => flag.get(),
                Object::Signal(source) => self.services.signaled(source),
                Object::Thread(thread) => ready(&self.threads[*thread]),
                _ => false,
            })
            .map(|pos| pos as u64)
    }

    pub(super) fn poll_waits(&mut self) {
        for id in 0..self.threads.len() {
            let Life::Waiting(until) = self.threads[id].life else {
                continue;
            };
            let fired = if until == u64::MAX || self.counter < until {
                self.signaled_index(&self.threads[id].waits)
            } else {
                None
            };
            let thread = &mut self.threads[id];
            if fired.is_none() && self.counter < until {
                continue;
            }
            thread.cpu.x[0] = if fired.is_some() { 0 } else { TIMEOUT };
            thread.cpu.x[1] = fired.unwrap_or(u32::MAX as u64);
            thread.waits.clear();
            thread.life = Life::Ready;
        }
    }

    fn wait_sync(&mut self, id: usize, addr: u64, count: u64, timeout: i64) -> (u64, u64) {
        let error = |code| (code, u64::from(u32::MAX));
        if count > 64 {
            return error(INVALID_SIZE);
        }
        let mut objects = Vec::with_capacity(count as usize);
        for n in 0..count {
            let Some(p) = addr.checked_add(n * 4) else {
                return error(INVALID_ADDRESS);
            };
            let Ok(raw) = self.memory.bytes::<4>(p) else {
                return error(INVALID_ADDRESS);
            };
            let Some(object) = self.objects.get(u32::from_le_bytes(raw)) else {
                return error(INVALID_HANDLE);
            };
            if !matches!(
                object,
                Object::Event {
                    writable: false,
                    ..
                } | Object::Signal(_)
                    | Object::Thread(_)
            ) {
                return error(INVALID_HANDLE);
            }
            objects.push(object.clone());
        }
        if let Some(n) = self.signaled_index(&objects) {
            return (0, n);
        }
        if timeout == 0 {
            return error(TIMEOUT);
        }
        let thread = &mut self.threads[id];
        if std::mem::take(&mut thread.cancel_pending) {
            return error(CANCELLED);
        }
        thread.waits = objects;
        thread.life = Life::Waiting(if timeout < 0 {
            u64::MAX
        } else {
            self.counter.saturating_add(ticks(timeout as u64))
        });
        // Until wakeup the guest cannot observe the provisional result.
        (0, 0)
    }

    fn sync_request(&mut self, h: u32, addr: u64, size: usize) -> Result<u64> {
        if !matches!(
            self.objects.get(h),
            Some(Object::Channel(_) | Object::Domain(_))
        ) {
            return Ok(INVALID_HANDLE);
        }
        if size == 0 || size > 0x10000 {
            return Ok(INVALID_SIZE);
        }
        if self
            .memory
            .check(addr, size, Permissions::ReadWrite)
            .is_err()
        {
            return Ok(INVALID_MEMORY);
        }
        let mut buf = vec![0; size];
        self.memory.read(addr, &mut buf)?;
        self.memory.reserve_output(addr, size)?;
        let reply = self.services.route(
            &mut self.objects,
            &mut self.memory,
            h,
            addr,
            &buf,
            self.counter,
        );
        self.services
            .release_audio(&self.objects, &mut self.memory)?;
        self.memory.write(addr, &reply?)?;
        self.exited |= self.services.applet.host.exit;
        Ok(0)
    }
    fn overlaps_transfer(&self, start: u64, size: u64) -> bool {
        let Some(end) = start.checked_add(size) else {
            return true;
        };
        self.services.audio_pins(start,size) || self.objects.values().any(|obj|matches!(obj,Object::Transfer{start:a,size:n} if *a<end && start<a.saturating_add(*n)))
    }
    fn transfer(&mut self, start: u64, size: u64, permission: u64) -> (u64, u64) {
        if !start.is_multiple_of(PAGE) {
            return (INVALID_ADDRESS, 0);
        }
        if size == 0 || !size.is_multiple_of(PAGE) {
            return (INVALID_SIZE, 0);
        }
        let perm = match permission {
            0 => Permissions::None,
            1 => Permissions::Read,
            3 => Permissions::ReadWrite,
            _ => return (PERMISSION, 0),
        };
        let block = self.memory.query(start);
        if block.state != State::Heap
            || block.permissions != Permissions::ReadWrite
            || start
                .checked_add(size)
                .is_none_or(|end| end > block.start + block.size)
            || self.overlaps_transfer(start, size)
            || self.services.video.pins(start, size)
        {
            return (INVALID_MEMORY, 0);
        }
        let Some(id) = self.objects.insert(Object::Transfer { start, size }) else {
            return (TABLE_FULL, 0);
        };
        if self.memory.protect(start, size, perm).is_err() {
            self.objects.close(id);
            return (INVALID_MEMORY, 0);
        }
        (0, id as u64)
    }
    fn change_pages(&mut self, address: u64, size: u64, setting: u64, value: Option<u64>) -> u64 {
        if !address.is_multiple_of(PAGE) {
            return INVALID_ADDRESS;
        }
        if size == 0 || !size.is_multiple_of(PAGE) {
            return INVALID_SIZE;
        }
        if address.checked_add(size).is_none_or(|end| end > LIMIT) {
            return INVALID_MEMORY;
        }
        if let Some(value) = value {
            let mask = setting as u8;
            let attr = value as u8;
            if mask & !(UNCACHED | PERMISSION_LOCKED) != 0
                || attr & !mask != 0
                || (mask ^ attr) & PERMISSION_LOCKED != 0
            {
                return INVALID_COMBINATION;
            }
            if self.overlaps_transfer(address, size) {
                return INVALID_MEMORY;
            }
            memory_result(self.memory.set_attributes(address, size, mask, attr))
        } else {
            let permission = match setting {
                0 => Permissions::None,
                1 => Permissions::Read,
                3 => Permissions::ReadWrite,
                _ => return PERMISSION,
            };
            if self.overlaps_transfer(address, size)
                || (permission != Permissions::ReadWrite && self.services.video.pins(address, size))
            {
                return INVALID_MEMORY;
            }
            memory_result(self.memory.protect(address, size, permission))
        }
    }

    fn stack_pages(&mut self, dst: u64, src: u64, size: u64, restore: bool) -> u64 {
        if !(dst | src).is_multiple_of(PAGE) {
            return INVALID_ADDRESS;
        }
        if size == 0 || !size.is_multiple_of(PAGE) {
            return INVALID_SIZE;
        }
        let Some(end) = dst.checked_add(size) else {
            return INVALID_MEMORY;
        };
        if src.checked_add(size).is_none_or(|n| n > LIMIT) {
            return INVALID_MEMORY;
        }
        if dst < STACK_REGION || end > STACK_TOP {
            return INVALID_MEM_RANGE;
        }
        if self.overlaps_transfer(src, size)
            || self.services.video.pins(src, size)
            || self.overlaps_transfer(dst, size)
            || self.services.video.pins(dst, size)
        {
            return INVALID_MEMORY;
        }
        if restore {
            memory_result(self.memory.give_back(dst, src, size))
        } else {
            memory_result(self.memory.lend(dst, src, size))
        }
    }

    fn physical_pages(&mut self, address: u64, size: u64, release: bool) -> u64 {
        if !address.is_multiple_of(PAGE) {
            return INVALID_ADDRESS;
        }
        if size == 0 || !size.is_multiple_of(PAGE) {
            return INVALID_SIZE;
        }
        let Some(end) = address.checked_add(size) else {
            return INVALID_MEM_RANGE;
        };
        if self.system_resource == 0 {
            return INVALID_STATE;
        }
        if address < ALIAS_REGION || end > ALIAS_REGION + ALIAS_REGION_SIZE {
            return INVALID_MEM_RANGE;
        }
        if release
            && (self.overlaps_transfer(address, size) || self.services.video.pins(address, size))
        {
            return INVALID_MEMORY;
        }
        let budget = if release {
            self.physical_memory
        } else {
            MEMORY_BUDGET - self.committed()
        };
        match self.memory.physical(address, size, release, budget) {
            Ok(n) => {
                if release {
                    self.physical_memory -= n;
                } else {
                    self.physical_memory += n;
                }
                0
            }
            Err(Fault::Budget) if !release => OVER_LIMIT,
            Err(e) => memory_result(Err(e)),
        }
    }

    /// Syscall.GetInfo and KProcess.GetMemoryUsage. Keep the four
    /// per-process words stable across requests and out of public logs.
    fn process_info(&self, kind: u32, handle: u32, sub_id: u64) -> std::result::Result<u64, u64> {
        if matches!(kind, 8 | 11) {
            if handle != 0 {
                return Err(INVALID_HANDLE);
            }
            if kind == 8 && sub_id == 0 {
                return Ok(0);
            }
            if kind == 11 && sub_id < 4 {
                return Ok(self.entropy[sub_id as usize]);
            }
            return Err(INVALID_COMBINATION);
        }
        if !matches!(kind,0..=7|12..=18|20..=24|28) {
            return Err(INVALID_ENUM);
        }
        if sub_id != 0 {
            return Err(INVALID_COMBINATION);
        }
        if handle != CURRENT_PROCESS {
            return Err(INVALID_HANDLE);
        }
        Ok(match kind {
            0 => 0xf,
            1 => u64::MAX,
            2 => ALIAS_REGION,
            3 => ALIAS_REGION_SIZE,
            4 => HEAP,
            5 => HEAP_SIZE,
            6 => MEMORY_BUDGET,
            7 => self.committed(),
            12 => 0x800_0000,
            13 => LIMIT - 0x800_0000,
            14 => STACK_REGION,
            15 => STACK_REGION_SIZE,
            16 => self.system_resource,
            17 => self.memory.metadata_bytes().min(self.system_resource),
            18 => self.title_id,
            20 => EXCEPTION_CONTEXT,
            21 => MEMORY_BUDGET - self.system_resource,
            22 => self.committed() - self.system_resource,
            23 => 1,
            24 => self.available_threads() as u64,
            28 => 0,
            _ => return Err(INVALID_ENUM),
        })
    }

    pub(super) fn supervise(&mut self, i: usize, svc: u16) -> Result<()> {
        let x = self.threads[i].cpu.x;
        let mut value = 0;
        let mut second = 0;
        let status = match svc {
            1 => {
                if x[1] & 0xffff_fffe_001f_ffff != 0 {
                    INVALID_SIZE
                } else if x[1] < self.heap_size
                    && (self.overlaps_transfer(HEAP + x[1], self.heap_size - x[1])
                        || self.services.video.pins(HEAP + x[1], self.heap_size - x[1]))
                {
                    INVALID_MEMORY
                } else if x[1] > HEAP_SIZE {
                    OUT_OF_MEMORY
                } else if x[1].saturating_sub(self.heap_size) > MEMORY_BUDGET - self.committed() {
                    OVER_LIMIT
                } else if let Err(e) = self.memory.resize_heap(HEAP, self.heap_size, x[1]) {
                    memory_result(Err(e))
                } else {
                    self.heap_size = x[1];
                    value = HEAP;
                    0
                }
            }
            2 => self.change_pages(x[0], x[1], x[2], None),
            3 => self.change_pages(x[0], x[1], x[2], Some(x[3])),
            4 | 5 => self.stack_pages(x[0], x[1], x[2], svc == 5),
            6 => {
                let block = self.memory.query(x[2]);
                if self.memory.write(x[0], &block.info()).is_err() {
                    INVALID_ADDRESS
                } else {
                    0
                }
            }
            7 => {
                self.exited = true;
                return Ok(());
            }
            8 => {
                let chosen = match x[5] as i32 {
                    -2 => i32::from(self.default_core),
                    value => value,
                };
                if !(0..4).contains(&chosen) {
                    INVALID_CORE
                } else if x[4] as u32 >= 64 {
                    INVALID_PRIORITY
                } else {
                    match self.create_thread(x[1], x[2], x[3], x[4] as u8, chosen as u8) {
                        Ok(handle) => {
                            value = handle as u64;
                            0
                        }
                        Err(Error::Resource) => TABLE_FULL,
                        _ => INVALID_ADDRESS,
                    }
                }
            }
            9 => match thread_index(self, i, x[0] as u32) {
                Some(t) if self.threads[t].life == Life::New => {
                    self.threads[t].life = Life::Ready;
                    0
                }
                Some(_) => INVALID_STATE,
                None => INVALID_HANDLE,
            },
            0xa => {
                self.retire_thread(i)?;
                return Ok(());
            }
            0xb => {
                if x[0] as i64 > 0 {
                    self.threads[i].life = Life::Sleep(self.counter.saturating_add(ticks(x[0])))
                }
                0
            }
            0xc => match thread_index(self, i, x[1] as u32) {
                Some(t) => {
                    value = self.effective_priority(t) as u64;
                    0
                }
                None => INVALID_HANDLE,
            },
            0xd => match thread_index(self, i, x[0] as u32) {
                Some(t) if x[1] < 64 => {
                    if self.update_priority(t, x[1] as u8) {
                        0
                    } else {
                        INVALID_STATE
                    }
                }
                Some(_) => INVALID_ENUM,
                None => INVALID_HANDLE,
            },
            0xe => match thread_index(self, i, x[2] as u32) {
                Some(t) => {
                    value = self.threads[t].preferred as u64;
                    second = self.threads[t].affinity;
                    0
                }
                None => INVALID_HANDLE,
            },
            0xf => self.assign_cores(i, x[0] as u32, x[1] as i32, x[2]),
            0x10 => self.threads[i].core as u64,
            0x11 | 0x12 | 0x17 => match self.objects.get(x[0] as u32) {
                Some(Object::Event { flag, writable }) if svc != 0x11 || *writable => {
                    if svc == 0x17 && !flag.get() {
                        INVALID_STATE
                    } else {
                        flag.set(svc == 0x11);
                        0
                    }
                }
                Some(Object::Signal(signal)) if svc != 0x11 => {
                    if svc == 0x17 && !self.services.signaled(signal) {
                        INVALID_STATE
                    } else {
                        self.services.clear(signal);
                        0
                    }
                }
                _ => INVALID_HANDLE,
            },
            0x13 | 0x14 => {
                let shared = match self.objects.get(x[0] as u32) {
                    Some(Object::HidMemory) => {
                        Some((self.services.hid.as_slice(), &mut self.services.mappings))
                    }
                    Some(Object::TimeMemory) => Some((
                        self.services.clock.shared_memory(),
                        &mut self.services.time_pages,
                    )),
                    _ => None,
                };
                if let Some((image, maps)) = shared {
                    if x[2] != image.len() as u64 {
                        INVALID_SIZE
                    } else if svc == 0x14 {
                        if maps.contains(&x[1])
                            && self.memory.unmap(x[1], x[2], State::Shared).is_ok()
                        {
                            maps.retain(|p| *p != x[1]);
                            if maps.is_empty()
                                && matches!(self.objects.get(x[0] as u32), Some(Object::HidMemory))
                            {
                                self.touch(ryubing_hid::TouchEvent::End(None))?;
                            }
                            0
                        } else {
                            INVALID_MEMORY
                        }
                    } else if x[3] != 1 {
                        PERMISSION
                    } else if maps.len() >= 16 {
                        OUT_OF_MEMORY
                    } else if self
                        .memory
                        .map_image(x[1], image, x[2], State::Shared, Permissions::Read)
                        .is_ok()
                    {
                        maps.push(x[1]);
                        0
                    } else {
                        INVALID_MEMORY
                    }
                } else {
                    INVALID_HANDLE
                }
            }
            0x15 => {
                let (result, h) = self.transfer(x[1], x[2], x[3]);
                value = h;
                result
            }
            0x16 => {
                if let Some(Object::Transfer { start, size }) = self.objects.get(x[0] as u32)
                    && !self.services.audio_pins(*start, *size)
                {
                    self.memory.protect(*start, *size, Permissions::ReadWrite)?;
                }
                let abandoned = match self.objects.get(x[0] as u32) {
                    Some(Object::Thread(t)) if self.threads[*t].life == Life::New => Some(*t),
                    _ => None,
                };
                if self.services.close(&mut self.objects, x[0] as u32) {
                    self.services
                        .release_audio(&self.objects, &mut self.memory)?;
                    if let Some(t) = abandoned
                        && !self
                            .objects
                            .values()
                            .any(|o| matches!(o,Object::Thread(n) if *n==t))
                    {
                        self.retire_thread(t)?;
                    }
                    0
                } else {
                    INVALID_HANDLE
                }
            }
            0x18 => {
                let (result, index) = self.wait_sync(i, x[1], x[2], x[3] as i64);
                value = index;
                result
            }
            0x19 => match thread_index(self, i, x[0] as u32) {
                Some(id) => {
                    let t = &mut self.threads[id];
                    if matches!(t.life, Life::Waiting(_)) {
                        t.waits.clear();
                        t.life = Life::Ready;
                        t.cpu.x[0] = CANCELLED;
                        t.cpu.x[1] = u32::MAX as u64;
                    } else {
                        t.cancel_pending = true
                    }
                    0
                }
                None => INVALID_HANDLE,
            },
            0x1a..=0x1d | 0x34 | 0x35 => self.arbitrate(i, svc),
            0x1e => self.counter,
            0x1f => match self.memory.string(x[1], 12) {
                Ok(name) if name == "sm:" => {
                    match self.objects.insert(Object::Channel(Service::Manager)) {
                        Some(id) => {
                            value = id as u64;
                            0
                        }
                        None => TABLE_FULL,
                    }
                }
                Ok(_) => NOT_FOUND,
                Err(_) => INVALID_ADDRESS,
            },
            0x21 => self.sync_request(x[0] as u32, self.threads[i].tls, 0x100)?,
            0x22 => self.sync_request(x[2] as u32, x[0], x[1] as usize)?,
            0x24 => {
                if x[1] as u32 == CURRENT_PROCESS || thread_index(self, i, x[1] as u32).is_some() {
                    value = crate::PROCESS_ID;
                    0
                } else {
                    INVALID_HANDLE
                }
            }
            0x25 => match thread_index(self, i, x[1] as u32) {
                Some(t) => {
                    value = self.threads[t].id;
                    0
                }
                None => INVALID_HANDLE,
            },
            0x26 => return Err(Error::Break(self.threads[i].cpu.pc.wrapping_sub(4))),
            0x27 => {
                // Debug output is optional. Never copy user content to host logs.
                if x[1] > 0x10000 {
                    INVALID_SIZE
                } else if self
                    .memory
                    .check(x[0], x[1] as usize, Permissions::Read)
                    .is_err()
                {
                    INVALID_ADDRESS
                } else {
                    0
                }
            }
            0x29 => match self.process_info(x[1] as u32, x[2] as u32, x[3]) {
                Ok(info) => {
                    value = info;
                    0
                }
                Err(code) => code,
            },
            0x2c | 0x2d => self.physical_pages(x[0], x[1], svc == 0x2d),
            0x32 => self.set_activity(i, x[0] as u32, x[1] & 1 != 0),
            0x33 => self.read_thread_context(i, x[1] as u32, x[0]),
            0x45 => {
                let flag = Rc::new(Cell::new(false));
                match self.objects.insert(Object::Event {
                    flag: flag.clone(),
                    writable: true,
                }) {
                    None => TABLE_FULL,
                    Some(w) => match self.objects.insert(Object::Event {
                        flag,
                        writable: false,
                    }) {
                        Some(r) => {
                            value = w as u64;
                            second = r as u64;
                            0
                        }
                        None => {
                            self.objects.close(w);
                            TABLE_FULL
                        }
                    },
                }
            }
            _ => return Err(Error::Syscall(svc)),
        };
        let cpu = &mut self.threads[i].cpu;
        // SyscallGenerator.GenerateMethod64 clears every unused return
        // register through X7. In particular a void SleepThread call must
        // not leave its duration in X0. Arguments have all been consumed.
        cpu.x[..8].fill(0);
        cpu.x[0] = status;
        if matches!(
            svc,
            1 | 6 | 8 | 0xc | 0xe | 0x15 | 0x18 | 0x1f | 0x24 | 0x25 | 0x29 | 0x45
        ) {
            cpu.x[1] = value
        }
        if matches!(svc, 0xe | 0x45) {
            cpu.x[2] = second
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_process() -> Process {
        crate::scheduling::load(&[0xd400_00e1])
    }
    #[test]
    fn limits_are_charged_before_a_physical_page_is_written() {
        let mut p = test_process();
        let at = ALIAS_REGION;
        assert_eq!(p.physical_pages(at, PAGE, false), INVALID_STATE);
        p.system_resource = 2 * PAGE;
        assert_eq!(p.physical_pages(at - 1, PAGE, false), INVALID_ADDRESS);
        assert_eq!(p.physical_pages(at, 0, false), INVALID_SIZE);
        assert_eq!(p.physical_pages(at - PAGE, PAGE, false), INVALID_MEM_RANGE);
        assert_eq!(
            p.physical_pages(at + ALIAS_REGION_SIZE - PAGE, 2 * PAGE, false),
            INVALID_MEM_RANGE
        );
        let before = p.committed();
        let allocated = p.memory.allocated();
        p.threads[0].cpu.x[..2].copy_from_slice(&[at, 2 * PAGE]);
        p.supervise(0, 0x2c).unwrap();
        assert_eq!(p.threads[0].cpu.x[0], 0);
        assert_eq!(p.physical_pages(at + PAGE, 2 * PAGE, false), 0);
        assert_eq!(p.memory.allocated(), allocated);
        assert_eq!(p.committed(), before + 3 * PAGE);
        assert_eq!(p.process_info(7, CURRENT_PROCESS, 0), Ok(before + 3 * PAGE));
        assert_eq!(p.process_info(22, CURRENT_PROCESS, 0), Ok(before + PAGE));
        assert_eq!(p.physical_pages(at, MEMORY_BUDGET, false), OVER_LIMIT);
        assert_eq!(p.committed(), before + 3 * PAGE);
        p.threads[0].cpu.x[..2].copy_from_slice(&[at, 3 * PAGE]);
        p.supervise(0, 0x2d).unwrap();
        assert_eq!(p.threads[0].cpu.x[0], 0);
        assert_eq!(p.committed(), before);
        p.threads[0].cpu.x[1] = MEMORY_BUDGET;
        p.supervise(0, 1).unwrap();
        assert_eq!(p.threads[0].cpu.x[0], OVER_LIMIT);
        assert_eq!(p.heap_size, 0);
    }
    #[test]
    fn context_and_per_process_info_obey_handle_and_selector_rules() {
        let p = test_process();
        assert_eq!(p.process_info(0, 0, 0), Err(INVALID_HANDLE));
        assert_eq!(
            p.process_info(14, CURRENT_PROCESS, 1),
            Err(INVALID_COMBINATION)
        );
        assert_eq!(p.process_info(0xf1, CURRENT_PROCESS, 0), Err(INVALID_ENUM));
        assert_eq!(p.process_info(11, 0, 4), Err(INVALID_COMBINATION));
        assert_eq!(p.process_info(8, CURRENT_PROCESS, 0), Err(INVALID_HANDLE));
        assert_eq!(p.process_info(11, CURRENT_PROCESS, 0), Err(INVALID_HANDLE));
        for i in 0..4 {
            let Ok(word) = p.process_info(11, 0, i) else {
                panic!("missing process word")
            };
            assert!(p.process_info(11, 0, i) == Ok(word));
        }
        let address = p.process_info(20, CURRENT_PROCESS, 0).unwrap();
        assert_eq!(p.memory.query(address).state, State::ThreadLocal);
        assert_ne!(address, p.cpu(0).unwrap().tpidrro_el0);
    }
    #[test]
    fn wrong_permissions_and_invalid_stack_requests_report_kernel_results() {
        let mut p = test_process();
        assert_eq!(p.change_pages(HEAP, 0, 0, None), INVALID_SIZE);
        assert_eq!(p.change_pages(HEAP + 1, PAGE, 0, None), INVALID_ADDRESS);
        assert_eq!(p.change_pages(HEAP, PAGE, 4, None), PERMISSION);
        assert_eq!(p.change_pages(HEAP, PAGE, 8, Some(1)), INVALID_COMBINATION);
        assert_eq!(p.change_pages(HEAP, PAGE, 16, Some(0)), INVALID_COMBINATION);
        assert_eq!(p.stack_pages(HEAP, HEAP, PAGE, false), INVALID_MEM_RANGE);
        assert_eq!(
            p.stack_pages(STACK_REGION + 1, HEAP, PAGE, false),
            INVALID_ADDRESS
        );
        assert_eq!(p.stack_pages(STACK_REGION, HEAP, 1, false), INVALID_SIZE);
        assert_eq!(
            p.stack_pages(STACK_REGION, LIMIT, PAGE, false),
            INVALID_MEMORY
        );
        assert_eq!(
            p.stack_pages(STACK_REGION, HEAP, PAGE, false),
            INVALID_MEMORY
        );
    }
}

#[cfg(test)]
mod return_registers {
    use super::*;
    #[test]
    fn the_guest_receives_only_declared_outputs_through_x7() {
        for (svc, arguments, expected) in [
            (0xb, [7000, 1, 2], [0, 0, 0]),
            (0x10, [8, 9, 10], [0, 0, 0]),
            (0xe, [9, 10, CURRENT_THREAD as u64], [0, 0, 1]),
            (0x25, [9, 0, 11], [INVALID_HANDLE, 0, 0]),
            (0x27, [STACK_TOP - 8, 8, 12], [0, 0, 0]),
        ] {
            let mut p = crate::scheduling::load(&[0xd40000e1]);
            p.threads[0].cpu.x = [0xfedcba98; 31];
            p.threads[0].cpu.x[..3].copy_from_slice(&arguments);
            p.supervise(0, svc).unwrap();
            let output = p.threads[0].cpu.x;
            assert_eq!(output[..3], expected, "svc {svc:x}");
            assert_eq!(output[3..8], [0; 5]);
            assert_eq!(output[8..], [0xfedcba98; 23]);
        }
    }
}
