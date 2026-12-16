#![forbid(unsafe_code)]

//! Cooperative, single-process port of KAddressArbiter.
//! All calls are serialized by the guest scheduler.
//! No host waits, clocks, pointers, atomics or synchronization objects.

use std::collections::VecDeque;

pub const MAX_SLOTS: usize = 64;
pub const HAS_LISTENERS: u32 = 0x4000_0000;

pub type Slot = usize;
pub type Address = u64;
pub type Tick = u64;

/// Symbolic Horizon results. The caller supplies the numeric ABI mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelResult {
    Success,
    InvalidMemState,
    InvalidHandle,
    InvalidState,
    TimedOut,
    ThreadTerminating,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Outcome {
    Complete(KernelResult),
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub slot: Slot,
    pub result: KernelResult,
}

/// Integration errors have no implied guest result code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidSlot,
    UnregisteredSlot,
    SlotBusy,
    NotWaiting,
    InvalidPriority,
    InvalidMutexHandle,
    InvalidArbitrationType(u32),
    InvalidSignalType(u32),
    UnrepresentedOwner,
    InvalidResolution,
    MutexCycle,
    AliasedKeyAndMutex,
    ReacquireMemory(Address),
    KeyMemory(Address),
    TickOverflow,
    ClockReversed,
}

pub type Call = Result<Outcome, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timeout {
    Immediate,
    Infinite,
    At(Tick),
}

impl Timeout {
    /// Convert a signed relative duration already expressed in guest ticks.
    pub fn from_ticks(now: Tick, duration: i64) -> Result<Self, Error> {
        match duration {
            0 => Ok(Self::Immediate),
            n if n < 0 => Ok(Self::Infinite),
            n => now
                .checked_add(n as u64)
                .map(Self::At)
                .ok_or(Error::TickOverflow),
        }
    }

    fn expired(self, now: Tick) -> bool {
        match self {
            Self::Immediate => true,
            Self::Infinite => false,
            Self::At(t) => t <= now,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ArbitrationType {
    WaitIfLessThan = 0,
    DecrementAndWaitIfLessThan = 1,
    WaitIfEqual = 2,
}

impl TryFrom<u32> for ArbitrationType {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::WaitIfLessThan),
            1 => Ok(Self::DecrementAndWaitIfLessThan),
            2 => Ok(Self::WaitIfEqual),
            n => Err(Error::InvalidArbitrationType(n)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SignalType {
    Signal = 0,
    SignalAndIncrementIfEqual = 1,
    SignalAndModifyIfEqual = 2,
}

impl TryFrom<u32> for SignalType {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Signal),
            1 => Ok(Self::SignalAndIncrementIfEqual),
            2 => Ok(Self::SignalAndModifyIfEqual),
            n => Err(Error::InvalidSignalType(n)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Write {
    pub address: Address,
    pub value: u32,
}

/// Each access covers exactly four guest bytes.
///
/// read_u32 checks mapping and read permission.
/// writable_u32 checks mapping and write permission.
/// write_checked validates the entire ordered batch before changing memory.
/// On false, no bytes may have changed. Repeated addresses are allowed.
///
/// Guest mappings and contents must remain stable throughout an arbiter call,
/// except for the writes committed through this interface.
pub trait GuestMemory {
    fn read_u32(&self, address: Address) -> Option<u32>;
    fn writable_u32(&self, address: Address) -> bool;
    fn write_checked(&mut self, writes: &[Write]) -> bool;
}

/// The host resolves a process handle to a registered thread identity.
/// Multiple valid handles may resolve to the same slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Thread(Slot),
    Invalid,
    Unrepresented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    Mutex {
        address: Address,
        owner: Slot,
        handle: u32,
        timeout: Timeout,
    },
    Key {
        mutex: Address,
        key: Address,
        handle: u32,
        timeout: Timeout,
    },
    Address {
        address: Address,
        timeout: Timeout,
    },
}

impl Wait {
    fn timeout(self) -> Timeout {
        match self {
            Self::Mutex { timeout, .. }
            | Self::Key { timeout, .. }
            | Self::Address { timeout, .. } => timeout,
        }
    }

    fn owner(self) -> Option<Slot> {
        match self {
            Self::Mutex { owner, .. } => Some(owner),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Thread {
    live: bool,
    terminating: bool,
    base: u8,
    dynamic: u8,
    wait: Option<Wait>,
    pending: bool,
}

/// One arbiter per guest process.
///
/// Queue vectors contain at most MAX_SLOTS entries each. A slot can have
/// at most one outstanding wait or one undrained completion.
#[derive(Clone, Debug)]
pub struct Arbiter {
    threads: [Thread; MAX_SLOTS],
    mutex_queue: Vec<Slot>,
    key_queue: Vec<Slot>,
    address_queue: Vec<Slot>,
    ready: VecDeque<Completion>,
    now: Tick,
}

impl Default for Arbiter {
    fn default() -> Self {
        Self::new()
    }
}

fn valid_word(address: Address) -> bool {
    address & 3 == 0 && address.checked_add(3).is_some()
}

fn readable<M: GuestMemory>(memory: &M, address: Address) -> Option<u32> {
    if valid_word(address) {
        memory.read_u32(address)
    } else {
        None
    }
}

fn writable<M: GuestMemory>(memory: &M, address: Address) -> bool {
    valid_word(address) && memory.writable_u32(address)
}

fn store<M: GuestMemory>(memory: &mut M, address: Address, value: u32) -> bool {
    writable(memory, address) && memory.write_checked(&[Write { address, value }])
}

fn complete(result: KernelResult) -> Call {
    Ok(Outcome::Complete(result))
}

fn valid_handle(handle: u32) -> bool {
    handle != 0 && handle & HAS_LISTENERS == 0
}

impl Arbiter {
    pub fn new() -> Self {
        Self {
            threads: [Thread::default(); MAX_SLOTS],
            mutex_queue: Vec::with_capacity(MAX_SLOTS),
            key_queue: Vec::with_capacity(MAX_SLOTS),
            address_queue: Vec::with_capacity(MAX_SLOTS),
            ready: VecDeque::with_capacity(MAX_SLOTS),
            now: 0,
        }
    }

    fn thread(&self, slot: Slot) -> Result<&Thread, Error> {
        let thread = self.threads.get(slot).ok_or(Error::InvalidSlot)?;
        if !thread.live {
            return Err(Error::UnregisteredSlot);
        }
        Ok(thread)
    }

    fn available(&self, slot: Slot) -> Result<&Thread, Error> {
        let thread = self.thread(slot)?;
        if thread.wait.is_some() || thread.pending {
            return Err(Error::SlotBusy);
        }
        Ok(thread)
    }

    pub fn register(&mut self, slot: Slot, priority: u8) -> Result<(), Error> {
        let thread = self.threads.get_mut(slot).ok_or(Error::InvalidSlot)?;
        if thread.live {
            return Err(Error::SlotBusy);
        }
        if priority >= 64 {
            return Err(Error::InvalidPriority);
        }
        *thread = Thread {
            live: true,
            base: priority,
            dynamic: priority,
            ..Thread::default()
        };
        Ok(())
    }

    /// Refuses reuse while a wait, completion or owner reference remains.
    pub fn unregister(&mut self, slot: Slot) -> Result<(), Error> {
        self.available(slot)?;
        if self
            .threads
            .iter()
            .any(|t| t.wait.and_then(Wait::owner) == Some(slot))
        {
            return Err(Error::SlotBusy);
        }
        self.threads[slot] = Thread::default();
        Ok(())
    }

    pub fn priority(&self, slot: Slot) -> Result<u8, Error> {
        Ok(self.thread(slot)?.dynamic)
    }

    pub fn set_priority(&mut self, slot: Slot, priority: u8) -> Result<(), Error> {
        self.thread(slot)?;
        if priority >= 64 {
            return Err(Error::InvalidPriority);
        }
        self.threads[slot].base = priority;
        self.update_priority(slot);
        Ok(())
    }

    pub fn waiting(&self, slot: Slot) -> Result<bool, Error> {
        Ok(self.thread(slot)?.wait.is_some())
    }

    pub fn pending(&self, slot: Slot) -> Result<bool, Error> {
        Ok(self.thread(slot)?.pending)
    }

    pub fn now(&self) -> Tick {
        self.now
    }

    pub fn next_deadline(&self) -> Option<Tick> {
        self.threads
            .iter()
            .filter_map(|thread| match thread.wait?.timeout() {
                Timeout::At(t) => Some(t),
                _ => None,
            })
            .min()
    }

    pub fn pop_completion(&mut self) -> Option<Completion> {
        let completion = self.ready.pop_front()?;
        self.threads[completion.slot].pending = false;
        Some(completion)
    }

    /// Drain completely before dispatching a resumed guest.
    pub fn drain_completions(&mut self) -> impl Iterator<Item = Completion> + '_ {
        std::iter::from_fn(move || self.pop_completion())
    }

    fn insert_mutex(&mut self, slot: Slot) {
        let priority = self.threads[slot].dynamic;
        let index = self
            .mutex_queue
            .iter()
            .position(|&other| self.threads[other].dynamic > priority)
            .unwrap_or(self.mutex_queue.len());
        self.mutex_queue.insert(index, slot);
    }

    /// Reinsert a waiter after priority changes, including equal-priority
    /// FIFO placement, and propagate inheritance through its owner chain.
    fn update_priority(&mut self, mut slot: Slot) {
        for _ in 0..MAX_SLOTS {
            let mut priority = self.threads[slot].base;
            for &waiter in &self.mutex_queue {
                let thread = self.threads[waiter];
                if thread.wait.and_then(Wait::owner) == Some(slot) {
                    priority = priority.min(thread.dynamic);
                }
            }

            if priority == self.threads[slot].dynamic {
                return;
            }

            self.threads[slot].dynamic = priority;
            let Some(owner) = self.threads[slot].wait.and_then(Wait::owner) else {
                return;
            };

            self.mutex_queue.retain(|&s| s != slot);
            self.insert_mutex(slot);
            slot = owner;
        }
    }

    fn check_owner(&self, requester: Slot, mut owner: Slot) -> Result<(), Error> {
        for _ in 0..MAX_SLOTS {
            if owner == requester {
                return Err(Error::MutexCycle);
            }

            let thread = self.thread(owner).map_err(|_| Error::InvalidResolution)?;
            match thread.wait.and_then(Wait::owner) {
                Some(next) => owner = next,
                None => return Ok(()),
            }
        }
        Err(Error::MutexCycle)
    }

    fn resolve_owner(
        &self,
        handle: u32,
        resolve: &impl Fn(u32) -> Resolution,
    ) -> Result<Option<Slot>, Error> {
        if !valid_handle(handle) {
            return Ok(None);
        }
        match resolve(handle) {
            Resolution::Invalid => Ok(None),
            Resolution::Unrepresented => Err(Error::UnrepresentedOwner),
            Resolution::Thread(slot) => {
                self.thread(slot).map_err(|_| Error::InvalidResolution)?;
                Ok(Some(slot))
            }
        }
    }

    fn enqueue_mutex(
        &mut self,
        slot: Slot,
        owner: Slot,
        address: Address,
        handle: u32,
        timeout: Timeout,
    ) {
        self.threads[slot].wait = Some(Wait::Mutex {
            address,
            owner,
            handle,
            timeout,
        });
        self.insert_mutex(slot);
        self.update_priority(owner);
    }

    fn detach(&mut self, slot: Slot) {
        match self.threads[slot].wait.take() {
            Some(Wait::Mutex { owner, .. }) => {
                self.mutex_queue.retain(|&s| s != slot);
                self.update_priority(owner);
            }
            Some(Wait::Key { .. }) => self.key_queue.retain(|&s| s != slot),
            Some(Wait::Address { .. }) => self.address_queue.retain(|&s| s != slot),
            None => {}
        }
    }

    fn finish(&mut self, slot: Slot, result: KernelResult) {
        self.detach(slot);
        self.threads[slot].pending = true;
        self.ready.push_back(Completion { slot, result });
    }

    /// Scheduler-level cancellation of an outstanding arbiter operation.
    pub fn cancel(&mut self, slot: Slot) -> Result<(), Error> {
        if self.thread(slot)?.wait.is_none() {
            return Err(Error::NotWaiting);
        }
        self.finish(slot, KernelResult::Cancelled);
        Ok(())
    }

    /// Mark termination and complete any outstanding wait exactly once.
    pub fn request_termination(&mut self, slot: Slot) -> Result<(), Error> {
        self.thread(slot)?;
        self.threads[slot].terminating = true;
        if self.threads[slot].wait.is_some() {
            self.finish(slot, KernelResult::ThreadTerminating);
        }
        Ok(())
    }

    /// Explicit equivalent of the mutex-waiter cleanup in FreeResources.
    /// The owner must already have left its own wait and drained its result.
    pub fn release_owner(&mut self, slot: Slot) -> Result<(), Error> {
        self.available(slot)?;
        let waiters: Vec<_> = self
            .mutex_queue
            .iter()
            .copied()
            .filter(|&s| self.threads[s].wait.and_then(Wait::owner) == Some(slot))
            .collect();

        for waiter in waiters {
            self.finish(waiter, KernelResult::InvalidState);
        }
        Ok(())
    }

    /// Advance the monotonic guest clock. Equal deadlines use slot order.
    pub fn poll(&mut self, now: Tick) -> Result<usize, Error> {
        if now < self.now {
            return Err(Error::ClockReversed);
        }

        let mut expired = Vec::new();
        for (slot, thread) in self.threads.iter().enumerate() {
            if let Some(wait) = thread.wait {
                if let Timeout::At(deadline) = wait.timeout() {
                    if deadline <= now {
                        expired.push((deadline, slot));
                    }
                }
            }
        }

        expired.sort_unstable();
        self.now = now;
        let count = expired.len();

        for (_, slot) in expired {
            self.finish(slot, KernelResult::TimedOut);
        }
        Ok(count)
    }

    /// The requester handle is the guest mutex tag supplied by the caller.
    /// The host must establish that it identifies the current thread.
    pub fn arbitrate_lock<M: GuestMemory>(
        &mut self,
        memory: &M,
        slot: Slot,
        owner_handle: u32,
        mutex: Address,
        requester_handle: u32,
        resolve: impl Fn(u32) -> Resolution,
    ) -> Call {
        if self.available(slot)?.terminating {
            return complete(KernelResult::ThreadTerminating);
        }

        let Some(word) = readable(memory, mutex) else {
            return complete(KernelResult::InvalidMemState);
        };

        // The source checks the word before looking up the owner.
        if word != (owner_handle | HAS_LISTENERS) {
            return complete(KernelResult::Success);
        }

        if !valid_handle(requester_handle) {
            return Err(Error::InvalidMutexHandle);
        }

        let Some(owner) = self.resolve_owner(owner_handle, &resolve)? else {
            return complete(KernelResult::InvalidHandle);
        };

        self.check_owner(slot, owner)?;
        self.enqueue_mutex(slot, owner, mutex, requester_handle, Timeout::Infinite);
        Ok(Outcome::Blocked)
    }

    /// Called on staged state before committing the guest mutex word.
    fn relinquish(&mut self, owner: Slot, address: Address) -> u32 {
        let matching: Vec<_> = self
            .mutex_queue
            .iter()
            .copied()
            .filter(|&s| {
                matches!(
                    self.threads[s].wait,
                    Some(Wait::Mutex {
                        address: a,
                        owner: o,
                        ..
                    }) if a == address && o == owner
                )
            })
            .collect();

        let Some(&next) = matching.first() else {
            return 0;
        };

        let Some(Wait::Mutex { handle, .. }) = self.threads[next].wait else {
            return 0;
        };

        // Remove the selected group before reattaching the remaining
        // waiters to their new owner in the original sorted order.
        self.mutex_queue.retain(|s| !matching.contains(s));
        self.threads[next].wait = None;

        for &waiter in &matching[1..] {
            if let Some(Wait::Mutex { owner, .. }) = &mut self.threads[waiter].wait {
                *owner = next;
            }
            self.insert_mutex(waiter);
        }

        self.update_priority(owner);
        self.update_priority(next);
        self.finish(next, KernelResult::Success);

        if matching.len() >= 2 {
            handle | HAS_LISTENERS
        } else {
            handle
        }
    }

    pub fn arbitrate_unlock<M: GuestMemory>(
        &mut self,
        memory: &mut M,
        slot: Slot,
        mutex: Address,
    ) -> Call {
        self.available(slot)?;

        if !writable(memory, mutex) {
            return complete(KernelResult::InvalidMemState);
        }

        let mut staged = self.clone();
        let value = staged.relinquish(slot, mutex);

        if !memory.write_checked(&[Write {
            address: mutex,
            value,
        }]) {
            return complete(KernelResult::InvalidMemState);
        }

        *self = staged;
        complete(KernelResult::Success)
    }

    pub fn wait_process_wide_key_atomic<M: GuestMemory>(
        &mut self,
        memory: &mut M,
        slot: Slot,
        mutex: Address,
        key: Address,
        requester_handle: u32,
        timeout: Timeout,
    ) -> Call {
        if self.available(slot)?.terminating {
            return complete(KernelResult::ThreadTerminating);
        }
        if !valid_handle(requester_handle) {
            return Err(Error::InvalidMutexHandle);
        }
        if mutex == key {
            return Err(Error::AliasedKeyAndMutex);
        }
        if !writable(memory, key) || !writable(memory, mutex) {
            return complete(KernelResult::InvalidMemState);
        }

        let mut staged = self.clone();
        let mutex_value = staged.relinquish(slot, mutex);

        let writes = [
            Write {
                address: key,
                value: 1,
            },
            Write {
                address: mutex,
                value: mutex_value,
            },
        ];

        if !memory.write_checked(&writes) {
            return complete(KernelResult::InvalidMemState);
        }

        // Zero timeout still releases the mutex and stores the key flag.
        let outcome = if timeout.expired(self.now) {
            Outcome::Complete(KernelResult::TimedOut)
        } else {
            staged.threads[slot].wait = Some(Wait::Key {
                mutex,
                key,
                handle: requester_handle,
                timeout,
            });
            staged.key_queue.push(slot);
            Outcome::Blocked
        };

        *self = staged;
        Ok(outcome)
    }

    fn select(&self, queue: &[Slot], count: i32, matches: impl Fn(Wait) -> bool) -> Vec<Slot> {
        let mut selected: Vec<_> = queue
            .iter()
            .copied()
            .filter(|&slot| self.threads[slot].wait.is_some_and(&matches))
            .collect();

        // Stable sort preserves original arrival order among equal priorities.
        selected.sort_by_key(|&slot| self.threads[slot].dynamic);

        if count > 0 {
            selected.truncate(count as usize);
        }
        selected
    }

    /// Signal a stable snapshot of key waiters and attempt mutex reacquisition.
    /// Returns the number selected, including those moved to mutex queues.
    pub fn signal_process_wide_key<M: GuestMemory>(
        &mut self,
        memory: &mut M,
        key: Address,
        count: i32,
        resolve: impl Fn(u32) -> Resolution,
    ) -> Result<usize, Error> {
        if !valid_word(key) {
            return Err(Error::KeyMemory(key));
        }

        let selected = self.select(
            &self.key_queue,
            count,
            |wait| matches!(wait, Wait::Key { key: k, .. } if k == key),
        );

        let mut staged = self.clone();
        let mut writes: Vec<Write> = Vec::with_capacity(selected.len() + 1);

        for &slot in &selected {
            let Some(Wait::Key {
                mutex,
                handle,
                timeout,
                ..
            }) = staged.threads[slot].wait
            else {
                return Err(Error::NotWaiting);
            };

            if mutex == key {
                return Err(Error::AliasedKeyAndMutex);
            }

            if !writable(memory, mutex) {
                return Err(Error::ReacquireMemory(mutex));
            }

            // Later candidates must observe earlier staged acquisitions.
            let word = match writes.iter().rev().find(|w| w.address == mutex) {
                Some(write) => write.value,
                None => readable(memory, mutex).ok_or(Error::ReacquireMemory(mutex))?,
            };

            if word == 0 {
                writes.push(Write {
                    address: mutex,
                    value: handle,
                });
                staged.finish(slot, KernelResult::Success);
                continue;
            }

            let owner_handle = word & !HAS_LISTENERS;
            let owner = staged.resolve_owner(owner_handle, &resolve)?;

            if let Some(owner) = owner {
                staged.check_owner(slot, owner)?;
            }

            // TryAcquireMutex sets the listener flag even for an invalid
            // owner handle, then returns InvalidHandle to this requester.
            writes.push(Write {
                address: mutex,
                value: word | HAS_LISTENERS,
            });

            match owner {
                Some(owner) => {
                    staged.detach(slot);
                    staged.enqueue_mutex(slot, owner, mutex, handle, timeout);
                }
                None => staged.finish(slot, KernelResult::InvalidHandle),
            }
        }

        let remaining = staged.key_queue.iter().any(|&slot| {
            matches!(
                staged.threads[slot].wait,
                Some(Wait::Key { key: k, .. }) if k == key
            )
        });

        if !remaining {
            if !writable(memory, key) {
                return Err(Error::KeyMemory(key));
            }
            writes.push(Write {
                address: key,
                value: 0,
            });
        }

        if !writes.is_empty() && !memory.write_checked(&writes) {
            return Err(Error::KeyMemory(key));
        }

        *self = staged;
        Ok(selected.len())
    }

    pub fn wait_for_address<M: GuestMemory>(
        &mut self,
        memory: &mut M,
        slot: Slot,
        address: Address,
        kind: ArbitrationType,
        value: i32,
        timeout: Timeout,
    ) -> Call {
        if self.available(slot)?.terminating {
            return complete(KernelResult::ThreadTerminating);
        }

        let Some(word) = readable(memory, address) else {
            return complete(KernelResult::InvalidMemState);
        };

        let current = word as i32;

        // Decrement is unconditional after a successful read. The comparison
        // uses the original signed value, including on failure or timeout.
        if kind == ArbitrationType::DecrementAndWaitIfLessThan
            && !store(memory, address, word.wrapping_sub(1))
        {
            return complete(KernelResult::InvalidMemState);
        }

        let should_wait = match kind {
            ArbitrationType::WaitIfEqual => current == value,
            ArbitrationType::WaitIfLessThan | ArbitrationType::DecrementAndWaitIfLessThan => {
                current < value
            }
        };

        if !should_wait {
            return complete(KernelResult::InvalidState);
        }

        if timeout.expired(self.now) {
            return complete(KernelResult::TimedOut);
        }

        self.threads[slot].wait = Some(Wait::Address { address, timeout });
        self.address_queue.push(slot);
        Ok(Outcome::Blocked)
    }

    pub fn signal_to_address<M: GuestMemory>(
        &mut self,
        memory: &mut M,
        address: Address,
        kind: SignalType,
        value: i32,
        count: i32,
    ) -> Call {
        if !valid_word(address) {
            return complete(KernelResult::InvalidMemState);
        }

        let selected = self.select(
            &self.address_queue,
            count,
            |wait| matches!(wait, Wait::Address { address: a, .. } if a == address),
        );

        if kind != SignalType::Signal {
            let Some(word) = readable(memory, address) else {
                return complete(KernelResult::InvalidMemState);
            };

            if word != value as u32 {
                return complete(KernelResult::InvalidState);
            }

            let addend: i32 = match kind {
                SignalType::SignalAndIncrementIfEqual => 1,
                SignalType::SignalAndModifyIfEqual => {
                    // selected.len() is the source's capped waitingCount.
                    if selected.is_empty() {
                        1
                    } else if count <= 0 {
                        -2
                    } else if selected.len() < count as usize {
                        -1
                    } else {
                        0
                    }
                }
                SignalType::Signal => 0,
            };

            if !store(memory, address, word.wrapping_add_signed(addend)) {
                return complete(KernelResult::InvalidMemState);
            }
        }

        // Plain Signal performs no guest memory transfer.
        for slot in selected {
            self.finish(slot, KernelResult::Success);
        }

        complete(KernelResult::Success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Address = 0x1000;
    const B: Address = 0x1004;
    const K: Address = 0x1008;

    struct Memory {
        words: [u32; 3],
        readable: [bool; 3],
        writable: [bool; 3],
        fail_commit: bool,
    }

    impl Memory {
        fn new(words: [u32; 3]) -> Self {
            Self {
                words,
                readable: [true; 3],
                writable: [true; 3],
                fail_commit: false,
            }
        }

        fn index(address: Address) -> Option<usize> {
            let offset = address.checked_sub(A)?;
            if offset & 3 != 0 || offset > 8 {
                return None;
            }
            usize::try_from(offset / 4).ok()
        }
    }

    impl GuestMemory for Memory {
        fn read_u32(&self, address: Address) -> Option<u32> {
            let index = Self::index(address)?;
            self.readable[index].then_some(self.words[index])
        }

        fn writable_u32(&self, address: Address) -> bool {
            Self::index(address).is_some_and(|i| self.writable[i])
        }

        fn write_checked(&mut self, writes: &[Write]) -> bool {
            if self.fail_commit {
                return false;
            }
            let mut next = self.words;
            for write in writes {
                let Some(index) = Self::index(write.address) else {
                    return false;
                };
                if !self.writable[index] {
                    return false;
                }
                next[index] = write.value;
            }
            self.words = next;
            true
        }
    }

    fn resolve(handle: u32) -> Resolution {
        match handle {
            1..=4 => Resolution::Thread((handle - 1) as usize),
            5 => Resolution::Unrepresented,
            _ => Resolution::Invalid,
        }
    }

    fn setup() -> Arbiter {
        let mut arbiter = Arbiter::new();
        for (slot, priority) in [30, 20, 5, 5].into_iter().enumerate() {
            arbiter.register(slot, priority).unwrap();
        }
        arbiter
    }

    fn done(result: KernelResult) -> Call {
        Ok(Outcome::Complete(result))
    }

    fn wake(slot: Slot, result: KernelResult) -> Completion {
        Completion { slot, result }
    }

    #[test]
    fn mutex_handoff_inheritance_fifo_and_reuse() {
        let mut arb = setup();
        let mut mem = Memory::new([HAS_LISTENERS | 1, 0, 0]);

        for slot in [1, 2, 3] {
            assert_eq!(
                arb.arbitrate_lock(&mem, slot, 1, A, slot as u32 + 1, resolve),
                Ok(Outcome::Blocked)
            );
        }

        assert_eq!(arb.priority(0), Ok(5));
        assert_eq!(arb.unregister(0), Err(Error::SlotBusy));

        assert_eq!(
            arb.arbitrate_unlock(&mut mem, 0, A),
            done(KernelResult::Success)
        );
        assert_eq!(mem.words[0], 0x4000_0003);
        assert_eq!(arb.priority(0), Ok(30));
        assert_eq!(arb.unregister(2), Err(Error::SlotBusy));
        assert_eq!(arb.pop_completion(), Some(wake(2, KernelResult::Success)));
        assert_eq!(arb.unregister(2), Err(Error::SlotBusy));

        assert_eq!(
            arb.arbitrate_unlock(&mut mem, 2, A),
            done(KernelResult::Success)
        );
        assert_eq!(mem.words[0], 0x4000_0004);
        assert_eq!(arb.pop_completion(), Some(wake(3, KernelResult::Success)));

        assert_eq!(
            arb.arbitrate_unlock(&mut mem, 3, A),
            done(KernelResult::Success)
        );
        assert_eq!(mem.words[0], 2);
        assert_eq!(arb.pop_completion(), Some(wake(1, KernelResult::Success)));
        assert_eq!(arb.pop_completion(), None);

        arb.unregister(2).unwrap();
        arb.register(2, 12).unwrap();
        assert_eq!(arb.priority(2), Ok(12));
    }

    #[test]
    fn transitive_inheritance_cycle_and_cancellation() {
        let mut arb = setup();
        let mem = Memory::new([HAS_LISTENERS | 1, HAS_LISTENERS | 2, 0]);

        assert_eq!(
            arb.arbitrate_lock(&mem, 1, 1, A, 2, resolve),
            Ok(Outcome::Blocked)
        );
        assert_eq!(
            arb.arbitrate_lock(&mem, 2, 2, B, 3, resolve),
            Ok(Outcome::Blocked)
        );
        assert_eq!(arb.priority(0), Ok(5));
        assert_eq!(arb.priority(1), Ok(5));

        assert_eq!(
            arb.arbitrate_lock(&mem, 0, 2, B, 1, resolve),
            Err(Error::MutexCycle)
        );

        arb.cancel(2).unwrap();
        assert_eq!(arb.priority(1), Ok(20));
        assert_eq!(arb.priority(0), Ok(20));
        assert_eq!(arb.cancel(2), Err(Error::NotWaiting));
        assert_eq!(arb.pop_completion(), Some(wake(2, KernelResult::Cancelled)));

        arb.release_owner(0).unwrap();
        assert_eq!(arb.priority(0), Ok(30));
        assert_eq!(
            arb.pop_completion(),
            Some(wake(1, KernelResult::InvalidState))
        );
    }

    #[test]
    fn failed_unlock_preserves_waiters_and_order() {
        let mut arb = setup();
        let mut mem = Memory::new([HAS_LISTENERS | 1, 0, 0]);

        for slot in [3, 2] {
            assert_eq!(
                arb.arbitrate_lock(&mem, slot, 1, A, slot as u32 + 1, resolve),
                Ok(Outcome::Blocked)
            );
        }

        mem.fail_commit = true;
        assert_eq!(
            arb.arbitrate_unlock(&mut mem, 0, A),
            done(KernelResult::InvalidMemState)
        );
        assert_eq!(mem.words[0], 0x4000_0001);
        assert_eq!(arb.priority(0), Ok(5));
        assert_eq!(arb.pop_completion(), None);

        mem.fail_commit = false;
        assert_eq!(
            arb.arbitrate_unlock(&mut mem, 0, A),
            done(KernelResult::Success)
        );
        assert_eq!(mem.words[0], 0x4000_0004);
        assert_eq!(arb.pop_completion(), Some(wake(3, KernelResult::Success)));
    }

    #[test]
    fn key_reacquisition_and_original_deadline() {
        let mut arb = setup();
        let mut mem = Memory::new([2, 0, 0]);

        assert_eq!(
            arb.wait_process_wide_key_atomic(&mut mem, 1, A, K, 2, Timeout::At(40)),
            Ok(Outcome::Blocked)
        );
        assert_eq!(mem.words, [0, 0, 1]);

        assert_eq!(
            arb.wait_process_wide_key_atomic(&mut mem, 2, A, K, 3, Timeout::At(50)),
            Ok(Outcome::Blocked)
        );

        assert_eq!(arb.signal_process_wide_key(&mut mem, K, 0, resolve), Ok(2));
        assert_eq!(mem.words, [0x4000_0003, 0, 0]);
        assert_eq!(arb.pop_completion(), Some(wake(2, KernelResult::Success)));
        assert_eq!(arb.waiting(1), Ok(true));
        assert_eq!(arb.next_deadline(), Some(40));

        assert_eq!(arb.poll(39), Ok(0));
        assert_eq!(arb.poll(40), Ok(1));
        assert_eq!(arb.pop_completion(), Some(wake(1, KernelResult::TimedOut)));
        assert_eq!(arb.poll(50), Ok(0));
        assert_eq!(arb.poll(49), Err(Error::ClockReversed));

        // Timeout removes the waiter without rewriting guest mutex flags.
        assert_eq!(mem.words[0], 0x4000_0003);
    }

    #[test]
    fn key_zero_timeout_and_failed_batch() {
        let mut arb = setup();
        let mut mem = Memory::new([1, 0, 0]);

        mem.writable[0] = false;
        assert_eq!(
            arb.wait_process_wide_key_atomic(&mut mem, 0, A, K, 1, Timeout::Immediate),
            done(KernelResult::InvalidMemState)
        );
        assert_eq!(mem.words, [1, 0, 0]);

        mem.writable[0] = true;
        assert_eq!(
            arb.wait_process_wide_key_atomic(&mut mem, 0, A, K, 1, Timeout::Immediate),
            done(KernelResult::TimedOut)
        );
        assert_eq!(mem.words, [0, 0, 1]);
        assert_eq!(arb.waiting(0), Ok(false));
        assert_eq!(arb.pop_completion(), None);

        assert_eq!(arb.signal_process_wide_key(&mut mem, K, 1, resolve), Ok(0));
        assert_eq!(mem.words[2], 0);
    }

    #[test]
    fn key_signal_failure_is_transactional() {
        let mut arb = setup();
        let mut mem = Memory::new([0, 0, 0]);

        for (slot, mutex) in [(2, A), (3, B)] {
            assert_eq!(
                arb.wait_process_wide_key_atomic(
                    &mut mem,
                    slot,
                    mutex,
                    K,
                    slot as u32 + 1,
                    Timeout::Infinite,
                ),
                Ok(Outcome::Blocked)
            );
        }

        mem.words[1] = 5;
        assert_eq!(
            arb.signal_process_wide_key(&mut mem, K, 0, resolve),
            Err(Error::UnrepresentedOwner)
        );
        assert_eq!(mem.words, [0, 5, 1]);
        assert_eq!(arb.pop_completion(), None);
        assert_eq!(arb.waiting(2), Ok(true));
        assert_eq!(arb.waiting(3), Ok(true));

        mem.words[1] = 99;
        assert_eq!(arb.signal_process_wide_key(&mut mem, K, 0, resolve), Ok(2));
        assert_eq!(mem.words, [3, 0x4000_0063, 0]);
        assert_eq!(
            arb.drain_completions().collect::<Vec<_>>(),
            vec![
                wake(2, KernelResult::Success),
                wake(3, KernelResult::InvalidHandle),
            ]
        );
    }

    #[test]
    fn signed_decrement_and_wrapping() {
        let mut arb = setup();
        let mut mem = Memory::new([7, 0, 0]);
        let kind = ArbitrationType::DecrementAndWaitIfLessThan;

        assert_eq!(
            arb.wait_for_address(&mut mem, 0, A, kind, 7, Timeout::Infinite),
            done(KernelResult::InvalidState)
        );
        assert_eq!(mem.words[0], 6);

        mem.words[0] = 0x8000_0000;
        assert_eq!(
            arb.wait_for_address(&mut mem, 0, A, kind, 0, Timeout::Immediate),
            done(KernelResult::TimedOut)
        );
        assert_eq!(mem.words[0], 0x7fff_ffff);

        assert_eq!(
            arb.signal_to_address(
                &mut mem,
                A,
                SignalType::SignalAndIncrementIfEqual,
                i32::MAX,
                1,
            ),
            done(KernelResult::Success)
        );
        assert_eq!(mem.words[0], 0x8000_0000);
    }

    #[test]
    fn modify_if_equal_all_addends() {
        for (waiting, count, expected, woken) in [
            (0usize, 0, 11u32, 0usize),
            (2, 0, 8, 2),
            (2, -1, 8, 2),
            (2, 3, 9, 2),
            (2, 2, 10, 2),
            (2, 1, 10, 1),
        ] {
            let mut arb = setup();
            let mut mem = Memory::new([10, 0, 0]);

            for slot in 0..waiting {
                assert_eq!(
                    arb.wait_for_address(
                        &mut mem,
                        slot,
                        A,
                        ArbitrationType::WaitIfEqual,
                        10,
                        Timeout::Infinite,
                    ),
                    Ok(Outcome::Blocked)
                );
            }

            assert_eq!(
                arb.signal_to_address(&mut mem, A, SignalType::SignalAndModifyIfEqual, 10, count,),
                done(KernelResult::Success)
            );
            assert_eq!(mem.words[0], expected);
            assert_eq!(arb.drain_completions().count(), woken);
        }
    }

    #[test]
    fn failed_signal_preserves_priority_and_fifo_order() {
        let mut arb = setup();
        let mut mem = Memory::new([10, 0, 0]);

        for slot in [1, 3, 2] {
            assert_eq!(
                arb.wait_for_address(
                    &mut mem,
                    slot,
                    A,
                    ArbitrationType::WaitIfEqual,
                    10,
                    Timeout::Infinite,
                ),
                Ok(Outcome::Blocked)
            );
        }

        assert_eq!(
            arb.signal_to_address(&mut mem, A, SignalType::SignalAndIncrementIfEqual, 9, 1,),
            done(KernelResult::InvalidState)
        );

        mem.writable[0] = false;
        assert_eq!(
            arb.signal_to_address(&mut mem, A, SignalType::SignalAndIncrementIfEqual, 10, 1,),
            done(KernelResult::InvalidMemState)
        );

        assert_eq!(mem.words[0], 10);
        assert_eq!(arb.pop_completion(), None);

        // Plain Signal does not require read or write permission.
        mem.readable[0] = false;
        assert_eq!(
            arb.signal_to_address(&mut mem, A, SignalType::Signal, 0, -1),
            done(KernelResult::Success)
        );
        assert_eq!(
            arb.drain_completions().collect::<Vec<_>>(),
            vec![
                wake(3, KernelResult::Success),
                wake(2, KernelResult::Success),
                wake(1, KernelResult::Success),
            ]
        );
    }

    #[test]
    fn malformed_inputs_and_termination() {
        let mut arb = setup();
        let mut mem = Memory::new([HAS_LISTENERS | 1, 0, 0]);

        assert_eq!(arb.register(64, 0), Err(Error::InvalidSlot));
        assert_eq!(arb.register(4, 64), Err(Error::InvalidPriority));
        assert_eq!(arb.register(0, 1), Err(Error::SlotBusy));
        assert_eq!(arb.priority(usize::MAX), Err(Error::InvalidSlot));

        assert_eq!(
            ArbitrationType::try_from(3),
            Err(Error::InvalidArbitrationType(3))
        );
        assert_eq!(
            SignalType::try_from(u32::MAX),
            Err(Error::InvalidSignalType(u32::MAX))
        );
        assert_eq!(Timeout::from_ticks(u64::MAX, 1), Err(Error::TickOverflow));

        for address in [A + 1, u64::MAX, 0, A + 12] {
            assert_eq!(
                arb.wait_for_address(
                    &mut mem,
                    0,
                    address,
                    ArbitrationType::WaitIfEqual,
                    0,
                    Timeout::Immediate,
                ),
                done(KernelResult::InvalidMemState)
            );
        }

        assert_eq!(
            arb.arbitrate_lock(&mem, 1, 1, A, HAS_LISTENERS, resolve),
            Err(Error::InvalidMutexHandle)
        );
        assert_eq!(
            arb.wait_process_wide_key_atomic(&mut mem, 0, A, A, 1, Timeout::Infinite,),
            Err(Error::AliasedKeyAndMutex)
        );

        // Word mismatch succeeds before owner lookup.
        assert_eq!(
            arb.arbitrate_lock(&mem, 1, 99, A, 2, |_| { panic!("unexpected owner lookup") }),
            done(KernelResult::Success)
        );

        arb.request_termination(0).unwrap();
        assert_eq!(
            arb.wait_for_address(
                &mut mem,
                0,
                A,
                ArbitrationType::DecrementAndWaitIfLessThan,
                0,
                Timeout::Infinite,
            ),
            done(KernelResult::ThreadTerminating)
        );
        assert_eq!(mem.words[0], 0x4000_0001);
    }

    #[test]
    fn full_table_and_completion_lifetime() {
        let mut arb = Arbiter::new();
        let mut mem = Memory::new([0, 0, 0]);

        for slot in 0..MAX_SLOTS {
            arb.register(slot, 10).unwrap();
            assert_eq!(
                arb.wait_for_address(
                    &mut mem,
                    slot,
                    A,
                    ArbitrationType::WaitIfEqual,
                    0,
                    Timeout::At(100),
                ),
                Ok(Outcome::Blocked)
            );
        }

        assert_eq!(arb.poll(100), Ok(64));
        assert_eq!(arb.unregister(63), Err(Error::SlotBusy));

        for slot in 0..MAX_SLOTS {
            assert_eq!(
                arb.pop_completion(),
                Some(wake(slot, KernelResult::TimedOut))
            );
            arb.unregister(slot).unwrap();
        }

        assert_eq!(arb.pop_completion(), None);
        assert_eq!(arb.poll(101), Ok(0));
    }
}
