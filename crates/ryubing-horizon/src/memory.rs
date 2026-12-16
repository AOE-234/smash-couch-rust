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

#[derive(Default)]
pub struct AddressSpace {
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
        self.pages.retain(|k, _| *k < start || *k >= end);
        self.blocks.remove(&start);
        Ok(())
    }
    pub fn resize_heap(&mut self, start: u64, old: u64, new: u64) -> Result<()> {
        if old == new {
            return Ok(());
        }
        if old == 0 {
            return self.map(start, new, State::Heap, Permissions::ReadWrite);
        }
        if new == 0 {
            return self.unmap(start, old, State::Heap);
        }
        let end = Self::range(start, new)?;
        let block = self.blocks.get(&start).ok_or(Fault::Unmapped)?;
        if block.size != old || block.state != State::Heap {
            return Err(Fault::Range);
        }
        if new > old {
            if let Some((next, _)) = self.blocks.range((start + 1)..).next()
                && *next < end
            {
                return Err(Fault::Overlap);
            }
        } else {
            self.pages
                .retain(|addr, _| *addr < end || *addr >= start + old);
        }
        self.blocks.get_mut(&start).ok_or(Fault::Unmapped)?.size = new;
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
                if prev.end() == b.start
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
        self.get(addr, dst, Permissions::ReadExecute)
    }
    fn write(&mut self, addr: u64, src: &[u8]) -> Result<()> {
        self.put(addr, src, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn shrink_discards_guest_bytes() {
        let mut m = AddressSpace::new();
        m.resize_heap(PAGE, 0, PAGE * 2).unwrap();
        m.write(PAGE * 2, &[42]).unwrap();
        m.resize_heap(PAGE, PAGE * 2, PAGE).unwrap();
        m.resize_heap(PAGE, PAGE, PAGE * 2).unwrap();
        assert_eq!(m.bytes::<1>(PAGE * 2).unwrap(), [0]);
    }
}
