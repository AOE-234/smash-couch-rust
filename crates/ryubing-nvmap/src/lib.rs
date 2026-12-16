#![forbid(unsafe_code)]

//! Guest NvMap objects and NvHostAsGpu address translation.
//!
//! One Driver represents one guest ownership domain and one GPU address space.
//! All addresses are guest addresses. Only metadata is stored here.
//!
//! The caller supplies a backing validator. It must authorize the entire
//! requested CPU interval for the indicated object, including permissions,
//! ownership, heap and allocation flags. Checking just the endpoints of a
//! sparse interval is insufficient.
//!
//! The caller must serialize guest memory changes with translation and use.
//! No returned address is a host pointer or a permanent memory pin.

use std::collections::BTreeMap;

/// These tables hold guest-selected metadata independently of page memory.
const MAX_OBJECTS: usize = 4096;
const MAX_REGIONS: usize = 8192;
const MAX_KIND_BOUNDARIES: usize = 16384;
pub const PAGE: u64 = 0x1000;
pub const BIG_PAGE: u64 = 0x10000;
pub const VA_START: u64 = 0x1_0000_0000;
pub const VA_SPLIT: u64 = 0x4_0000_0000;
pub const VA_END: u64 = 1 << 37;

pub const FIXED_OFFSET: u32 = 1;
pub const REMAP_SUB_RANGE: u32 = 0x100;
pub const NOT_FREED_YET: u32 = 1;

pub type Handle = u32;
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidInput,
    InvalidSize,
    InvalidAddress,
    OutOfMemory,
    Busy,
    NotSupported,
    NotImplemented,
}

use Error::*;

/// Guest ioctl words. The number occupies bits 0..7, type 8..15,
/// argument size 16..29, and direction 30..31.
pub mod ioctl {
    pub const CREATE: u32 = 0xc008_0101;
    pub const FROM_ID: u32 = 0xc008_0103;
    pub const ALLOC: u32 = 0xc020_0104;
    pub const FREE: u32 = 0xc018_0105;
    pub const PARAM: u32 = 0xc00c_0109;
    pub const GET_ID: u32 = 0xc008_010e;

    pub const BIND_CHANNEL: u32 = 0x4004_4101;
    pub const ALLOC_SPACE: u32 = 0xc018_4102;
    pub const FREE_SPACE: u32 = 0xc010_4103;
    pub const UNMAP_BUFFER: u32 = 0xc008_4105;
    pub const MAP_BUFFER_EX: u32 = 0xc028_4106;
    pub const GET_VA_REGIONS: u32 = 0xc040_4108;
    pub const INITIALIZE_EX: u32 = 0x4028_4109;
    pub const REMAP_ONE: u32 = 0xc014_4114;

    pub const fn number(raw: u32) -> u8 {
        raw as u8
    }

    pub const fn magic(raw: u32) -> u8 {
        (raw >> 8) as u8
    }

    pub const fn size(raw: u32) -> usize {
        ((raw >> 16) & 0x3fff) as usize
    }

    pub const fn direction(raw: u32) -> u8 {
        (raw >> 30) as u8
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub offset: u64,
    pub page_size: u32,
    pub pages: u64,
}

pub const REGIONS: [Region; 2] = [
    Region {
        offset: VA_START,
        page_size: PAGE as u32,
        pages: (VA_SPLIT - VA_START) / PAGE,
    },
    Region {
        offset: VA_SPLIT,
        page_size: BIG_PAGE as u32,
        pages: (VA_END - VA_SPLIT) / BIG_PAGE,
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Object {
    pub size: u32,
    pub align: u32,
    pub kind: u8,
    pub address: Option<u64>,
    pub refs: u64,
    pub heap_mask: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Allocation {
    pub handle: Handle,
    pub heap_mask: u32,
    pub flags: u32,
    pub align: u32,
    pub kind: u64,
    pub address: u64,
}

/// The extract supplies no NvMap heap-mask or allocation-flag definitions.
/// The parent must reject unsupported values in its authorization policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Backing {
    pub handle: Handle,
    pub object_base: u64,
    pub object_size: u32,
    pub address: u64,
    pub size: u64,
    pub heap_mask: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FreeInfo {
    pub address: u64,
    pub size: u32,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reservation {
    pub offset: u64,
    pub size: u64,
    pub page_size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapRequest {
    pub flags: u32,
    pub kind: u32,
    pub handle: Handle,
    pub page_size: u32,
    pub buffer_offset: u64,
    pub mapping_size: u64,
    pub offset: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mapping {
    pub offset: u64,
    pub size: u64,
    pub handle: Handle,
    pub buffer_offset: u64,
    pub cpu_address: u64,
    pub kind: u8,
    pub va_allocated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Remap {
    pub flags: u16,
    pub kind: u16,
    pub handle: Handle,
    pub map_offset: u32,
    pub gpu_offset: u32,
    pub pages: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Translation {
    pub handle: Handle,
    pub cpu_address: u64,
    pub object_offset: u64,
    pub kind: u8,
}

fn end(start: u64, size: u64) -> Result<u64> {
    if size == 0 {
        return Err(InvalidSize);
    }
    start.checked_add(size).ok_or(InvalidAddress)
}

fn align_up(value: u64, alignment: u64) -> Result<u64> {
    if !alignment.is_power_of_two() {
        return Err(InvalidInput);
    }
    let mask = alignment - 1;
    Ok(value.checked_add(mask).ok_or(InvalidAddress)? & !mask)
}

fn aligned(value: u64, alignment: u64) -> bool {
    alignment.is_power_of_two() && value & (alignment - 1) == 0
}

fn page_size(value: u32) -> Result<u64> {
    match u64::from(value) {
        PAGE => Ok(PAGE),
        BIG_PAGE => Ok(BIG_PAGE),
        _ => Err(InvalidInput),
    }
}

fn space_size(pages: u32, page: u32) -> Result<u64> {
    if pages == 0 {
        return Err(InvalidSize);
    }
    u64::from(pages)
        .checked_mul(page_size(page)?)
        .ok_or(InvalidSize)
}

fn va_range(start: u64, size: u64) -> Result<u64> {
    let limit = end(start, size)?;
    if start < VA_START || limit > VA_END {
        return Err(InvalidAddress);
    }
    Ok(limit)
}

fn backing(handle: Handle, object: Object, offset: u64, size: u64) -> Result<Backing> {
    let base = object.address.ok_or(InvalidAddress)?;
    if end(offset, size)? > u64::from(object.size) {
        return Err(InvalidAddress);
    }
    let address = base.checked_add(offset).ok_or(InvalidAddress)?;
    end(address, size)?;
    Ok(Backing {
        handle,
        object_base: base,
        object_size: object.size,
        address,
        size,
        heap_mask: object.heap_mask,
        flags: object.flags,
    })
}

fn authorize(range: Backing, valid: &mut impl FnMut(Backing) -> bool) -> Result<()> {
    if valid(range) {
        Ok(())
    } else {
        Err(InvalidAddress)
    }
}

/// Entries in each interval table are nonempty, disjoint and nonwrapping.
trait Interval {
    fn size(&self) -> u64;
}

impl Interval for Reservation {
    fn size(&self) -> u64 {
        self.size
    }
}

impl Interval for Mapping {
    fn size(&self) -> u64 {
        self.size
    }
}

fn containing<T: Interval>(table: &BTreeMap<u64, T>, address: u64) -> Option<&T> {
    let (&start, item) = table.range(..=address).next_back()?;
    (address - start < item.size()).then_some(item)
}

fn overlap_end<T: Interval>(table: &BTreeMap<u64, T>, start: u64, limit: u64) -> Option<u64> {
    let (&base, item) = table.range(..limit).next_back()?;
    let last = base.checked_add(item.size())?;
    (last > start).then_some(last)
}

#[derive(Debug, Default)]
pub struct Driver {
    last_id: Handle,
    objects: BTreeMap<Handle, Object>,
    display_owners: std::collections::BTreeSet<Handle>,
    reservations: BTreeMap<u64, Reservation>,
    mappings: BTreeMap<u64, Mapping>,
    // Sparse kind changes within a mapping, keyed by GPU VA.
    kinds: BTreeMap<u64, u8>,
}

impl Driver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn object(&self, handle: Handle) -> Result<Object> {
        self.objects.get(&handle).copied().ok_or(InvalidInput)
    }

    pub fn reservation(&self, address: u64) -> Option<Reservation> {
        containing(&self.reservations, address).copied()
    }

    pub fn mapping(&self, address: u64) -> Option<Mapping> {
        containing(&self.mappings, address).copied()
    }

    fn pinned_handles(&self) -> impl Iterator<Item = Handle> + '_ {
        self.display_owners
            .iter()
            .copied()
            .chain(self.mappings.values().map(|m| m.handle))
    }

    /// Display and GPU access require the whole object to remain authorized,
    /// even when a mapping exposes only part of it. A handle alone is no pin.
    pub fn overlaps_pinned(&self, start: u64, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        let Some(limit) = start.checked_add(size) else {
            return true;
        };
        self.pinned_handles().any(|id| {
            let Ok(object) = self.object(id) else {
                return true;
            };
            let Some(base) = object.address else {
                return true;
            };
            base < limit
                && base
                    .checked_add(u64::from(object.size))
                    .is_none_or(|end| start < end)
        })
    }

    pub fn create(&mut self, size: u32) -> Result<Handle> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(OutOfMemory);
        }
        if size == 0 {
            return Err(InvalidInput);
        }
        let size = u32::try_from(align_up(u64::from(size), PAGE)?).map_err(|_| InvalidSize)?;
        let id = self.last_id.checked_add(4).ok_or(OutOfMemory)?;
        let object = Object {
            size,
            align: 0,
            kind: 0,
            address: None,
            refs: 1,
            heap_mask: 0,
            flags: 0,
        };
        self.objects.insert(id, object);
        self.last_id = id;
        Ok(id)
    }

    pub fn get_id(&self, handle: Handle) -> Result<Handle> {
        self.object(handle)?;
        Ok(handle)
    }

    pub fn from_id(&mut self, id: Handle) -> Result<Handle> {
        let object = self.objects.get_mut(&id).ok_or(InvalidInput)?;
        object.refs = object.refs.checked_add(1).ok_or(OutOfMemory)?;
        Ok(id)
    }

    /// Returns the normalized alignment written back by NvMapAlloc.
    /// Existing allocations cannot be redirected by a second allocation.
    pub fn alloc(
        &mut self,
        request: Allocation,
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<u32> {
        let mut object = self.object(request.handle)?;
        let alignment = request.align;
        if alignment > i32::MAX as u32 || (alignment != 0 && !alignment.is_power_of_two()) {
            return Err(InvalidInput);
        }
        let alignment = alignment.max(PAGE as u32);
        if object.address.is_some() {
            return Ok(alignment);
        }
        if request.address == 0 {
            return Err(OutOfMemory);
        }
        if !aligned(request.address, u64::from(alignment)) {
            return Err(InvalidAddress);
        }
        end(request.address, u64::from(object.size))?;
        object.address = Some(request.address);
        object.align = alignment;
        object.kind = request.kind as u8;
        object.heap_mask = request.heap_mask;
        object.flags = request.flags;

        let range = backing(request.handle, object, 0, u64::from(object.size))?;
        authorize(range, &mut valid)?;
        self.objects.insert(request.handle, object);
        Ok(alignment)
    }

    pub fn param(&self, handle: Handle, param: u32) -> Result<u32> {
        let object = self.object(handle)?;
        match param {
            1 => Ok(object.size),
            2 => Ok(object.align),
            4 => Ok(0x4000_0000),
            5 => Ok(u32::from(object.kind)),
            6 => Ok(0),
            // Base (3) and unknown selectors return InvalidInput.
            _ => Err(InvalidInput),
        }
    }

    /// The final release is refused while translations depend on the object.
    /// Imported references have the same handle as the original.
    pub fn free(&mut self, handle: Handle) -> Result<FreeInfo> {
        let object = self.object(handle)?;
        if object.refs == 0 {
            return Err(InvalidInput);
        }
        if object.refs > 1 || self.display_owners.contains(&handle) {
            self.objects.get_mut(&handle).ok_or(InvalidInput)?.refs -= 1;
            return Ok(FreeInfo {
                address: 0,
                size: object.size,
                flags: NOT_FREED_YET,
            });
        }
        if self.mappings.values().any(|m| m.handle == handle) {
            return Err(Busy);
        }
        self.objects.remove(&handle);
        Ok(FreeInfo {
            address: object.address.unwrap_or(0),
            size: object.size,
            flags: 0,
        })
    }

    /// Display ownership is independent of references held by the
    /// application. Sending a Free twice cannot release a compositor pin.
    /// Replace the complete set after a successful slot transaction.
    pub fn set_display_objects(
        &mut self,
        ids: &[Handle],
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<()> {
        if ids.len() > 64 {
            return Err(InvalidSize);
        }
        let mut next = std::collections::BTreeSet::new();
        for &id in ids {
            if next.insert(id) {
                let object = self.object(id)?;
                let area = backing(id, object, 0, u64::from(object.size))?;
                authorize(area, &mut valid)?;
            }
        }
        for &id in self.display_owners.difference(&next) {
            if self.objects.get(&id).is_some_and(|o| o.refs == 0)
                && !self.mappings.values().any(|v| v.handle == id)
            {
                self.objects.remove(&id);
            }
        }
        self.display_owners = next;
        Ok(())
    }
    fn collision(&self, start: u64, limit: u64) -> Option<u64> {
        overlap_end(&self.reservations, start, limit).max(overlap_end(&self.mappings, start, limit))
    }

    // Deterministic first fit within the advertised guest VA extent.
    // The extract does not include NvMemoryAllocator's placement algorithm.
    fn find_free(&self, size: u64, alignment: u64) -> Result<u64> {
        let mut address = align_up(VA_START, alignment)?;
        loop {
            let limit = end(address, size).map_err(|_| OutOfMemory)?;
            if limit > VA_END {
                return Err(OutOfMemory);
            }
            match self.collision(address, limit) {
                None => return Ok(address),
                Some(next) => {
                    address = align_up(next, alignment).map_err(|_| OutOfMemory)?;
                }
            }
        }
    }

    /// With FIXED_OFFSET, value is a GPU address. Otherwise it is alignment.
    pub fn reserve(&mut self, pages: u32, page: u32, flags: u32, value: u64) -> Result<u64> {
        if flags & !FIXED_OFFSET != 0 {
            return Err(InvalidInput);
        }
        if self.reservations.len() >= MAX_REGIONS {
            return Err(OutOfMemory);
        }
        let size = space_size(pages, page)?;
        let unit = u64::from(page);
        let offset = if flags & FIXED_OFFSET != 0 {
            if !aligned(value, unit) {
                return Err(InvalidInput);
            }
            let limit = va_range(value, size)?;
            if self.collision(value, limit).is_some() {
                return Err(OutOfMemory);
            }
            value
        } else {
            if value != 0 && !value.is_power_of_two() {
                return Err(InvalidInput);
            }
            self.find_free(size, value.max(unit))?
        };
        self.reservations.insert(
            offset,
            Reservation {
                offset,
                size,
                page_size: page,
            },
        );
        Ok(offset)
    }

    /// FreeSpace unmaps all fixed mappings wholly inside this reservation.
    pub fn unreserve(&mut self, offset: u64, pages: u32, page: u32) -> Result<()> {
        let size = space_size(pages, page)?;
        let reservation = self.reservations.get(&offset).ok_or(InvalidInput)?;
        if reservation.size != size || reservation.page_size != page {
            return Err(InvalidInput);
        }
        let limit = va_range(offset, size)?;
        self.mappings
            .retain(|&base, _| base < offset || base >= limit);
        let pinned: std::collections::BTreeSet<_> = self.pinned_handles().collect();
        self.objects
            .retain(|id, o| o.refs != 0 || pinned.contains(id));
        self.kinds.retain(|&base, _| base < offset || base >= limit);
        self.reservations.remove(&offset);
        Ok(())
    }

    fn check_fixed(&self, offset: u64, size: u64, alignment: u64) -> Result<()> {
        if !aligned(offset, alignment) {
            return Err(InvalidInput);
        }
        let limit = va_range(offset, size)?;
        let reservation = self.reservation(offset).ok_or(InvalidInput)?;
        if limit > end(reservation.offset, reservation.size)? {
            return Err(InvalidInput);
        }
        if overlap_end(&self.mappings, offset, limit).is_some() {
            return Err(InvalidInput);
        }
        Ok(())
    }

    pub fn map(
        &mut self,
        request: MapRequest,
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<u64> {
        if request.flags & !(FIXED_OFFSET | REMAP_SUB_RANGE) != 0 {
            return Err(InvalidInput);
        }
        let kind = u8::try_from(request.kind).map_err(|_| InvalidInput)?;
        if request.flags & REMAP_SUB_RANGE != 0 {
            return self.remap_subrange(request, kind, &mut valid);
        }

        let object = self.object(request.handle)?;
        let alignment = if request.page_size == 0 {
            let alignment = u64::from(object.align);
            if alignment < PAGE || !alignment.is_power_of_two() {
                return Err(InvalidInput);
            }
            alignment
        } else {
            page_size(request.page_size)?
        };
        let size = if request.mapping_size == 0 {
            u64::from(object.size)
        } else {
            request.mapping_size
        };
        if !aligned(request.buffer_offset, PAGE) || !aligned(size, PAGE) {
            return Err(InvalidInput);
        }
        let range = backing(request.handle, object, request.buffer_offset, size)?;
        if !aligned(range.address, PAGE) {
            return Err(InvalidAddress);
        }

        if self.mappings.len() >= MAX_REGIONS {
            return Err(OutOfMemory);
        }
        let dynamic = request.flags & FIXED_OFFSET == 0;
        let offset = if dynamic {
            // MapBufferEx uses pageSize for dynamic VA alignment.
            self.find_free(size, alignment)?
        } else {
            self.check_fixed(request.offset, size, alignment)?;
            request.offset
        };

        authorize(range, &mut valid)?;
        self.mappings.insert(
            offset,
            Mapping {
                offset,
                size,
                handle: request.handle,
                buffer_offset: request.buffer_offset,
                cpu_address: range.address,
                kind,
                va_allocated: dynamic,
            },
        );
        Ok(offset)
    }

    fn kind_at(&self, mapping: Mapping, address: u64) -> u8 {
        self.kinds
            .range(mapping.offset..=address)
            .next_back()
            .map_or(mapping.kind, |(_, &kind)| kind)
    }

    fn remap_subrange(
        &mut self,
        request: MapRequest,
        kind: u8,
        valid: &mut impl FnMut(Backing) -> bool,
    ) -> Result<u64> {
        // Require the original base. An interior VA must never become an
        // alias of the beginning of a different object or mapping.
        let mapping = *self.mappings.get(&request.offset).ok_or(InvalidInput)?;
        if request.handle != 0 && request.handle != mapping.handle {
            return Err(InvalidInput);
        }
        if request.page_size != 0 {
            page_size(request.page_size)?;
        }
        if !aligned(request.buffer_offset, PAGE)
            || !aligned(request.mapping_size, PAGE)
            || end(request.buffer_offset, request.mapping_size)? > mapping.size
        {
            return Err(InvalidInput);
        }
        let start = mapping
            .offset
            .checked_add(request.buffer_offset)
            .ok_or(InvalidAddress)?;
        let limit = end(start, request.mapping_size)?;
        let object_offset = mapping
            .buffer_offset
            .checked_add(request.buffer_offset)
            .ok_or(InvalidAddress)?;
        let range = backing(
            mapping.handle,
            self.object(mapping.handle)?,
            object_offset,
            request.mapping_size,
        )?;
        authorize(range, valid)?;

        let mapping_end = end(mapping.offset, mapping.size)?;
        let after = if limit < mapping_end {
            Some(self.kind_at(mapping, limit))
        } else {
            None
        };
        let erased = self.kinds.range(start..limit).count();
        let extra = usize::from(after.is_some() && !self.kinds.contains_key(&limit));
        if self.kinds.len() - erased + 1 + extra > MAX_KIND_BOUNDARIES {
            return Err(OutOfMemory);
        }
        self.kinds.retain(|&at, _| at < start || at >= limit);
        self.kinds.insert(start, kind);
        if let Some(previous) = after {
            self.kinds.insert(limit, previous);
        }
        Ok(mapping.offset)
    }

    fn remove_mapping(&mut self, mapping: Mapping) -> Result<()> {
        let limit = end(mapping.offset, mapping.size)?;
        self.kinds
            .retain(|&at, _| at < mapping.offset || at >= limit);
        self.mappings.remove(&mapping.offset);
        let id = mapping.handle;
        if self.objects.get(&id).is_some_and(|o| o.refs == 0)
            && !self.display_owners.contains(&id)
            && !self.mappings.values().any(|m| m.handle == id)
        {
            self.objects.remove(&id);
        }
        Ok(())
    }

    /// Mirrors UnmapBuffer's successful no-op for an unknown base.
    pub fn unmap(&mut self, offset: u64) -> Result<()> {
        if let Some(mapping) = self.mappings.get(&offset).copied() {
            self.remove_mapping(mapping)?;
        }
        Ok(())
    }

    /// Checked subset of the 64 KiB Remap operation.
    ///
    /// Each entry must occupy a reserved, disjoint interval. A zero handle
    /// removes exactly one existing fixed mapping. Replacement of live
    /// mappings and partial unmaps are deliberately unsupported.
    /// The full batch is validated before any table is changed.
    pub fn remap(
        &mut self,
        entries: &[Remap],
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<()> {
        if entries.is_empty() || entries.len() > 0x3fff / 20 {
            return Err(InvalidSize);
        }
        let mut staged = BTreeMap::<u64, Mapping>::new();
        let mut removals = Vec::new();

        for entry in entries {
            if entry.flags != 0 {
                return Err(NotSupported);
            }
            let kind = u8::try_from(entry.kind).map_err(|_| InvalidInput)?;
            let offset = u64::from(entry.gpu_offset) << 16;
            let size = u64::from(entry.pages) << 16;
            let limit = va_range(offset, size)?;
            if overlap_end(&staged, offset, limit).is_some() {
                return Err(InvalidInput);
            }
            let buffer_offset = u64::from(entry.map_offset) << 16;

            let mapping = if entry.handle == 0 {
                if entry.map_offset != 0 {
                    return Err(InvalidInput);
                }
                let old = *self.mappings.get(&offset).ok_or(InvalidInput)?;
                if old.size != size || old.va_allocated {
                    return Err(NotSupported);
                }
                removals.push(old);
                old
            } else {
                self.check_fixed(offset, size, BIG_PAGE)?;
                let object = self.object(entry.handle)?;
                let range = backing(entry.handle, object, buffer_offset, size)?;
                if !aligned(range.address, PAGE) {
                    return Err(InvalidAddress);
                }
                authorize(range, &mut valid)?;
                Mapping {
                    offset,
                    size,
                    handle: entry.handle,
                    buffer_offset,
                    cpu_address: range.address,
                    kind,
                    va_allocated: false,
                }
            };
            staged.insert(offset, mapping);
        }

        let removed = removals.len();
        if self.mappings.len() - removed + (staged.len() - removed) > MAX_REGIONS {
            return Err(OutOfMemory);
        }
        // A batch can move the last mapping of an object with no other owners.
        // Publish additions before removing any of the original mappings.
        for old in &removals {
            staged.remove(&old.offset);
        }
        self.mappings.extend(staged);
        for old in removals {
            self.remove_mapping(old)?;
        }
        Ok(())
    }

    /// Resolve one nonempty, contiguous interval in a single mapping.
    /// Revalidate against the current sparse guest address space.
    /// The returned kind describes the first byte.
    pub fn translate(
        &self,
        gpu_address: u64,
        size: u64,
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<Translation> {
        let limit = va_range(gpu_address, size)?;
        let mapping = self.mapping(gpu_address).ok_or(InvalidAddress)?;
        if limit > end(mapping.offset, mapping.size)? {
            return Err(InvalidAddress);
        }
        let delta = gpu_address - mapping.offset;
        let object_offset = mapping
            .buffer_offset
            .checked_add(delta)
            .ok_or(InvalidAddress)?;
        let range = backing(
            mapping.handle,
            self.object(mapping.handle)?,
            object_offset,
            size,
        )?;
        if mapping.cpu_address.checked_add(delta) != Some(range.address) {
            return Err(InvalidAddress);
        }
        authorize(range, &mut valid)?;
        Ok(Translation {
            handle: mapping.handle,
            cpu_address: range.address,
            object_offset,
            kind: self.kind_at(mapping, gpu_address),
        })
    }

    /// Resolve an object-relative interval without a GPU VA.
    /// Suitable for a parent handling object-based command buffers.
    pub fn object_address(
        &self,
        handle: Handle,
        offset: u64,
        size: u64,
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<u64> {
        let range = backing(handle, self.object(handle)?, offset, size)?;
        authorize(range, &mut valid)?;
        Ok(range.address)
    }

    /// In-place little-endian /dev/nvmap argument handling.
    /// The service layer supplies the exact encoded argument span.
    pub fn nvmap_ioctl(
        &mut self,
        raw: u32,
        args: &mut [u8],
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<()> {
        use ioctl::*;
        if magic(raw) != 1 {
            return Err(NotImplemented);
        }
        let expected = match number(raw) {
            0x01 => CREATE,
            0x03 => FROM_ID,
            0x04 => ALLOC,
            0x05 => FREE,
            0x09 => PARAM,
            0x0e => GET_ID,
            0x02 | 0x06 | 0x07 | 0x08 | 0x0a | 0x0c | 0x0d | 0x0f | 0x10 | 0x11 => {
                return Err(NotSupported);
            }
            _ => return Err(NotImplemented),
        };
        check_ioctl(raw, expected, args)?;
        match raw {
            CREATE => {
                let handle = self.create(read32(args, 0)?)?;
                write32(args, 4, handle)
            }
            FROM_ID => {
                let handle = self.from_id(read32(args, 0)?)?;
                write32(args, 4, handle)
            }
            ALLOC => {
                let request = Allocation {
                    handle: read32(args, 0)?,
                    heap_mask: read32(args, 4)?,
                    flags: read32(args, 8)?,
                    align: read32(args, 12)?,
                    kind: read64(args, 16)?,
                    address: read64(args, 24)?,
                };
                let alignment = self.alloc(request, &mut valid)?;
                write32(args, 12, alignment)
            }
            FREE => {
                let info = self.free(read32(args, 0)?)?;
                write64(args, 8, info.address)?;
                write32(args, 16, info.size)?;
                write32(args, 20, info.flags)
            }
            PARAM => {
                let value = self.param(read32(args, 0)?, read32(args, 4)?)?;
                write32(args, 8, value)
            }
            GET_ID => {
                let id = self.get_id(read32(args, 4)?)?;
                write32(args, 0, id)
            }
            _ => Err(NotImplemented),
        }
    }

    /// In-place little-endian /dev/nvhost-as-gpu argument handling.
    /// BindChannel requires the parent's descriptor registry and channel.
    pub fn as_gpu_ioctl(
        &mut self,
        raw: u32,
        args: &mut [u8],
        mut valid: impl FnMut(Backing) -> bool,
    ) -> Result<()> {
        use ioctl::*;
        if magic(raw) != 0x41 {
            return Err(NotImplemented);
        }
        let expected = match number(raw) {
            0x01 => BIND_CHANNEL,
            0x02 => ALLOC_SPACE,
            0x03 => FREE_SPACE,
            0x05 => UNMAP_BUFFER,
            0x06 => MAP_BUFFER_EX,
            0x08 => GET_VA_REGIONS,
            0x09 => INITIALIZE_EX,
            0x14 => {
                if direction(raw) != direction(REMAP_ONE) {
                    return Err(InvalidInput);
                }
                if size(raw) != args.len() || args.is_empty() || !args.len().is_multiple_of(20) {
                    return Err(InvalidSize);
                }
                let mut entries = Vec::new();
                entries
                    .try_reserve_exact(args.len() / 20)
                    .map_err(|_| OutOfMemory)?;
                for data in args.as_chunks::<20>().0 {
                    entries.push(Remap {
                        flags: read16(data, 0)?,
                        kind: read16(data, 2)?,
                        handle: read32(data, 4)?,
                        map_offset: read32(data, 8)?,
                        gpu_offset: read32(data, 12)?,
                        pages: read32(data, 16)?,
                    });
                }
                return self.remap(&entries, &mut valid);
            }
            _ => return Err(NotImplemented),
        };
        check_ioctl(raw, expected, args)?;
        match raw {
            BIND_CHANNEL => Err(NotSupported),
            ALLOC_SPACE => {
                let result = self.reserve(
                    read32(args, 0)?,
                    read32(args, 4)?,
                    read32(args, 8)?,
                    read64(args, 16)?,
                );
                match result {
                    Ok(offset) => write64(args, 16, offset),
                    Err(OutOfMemory) => {
                        write64(args, 16, 0)?;
                        Err(OutOfMemory)
                    }
                    Err(error) => Err(error),
                }
            }
            FREE_SPACE => self.unreserve(read64(args, 0)?, read32(args, 8)?, read32(args, 12)?),
            UNMAP_BUFFER => self.unmap(read64(args, 0)?),
            MAP_BUFFER_EX => {
                let request = MapRequest {
                    flags: read32(args, 0)?,
                    kind: read32(args, 4)?,
                    handle: read32(args, 8)?,
                    page_size: read32(args, 12)?,
                    buffer_offset: read64(args, 16)?,
                    mapping_size: read64(args, 24)?,
                    offset: read64(args, 32)?,
                };
                match self.map(request, &mut valid) {
                    Ok(offset) => write64(args, 32, offset),
                    Err(OutOfMemory) => {
                        write64(args, 32, 0)?;
                        Err(InvalidInput)
                    }
                    Err(error) => Err(error),
                }
            }
            GET_VA_REGIONS => write_regions(args),
            // The supplied implementation is a successful stub.
            // Only the zero-flags form is accepted here.
            INITIALIZE_EX => {
                if read32(args, 0)? != 0 {
                    return Err(NotSupported);
                }
                let big = read32(args, 8)?;
                if big != 0 && u64::from(big) != BIG_PAGE {
                    return Err(NotSupported);
                }
                Ok(())
            }
            _ => Err(NotImplemented),
        }
    }

    /// Ioctl3 has the same region output in the main argument structure.
    /// The parent owns any separate inline output buffer.
    pub fn as_gpu_ioctl3(&self, raw: u32, args: &mut [u8]) -> Result<()> {
        if ioctl::magic(raw) != 0x41 || ioctl::number(raw) != 8 {
            return Err(NotImplemented);
        }
        check_ioctl(raw, ioctl::GET_VA_REGIONS, args)?;
        write_regions(args)
    }
}

fn check_ioctl(raw: u32, expected: u32, args: &[u8]) -> Result<()> {
    if ioctl::size(raw) != ioctl::size(expected) || args.len() != ioctl::size(expected) {
        return Err(InvalidSize);
    }
    if raw != expected {
        return Err(InvalidInput);
    }
    Ok(())
}

fn write_regions(args: &mut [u8]) -> Result<()> {
    let count = (read32(args, 8)? / 24).min(2) as usize;
    for (index, region) in REGIONS.iter().take(count).enumerate() {
        let at = 16 + index * 24;
        write64(args, at, region.offset)?;
        write32(args, at + 8, region.page_size)?;
        write32(args, at + 12, 0)?;
        write64(args, at + 16, region.pages)?;
    }
    write32(args, 8, 48)
}

fn bytes<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    let limit = at.checked_add(N).ok_or(InvalidSize)?;
    data.get(at..limit)
        .ok_or(InvalidSize)?
        .try_into()
        .map_err(|_| InvalidSize)
}

fn read16(data: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(data, at)?))
}

fn read32(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(data, at)?))
}

fn read64(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(data, at)?))
}

fn write(data: &mut [u8], at: usize, value: &[u8]) -> Result<()> {
    let limit = at.checked_add(value.len()).ok_or(InvalidSize)?;
    data.get_mut(at..limit)
        .ok_or(InvalidSize)?
        .copy_from_slice(value);
    Ok(())
}

fn write32(data: &mut [u8], at: usize, value: u32) -> Result<()> {
    write(data, at, &value.to_le_bytes())
}

fn write64(data: &mut [u8], at: usize, value: u64) -> Result<()> {
    write(data, at, &value.to_le_bytes())
}

/// Maxwell-style packed GPFIFO entry. The provided channel source passes
/// these words through as ulongs and does not define their packed layout.
/// Keep this ABI assumption isolated from the memory tables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpfifoEntry(pub u64);

impl GpfifoEntry {
    pub fn from_le_bytes(data: [u8; 8]) -> Self {
        Self(u64::from_le_bytes(data))
    }

    pub const fn gpu_address(self) -> u64 {
        self.0 & 0x00ff_ffff_fffc
    }

    pub const fn privileged(self) -> bool {
        self.0 & (1 << 40) != 0
    }

    pub const fn level(self) -> bool {
        self.0 & (1 << 41) != 0
    }

    pub const fn words(self) -> u32 {
        ((self.0 >> 42) & 0x1f_ffff) as u32
    }

    pub const fn sync(self) -> bool {
        self.0 & (1 << 63) != 0
    }

    pub const fn byte_len(self) -> u64 {
        (self.words() as u64) * 4
    }

    /// Ordinary unprivileged push-buffer fetch only.
    /// Control entries require separate FIFO interpretation by the parent.
    pub fn translate(
        self,
        driver: &Driver,
        valid: impl FnMut(Backing) -> bool,
    ) -> Result<Translation> {
        if self.0 & 3 != 0 || self.privileged() || self.words() == 0 {
            return Err(NotSupported);
        }
        driver.translate(self.gpu_address(), self.byte_len(), valid)
    }
}

pub mod submit_flags {
    pub const FENCE_WAIT: u32 = 1;
    pub const FENCE_INCREMENT: u32 = 2;
    pub const HW_FORMAT: u32 = 4;
    pub const SUPPRESS_WFI: u32 = 0x10;
    pub const INCREMENT_WITH_VALUE: u32 = 0x100;
    pub const KNOWN: u32 =
        FENCE_WAIT | FENCE_INCREMENT | HW_FORMAT | SUPPRESS_WFI | INCREMENT_WITH_VALUE;
}

/// Parses the inline entries following SubmitGpfifoArguments.
/// No submission, fence mutation or synchronization is performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Submission<'a> {
    pub address: u64,
    pub flags: u32,
    pub fence_id: u32,
    pub fence_value: u32,
    entries: &'a [u8],
}

impl<'a> Submission<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        use submit_flags::*;
        let address = read64(data, 0)?;
        let count = read32(data, 8)?;
        if count > i32::MAX as u32 {
            return Err(InvalidSize);
        }
        let flags = read32(data, 12)?;
        if flags & !KNOWN != 0 || (flags & FENCE_WAIT != 0 && flags & INCREMENT_WITH_VALUE != 0) {
            return Err(InvalidInput);
        }
        let length = usize::try_from(count)
            .map_err(|_| InvalidSize)?
            .checked_mul(8)
            .and_then(|n| n.checked_add(24))
            .ok_or(InvalidSize)?;
        if data.len() != length {
            return Err(InvalidSize);
        }
        Ok(Self {
            address,
            flags,
            fence_id: read32(data, 16)?,
            fence_value: read32(data, 20)?,
            entries: data.get(24..).ok_or(InvalidSize)?,
        })
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = GpfifoEntry> + '_ {
        self.entries.as_chunks::<8>().0.iter().map(|chunk| {
            let mut word = [0; 8];
            word.copy_from_slice(chunk);
            GpfifoEntry::from_le_bytes(word)
        })
    }

    pub fn increment_count(&self) -> Result<u32> {
        use submit_flags::*;
        let extra = if self.flags & INCREMENT_WITH_VALUE != 0 {
            self.fence_value
        } else {
            0
        };
        let ordinary = if self.flags & FENCE_INCREMENT != 0 {
            2
        } else {
            0
        };
        let total = extra.checked_add(ordinary).ok_or(InvalidInput)?;
        if total > i32::MAX as u32 {
            return Err(InvalidInput);
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU: u64 = 0x8000_0000;

    fn valid(b: Backing) -> bool {
        b.flags == 0
            && b.heap_mask == 0
            && b.address >= CPU
            && b.address
                .checked_add(b.size)
                .is_some_and(|e| e <= CPU + 0x80000)
    }

    fn allocation(handle: Handle) -> Allocation {
        Allocation {
            handle,
            heap_mask: 0,
            flags: 0,
            align: 0,
            kind: 0x12a,
            address: CPU,
        }
    }

    fn allocated(size: u32) -> (Driver, Handle) {
        let mut driver = Driver::new();
        let handle = driver.create(size).unwrap();
        assert_eq!(driver.alloc(allocation(handle), valid), Ok(0x1000));
        (driver, handle)
    }

    fn request(handle: Handle) -> MapRequest {
        MapRequest {
            flags: FIXED_OFFSET,
            kind: 7,
            handle,
            page_size: 0x1000,
            buffer_offset: 0,
            mapping_size: 0x1000,
            offset: VA_START,
        }
    }

    #[test]
    fn a_program_cannot_free_the_displays_last_reference() {
        let (mut d, id) = allocated(0x4000);
        d.set_display_objects(&[id, id], valid).unwrap();
        assert_eq!(d.free(id).unwrap().flags, NOT_FREED_YET);
        assert_eq!(d.free(id), Err(InvalidInput));
        assert_eq!(d.object_address(id, 32, 16, valid), Ok(CPU + 32));
        assert!(d.set_display_objects(&[id + 4], valid).is_err());
        assert_eq!(d.object_address(id, 0, 1, valid), Ok(CPU));
        d.set_display_objects(&[], valid).unwrap();
        assert_eq!(d.object(id), Err(InvalidInput));
    }
    #[test]
    fn metadata_alone_cannot_grow_indefinitely() {
        let mut d = Driver::new();
        let first = d.create(1).unwrap();
        for _ in 1..MAX_OBJECTS {
            d.create(1).unwrap();
        }
        assert_eq!(d.create(1), Err(OutOfMemory));
        assert!(d.object(first).is_ok());
    }
    #[test]
    fn object_identity_and_lifetime() {
        let (mut d, h) = allocated(0x1001);
        assert_eq!(h, 4);
        assert_eq!(d.create(1), Ok(8));
        assert_eq!(d.param(h, 1), Ok(0x2000));
        assert_eq!(d.param(h, 2), Ok(0x1000));
        assert_eq!(d.param(h, 3), Err(InvalidInput));
        assert_eq!(d.param(h, 4), Ok(0x4000_0000));
        assert_eq!(d.param(h, 5), Ok(0x2a));
        assert_eq!(d.param(h, 6), Ok(0));
        assert_eq!(d.get_id(h), Ok(4));
        assert_eq!(d.from_id(h), Ok(4));
        assert_eq!(d.object(h).unwrap().refs, 2);
        assert_eq!(
            d.free(h),
            Ok(FreeInfo {
                address: 0,
                size: 8192,
                flags: 1,
            })
        );
        assert_eq!(
            d.free(h),
            Ok(FreeInfo {
                address: CPU,
                size: 8192,
                flags: 0,
            })
        );
        assert_eq!(d.free(h), Err(InvalidInput));
        assert_eq!(d.from_id(h), Err(InvalidInput));
    }

    #[test]
    fn rejected_backing_never_commits() {
        let mut d = Driver::new();
        assert_eq!(d.create(0), Err(InvalidInput));
        assert_eq!(d.create(u32::MAX), Err(InvalidSize));
        let h = d.create(0x2000).unwrap();
        let a = allocation(h);
        assert_eq!(
            d.alloc(Allocation { address: 0, ..a }, valid),
            Err(OutOfMemory)
        );
        assert_eq!(
            d.alloc(Allocation { align: 3, ..a }, valid),
            Err(InvalidInput)
        );
        assert_eq!(
            d.alloc(
                Allocation {
                    address: 0xffff_ffff_ffff_f000,
                    ..a
                },
                |_| true
            ),
            Err(InvalidAddress)
        );
        assert_eq!(d.alloc(a, |_| false), Err(InvalidAddress));
        assert_eq!(d.object(h).unwrap().address, None);
        assert_eq!(d.alloc(a, valid), Ok(4096));
        assert_eq!(
            d.alloc(
                Allocation {
                    address: CPU + 0x4000,
                    ..a
                },
                valid
            ),
            Ok(4096)
        );
        assert_eq!(d.object(h).unwrap().address, Some(CPU));
        assert_eq!(d.object_address(h, 8191, 2, valid), Err(InvalidAddress));
    }

    #[test]
    fn reservation_bounds_and_translation() {
        let (mut d, h) = allocated(0x4000);
        let r = MapRequest {
            buffer_offset: 0x2000,
            ..request(h)
        };
        assert_eq!(d.map(r, valid), Err(InvalidInput));
        assert_eq!(d.reserve(2, 4096, 1, VA_START), Ok(VA_START));
        assert_eq!(d.reserve(1, 4096, 1, VA_START), Err(OutOfMemory));
        assert_eq!(d.map(r, |_| false), Err(InvalidAddress));
        assert!(d.mapping(VA_START).is_none());
        assert_eq!(d.map(r, valid), Ok(VA_START));
        assert_eq!(d.map(r, valid), Err(InvalidInput));
        assert_eq!(
            d.translate(VA_START + 0x123, 4, valid),
            Ok(Translation {
                handle: h,
                cpu_address: 0x8000_2123,
                object_offset: 0x2123,
                kind: 7,
            })
        );
        assert_eq!(d.translate(VA_START, 4, |_| false), Err(InvalidAddress));
        assert_eq!(d.translate(VA_START + 0xfff, 2, valid), Err(InvalidAddress));
        assert_eq!(d.translate(VA_START, 0, valid), Err(InvalidSize));
        assert_eq!(d.free(h), Err(Busy));
        assert_eq!(
            d.map(
                MapRequest {
                    offset: VA_START + PAGE,
                    mapping_size: 8192,
                    ..r
                },
                valid
            ),
            Err(InvalidInput)
        );
        assert_eq!(d.unreserve(VA_START, 1, 4096), Err(InvalidInput));
        assert_eq!(d.unreserve(VA_START, 2, 4096), Ok(()));
        assert_eq!(d.translate(VA_START, 1, valid), Err(InvalidAddress));
        assert_eq!(d.free(h).unwrap().address, CPU);
    }

    #[test]
    fn adjacent_mappings_cannot_be_crossed() {
        let (mut d, h) = allocated(0x3000);
        let r = MapRequest {
            flags: 0,
            offset: 0,
            ..request(h)
        };
        let first = d.map(r, valid).unwrap();
        let second = d
            .map(
                MapRequest {
                    buffer_offset: PAGE,
                    ..r
                },
                valid,
            )
            .unwrap();
        assert_eq!(first, VA_START);
        assert_eq!(second, VA_START + PAGE);
        assert_eq!(d.translate(first + 4092, 8, valid), Err(InvalidAddress));
        assert_eq!(
            d.translate(second, 4, valid).unwrap().cpu_address,
            CPU + PAGE
        );
        assert_eq!(
            d.map(
                MapRequest {
                    buffer_offset: PAGE,
                    mapping_size: 0,
                    ..r
                },
                valid
            ),
            Err(InvalidAddress)
        );
        assert_eq!(
            d.map(MapRequest { flags: 2, ..r }, valid),
            Err(InvalidInput)
        );
        d.unmap(first).unwrap();
        d.unmap(first).unwrap();
        assert_eq!(d.map(r, valid), Ok(first));
    }

    #[test]
    fn subrange_keeps_object_and_restores_kind() {
        let (mut d, h) = allocated(0x4000);
        let r = MapRequest {
            flags: 0,
            buffer_offset: PAGE,
            mapping_size: 0x3000,
            ..request(h)
        };
        let base = d.map(r, valid).unwrap();
        let sub = MapRequest {
            flags: REMAP_SUB_RANGE,
            offset: base,
            kind: 12,
            buffer_offset: PAGE,
            mapping_size: PAGE,
            ..r
        };
        assert_eq!(
            d.map(MapRequest { handle: 8, ..sub }, valid),
            Err(InvalidInput)
        );
        assert_eq!(
            d.map(
                MapRequest {
                    offset: base + PAGE,
                    ..sub
                },
                valid
            ),
            Err(InvalidInput)
        );
        assert_eq!(d.map(sub, valid), Ok(base));
        assert_eq!(d.translate(base, 1, valid).unwrap().kind, 7);
        let changed = d.translate(base + PAGE, 1, valid).unwrap();
        assert_eq!(changed.kind, 12);
        assert_eq!(changed.cpu_address, CPU + 0x2000);
        assert_eq!(d.translate(base + 0x2000, 1, valid).unwrap().kind, 7);
    }

    #[test]
    fn remap_preserves_a_moved_pin_and_reclaims_the_last_mapping() {
        let (mut d, h) = allocated(0x20000);
        d.reserve(2, 0x10000, FIXED_OFFSET, VA_SPLIT).unwrap();
        let first = Remap {
            flags: 0,
            kind: 0,
            handle: h,
            map_offset: 0,
            gpu_offset: 0x40000,
            pages: 1,
        };
        let second = Remap {
            gpu_offset: first.gpu_offset + 1,
            ..first
        };
        let remove = |entry: Remap| Remap { handle: 0, ..entry };
        assert!(!d.overlaps_pinned(CPU, PAGE));
        d.remap(&[first], valid).unwrap();
        d.set_display_objects(&[h], valid).unwrap();
        d.free(h).unwrap();
        d.set_display_objects(&[], valid).unwrap();
        assert_eq!(d.object(h).unwrap().refs, 0);
        assert!(d.overlaps_pinned(CPU + BIG_PAGE, PAGE));
        for (old, new) in [(first, second), (second, first)] {
            d.remap(&[remove(old), new], valid).unwrap();
            let va = u64::from(new.gpu_offset) << 16;
            assert_eq!(d.translate(va, PAGE, valid).unwrap().cpu_address, CPU);
        }
        assert_eq!(d.remap(&[remove(first); 2], valid), Err(InvalidInput));
        assert!(d.overlaps_pinned(CPU, PAGE));
        d.remap(&[remove(first)], valid).unwrap();
        assert_eq!(d.object(h), Err(InvalidInput));
        assert!(!d.overlaps_pinned(CPU, PAGE));
    }

    #[test]
    fn display_and_imports_outlive_mapping_removal() {
        let (mut d, h) = allocated(0x10000);
        d.reserve(1, 0x10000, FIXED_OFFSET, VA_SPLIT).unwrap();
        let entry = Remap {
            flags: 0,
            kind: 0,
            handle: h,
            map_offset: 0,
            gpu_offset: 0x40000,
            pages: 1,
        };
        d.set_display_objects(&[h], valid).unwrap();
        d.free(h).unwrap();
        d.remap(&[entry], valid).unwrap();
        d.remap(&[Remap { handle: 0, ..entry }], valid).unwrap();
        assert!(d.overlaps_pinned(CPU, PAGE));
        assert_eq!(d.from_id(h), Ok(h));
        d.set_display_objects(&[], valid).unwrap();
        assert_eq!(d.object(h).unwrap().refs, 1);
        assert!(!d.overlaps_pinned(CPU, PAGE));
        d.remap(&[entry], valid).unwrap();
        d.set_display_objects(&[h], valid).unwrap();
        d.free(h).unwrap();
        d.set_display_objects(&[], valid).unwrap();
        d.unreserve(VA_SPLIT, 1, 0x10000).unwrap();
        assert_eq!(d.object(h), Err(InvalidInput));
    }

    #[test]
    fn remap_batch_is_preflighted() {
        let (mut d, h) = allocated(0x20000);
        d.reserve(2, 0x10000, FIXED_OFFSET, VA_SPLIT).unwrap();
        let entry = Remap {
            flags: 0,
            kind: 9,
            handle: h,
            map_offset: 1,
            gpu_offset: 0x40000,
            pages: 1,
        };
        let bad = Remap {
            gpu_offset: 0x40001,
            map_offset: 2,
            ..entry
        };
        assert_eq!(d.remap(&[entry, bad], valid), Err(InvalidAddress));
        assert!(d.mapping(VA_SPLIT).is_none());
        d.remap(&[entry], valid).unwrap();
        assert_eq!(
            d.translate(VA_SPLIT + 8, 4, valid).unwrap().cpu_address,
            0x8001_0008
        );
        d.remap(
            &[Remap {
                handle: 0,
                map_offset: 0,
                ..entry
            }],
            valid,
        )
        .unwrap();
        assert!(d.mapping(VA_SPLIT).is_none());
    }

    #[test]
    fn raw_nvmap_little_endian() {
        let mut d = Driver::new();
        let mut create = [1, 16, 0, 0, 0, 0, 0, 0];
        d.nvmap_ioctl(0xc008_0101, &mut create, valid).unwrap();
        assert_eq!(create, [1, 16, 0, 0, 4, 0, 0, 0]);
        let mut alloc = [0u8; 32];
        alloc[0] = 4;
        alloc[16] = 0x2a;
        alloc[27] = 0x80;
        d.nvmap_ioctl(0xc020_0104, &mut alloc, valid).unwrap();
        assert_eq!(&alloc[12..16], &[0, 16, 0, 0]);
        let mut param = [0u8; 12];
        param[0] = 4;
        param[4] = 1;
        d.nvmap_ioctl(0xc00c_0109, &mut param, valid).unwrap();
        assert_eq!(&param[8..], &[0, 32, 0, 0]);
        let mut free = [0u8; 24];
        free[0] = 4;
        d.nvmap_ioctl(0xc018_0105, &mut free, valid).unwrap();
        assert_eq!(&free[8..16], &[0, 0, 0, 128, 0, 0, 0, 0]);
        assert_eq!(&free[16..20], &[0, 32, 0, 0]);
    }

    #[test]
    fn raw_as_gpu_and_regions() {
        let (mut d, _) = allocated(0x2000);
        let mut space = [0u8; 24];
        space[0] = 2;
        space[5] = 16;
        d.as_gpu_ioctl(0xc018_4102, &mut space, valid).unwrap();
        assert_eq!(&space[16..], &[0, 0, 0, 0, 1, 0, 0, 0]);

        let mut map = [0u8; 40];
        map[0] = 1;
        map[8] = 4;
        map[17] = 16;
        map[25] = 16;
        map[36] = 1;
        d.as_gpu_ioctl(0xc028_4106, &mut map, valid).unwrap();
        assert_eq!(
            d.translate(VA_START + 4, 4, valid).unwrap().cpu_address,
            0x8000_1004
        );

        let mut regions = [0u8; 64];
        regions[8] = 48;
        d.as_gpu_ioctl3(0xc040_4108, &mut regions).unwrap();
        assert_eq!(read64(&regions, 16), Ok(0x1_0000_0000));
        assert_eq!(read32(&regions, 24), Ok(0x1000));
        assert_eq!(read64(&regions, 32), Ok(0x30_0000));
        assert_eq!(read64(&regions, 40), Ok(0x4_0000_0000));
        assert_eq!(read32(&regions, 48), Ok(0x10000));
        assert_eq!(read64(&regions, 56), Ok(0x1c_0000));

        let mut short = [0xa5u8; 64];
        write32(&mut short, 8, 23).unwrap();
        d.as_gpu_ioctl3(0xc040_4108, &mut short).unwrap();
        assert_eq!(read32(&short, 8), Ok(48));
        assert!(short[16..].iter().all(|&v| v == 0xa5));
    }

    #[test]
    fn malformed_ioctls_and_sizes() {
        let mut d = Driver::new();
        assert_eq!(
            d.nvmap_ioctl(0xc008_0101, &mut [0; 7], valid),
            Err(InvalidSize)
        );
        assert_eq!(
            d.nvmap_ioctl(0xc009_0101, &mut [0; 9], valid),
            Err(InvalidSize)
        );
        assert_eq!(
            d.nvmap_ioctl(0x4008_0101, &mut [0; 8], valid),
            Err(InvalidInput)
        );
        assert_eq!(
            d.nvmap_ioctl(0xc008_0102, &mut [0; 8], valid),
            Err(NotSupported)
        );
        assert_eq!(
            d.nvmap_ioctl(0xc008_010b, &mut [0; 8], valid),
            Err(NotImplemented)
        );
        assert_eq!(
            d.as_gpu_ioctl(0xc013_4114, &mut [0; 19], valid),
            Err(InvalidSize)
        );
        assert_eq!(d.reserve(0, 4096, 0, 0), Err(InvalidSize));
        assert_eq!(d.reserve(1, 8192, 0, 0), Err(InvalidInput));
        assert_eq!(d.reserve(1, 4096, 0, 3), Err(InvalidInput));
        assert_eq!(d.reserve(1, 4096, 1, VA_END), Err(InvalidAddress));
        assert_eq!(d.reserve(1, 4096, 1, u64::MAX - 4095), Err(InvalidAddress));
        assert_eq!(d.create(1), Ok(4));
    }

    #[test]
    fn packed_fifo_and_header() {
        // Address 0x1_0000_0010, three words, level and sync set.
        let entry = GpfifoEntry(0x8000_0e01_0000_0010);
        assert_eq!(entry.gpu_address(), 0x1_0000_0010);
        assert_eq!(entry.words(), 3);
        assert_eq!(entry.byte_len(), 12);
        assert!(entry.level());
        assert!(entry.sync());
        assert!(!entry.privileged());

        let (mut d, h) = allocated(4096);
        d.map(
            MapRequest {
                flags: 0,
                ..request(h)
            },
            valid,
        )
        .unwrap();
        assert_eq!(entry.translate(&d, valid).unwrap().cpu_address, CPU + 16);
        let crossing = GpfifoEntry(0x0000_0801_0000_0ffc);
        assert_eq!(crossing.translate(&d, valid), Err(InvalidAddress));

        let mut data = [0u8; 32];
        data[8] = 1;
        data[12] = 2;
        data[13] = 1;
        data[20] = 5;
        data[24..].copy_from_slice(&entry.0.to_le_bytes());
        let submission = Submission::parse(&data).unwrap();
        assert_eq!(submission.increment_count(), Ok(7));
        assert_eq!(submission.entries().next(), Some(entry));
        data[12] = 1;
        assert_eq!(Submission::parse(&data), Err(InvalidInput));
        data[12] = 0;
        data[13] = 0;
        data[8] = 2;
        assert_eq!(Submission::parse(&data), Err(InvalidSize));
        assert_eq!(Submission::parse(&data[..12]), Err(InvalidSize));
    }
}
