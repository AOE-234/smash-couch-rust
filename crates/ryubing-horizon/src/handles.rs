//! KHandleTable uses a 15-bit slot index and a nonzero generation.
//! Closing a handle invalidates its earlier copies when the slot is reused.
use std::collections::BTreeMap;
pub const CURRENT_THREAD: u32 = 0xffff_8000;
pub const CURRENT_PROCESS: u32 = 0xffff_8001;
#[derive(Debug)]
pub struct Handles<T> {
    entries: BTreeMap<u16, (u16, T)>,
    next: u16,
    capacity: u16,
}
impl<T> Handles<T> {
    pub fn new(capacity: u16) -> Option<Self> {
        (capacity <= 1024).then_some(Self {
            entries: BTreeMap::new(),
            next: 1,
            capacity: if capacity == 0 { 1024 } else { capacity },
        })
    }
    pub fn is_full(&self) -> bool {
        self.entries.len() >= usize::from(self.capacity)
    }
    pub fn insert(&mut self, value: T) -> Option<u32> {
        let index = (0..self.capacity).find(|i| !self.entries.contains_key(i))?;
        let generation = self.next;
        self.next = if generation == 0x7fff {
            1
        } else {
            generation + 1
        };
        self.entries.insert(index, (generation, value));
        Some(((generation as u32) << 15) | index as u32)
    }
    fn index(&self, handle: u32) -> Option<u16> {
        let index = (handle & 0x7fff) as u16;
        let id = handle >> 15;
        if id == 0 || id > 0x7fff {
            return None;
        }
        self.entries
            .get(&index)
            .filter(|(g, _)| *g as u32 == id)
            .map(|_| index)
    }
    pub fn get(&self, handle: u32) -> Option<&T> {
        self.entries.get(&self.index(handle)?).map(|(_, v)| v)
    }
    pub fn get_mut(&mut self, handle: u32) -> Option<&mut T> {
        let i = self.index(handle)?;
        self.entries.get_mut(&i).map(|(_, v)| v)
    }
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.values().map(|(_, object)| object)
    }
    pub fn close(&mut self, handle: u32) -> Option<T> {
        let i = self.index(handle)?;
        self.entries.remove(&i).map(|(_, v)| v)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_or_special_handle_cannot_alias() {
        let mut h = Handles::new(1).unwrap();
        let id = h.insert(4).unwrap();
        assert!(h.insert(3).is_none());
        assert_eq!(h.close(id), Some(4));
        let fresh = h.insert(9).unwrap();
        assert_ne!(id, fresh);
        assert!(h.get(id).is_none());
        assert!(h.close(CURRENT_THREAD).is_none());
        assert_eq!(h.get(fresh), Some(&9));
    }
}
