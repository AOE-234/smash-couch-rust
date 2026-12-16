//! Sparse 39-bit memory. Follows Ryubing's KPageTableBase, KMemoryBlock
//! and MemoryState, with a checked host implementation of each guest access.
use ryubing_cpu::Memory;
use std::collections::{BTreeMap, HashMap};

pub const PAGE: u64 = 0x1000;
pub const BORROWED: u8 = 1;
pub const UNCACHED: u8 = 1 << 3;
pub const PERMISSION_LOCKED: u8 = 1 << 4;
pub const LIMIT: u64 = 1 << 39;
const MAX_BLOCKS: usize = 8192;
const MAX_WRITTEN: usize = 512 * 1024 * 1024 / PAGE as usize;
pub const fn align(n: u64) -> Option<u64> {
    match n.checked_add(PAGE - 1) {
        Some(v) => Some(v & !(PAGE - 1)),
        None => None,
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum State {
    Unmapped = 0,
    CodeStatic = 3,
    CodeMutable = 4,
    Heap = 5,
    Shared = 6,
    Stack = 11,
    ThreadLocal = 12,
    Reserved = 16,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Permissions {
    None = 0,
    Read = 1,
    ReadWrite = 3,
    ReadExecute = 5,
}
impl Permissions {
    pub fn allows(self, requested: Self) -> bool {
        self as u32 & requested as u32 == requested as u32
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub start: u64,
    pub size: u64,
    pub state: State,
    pub permissions: Permissions,
    pub attributes: u8,
    // Only a temporary stack has a matching, inaccessible source range.
    return_to: Option<u64>,
}
impl Block {
    fn end(self) -> u64 {
        self.start + self.size
    }
    pub fn info(self) -> [u8; 40] {
        let mut v = [0; 40];
        v[0..8].copy_from_slice(&self.start.to_le_bytes());
        v[8..16].copy_from_slice(&self.size.to_le_bytes());
        v[16..20].copy_from_slice(&(self.state as u32).to_le_bytes());
        v[20] = self.attributes;
        v[24..28].copy_from_slice(&(self.permissions as u32).to_le_bytes());
        v
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Fault {
    #[error("The program requested an invalid memory range.")]
    Range,
    #[error("A memory mapping did not start and end on a page boundary.")]
    Alignment,
    #[error("A memory mapping is already in use.")]
    Overlap,
    #[error("The program tried to use memory it cannot access.")]
    Permission,
    #[error("The program used more memory than this preview supports.")]
    Capacity,
    #[error("The program requested more memory than it has available.")]
    Budget,
    #[error("The requested memory is unavailable.")]
    Unmapped,
}
type Result<T> = std::result::Result<T, Fault>;

/// A hot block of AArch64 instructions fits in a few lines. Keep only
/// immutable executable bytes, owned here so an address table move can
/// never invalidate a borrowed pointer. A tag of zero is always invalid
/// because guest mappings must start at or above PAGE.
const LINE: usize = 64;
const LINES: usize = 64;
struct Instructions {
    tags: [u64; LINES],
    data: [[u8; LINE]; LINES],
    #[cfg(test)]
    fills: usize,
}
impl Default for Instructions {
    fn default() -> Self {
        Self {
            tags: [0; LINES],
            data: [[0; LINE]; LINES],
            #[cfg(test)]
            fills: 0,
        }
    }
}

#[derive(Default)]
pub struct AddressSpace {
    instructions: Box<Instructions>,
    blocks: BTreeMap<u64, Block>,
    pages: HashMap<u64, Box<[u8; PAGE as usize]>>,
}
impl AddressSpace {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn allocated(&self) -> u64 {
        self.pages.len() as u64 * PAGE
    }
    pub fn mapped(&self) -> u64 {
        self.blocks.values().map(|b| b.size).sum()
    }
    pub fn query(&self, addr: u64) -> Block {
        if addr >= LIMIT {
            return Block {
                start: LIMIT,
                size: 0u64.wrapping_sub(LIMIT),
                state: State::Reserved,
                attributes: 0,
                return_to: None,
                permissions: Permissions::None,
            };
        }
        let start = if let Some((_, block)) = self.blocks.range(..=addr).next_back() {
            if addr < block.end() {
                return *block;
            }
            block.end()
        } else {
            0
        };
        let end = self
            .blocks
            .range(addr..)
            .next()
            .map(|(p, _)| *p)
            .unwrap_or(LIMIT);
        Block {
            start,
            size: end - start,
            state: State::Unmapped,
            attributes: 0,
            return_to: None,
            permissions: Permissions::None,
        }
    }
    fn range(start: u64, size: u64) -> Result<u64> {
        if start == 0 || size == 0 || !start.is_multiple_of(PAGE) || !size.is_multiple_of(PAGE) {
            return Err(Fault::Alignment);
        }
        start
            .checked_add(size)
            .filter(|end| *end <= LIMIT)
            .ok_or(Fault::Range)
    }
    pub fn map(
        &mut self,
        start: u64,
        size: u64,
        state: State,
        permissions: Permissions,
    ) -> Result<()> {
        let end = Self::range(start, size)?;
        if matches!(state, State::Reserved | State::Unmapped) {
            return Err(Fault::Range);
        }
        let old = self.query(start);
        if old.state != State::Unmapped || end > old.end() {
            return Err(Fault::Overlap);
        }
        if self.blocks.len() >= MAX_BLOCKS {
            return Err(Fault::Capacity);
        }
        self.blocks.insert(
            start,
            Block {
                start,
                size,
                state,
                permissions,
                attributes: 0,
                return_to: None,
            },
        );
        Ok(())
    }
    pub fn map_image(
        &mut self,
        start: u64,
        data: &[u8],
        size: u64,
        state: State,
        permissions: Permissions,
    ) -> Result<()> {
        if data.len() as u64 > size {
            return Err(Fault::Range);
        }
        self.map(start, size, state, permissions)?;
        if let Err(e) = self.put(start, data, true) {
            self.blocks.remove(&start);
            return Err(e);
        }
        Ok(())
    }
    pub fn unmap(&mut self, start: u64, size: u64, expected: State) -> Result<()> {
        let end = Self::range(start, size)?;
        let old = self.blocks.get(&start).ok_or(Fault::Unmapped)?;
        if old.size != size
            || old.state != expected
            || old.return_to.is_some()
            || old.attributes & BORROWED != 0
        {
            return Err(Fault::Range);
        }
        // Only CodeStatic + RX can be cached. protect and resize_heap
        // reject that state. Unmapping is the sole way to replace it.
        if old.state == State::CodeStatic {
            self.instructions.tags.fill(0);
        }
        self.pages.retain(|k, _| *k < start || *k >= end);
        self.blocks.remove(&start);
        Ok(())
    }
    /// Resizing a heap preserves each existing protection boundary. Validate
    /// the complete old span before removing a single page or changing a map.
    pub fn resize_heap(&mut self, start: u64, old: u64, new: u64) -> Result<()> {
        if old == 0 {
            if new == 0 {
                return Ok(());
            }
            return self.map(start, new, State::Heap, Permissions::ReadWrite);
        }
        let old_end = Self::range(start, old)?;
        let end = if new == 0 {
            start
        } else {
            Self::range(start, new)?
        };
        let mut cursor = start;
        while cursor < old_end {
            let b = self.blocks.get(&cursor).ok_or(Fault::Unmapped)?;
            if b.state != State::Heap
                || b.end() > old_end
                || (b.end() > end && b.attributes & BORROWED != 0)
            {
                return Err(Fault::Range);
            }
            cursor = b.end();
        }
        if new > old {
            // Extending a read-only or transfer-memory block must never
            // propagate its permissions into freshly allocated storage.
            let extra = new - old;
            if self.blocks.range(old_end..end).next().is_some() {
                return Err(Fault::Overlap);
            }
            let last = self.query(old_end - 1);
            if last.permissions == Permissions::ReadWrite && last.attributes == 0 {
                self.blocks
                    .get_mut(&last.start)
                    .ok_or(Fault::Unmapped)?
                    .size += extra;
            } else {
                self.map(old_end, extra, State::Heap, Permissions::ReadWrite)?;
            }
        } else if new < old {
            self.pages.retain(|addr, _| *addr < end || *addr >= old_end);
            self.blocks
                .retain(|addr, _| *addr < end || *addr >= old_end);
            if end != start {
                let last = self.query(end - 1);
                self.blocks
                    .get_mut(&last.start)
                    .ok_or(Fault::Unmapped)?
                    .size = end - last.start;
            }
        }
        Ok(())
    }
    /// Split one mapping without making writable guest pages executable.
    pub fn protect(&mut self, start: u64, size: u64, value: Permissions) -> Result<()> {
        let b = self.within(start, size)?;
        if !matches!(b.state, State::Heap | State::CodeMutable)
            || b.attributes != 0
            || value == Permissions::ReadExecute
        {
            return Err(Fault::Permission);
        }
        if b.permissions == value {
            return Ok(());
        }
        self.room(b, start, size, 1)?;
        self.replace(
            b,
            start,
            size,
            Some(Block {
                permissions: value,
                ..b
            }),
        );
        self.coalesce();
        Ok(())
    }

    fn within(&self, start: u64, size: u64) -> Result<Block> {
        let end = Self::range(start, size)?;
        let block = self.query(start);
        if block.state == State::Unmapped || end > block.end() {
            return Err(Fault::Permission);
        }
        Ok(block)
    }

    // Check metadata capacity before changing either side of a loan.
    fn room(&self, b: Block, start: u64, size: u64, inserted: usize) -> Result<()> {
        let remaining = usize::from(start > b.start) + usize::from(start + size < b.end());
        if self.blocks.len() - 1 + remaining + inserted > MAX_BLOCKS {
            return Err(Fault::Capacity);
        }
        Ok(())
    }

    fn replace(&mut self, b: Block, start: u64, size: u64, replacement: Option<Block>) {
        let end = start + size;
        self.blocks.remove(&b.start);
        if b.start < start {
            self.blocks.insert(
                b.start,
                Block {
                    size: start - b.start,
                    ..b
                },
            );
        }
        if let Some(v) = replacement {
            self.blocks.insert(start, Block { start, size, ..v });
        }
        if end < b.end() {
            self.blocks.insert(
                end,
                Block {
                    start: end,
                    size: b.end() - end,
                    return_to: b.return_to.map(|a| a + (end - b.start)),
                    ..b
                },
            );
        }
    }

    /// KPageTableBase.SetMemoryAttribute. Cacheability is recorded for
    /// queries. This CPU has a single coherent, serialized view of data.
    pub(super) fn set_attributes(
        &mut self,
        start: u64,
        size: u64,
        mask: u8,
        value: u8,
    ) -> Result<()> {
        let b = self.within(start, size)?;
        if mask & !(UNCACHED | PERMISSION_LOCKED) != 0
            || value & !mask != 0
            || (mask ^ value) & PERMISSION_LOCKED != 0
            || b.attributes & BORROWED != 0
            || (mask & UNCACHED != 0 && !matches!(b.state, State::Heap | State::CodeMutable))
            || (mask & PERMISSION_LOCKED != 0 && b.state != State::CodeMutable)
        {
            return Err(Fault::Permission);
        }
        let attributes = (b.attributes & !mask) | value;
        if attributes == b.attributes {
            return Ok(());
        }
        self.room(b, start, size, 1)?;
        self.replace(b, start, size, Some(Block { attributes, ..b }));
        self.coalesce();
        Ok(())
    }

    // There is one accessible owner at a time. Move the backing boxes,
    // retaining zero-fill for any untouched pages, with no second copy.
    fn relocate(&mut self, src: u64, dst: u64, size: u64) {
        let end = src + size;
        let keys: Vec<_> = if size / PAGE <= self.pages.len() as u64 {
            (src..end)
                .step_by(PAGE as usize)
                .filter(|k| self.pages.contains_key(k))
                .collect()
        } else {
            self.pages
                .keys()
                .copied()
                .filter(|k| (src..end).contains(k))
                .collect()
        };
        for key in keys {
            let page = self.pages.remove(&key).expect("selected existing page");
            let existing = self.pages.insert(dst + (key - src), page);
            debug_assert!(existing.is_none());
        }
    }

    /// SVC MapMemory borrows a writable source for a new thread's stack.
    pub(super) fn lend(&mut self, dst: u64, src: u64, size: u64) -> Result<()> {
        let source = self.within(src, size)?;
        let end = Self::range(dst, size)?;
        let target = self.query(dst);
        if !matches!(source.state, State::Heap | State::CodeMutable)
            || source.permissions != Permissions::ReadWrite
            || source.attributes != 0
            || target.state != State::Unmapped
            || end > target.end()
        {
            return Err(Fault::Permission);
        }
        self.room(source, src, size, 2)?;
        self.replace(
            source,
            src,
            size,
            Some(Block {
                attributes: BORROWED,
                permissions: Permissions::None,
                ..source
            }),
        );
        self.blocks.insert(
            dst,
            Block {
                start: dst,
                size,
                state: State::Stack,
                permissions: Permissions::ReadWrite,
                attributes: 0,
                return_to: Some(src),
            },
        );
        self.relocate(src, dst, size);
        self.coalesce();
        Ok(())
    }

    /// The stack may be returned a page at a time, but it can only go
    /// back to the exact range that was lent. Never unmap the main stack.
    pub(super) fn give_back(&mut self, dst: u64, src: u64, size: u64) -> Result<()> {
        let source = self.within(src, size)?;
        let target = self.within(dst, size)?;
        let delta = dst - target.start;
        if source.permissions != Permissions::None
            || source.attributes != BORROWED
            || target.state != State::Stack
            || target.attributes != 0
            || target.return_to.map(|a| a + delta) != Some(src)
        {
            return Err(Fault::Permission);
        }
        let extra = usize::from(target.start < dst) + usize::from(target.end() > dst + size);
        self.room(source, src, size, extra)?;
        self.replace(target, dst, size, None);
        self.replace(
            source,
            src,
            size,
            Some(Block {
                attributes: 0,
                permissions: Permissions::ReadWrite,
                ..source
            }),
        );
        self.relocate(dst, src, size);
        self.coalesce();
        Ok(())
    }

    /// Match the guest's memory block accounting (64-byte records,
    /// including gaps). This is distinct from the host's sparse page count.
    pub(super) fn metadata_bytes(&self) -> u64 {
        let mut cursor = 0;
        let mut records = 0;
        for b in self.blocks.values() {
            records += 1 + u64::from(b.start > cursor);
            cursor = b.end();
        }
        records += u64::from(cursor < LIMIT);
        (records * 0x40).div_ceil(PAGE) * PAGE
    }

    /// MapPhysicalMemory covers only holes in the alias region. Existing
    /// pages keep all data, attributes and permissions. Plan the complete
    /// interval before adding blocks or releasing a single byte.
    pub(super) fn physical(
        &mut self,
        start: u64,
        size: u64,
        release: bool,
        budget: u64,
    ) -> Result<u64> {
        let end = Self::range(start, size)?;
        let mut change = Vec::new();
        let mut total = 0;
        let mut cursor = start;
        let mut count = self.blocks.len();
        while cursor < end {
            let b = self.query(cursor);
            let next = end.min(b.end());
            if release && b.state != State::Unmapped {
                if b.state != State::Heap || b.attributes != 0 {
                    return Err(Fault::Permission);
                }
                total += next - cursor;
                count = count - 1 + usize::from(cursor > b.start) + usize::from(next < b.end());
                change.push((b, cursor, next - cursor));
            } else if !release && b.state == State::Unmapped {
                total += next - cursor;
                count += 1;
                change.push((b, cursor, next - cursor));
            }
            cursor = next;
        }
        if total > budget {
            return Err(Fault::Budget);
        }
        if total == 0 {
            return Ok(0);
        }
        if count > MAX_BLOCKS {
            return Err(Fault::Capacity);
        }
        for (b, at, n) in change {
            if release {
                self.replace(b, at, n, None);
            } else {
                self.blocks.insert(
                    at,
                    Block {
                        start: at,
                        size: n,
                        state: State::Heap,
                        permissions: Permissions::ReadWrite,
                        attributes: 0,
                        return_to: None,
                    },
                );
            }
        }
        if release {
            self.pages.retain(|addr, _| !(start..end).contains(addr));
        }
        self.coalesce();
        Ok(total)
    }

    fn coalesce(&mut self) {
        let mut merged = BTreeMap::<u64, Block>::new();
        for b in self.blocks.values() {
            if let Some(mut prev) = merged.last_entry() {
                let prev = prev.get_mut();
                if matches!(b.state, State::Heap | State::CodeMutable)
                    && prev.attributes == b.attributes
                    && prev.end() == b.start
                    && prev.state == b.state
                    && prev.permissions == b.permissions
                {
                    prev.size += b.size;
                    continue;
                }
            }
            merged.insert(b.start, *b);
        }
        self.blocks = merged;
    }
    pub fn check(&self, addr: u64, length: usize, requested: Permissions) -> Result<()> {
        let end = addr
            .checked_add(length as u64)
            .filter(|v| *v <= LIMIT)
            .ok_or(Fault::Range)?;
        let mut at = addr;
        while at < end {
            let block = self.query(at);
            if matches!(block.state, State::Reserved | State::Unmapped) {
                return Err(Fault::Unmapped);
            }
            if !block.permissions.allows(requested) {
                return Err(Fault::Permission);
            }
            at = block.end();
        }
        Ok(())
    }
    fn get(&self, addr: u64, dst: &mut [u8], perm: Permissions) -> Result<()> {
        self.check(addr, dst.len(), perm)?;
        let mut done = 0;
        while done < dst.len() {
            let at = addr + done as u64;
            let base = at & !(PAGE - 1);
            let offset = (at - base) as usize;
            let take = (dst.len() - done).min(PAGE as usize - offset);
            if let Some(page) = self.pages.get(&base) {
                dst[done..done + take].copy_from_slice(&page[offset..offset + take])
            } else {
                dst[done..done + take].fill(0)
            }
            done += take;
        }
        Ok(())
    }
    pub fn bytes<const N: usize>(&self, addr: u64) -> Result<[u8; N]> {
        let mut data = [0; N];
        self.get(addr, &mut data, Permissions::Read)?;
        Ok(data)
    }
    pub fn string(&self, addr: u64, limit: usize) -> Result<String> {
        if limit > 0x1000 {
            return Err(Fault::Range);
        }
        let mut out = Vec::new();
        for i in 0..limit {
            let b = self.bytes::<1>(addr.checked_add(i as u64).ok_or(Fault::Range)?)?[0];
            if b == 0 {
                return String::from_utf8(out).map_err(|_| Fault::Range);
            }
            out.push(b);
        }
        Err(Fault::Range)
    }
    pub fn update_shared(&mut self, addr: u64, data: &[u8]) -> Result<()> {
        let block = self.query(addr);
        if block.state != State::Shared || block.start != addr || data.len() as u64 > block.size {
            return Err(Fault::Range);
        }
        self.put(addr, data, true)
    }
    pub(crate) fn update_shared_page(
        &mut self,
        base: u64,
        offset: usize,
        data: &[u8],
    ) -> Result<()> {
        let block = self.query(base);
        if block.state != State::Shared
            || block.start != base
            || data.len() > PAGE as usize
            || !offset.is_multiple_of(PAGE as usize)
            || offset
                .checked_add(data.len())
                .is_none_or(|n| n as u64 > block.size)
        {
            return Err(Fault::Range);
        }
        self.put(base + offset as u64, data, true)
    }

    /// Reserve writable pages without changing their contents. A later
    /// service reply cannot run out of page budget after a handle is issued.
    pub(crate) fn reserve_output(&mut self, addr: u64, len: usize) -> Result<()> {
        self.check(addr, len, Permissions::ReadWrite)?;
        if len == 0 {
            return Ok(());
        }
        let first = addr & !(PAGE - 1);
        let last = (addr + len as u64 - 1) & !(PAGE - 1);
        let pages = || (first..=last).step_by(PAGE as usize);
        let n = pages().filter(|p| !self.pages.contains_key(p)).count();
        if n > MAX_WRITTEN - self.pages.len() {
            return Err(Fault::Capacity);
        }
        self.pages.try_reserve(n).map_err(|_| Fault::Capacity)?;
        for page in pages() {
            self.pages
                .entry(page)
                .or_insert_with(|| Box::new([0; PAGE as usize]));
        }
        Ok(())
    }
    fn put(&mut self, addr: u64, src: &[u8], kernel: bool) -> Result<()> {
        self.check(
            addr,
            src.len(),
            if kernel {
                Permissions::None
            } else {
                Permissions::ReadWrite
            },
        )?;
        if src.is_empty() {
            return Ok(());
        }
        let mut page_base = addr & !(PAGE - 1);
        let end = addr + src.len() as u64;
        let mut need = 0;
        while page_base < end {
            if !self.pages.contains_key(&page_base) {
                need += 1;
                if need + self.pages.len() > MAX_WRITTEN {
                    return Err(Fault::Capacity);
                }
            }
            page_base += PAGE;
        }
        self.pages.try_reserve(need).map_err(|_| Fault::Capacity)?;
        let mut done = 0;
        while done < src.len() {
            let at = addr + done as u64;
            let base = at & !(PAGE - 1);
            let offset = (at - base) as usize;
            let take = (src.len() - done).min(PAGE as usize - offset);
            let page = self
                .pages
                .entry(base)
                .or_insert_with(|| Box::new([0; PAGE as usize]));
            page[offset..offset + take].copy_from_slice(&src[done..done + take]);
            done += take;
        }
        Ok(())
    }
}
impl Memory for AddressSpace {
    type Error = Fault;
    fn read(&mut self, addr: u64, dst: &mut [u8]) -> Result<()> {
        self.get(addr, dst, Permissions::Read)
    }
    fn fetch(&mut self, addr: u64, dst: &mut [u8]) -> Result<()> {
        if dst.len() != 4 || addr & 3 != 0 || !(PAGE..LIMIT).contains(&addr) {
            return self.get(addr, dst, Permissions::ReadExecute);
        }
        let base = addr & !(LINE as u64 - 1);
        let index = (base as usize / LINE) & (LINES - 1);
        if self.instructions.tags[index] != base {
            let block = self.query(addr);
            if block.state != State::CodeStatic || block.permissions != Permissions::ReadExecute {
                return self.get(addr, dst, Permissions::ReadExecute);
            }
            // LINE divides PAGE and all mappings start and end on pages.
            // One mapping and permission check covers the entire line.
            let page = base & !(PAGE - 1);
            let bytes = &mut self.instructions.data[index];
            if let Some(data) = self.pages.get(&page) {
                let at = (base - page) as usize;
                bytes.copy_from_slice(&data[at..at + LINE]);
            } else {
                bytes.fill(0);
            }
            self.instructions.tags[index] = base;
            #[cfg(test)]
            {
                self.instructions.fills += 1;
            }
        }
        let offset = (addr - base) as usize;
        dst.copy_from_slice(&self.instructions.data[index][offset..offset + 4]);
        Ok(())
    }
    fn write(&mut self, addr: u64, src: &[u8]) -> Result<()> {
        self.put(addr, src, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_stack_can_be_returned_in_sections_without_copying_untouched_pages() {
        let mut m = AddressSpace::new();
        let heap = PAGE;
        let stack = super::super::STACK_REGION;
        let src = heap + PAGE;
        m.resize_heap(heap, 0, 6 * PAGE).unwrap();
        m.write(src, &[9]).unwrap();
        m.write(src + PAGE * 2 + 5, &[6]).unwrap();
        let before = m.allocated();
        let box_before = m.pages[&src].as_ptr();
        m.lend(stack, src, 3 * PAGE).unwrap();
        assert_eq!(m.allocated(), before);
        assert_eq!(m.pages[&stack].as_ptr(), box_before);
        assert_eq!(m.bytes::<1>(src), Err(Fault::Permission));
        assert_eq!(m.query(src).info()[20], BORROWED);
        assert_eq!(m.bytes::<1>(stack).unwrap(), [9]);
        assert_eq!(m.bytes::<1>(stack + PAGE).unwrap(), [0]);
        assert!(m.protect(src, 3 * PAGE, Permissions::ReadWrite).is_err());
        assert!(m.set_attributes(src, PAGE, UNCACHED, UNCACHED).is_err());
        assert!(m.unmap(stack, 3 * PAGE, State::Stack).is_err());
        assert!(m.resize_heap(heap, 6 * PAGE, 2 * PAGE).is_err());
        m.write(stack + PAGE, &[22]).unwrap();
        assert!(m.give_back(stack + PAGE, src, PAGE).is_err());
        assert!(m.give_back(stack, src, 4 * PAGE).is_err());
        m.give_back(stack + PAGE, src + PAGE, PAGE).unwrap();
        assert_eq!(m.bytes::<1>(src + PAGE).unwrap(), [22]);
        assert!(m.bytes::<1>(stack + PAGE).is_err());
        m.give_back(stack + 2 * PAGE, src + 2 * PAGE, PAGE).unwrap();
        m.give_back(stack, src, PAGE).unwrap();
        assert_eq!(m.bytes::<1>(src + 2 * PAGE + 5).unwrap(), [6]);
        assert_eq!(m.query(heap).size, 6 * PAGE);
        assert_eq!(m.query(src).attributes, 0);
        assert_eq!(m.allocated(), before + PAGE);
        m.resize_heap(heap, 6 * PAGE, 0).unwrap();
        assert_eq!(m.allocated(), 0);
    }

    #[test]
    fn attributes_split_heap_blocks_and_do_not_spread_to_new_allocations() {
        let mut m = AddressSpace::new();
        m.resize_heap(PAGE, 0, PAGE * 2).unwrap();
        let src = 2 * PAGE;
        m.set_attributes(src, PAGE, UNCACHED, UNCACHED).unwrap();
        assert_eq!(m.query(src).info()[20..24], [8, 0, 0, 0]);
        assert!(m.lend(5 * PAGE, src, PAGE).is_err());
        assert!(m.protect(src, PAGE, Permissions::Read).is_err());
        assert!(
            m.set_attributes(src, PAGE, PERMISSION_LOCKED, PERMISSION_LOCKED)
                .is_err()
        );
        m.resize_heap(PAGE, 2 * PAGE, 3 * PAGE).unwrap();
        assert_eq!(m.query(3 * PAGE).attributes, 0);
        m.set_attributes(src, PAGE, UNCACHED, 0).unwrap();
        assert_eq!(m.query(src).size, 3 * PAGE);
        m.map(
            6 * PAGE,
            2 * PAGE,
            State::CodeMutable,
            Permissions::ReadWrite,
        )
        .unwrap();
        m.set_attributes(6 * PAGE, PAGE, PERMISSION_LOCKED, PERMISSION_LOCKED)
            .unwrap();
        assert!(m.protect(6 * PAGE, PAGE, Permissions::Read).is_err());
        assert!(
            m.set_attributes(6 * PAGE, PAGE, PERMISSION_LOCKED, 0)
                .is_err()
        );
        assert_eq!(m.query(6 * PAGE).attributes, PERMISSION_LOCKED);
        m.protect(7 * PAGE, PAGE, Permissions::Read).unwrap();
    }

    #[test]
    fn no_partial_loan_or_implicit_stack_when_a_range_is_invalid() {
        let mut m = AddressSpace::new();
        m.map(PAGE, 2 * PAGE, State::CodeMutable, Permissions::ReadWrite)
            .unwrap();
        m.map(6 * PAGE, PAGE, State::Stack, Permissions::ReadWrite)
            .unwrap();
        m.write(PAGE, &[81]).unwrap();
        assert!(m.lend(5 * PAGE, PAGE, 2 * PAGE).is_err());
        assert!(m.lend(5 * PAGE, PAGE, 3 * PAGE).is_err());
        assert!(m.lend(6 * PAGE, PAGE, PAGE).is_err());
        assert!(m.lend(4 * PAGE + 1, PAGE, PAGE).is_err());
        assert!(m.lend(LIMIT - PAGE, PAGE, 2 * PAGE).is_err());
        assert_eq!(m.bytes::<1>(PAGE).unwrap(), [81]);
        m.lend(5 * PAGE, PAGE, PAGE).unwrap();
        assert!(m.give_back(6 * PAGE, PAGE, PAGE).is_err());
        m.give_back(5 * PAGE, PAGE, PAGE).unwrap();
        assert_eq!(m.query(PAGE).state, State::CodeMutable);
        assert_eq!(m.bytes::<1>(PAGE).unwrap(), [81]);
    }

    #[test]
    fn physical_mapping_only_fills_holes_and_releasing_subranges_discards_their_bytes() {
        let mut m = AddressSpace::new();
        let at = super::super::ALIAS_REGION;
        assert_eq!(m.physical(at + PAGE, PAGE, false, PAGE), Ok(PAGE));
        m.write(at + PAGE, &[31]).unwrap();
        m.protect(at + PAGE, PAGE, Permissions::Read).unwrap();
        assert_eq!(m.physical(at, 3 * PAGE, false, PAGE), Err(Fault::Budget));
        assert_eq!(m.query(at).state, State::Unmapped);
        assert_eq!(m.physical(at, 3 * PAGE, false, 2 * PAGE), Ok(2 * PAGE));
        assert_eq!(m.physical(at, 3 * PAGE, false, 0), Ok(0));
        assert_eq!(m.read(at + PAGE, &mut [0; 1]), Ok(()));
        assert_eq!(m.bytes::<1>(at + PAGE).unwrap(), [31]);
        assert!(m.write(at + PAGE, &[2]).is_err());
        assert_eq!(m.allocated(), PAGE);
        m.write(at, &[8]).unwrap();
        m.write(at + 2 * PAGE, &[9]).unwrap();
        assert_eq!(m.physical(at + PAGE, PAGE, true, 3 * PAGE), Ok(PAGE));
        assert!(m.bytes::<1>(at + PAGE).is_err());
        assert_eq!(m.bytes::<1>(at).unwrap(), [8]);
        assert_eq!(m.bytes::<1>(at + 2 * PAGE).unwrap(), [9]);
        assert_eq!(m.physical(at, 3 * PAGE, false, PAGE), Ok(PAGE));
        assert_eq!(m.bytes::<1>(at + PAGE).unwrap(), [0]);
        assert_eq!(m.physical(at, 4 * PAGE, true, 3 * PAGE), Ok(3 * PAGE));
        assert_eq!(m.physical(at, 4 * PAGE, true, 0), Ok(0));
        assert_eq!(m.allocated(), 0);
    }
    #[test]
    fn a_failed_release_preserves_the_entire_mapping() {
        let mut m = AddressSpace::new();
        let at = super::super::ALIAS_REGION;
        m.map(at + 3 * PAGE, PAGE, State::Shared, Permissions::Read)
            .unwrap();
        assert_eq!(m.physical(at, 4 * PAGE, false, 3 * PAGE).unwrap(), 3 * PAGE);
        m.write(at, &[45]).unwrap();
        assert_eq!(
            m.physical(at, 4 * PAGE, true, 4 * PAGE),
            Err(Fault::Permission)
        );
        assert_eq!(m.bytes::<1>(at).unwrap(), [45]);
        m.set_attributes(at + 2 * PAGE, PAGE, UNCACHED, UNCACHED)
            .unwrap();
        assert_eq!(
            m.physical(at, 3 * PAGE, true, 3 * PAGE),
            Err(Fault::Permission)
        );
        assert_eq!(m.bytes::<1>(at).unwrap(), [45]);
        assert_eq!(m.query(at + PAGE).permissions, Permissions::ReadWrite);
        assert_eq!(m.query(at + 3 * PAGE).state, State::Shared);
        assert_eq!(m.metadata_bytes(), PAGE);
    }

    #[test]
    fn a_repeated_loop_needs_only_one_static_lookup_per_line() {
        let mut space = AddressSpace::new();
        let block = (0..128u8).collect::<Vec<_>>();
        space
            .map_image(
                PAGE,
                &block,
                PAGE,
                State::CodeStatic,
                Permissions::ReadExecute,
            )
            .unwrap();
        let mut instruction = [0; 4];
        for _ in 0..128 {
            for address in (0..128).step_by(4) {
                space
                    .fetch(PAGE + address as u64, &mut instruction)
                    .unwrap();
                assert_eq!(instruction, block[address..address + 4]);
            }
        }
        assert_eq!(space.instructions.fills, 2);
        assert_eq!(space.allocated(), PAGE);
    }

    #[test]
    fn replacing_or_removing_a_code_page_forgets_its_old_contents() {
        let mut space = AddressSpace::new();
        let mut out = [0; 4];
        for byte in [0x33, 0x7a] {
            space
                .map_image(
                    PAGE,
                    &[byte; 4],
                    PAGE,
                    State::CodeStatic,
                    Permissions::ReadExecute,
                )
                .unwrap();
            space.fetch(PAGE, &mut out).unwrap();
            assert_eq!(out, [byte; 4]);
            assert_eq!(space.write(PAGE, &[1]), Err(Fault::Permission));
            space.unmap(PAGE, PAGE, State::CodeStatic).unwrap();
            assert_eq!(space.fetch(PAGE, &mut out), Err(Fault::Unmapped));
        }
        space
            .map_image(PAGE, &[9; 4], PAGE, State::CodeStatic, Permissions::Read)
            .unwrap();
        assert_eq!(space.fetch(PAGE, &mut out), Err(Fault::Permission));
        assert_eq!(space.instructions.fills, 2);
    }

    #[test]
    fn unusual_reads_preserve_the_original_memory_checks() {
        let mut space = AddressSpace::new();
        space
            .map(PAGE, PAGE, State::CodeStatic, Permissions::ReadExecute)
            .unwrap();
        let mut out = [0x55; 4];
        for addr in [0, 4, PAGE - 4, PAGE * 2, LIMIT - 4, LIMIT, u64::MAX - 3] {
            assert!(space.fetch(addr, &mut out).is_err());
        }
        assert_eq!(out, [0x55; 4]);
        assert_eq!(space.fetch(PAGE * 2 - 3, &mut out), Err(Fault::Unmapped));
        assert_eq!(space.fetch(PAGE * 2 - 4, &mut [0; 8]), Err(Fault::Unmapped));
        space.fetch(PAGE * 2 - 4, &mut out).unwrap();
        assert_eq!(out, [0; 4]);
        assert_eq!(space.allocated(), 0);
        assert_eq!(space.instructions.fills, 1);
        space
            .map_image(
                2 * PAGE,
                &[3; 4],
                PAGE,
                State::Shared,
                Permissions::ReadExecute,
            )
            .unwrap();
        space.fetch(2 * PAGE, &mut out).unwrap();
        space.update_shared(2 * PAGE, &[4; 4]).unwrap();
        space.fetch(2 * PAGE, &mut out).unwrap();
        assert_eq!(out, [4; 4]);
        assert_eq!(space.instructions.fills, 1);
    }

    #[test]
    fn write_is_checked_before_any_page_changes() {
        let mut m = AddressSpace::new();
        m.map(PAGE, PAGE, State::Heap, Permissions::ReadWrite)
            .unwrap();
        assert!(m.write(PAGE * 2 - 2, &[1; 4]).is_err());
        assert_eq!(m.bytes::<2>(PAGE * 2 - 2).unwrap(), [0; 2]);
        assert_eq!(m.allocated(), 0);
        assert!(m.fetch(PAGE, &mut [0; 4]).is_err());
    }
    #[test]
    fn permissions_split_and_rejoin() {
        let mut m = AddressSpace::new();
        m.map(PAGE, 3 * PAGE, State::Heap, Permissions::ReadWrite)
            .unwrap();
        m.protect(PAGE * 2, PAGE, Permissions::Read).unwrap();
        assert_eq!(m.query(PAGE * 2 - 1).size, PAGE);
        assert!(m.write(PAGE * 2, &[1]).is_err());
        m.protect(PAGE * 2, PAGE, Permissions::ReadWrite).unwrap();
        assert_eq!(m.query(PAGE).size, 3 * PAGE);
    }
    #[test]
    fn protection_preserves_independent_shared_mappings() {
        let mut m = AddressSpace::new();
        for p in [PAGE, 2 * PAGE] {
            m.map(p, PAGE, State::Shared, Permissions::Read).unwrap();
        }
        m.resize_heap(3 * PAGE, 0, 3 * PAGE).unwrap();
        m.protect(4 * PAGE, PAGE, Permissions::None).unwrap();
        m.update_shared_page(2 * PAGE, 0, &[57]).unwrap();
        assert_eq!(m.bytes::<1>(2 * PAGE).unwrap(), [57]);
        assert_eq!(
            m.update_shared_page(PAGE, PAGE as usize, &[37]),
            Err(Fault::Range)
        );
        m.unmap(PAGE, PAGE, State::Shared).unwrap();
        m.unmap(2 * PAGE, PAGE, State::Shared).unwrap();
    }
    #[test]
    fn resizing_across_a_split_preserves_only_surviving_pages() {
        let mut m = AddressSpace::new();
        m.resize_heap(PAGE, 0, 3 * PAGE).unwrap();
        m.write(3 * PAGE, &[42]).unwrap();
        m.protect(2 * PAGE, 2 * PAGE, Permissions::Read).unwrap();
        m.resize_heap(PAGE, 3 * PAGE, 4 * PAGE).unwrap();
        assert_eq!(m.query(2 * PAGE).permissions, Permissions::Read);
        m.write(4 * PAGE, &[27]).unwrap();
        m.resize_heap(PAGE, 4 * PAGE, 2 * PAGE).unwrap();
        assert_eq!(m.query(2 * PAGE).size, PAGE);
        m.resize_heap(PAGE, 2 * PAGE, 4 * PAGE).unwrap();
        assert_eq!(m.bytes::<1>(3 * PAGE).unwrap(), [0]);
        assert_eq!(m.bytes::<1>(4 * PAGE).unwrap(), [0]);
        m.map(5 * PAGE, PAGE, State::Stack, Permissions::ReadWrite)
            .unwrap();
        assert_eq!(m.resize_heap(PAGE, 4 * PAGE, 5 * PAGE), Err(Fault::Overlap));
        assert_eq!(m.query(4 * PAGE).state, State::Heap);
        m.resize_heap(PAGE, 4 * PAGE, 0).unwrap();
        assert_eq!(m.query(PAGE).state, State::Unmapped);
        assert_eq!(m.query(5 * PAGE).state, State::Stack);
    }
    #[test]
    fn shrink_discards_guest_bytes() {
        let mut m = AddressSpace::new();
        m.resize_heap(PAGE, 0, PAGE * 2).unwrap();
        m.write(PAGE * 2, &[42]).unwrap();
        m.resize_heap(PAGE, PAGE * 2, PAGE).unwrap();
        m.resize_heap(PAGE, PAGE, PAGE * 2).unwrap();
        assert_eq!(m.bytes::<1>(PAGE * 2).unwrap(), [0]);
    }
}
