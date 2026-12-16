//! Port of Ryubing's HLE process, memory and service boundary. One host
//! thread schedules guest threads cooperatively. Unimplemented operations
//! stop with an explicit reason instead of returning fabricated game state.
#![forbid(unsafe_code)]
mod arbitration;
pub mod display_sample;
pub mod gpu;
pub mod handles;
pub mod memory;
mod service;
mod supervisor;
use handles::Handles;
use memory::{AddressSpace, Fault, PAGE, Permissions, State, align};
use ryubing_cpu::{Cpu, Outcome};
use ryubing_loader::{Kind, ProcessImage};
use service::{Object, Services};

/// The identity of both active playback sources. Changing either source
/// makes the Mac driver discard queued samples from the prior session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SoundStream {
    direct: Option<(ryubing_audio_out::SessionId, u64)>,
    renderer: Option<u64>,
}

pub const COUNTER_HZ: u64 = 19_200_000;
pub const HID_SIZE: usize = 0x40000;
const CODE: u64 = 0x0850_0000;
const HEAP: u64 = 0x40_0000_0000;
const HEAP_SIZE: u64 = 0x1_8000_0000;
const TLS: u64 = 0x60_0000_0000;
const STACK_TOP: u64 = 0x70_0000_0000;
// 39-bit KPageTableBase.Initialize sizes. The interpreter uses one
// deterministic, non-overlapping layout instead of randomized host maps.
const STACK_REGION_SIZE: u64 = 0x8000_0000;
const STACK_REGION: u64 = STACK_TOP - STACK_REGION_SIZE;
const ALIAS_REGION: u64 = 0x20_0000_0000;
const ALIAS_REGION_SIZE: u64 = 0x10_0000_0000;
const MAX_THREADS: usize = 64;
const EXCEPTION_CONTEXT: u64 = TLS + PAGE * MAX_THREADS as u64;
const MEMORY_BUDGET: u64 = 512 * 1024 * 1024;
const PROCESS_ID: u64 = 0x51;
const QUANTUM: u64 = 4096;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Memory(#[from] Fault),
    #[error(transparent)]
    Graphics(#[from] gpu::Error),
    #[error("This preview only supports 64-bit programs.")]
    Architecture,
    #[error("The program has no valid entry point.")]
    Entry,
    #[error("The program needs more kernel resources than this preview has.")]
    Resource,
    #[error("The CPU port cannot execute instruction {opcode:#010x} at {pc:#x} yet.")]
    Instruction { pc: u64, opcode: u32 },
    #[error("The program requested a debug break at {0:#x}.")]
    Break(u64),
    #[error("The program needs a kernel function that has not been ported yet ({0:#x}).")]
    Syscall(u16),
    #[error("The program needs an unported system service ({0}, request {1}).")]
    Service(&'static str, u32),
    #[error("The program sent an invalid system service request.")]
    Ipc,
    #[error("The program stopped with no runnable thread.")]
    Stalled,
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    Budget,
    WaitingUntil(u64),
    Exited,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Life {
    New,
    Ready,
    Sleep(u64),
    Waiting(u64),
    Arbitration,
    Dead,
}
struct Thread {
    id: u64,
    cpu: Cpu,
    tls: u64,
    life: Life,
    waits: Vec<Object>,
    cancel_pending: bool,
    priority: u8,
    core: u8,
}
pub struct Process {
    pub memory: AddressSpace,
    threads: Vec<Thread>,
    objects: Handles<Object>,
    services: Services,
    arbiter: ryubing_arbiter::Arbiter,
    heap_size: u64,
    initial_memory: u64,
    system_resource: u64,
    physical_memory: u64,
    entropy: [u64; 4],
    title_id: u64,
    counter: u64,
    next: usize,
    last_thread_id: u64,
    previous: Option<usize>,
    exited: bool,
}
impl Process {
    pub fn load(image: ProcessImage) -> Result<Self> {
        Self::load_at(image, 0)
    }
    /// Supply the wall clock once. Guest time then advances solely from
    /// the same elapsed-tick counter as sleep and scheduling.
    pub fn load_at(image: ProcessImage, unix_seconds: i64) -> Result<Self> {
        let mut memory = AddressSpace::new();
        let mut base = CODE;
        let mut entry = None;
        let mut priority = 44;
        let mut core = 0;
        let mut title_id = image.assets.control.as_ref().map_or(0, |c| c.program_id);
        let mut stack_size = 0x10_0000u64;
        let mut system_resource = 0;
        if let Some(meta) = image.metadata {
            if !meta.is_64_bit() {
                return Err(Error::Architecture);
            }
            title_id = meta.title_id;
            priority = meta.priority;
            core = meta.default_core;
            stack_size = meta.stack_size as u64;
            system_resource = u64::from(meta.system_resource_size) / PAGE * PAGE;
        }
        for (_, module) in image.modules {
            if let Some(k) = module.kip.as_ref() {
                if k.flags & 8 == 0 {
                    return Err(Error::Architecture);
                }
                title_id = k.program_id;
                priority = k.priority;
                core = k.core;
                stack_size = k.stack_size as u64;
                base = 0x0800_0000;
            }
            if module.kind == Kind::Nro && entry.is_some() {
                return Err(Error::Entry);
            }
            let start = base
                .checked_add(module.text.offset as u64)
                .ok_or(Fault::Range)?;
            if entry.is_none() {
                entry = Some(start)
            }
            let end = base
                .checked_add(module.footprint())
                .and_then(align)
                .filter(|p| *p <= HEAP)
                .ok_or(Fault::Range)?;
            let code_size = align(module.text.data.len() as u64).ok_or(Fault::Range)?;
            memory.map_image(
                start,
                &module.text.data,
                code_size,
                State::CodeStatic,
                Permissions::ReadExecute,
            )?;
            if !module.ro.data.is_empty() {
                memory.map_image(
                    base + module.ro.offset as u64,
                    &module.ro.data,
                    align(module.ro.data.len() as u64).ok_or(Fault::Range)?,
                    State::CodeStatic,
                    Permissions::Read,
                )?;
            }
            // Anonymous BSS pages remain zero until the first write.
            if !module.data.data.is_empty() || module.bss_size > 0 {
                let rw = if module.data.data.is_empty() {
                    module.bss_offset as u64
                } else {
                    module.data.offset as u64
                };
                let rw = rw & !(PAGE - 1);
                if !module.data.data.is_empty() && rw != module.data.offset as u64 {
                    return Err(Fault::Alignment.into());
                }
                memory.map_image(
                    base + rw,
                    &module.data.data,
                    end.checked_sub(base + rw).ok_or(Fault::Range)?,
                    State::CodeMutable,
                    Permissions::ReadWrite,
                )?;
            }
            base = end;
        }
        let pc = entry.ok_or(Error::Entry)?;
        if stack_size == 0 || stack_size > 64 * 1024 * 1024 || priority >= 64 || core >= 4 {
            return Err(Error::Entry);
        }
        let stack_size = align(stack_size).ok_or(Fault::Range)?;
        memory.map(
            STACK_TOP - stack_size,
            stack_size,
            State::Stack,
            Permissions::ReadWrite,
        )?;
        // The loader's code span includes any gaps between program
        // sections. Memory promised to the guest counts even when the
        // sparse address space has not yet materialized a backing page.
        let initial_memory = base - CODE + stack_size;
        if initial_memory + system_resource > MEMORY_BUDGET {
            return Err(Error::Resource);
        }
        memory.map(
            EXCEPTION_CONTEXT,
            PAGE,
            State::ThreadLocal,
            Permissions::ReadWrite,
        )?;
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| Error::Resource)?;
        let entropy = std::array::from_fn(|i| u64::from_le_bytes(bytes.as_chunks::<8>().0[i]));
        let mut this = Self {
            memory,
            initial_memory,
            system_resource,
            physical_memory: 0,
            entropy,
            threads: vec![],
            objects: Handles::new(1024).ok_or(Error::Resource)?,
            services: Services::new(),
            arbiter: Default::default(),
            heap_size: 0,
            title_id,
            counter: 0,
            next: 0,
            last_thread_id: 0,
            previous: None,
            exited: false,
        };
        this.services.applet.program_id = Some(title_id);
        this.services.storage.image = image.assets.romfs;
        if let Some(control) = image.assets.control {
            this.services.account = this
                .services
                .account
                .with_user_account_switch_lock(control.switch_locked);
            this.services.applet.display_version = control.display_version;
            if let Some(lang) = &mut this.services.applet.language {
                lang.supported = control.supported_languages;
            }
        }
        this.services.applet.user = Some(this.services.account.user_id());
        this.services.clock = ryubing_clock::State::new(unix_seconds, *b"Smash Couch time");
        let handle = this.create_thread(pc, 0, STACK_TOP, priority, core)?;
        this.threads[0].cpu.x[1] = handle as u64;
        this.threads[0].life = Life::Ready;
        Ok(this)
    }
    fn reusable_threads(&self) -> impl Iterator<Item = usize> + '_ {
        self.threads
            .iter()
            .enumerate()
            .filter_map(|(i, t)| (t.life == Life::Dead && !self.references_thread(i)).then_some(i))
    }
    fn available_threads(&self) -> usize {
        MAX_THREADS - self.threads.len() + self.reusable_threads().count()
    }
    fn create_thread(&mut self, pc: u64, arg: u64, sp: u64, priority: u8, core: u8) -> Result<u32> {
        // A thread slot is reusable only after its handle and every active
        // wait on it have gone away. Handles carry independent generations.
        let id = self.reusable_threads().next().unwrap_or(self.threads.len());
        let serial = self.last_thread_id.checked_add(1).ok_or(Error::Resource)?;
        if id >= MAX_THREADS {
            return Err(Error::Resource);
        }
        if pc & 3 != 0 || sp & 15 != 0 || priority >= 64 || core >= 4 {
            return Err(Error::Entry);
        }
        self.memory.check(pc, 4, Permissions::ReadExecute)?;
        let tls = TLS + PAGE * id as u64;
        self.memory
            .map(tls, PAGE, State::ThreadLocal, Permissions::ReadWrite)?;
        let Some(handle) = self.objects.insert(Object::Thread(id)) else {
            self.memory.unmap(tls, PAGE, State::ThreadLocal)?;
            return Err(Error::Resource);
        };
        if self.arbiter.register(id, priority).is_err() {
            self.objects.close(handle);
            self.memory.unmap(tls, PAGE, State::ThreadLocal)?;
            return Err(Error::Resource);
        }
        let mut cpu = Cpu {
            pc,
            sp,
            tpidrro_el0: tls,
            ..Cpu::new()
        };
        cpu.x[0] = arg;
        let replacement = Thread {
            id: serial,
            cpu,
            tls,
            life: Life::New,
            waits: Vec::new(),
            cancel_pending: false,
            priority,
            core,
        };
        if id < self.threads.len() {
            self.threads[id] = replacement;
            if self.previous == Some(id) {
                self.previous = None;
            }
        } else {
            self.threads.push(replacement);
        }
        self.last_thread_id = serial;
        Ok(handle)
    }
    fn references_thread(&self, id: usize) -> bool {
        self.objects
            .values()
            .chain(self.threads.iter().flat_map(|t| &t.waits))
            .any(|o| matches!(o,Object::Thread(n) if *n==id))
    }
    fn retire_thread(&mut self, id: usize) -> Result<()> {
        let t = &mut self.threads[id];
        if t.life != Life::Dead {
            // ExitThread and abandoned never-started threads are not waiting.
            self.arbiter
                .release_owner(id)
                .map_err(|_| Error::Resource)?;
            self.arbiter.unregister(id).map_err(|_| Error::Resource)?;
            self.memory.unmap(t.tls, PAGE, State::ThreadLocal)?;
            t.waits.clear();
            t.life = Life::Dead;
            self.deliver_completions();
        }
        Ok(())
    }
    pub fn cpu(&self, index: usize) -> Option<&Cpu> {
        self.threads.get(index).map(|t| &t.cpu)
    }
    pub fn wants_controllers(&self) -> bool {
        self.services.active && !self.services.mappings.is_empty()
    }
    pub fn set_input(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() != HID_SIZE {
            return Err(Fault::Range.into());
        }
        for (index, (fresh, old)) in bytes
            .as_chunks::<{ PAGE as usize }>()
            .0
            .iter()
            .zip(self.services.hid.as_chunks_mut::<{ PAGE as usize }>().0)
            .enumerate()
        {
            if fresh == old {
                continue;
            }
            let offset = index * PAGE as usize;
            for &addr in &self.services.mappings {
                self.memory.update_shared_page(addr, offset, fresh)?;
            }
            old.copy_from_slice(fresh);
        }
        Ok(())
    }
    fn committed(&self) -> u64 {
        self.initial_memory + self.system_resource + self.heap_size + self.physical_memory
    }
    pub fn title_id(&self) -> u64 {
        self.title_id
    }
    /// Resolve timeouts before introducing a new host event. Service calls
    /// rescan waiters at the tick where a guest-visible signal is delivered.
    pub fn advance_clock(&mut self, now: u64) {
        self.counter = self.counter.max(now);
        if self.counter > self.arbiter.now() {
            // The counter is monotonic. ClockReversed is the only poll error.
            if self.arbiter.poll(self.counter).is_ok_and(|n| n != 0) {
                self.deliver_completions();
            }
        }
        self.poll_waits();
    }
    /// The caller supplies elapsed ticks at KernelConstants.CounterFrequency.
    /// Individual slices cannot monopolize the launcher or its stop channel.
    pub fn run(&mut self, budget: u64, counter: u64) -> Result<Run> {
        if self.exited {
            return Ok(Run::Exited);
        }
        self.advance_clock(counter);
        if self.services.render_audio(self.counter)? {
            self.poll_waits();
        }
        let mut left = budget;
        while left > 0 {
            for t in &mut self.threads {
                if matches!(t.life,Life::Sleep(until) if until<=self.counter) {
                    t.life = Life::Ready
                }
            }
            let n = self.threads.len();
            let Some(index) = (0..n)
                .map(|off| (self.next + off) % n)
                .filter(|&i| self.threads[i].life == Life::Ready)
                .min_by_key(|&i| self.effective_priority(i))
            else {
                if self
                    .threads
                    .iter()
                    .all(|t| matches!(t.life, Life::Dead | Life::New))
                {
                    self.exited = true;
                    return Ok(Run::Exited);
                }
                return self
                    .threads
                    .iter()
                    .filter_map(|t| match t.life {
                        Life::Sleep(at) => Some(at),
                        Life::Arbitration => Some(self.arbiter.next_deadline().unwrap_or(u64::MAX)),
                        Life::Waiting(at) => {
                            Some(at.min(self.counter.saturating_add(COUNTER_HZ / 1000)))
                        }
                        _ => None,
                    })
                    .chain(self.services.audio_deadline())
                    .min()
                    .map(Run::WaitingUntil)
                    .ok_or(Error::Stalled);
            };
            // A host budget boundary alone is not a guest context switch.
            // Keep the reservation when the same guest thread resumes.
            if let Some(old) = self.previous.replace(index)
                && old != index
            {
                self.threads[old].cpu.vectors.clear_exclusive();
            }
            self.next = (index + 1) % n;

            self.threads[index].cpu.counter = self.counter;
            for _ in 0..left.min(QUANTUM) {
                left -= 1;
                let report = self.threads[index].cpu.step(&mut self.memory);
                match report {
                    Outcome::Continue => (),
                    Outcome::BudgetExhausted => return Ok(Run::Budget),
                    Outcome::Svc { immediate, .. } => {
                        self.supervise(index, immediate)?;
                        self.poll_waits();
                        if self.exited {
                            return Ok(Run::Exited);
                        }
                        break;
                    }
                    Outcome::Break { pc, .. } => return Err(Error::Break(pc)),
                    Outcome::InvalidOpcode { pc, opcode } => {
                        return Err(Error::Instruction { pc, opcode });
                    }
                    Outcome::MemoryError { error, .. } => return Err(error.into()),
                    Outcome::AddressFault { .. } => return Err(Fault::Range.into()),
                }
            }
        }
        Ok(Run::Budget)
    }
}

#[cfg(test)]
mod scheduling;
