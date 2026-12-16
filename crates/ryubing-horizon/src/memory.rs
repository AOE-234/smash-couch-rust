//! Sparse 39-bit memory. Follows Ryubing's KPageTableBase, KMemoryBlock
//! and MemoryState, with a checked host implementation of each guest access.
use ryubing_cpu::Memory;
use std::collections::{BTreeMap, HashMap};

pub const PAGE: u64 = 0x1000;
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
        if old.size != size || old.state != expected {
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
            if b.state != State::Heap || b.end() > old_end {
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
            if last.permissions == Permissions::ReadWrite {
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
        let end = Self::range(start, size)?;
        let b = self.query(start);
        if end > b.end()
            || !matches!(b.state, State::Heap | State::CodeMutable)
            || value == Permissions::ReadExecute
        {
            return Err(Fault::Permission);
        }
        if self.blocks.len() + 2 > MAX_BLOCKS {
            return Err(Fault::Capacity);
        }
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
        self.blocks.insert(
            start,
            Block {
                start,
                size,
                permissions: value,
                ..b
            },
        );
        if end < b.end() {
            self.blocks.insert(
                end,
                Block {
                    start: end,
                    size: b.end() - end,
                    ..b
                },
            );
        }
        self.coalesce();
        Ok(())
    }
    fn coalesce(&mut self) {
        let mut merged = BTreeMap::<u64, Block>::new();
        for b in self.blocks.values() {
            if let Some(mut prev) = merged.last_entry() {
                let prev = prev.get_mut();
                if b.state == State::Heap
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
