#![forbid(unsafe_code)]
//! ryubing-surface — single-threaded SurfaceFlinger buffer queue.
//!
//! All wire data is little-endian. Times are supplied by the caller in ns.
//! No allocation of guest buffers, synchronization waits, or rendering.
//! NvMap identifiers are guest identifiers, never host addresses.
//! The caller owns backing lifetimes and must validate mapping bounds and
//! vendor-specific layout support before importing a surface into Metal.

use std::collections::VecDeque;
use std::ops::Range;

pub const NUM_SLOTS: usize = 0x40;
pub const MAX_ACQUIRED: usize = NUM_SLOTS - 2;
pub const HISTORY_SIZE: usize = 8;
pub const GRAPHIC_SIZE: usize = 0x16c;
pub const NV_SIZE: usize = 0x144;
pub const SURFACE_SIZE: usize = 0x58;
pub const FENCE_SIZE: usize = 0x24;
pub const INPUT_SIZE: usize = 0x54;
pub const PRODUCER_TOKEN: &str = "android.gui.IGraphicBufferProducer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    WouldBlock,
    NoMemory,
    NoInit,
    BadValue,
    InvalidOperation,
    StaleBufferSlot,
    NoBufferAvailable,
    Unsupported,
    Overflow,
    Malformed,
}
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn status(self) -> Option<i32> {
        Some(match self {
            Self::WouldBlock => -11,
            Self::NoMemory => -12,
            Self::NoInit => -19,
            Self::BadValue => -22,
            Self::InvalidOperation => -37,
            Self::StaleBufferSlot => 1,
            Self::NoBufferAvailable => 2,
            _ => return None,
        })
    }
}

fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(Error::BadValue) }
}
fn exact(data: &[u8], n: usize) -> Result<()> {
    if data.len() == n {
        Ok(())
    } else {
        Err(Error::Malformed)
    }
}
fn bytes(data: &[u8], at: usize, n: usize) -> Result<&[u8]> {
    let end = at.checked_add(n).ok_or(Error::Overflow)?;
    data.get(at..end).ok_or(Error::Malformed)
}
fn word(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes(data, at, 4)?
            .try_into()
            .map_err(|_| Error::Malformed)?,
    ))
}
fn long(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes(data, at, 8)?
            .try_into()
            .map_err(|_| Error::Malformed)?,
    ))
}
fn positive(data: &[u8], at: usize) -> Result<u32> {
    let v = word(data, at)?;
    check(v != 0 && v <= i32::MAX as u32)?;
    Ok(v)
}
fn nonnegative(data: &[u8], at: usize) -> Result<u32> {
    let v = word(data, at)?;
    check(v <= i32::MAX as u32)?;
    Ok(v)
}
fn boolean(v: u32) -> Result<bool> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::BadValue),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum PixelFormat {
    #[default]
    Unknown = 0,
    Rgba8888 = 1,
    Rgbx8888 = 2,
    Rgb888 = 3,
    Rgb565 = 4,
    Bgra8888 = 5,
    Rgba5551 = 6,
    Rgba4444 = 7,
}
impl TryFrom<u32> for PixelFormat {
    type Error = Error;
    fn try_from(v: u32) -> Result<Self> {
        use PixelFormat::*;
        Ok(match v {
            0 => Unknown,
            1 => Rgba8888,
            2 => Rgbx8888,
            3 => Rgb888,
            4 => Rgb565,
            5 => Bgra8888,
            6 => Rgba5551,
            7 => Rgba4444,
            _ => return Err(Error::BadValue),
        })
    }
}
impl PixelFormat {
    pub fn bytes_per_pixel(self) -> Result<u32> {
        Ok(match self {
            Self::Unknown => return Err(Error::Unsupported),
            Self::Rgba8888 | Self::Rgbx8888 | Self::Bgra8888 => 4,
            Self::Rgb888 => 3,
            _ => 2,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum Scaling {
    #[default]
    Freeze = 0,
    ScaleToWindow = 1,
    ScaleCrop = 2,
    Unknown = 3,
    NoScaleCrop = 4,
}
impl TryFrom<u32> for Scaling {
    type Error = Error;
    fn try_from(v: u32) -> Result<Self> {
        Ok(match v {
            0 => Self::Freeze,
            1 => Self::ScaleToWindow,
            2 => Self::ScaleCrop,
            3 => Self::Unknown,
            4 => Self::NoScaleCrop,
            _ => return Err(Error::BadValue),
        })
    }
}

pub mod transform {
    pub const FLIP_X: u32 = 1;
    pub const FLIP_Y: u32 = 2;
    pub const ROTATE_90: u32 = 4;
    pub const ROTATE_180: u32 = FLIP_X | FLIP_Y;
    pub const ROTATE_270: u32 = ROTATE_90 | ROTATE_180;
    pub const INVERSE_DISPLAY: u32 = 8;
    pub const NO_VSYNC_CAPABILITY: u32 = 0x10;
    pub const RETURN_FRAME_NUMBER: u32 = 0x20;
    pub const MASK: u32 = 0x3f;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Rect {
    pub fn validate(self, width: u32, height: u32) -> Result<()> {
        check(
            self.left >= 0
                && self.top >= 0
                && self.right >= self.left
                && self.bottom >= self.top
                && self.right as u32 <= width
                && self.bottom as u32 <= height,
        )
    }
    pub fn is_empty(self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncPoint {
    pub id: u32,
    pub value: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fence {
    count: u8,
    points: [SyncPoint; 4],
}
impl Fence {
    pub fn new(points: &[SyncPoint]) -> Result<Self> {
        check(points.len() <= 4)?;
        let mut f = Self::default();
        f.points[..points.len()].copy_from_slice(points);
        f.count = points.len() as u8;
        Ok(f)
    }
    pub fn points(&self) -> &[SyncPoint] {
        &self.points[..self.count as usize]
    }
    pub fn parse(data: &[u8]) -> Result<Self> {
        exact(data, FENCE_SIZE)?;
        let n = word(data, 0)?;
        check(n <= 4)?;
        let mut f = Self {
            count: n as u8,
            ..Self::default()
        };
        for (i, point) in f.points[..n as usize].iter_mut().enumerate() {
            *point = SyncPoint {
                id: word(data, 4 + 8 * i)?,
                value: word(data, 8 + 8 * i)?,
            };
        }
        Ok(f)
    }
}

/// Vendor enums and flags are preserved verbatim. Their definitions are
/// absent from the extract. Never interpret an unknown layout as linear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    pub color_format: u64,
    pub layout: i32,
    pub pitch: u32,
    pub nv_map_handle: u32,
    pub offset: u32,
    pub kind: i32,
    pub block_height_log2: u32,
    pub scan_format: i32,
    pub flags: u64,
    pub size: u64,
}
impl Surface {
    pub fn parse(d: &[u8]) -> Result<Self> {
        exact(d, SURFACE_SIZE)?;
        let s = Self {
            width: positive(d, 0)?,
            height: positive(d, 4)?,
            color_format: long(d, 8)?,
            layout: word(d, 0x10)? as i32,
            pitch: nonnegative(d, 0x14)?,
            nv_map_handle: word(d, 0x18)?,
            offset: nonnegative(d, 0x1c)?,
            kind: word(d, 0x20)? as i32,
            block_height_log2: nonnegative(d, 0x24)?,
            scan_format: word(d, 0x28)? as i32,
            flags: long(d, 0x30)?,
            size: long(d, 0x38)?,
        };
        check(s.size > 0 && s.size <= i64::MAX as u64)?;
        check(s.block_height_log2 < 32)?;
        s.end()?;
        Ok(s)
    }
    fn end(&self) -> Result<u64> {
        u64::from(self.offset)
            .checked_add(self.size)
            .ok_or(Error::Overflow)
    }
    /// Check the actual resolved NvMap allocation before accessing any bytes.
    pub fn mapped_range(&self, allocation_len: u64) -> Result<Range<u64>> {
        let end = self.end()?;
        check(self.size != 0 && end <= allocation_len)?;
        Ok(u64::from(self.offset)..end)
    }
    /// Use only after independently confirming a packed, pitch-linear layout.
    pub fn linear_range(&self, format: PixelFormat, len: u64) -> Result<Range<u64>> {
        self.mapped_range(len)?;
        let row = u64::from(self.width) * u64::from(format.bytes_per_pixel()?);
        check(self.height != 0 && row != 0 && u64::from(self.pitch) >= row)?;
        let span = u64::from(self.height - 1)
            .checked_mul(u64::from(self.pitch))
            .and_then(|v| v.checked_add(row))
            .ok_or(Error::Overflow)?;
        check(span <= self.size)?;
        let start = u64::from(self.offset);
        Ok(start..start.checked_add(span).ok_or(Error::Overflow)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvGraphicBuffer {
    pub nv_map_id: u32,
    pub magic: u32,
    pub pid: i32,
    pub buffer_type: i32,
    pub usage: u32,
    pub pixel_format: i32,
    pub external_pixel_format: i32,
    pub stride: u32,
    pub frame_buffer_size: u32,
    surfaces: Vec<Surface>,
}
impl NvGraphicBuffer {
    pub fn surfaces(&self) -> &[Surface] {
        &self.surfaces
    }
    pub fn parse(d: &[u8]) -> Result<Self> {
        exact(d, NV_SIZE)?;
        let count = word(d, 0x2c)?;
        check((1..=3).contains(&count))?;
        let mut surfaces = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            surfaces.push(Surface::parse(bytes(
                d,
                0x34 + i * SURFACE_SIZE,
                SURFACE_SIZE,
            )?)?);
        }
        let nv_map_id = word(d, 4)?;
        check(
            surfaces
                .iter()
                .all(|s| s.nv_map_handle != 0 || nv_map_id != 0),
        )?;
        Ok(Self {
            nv_map_id,
            magic: word(d, 0xc)?,
            pid: word(d, 0x10)? as i32,
            buffer_type: word(d, 0x14)? as i32,
            usage: word(d, 0x18)?,
            pixel_format: word(d, 0x1c)? as i32,
            external_pixel_format: word(d, 0x20)? as i32,
            stride: nonnegative(d, 0x24)?,
            frame_buffer_size: positive(d, 0x28)?,
            surfaces,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub usage: u32,
    pub pid: i32,
    pub ref_count: i32,
}

/// Immutable after validation, apart from the queue's inner usage mask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphicBuffer {
    header: Header,
    nv: NvGraphicBuffer,
}
impl GraphicBuffer {
    pub fn header(&self) -> Header {
        self.header
    }
    pub fn nv(&self) -> &NvGraphicBuffer {
        &self.nv
    }
    pub fn primary(&self) -> &Surface {
        &self.nv.surfaces[0]
    }
    pub fn parse(d: &[u8]) -> Result<Self> {
        exact(d, GRAPHIC_SIZE)?;
        check(word(d, 0x20)? == 0 && word(d, 0x24)? == (NV_SIZE / 4) as u32)?;
        let h = Header {
            magic: word(d, 0)?,
            width: positive(d, 4)?,
            height: positive(d, 8)?,
            stride: positive(d, 0xc)?,
            format: word(d, 0x10)?.try_into()?,
            usage: word(d, 0x14)?,
            pid: word(d, 0x18)? as i32,
            ref_count: word(d, 0x1c)? as i32,
        };
        check(h.stride >= h.width && h.format != PixelFormat::Unknown)?;
        let nv = NvGraphicBuffer::parse(bytes(d, 0x28, NV_SIZE)?)?;
        let primary = &nv.surfaces[0];
        check(primary.width >= h.width && primary.height >= h.height)?;
        Ok(Self { header: h, nv })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueInput {
    pub timestamp: i64,
    pub auto_timestamp: bool,
    pub crop: Rect,
    pub scaling: Scaling,
    pub transform: u32,
    pub sticky_transform: u32,
    pub asynchronous: bool,
    pub swap_interval: i32,
    pub fence: Fence,
}
impl Default for QueueInput {
    fn default() -> Self {
        Self {
            timestamp: 0,
            auto_timestamp: false,
            crop: Rect::default(),
            scaling: Scaling::Freeze,
            transform: 0,
            sticky_transform: 0,
            asynchronous: false,
            swap_interval: 1,
            fence: Fence::default(),
        }
    }
}
impl QueueInput {
    fn validate_flags(&self) -> Result<()> {
        check((self.transform | self.sticky_transform) & !transform::MASK == 0)
    }
    pub fn parse(d: &[u8]) -> Result<Self> {
        exact(d, INPUT_SIZE)?;
        let input = Self {
            timestamp: long(d, 0)? as i64,
            auto_timestamp: boolean(word(d, 8)?)?,
            crop: Rect {
                left: word(d, 12)? as i32,
                top: word(d, 16)? as i32,
                right: word(d, 20)? as i32,
                bottom: word(d, 24)? as i32,
            },
            scaling: word(d, 28)?.try_into()?,
            transform: word(d, 32)?,
            sticky_transform: word(d, 36)?,
            asynchronous: boolean(word(d, 40)?)?,
            swap_interval: word(d, 44)? as i32,
            fence: Fence::parse(bytes(d, 48, FENCE_SIZE)?)?,
        };
        input.validate_flags()?;
        input.crop.validate(i32::MAX as u32, i32::MAX as u32)?;
        Ok(input)
    }
}

/// Checked reader for finished Android Parcel blobs. Object entries are
/// exposed as opaque bytes, never dereferenced or treated as host handles.
#[derive(Debug)]
pub struct Parcel<'a> {
    payload: &'a [u8],
    pos: usize,
    objects: &'a [u8],
}
impl<'a> Parcel<'a> {
    pub fn parse(d: &'a [u8]) -> Result<Self> {
        let n = word(d, 0)? as usize;
        let p = word(d, 4)? as usize;
        let m = word(d, 8)? as usize;
        let o = word(d, 12)? as usize;
        check(p >= 16 && (p | n | o | m) & 3 == 0)?;
        let payload = bytes(d, p, n)?;
        let objects = bytes(d, o, m)?;
        if m != 0 {
            check(
                o >= 16
                    && (o >= p.checked_add(n).ok_or(Error::Overflow)?
                        || p >= o.checked_add(m).ok_or(Error::Overflow)?),
            )?;
        }
        Ok(Self {
            payload,
            pos: 0,
            objects,
        })
    }
    pub fn objects(&self) -> &'a [u8] {
        self.objects
    }
    pub fn remaining(&self) -> usize {
        self.payload.len() - self.pos
    }
    pub fn finish(self) -> Result<()> {
        check(self.remaining() == 0)
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let aligned = n.checked_add(3).ok_or(Error::Overflow)? & !3;
        let data = bytes(self.payload, self.pos, aligned)?;
        self.pos = self.pos.checked_add(aligned).ok_or(Error::Overflow)?;
        bytes(data, 0, n)
    }
    pub fn u32(&mut self) -> Result<u32> {
        word(self.take(4)?, 0)
    }
    pub fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }
    pub fn u64(&mut self) -> Result<u64> {
        long(self.take(8)?, 0)
    }
    pub fn bool(&mut self) -> Result<bool> {
        boolean(self.u32()?)
    }
    pub fn slot(&mut self) -> Result<usize> {
        let i = self.u32()? as usize;
        check(i < NUM_SLOTS)?;
        Ok(i)
    }
    pub fn producer_token(&mut self) -> Result<()> {
        self.u32()?; // Strict-mode policy.
        let n = self.u32()? as usize;
        check(n == PRODUCER_TOKEN.len())?;
        let data = self.take((n + 1) * 2)?;
        for (i, unit) in PRODUCER_TOKEN.encode_utf16().chain([0]).enumerate() {
            check(bytes(data, 2 * i, 2)? == unit.to_le_bytes())?;
        }
        Ok(())
    }
    fn flat(&mut self, n: usize) -> Result<&'a [u8]> {
        check(self.u64()? == n as u64)?;
        self.take(n)
    }
    pub fn graphic(&mut self) -> Result<Option<GraphicBuffer>> {
        if !self.bool()? {
            return Ok(None);
        }
        GraphicBuffer::parse(self.flat(GRAPHIC_SIZE)?).map(Some)
    }
    pub fn queue_input(&mut self) -> Result<QueueInput> {
        QueueInput::parse(self.flat(INPUT_SIZE)?)
    }
    pub fn fence(&mut self) -> Result<Fence> {
        Fence::parse(self.flat(FENCE_SIZE)?)
    }
    pub fn dequeue_input(&mut self) -> Result<DequeueInput> {
        let input = DequeueInput {
            asynchronous: self.bool()?,
            width: self.u32()?,
            height: self.u32()?,
            format: self.u32()?.try_into()?,
            usage: self.u32()?,
        };
        input.validate()?;
        Ok(input)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DequeueInput {
    pub asynchronous: bool,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub usage: u32,
}
impl DequeueInput {
    fn validate(self) -> Result<()> {
        check(
            (self.width == 0) == (self.height == 0)
                && self.width <= i32::MAX as u32
                && self.height <= i32::MAX as u32,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Api {
    Nvn = 1,
    Cpu = 2,
    Media = 3,
    Camera = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum State {
    #[default]
    Free = 0,
    Dequeued = 1,
    Queued = 2,
    Acquired = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufferInfo {
    pub frame_number: u64,
    pub queue_time: i64,
    pub presentation_time: i64,
    pub state: State,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dequeued {
    pub slot: usize,
    pub fence: Fence,
    pub needs_reallocation: bool,
    pub release_all_buffers: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueOutput {
    pub width: u32,
    pub height: u32,
    pub transform_hint: u32,
    pub pending: usize,
    pub frame_number: Option<u64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameId {
    pub slot: usize,
    pub number: u64,
}

/// Complete acquired descriptor, including metadata on repeated acquisitions.
/// Retain the associated guest backing until release or explicit invalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: FrameId,
    pub buffer: GraphicBuffer,
    pub input: QueueInput,
    pub queue_time: i64,
    pub droppable: bool,
    pub previously_acquired: bool,
}
impl Frame {
    pub fn inverse_display(&self) -> bool {
        self.input.transform & transform::INVERSE_DISPLAY != 0
    }
    pub fn primary(&self) -> &Surface {
        self.buffer.primary()
    }
}

#[derive(Debug, Clone, Default)]
struct Slot {
    buffer: Option<GraphicBuffer>,
    state: State,
    requested: bool,
    acquired_before: bool,
    cleanup: bool,
    preallocated: bool,
    attached_by_consumer: bool,
    number: u64,
    fence: Fence,
    queue_time: i64,
    presentation_time: i64,
}
impl Slot {
    fn free_buffer(&mut self) {
        let cleanup = self.cleanup || self.state == State::Acquired;
        *self = Self {
            number: u32::MAX as u64,
            cleanup,
            ..Self::default()
        };
    }
}

#[derive(Debug, Clone)]
pub struct BufferQueue {
    slots: [Slot; NUM_SLOTS],
    pending: VecDeque<Frame>,
    history: [BufferInfo; HISTORY_SIZE],
    history_pos: usize,
    counter: u64,
    has_queued: bool,
    abandoned: bool,
    active: bool,
    consumer: Option<bool>,
    producer: Option<Api>,
    cannot_block: bool,
    default_count: usize,
    override_count: usize,
    max_acquired: usize,
    width: u32,
    height: u32,
    format: PixelFormat,
    consumer_usage: u32,
    transform_hint: u32,
    limit: usize,
}
impl Default for BufferQueue {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| Slot::default()),
            pending: VecDeque::new(),
            history: [BufferInfo::default(); HISTORY_SIZE],
            history_pos: 0,
            counter: 0,
            has_queued: false,
            abandoned: false,
            active: true,
            consumer: None,
            producer: None,
            cannot_block: false,
            default_count: 2,
            override_count: 0,
            max_acquired: 1,
            width: 1,
            height: 1,
            format: PixelFormat::Rgba8888,
            consumer_usage: 0,
            transform_hint: 0,
            limit: 2,
        }
    }
}
impl BufferQueue {
    pub fn new() -> Self {
        Self::default()
    }
    fn live(&self) -> Result<()> {
        if self.abandoned || !self.active {
            Err(Error::NoInit)
        } else {
            Ok(())
        }
    }
    fn slot(&self, i: usize) -> Result<&Slot> {
        self.slots.get(i).ok_or(Error::BadValue)
    }
    fn owned(&self, i: usize, state: State) -> Result<&Slot> {
        self.live()?;
        let s = self.slot(i)?;
        check(s.state == state)?;
        Ok(s)
    }
    fn acquired_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.state == State::Acquired)
            .count()
    }
    fn preallocated_count(&self) -> usize {
        self.slots.iter().filter(|s| s.preallocated).count()
    }
    fn clear(&mut self) {
        self.pending.clear();
        self.has_queued = false;
        for s in &mut self.slots {
            s.free_buffer();
        }
    }
    pub fn close(&mut self) {
        self.active = false;
    }
    pub fn state(&self, i: usize) -> Result<State> {
        Ok(self.slot(i)?.state)
    }
    pub fn front(&self) -> Option<&Frame> {
        self.pending.front()
    }
    /// A bit transitions to one after a cancellation, replacement or
    /// consumer release. Track these transitions independently of scanout.
    pub fn free_mask(&self) -> u64 {
        self.slots.iter().enumerate().fold(0, |mask, (i, s)| {
            mask | (u64::from(s.state == State::Free) << i)
        })
    }
    pub fn backing_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.slots
            .iter()
            .filter_map(|s| s.buffer.as_ref())
            .map(|b| {
                let h = b.primary().nv_map_handle;
                if h != 0 { h } else { b.nv().nv_map_id }
            })
    }
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
    pub fn frame_counter(&self) -> u64 {
        self.counter
    }
    pub fn defaults(&self) -> (u32, u32, PixelFormat) {
        (self.width, self.height, self.format)
    }
    pub fn set_queue_limit(&mut self, n: usize) -> Result<()> {
        check(n <= 2)?;
        self.limit = n;
        Ok(())
    }
    pub fn limit_holds(&self) -> bool {
        self.limit != 0 && self.has_queued && self.pending.len() >= self.limit
    }
    pub fn connect_consumer(&mut self, controlled: bool) -> Result<()> {
        self.live()?;
        self.consumer = Some(controlled);
        Ok(())
    }
    pub fn disconnect_consumer(&mut self) -> Result<()> {
        check(self.consumer.take().is_some())?;
        self.abandoned = true;
        self.clear();
        Ok(())
    }
    fn output(&self, frame: Option<u64>) -> QueueOutput {
        QueueOutput {
            width: self.width,
            height: self.height,
            pending: self.pending.len(),
            transform_hint: self.transform_hint
                | if frame.is_some() {
                    transform::RETURN_FRAME_NUMBER
                } else {
                    0
                },
            frame_number: frame,
        }
    }
    pub fn connect(&mut self, api: Api, controlled: bool) -> Result<QueueOutput> {
        self.live()?;
        let consumer = self.consumer.ok_or(Error::NoInit)?;
        check(self.producer.is_none())?;
        self.has_queued = false;
        self.cannot_block = consumer && controlled;
        self.producer = Some(api);
        Ok(self.output(None))
    }
    pub fn disconnect(&mut self, api: Api) -> Result<()> {
        if self.abandoned {
            return Ok(());
        }
        check(self.producer == Some(api))?;
        self.clear();
        self.producer = None;
        Ok(())
    }
    pub fn set_default_size(&mut self, w: u32, h: u32) -> Result<()> {
        check(w != 0 && h != 0 && w <= i32::MAX as u32 && h <= i32::MAX as u32)?;
        (self.width, self.height) = (w, h);
        Ok(())
    }
    pub fn set_default_format(&mut self, format: PixelFormat) {
        self.format = format;
    }
    pub fn set_consumer_usage(&mut self, usage: u32) {
        self.consumer_usage = usage;
    }
    pub fn set_transform_hint(&mut self, hint: u32) -> Result<()> {
        check(hint & !transform::MASK == 0)?;
        self.transform_hint = hint;
        Ok(())
    }
    pub fn set_max_acquired(&mut self, n: usize) -> Result<()> {
        check(n <= MAX_ACQUIRED)?;
        if self.producer.is_some() {
            return Err(Error::InvalidOperation);
        }
        self.max_acquired = n;
        Ok(())
    }
    pub fn set_default_count(&mut self, n: usize) -> Result<()> {
        check((1..=NUM_SLOTS).contains(&n))?;
        self.default_count = n;
        Ok(())
    }
    // UseAsyncBuffer starts false and is never enabled in this extract.
    pub fn min_undequeued(&self) -> usize {
        0
    }
    pub fn max_count(&self) -> usize {
        if self.override_count != 0 {
            return self.override_count;
        }
        self.slots
            .iter()
            .rposition(|s| matches!(s.state, State::Queued | State::Dequeued))
            .map_or(self.default_count, |i| self.default_count.max(i + 1))
    }
    pub fn set_buffer_count(&mut self, n: usize) -> Result<()> {
        self.live()?;
        check(n <= NUM_SLOTS && !self.slots.iter().any(|s| s.state == State::Dequeued))?;
        if n != 0 {
            let allocated = self.preallocated_count();
            if allocated == 0 {
                self.clear();
            } else if allocated < n {
                return Ok(());
            } // Source's successful no-op.
        }
        self.override_count = n;
        Ok(())
    }
    pub fn preallocate(&mut self, i: usize, mut buffer: Option<GraphicBuffer>) -> Result<()> {
        self.live()?;
        self.slot(i)?;
        if let Some(b) = &mut buffer {
            b.nv.usage &= self.consumer_usage;
            (self.width, self.height, self.format) =
                (b.header.width, b.header.height, b.header.format);
        }
        // Retire reset entries immediately. Never hand a stale backing to a consumer.
        self.pending.retain(|f| f.id.slot != i);
        self.slots[i] = Slot {
            preallocated: buffer.is_some(),
            buffer,
            ..Slot::default()
        };
        self.override_count = self.preallocated_count();
        if self.slots.iter().all(|s| s.buffer.is_none()) {
            self.clear();
        }
        Ok(())
    }
    fn free_slot(&mut self, needs_backing: bool) -> Result<(usize, bool)> {
        self.live()?;
        let n = self.max_count();
        let mut release_all = false;
        for s in &mut self.slots[n..] {
            if s.state == State::Free && s.buffer.is_some() && !s.preallocated {
                s.free_buffer();
                release_all = true;
            }
        }
        // A preallocation count is a capacity, not a highest slot number.
        // Slot 7 can be the only backed buffer. Do not pick an unbacked
        // hole before it, and count ownership across the whole table.
        let held = self
            .slots
            .iter()
            .filter(|s| s.state == State::Dequeued)
            .count();
        if (self.override_count == 0 && held != 0) || (self.has_queued && held >= n) {
            return Err(Error::InvalidOperation);
        }
        if self.pending.len() > n || self.limit_holds() {
            return Err(Error::WouldBlock);
        }
        let backed = needs_backing && self.slots.iter().any(|s| s.buffer.is_some());
        let i = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, s)| if backed { s.buffer.is_some() } else { *i < n })
            .take(n)
            .filter(|(_, s)| s.state == State::Free)
            .min_by_key(|(_, s)| s.number)
            .map(|(i, _)| i)
            .ok_or(Error::WouldBlock)?;
        Ok((i, release_all))
    }
    pub fn dequeue(&mut self, input: DequeueInput) -> Result<Dequeued> {
        input.validate()?;
        let (i, release_all_buffers) = self.free_slot(true)?;
        let (w, h) = if input.width == 0 {
            (self.width, self.height)
        } else {
            (input.width, input.height)
        };
        let format = if input.format == PixelFormat::Unknown {
            self.format
        } else {
            input.format
        };
        let usage = input.usage | self.consumer_usage;
        let s = &mut self.slots[i];
        let b = s.buffer.as_ref().ok_or(Error::NoMemory)?.header;
        if (b.width, b.height, b.format) != (w, h, format) || b.usage & usage != usage {
            return Err(if s.preallocated {
                Error::NoInit
            } else {
                Error::NoMemory
            });
        }
        s.state = State::Dequeued;
        s.queue_time = 0;
        s.presentation_time = 0;
        Ok(Dequeued {
            slot: i,
            fence: std::mem::take(&mut s.fence),
            needs_reallocation: s.attached_by_consumer,
            release_all_buffers,
        })
    }
    pub fn request(&mut self, i: usize) -> Result<&GraphicBuffer> {
        self.owned(i, State::Dequeued)?;
        let s = &mut self.slots[i];
        s.requested = true;
        s.buffer.as_ref().ok_or(Error::NoMemory)
    }
    pub fn cancel(&mut self, i: usize, fence: Fence) -> Result<()> {
        self.owned(i, State::Dequeued)?;
        let s = &mut self.slots[i];
        s.state = State::Free;
        s.number = 0;
        s.fence = fence;
        Ok(())
    }
    pub fn attach(&mut self, buffer: GraphicBuffer) -> Result<Dequeued> {
        let (i, release_all_buffers) = self.free_slot(false)?;
        self.slots[i] = Slot {
            state: State::Dequeued,
            requested: true,
            buffer: Some(buffer),
            ..Slot::default()
        };
        Ok(Dequeued {
            slot: i,
            fence: Fence::default(),
            needs_reallocation: false,
            release_all_buffers,
        })
    }
    pub fn detach(&mut self, i: usize) -> Result<GraphicBuffer> {
        check(self.owned(i, State::Dequeued)?.requested)?;
        let s = &mut self.slots[i];
        let b = s.buffer.take().ok_or(Error::NoMemory)?;
        s.free_buffer();
        Ok(b)
    }
    /// Select the oldest available backing. Ties keep the first slot, as
    /// in BufferQueueProducer.DetachNextBuffer. Let the producer check
    /// its reply buffer and recover the original bytes before committing.
    pub fn next_detachable(&self) -> Result<(usize, &GraphicBuffer, Fence)> {
        self.live()?;
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.state == State::Free)
            .filter_map(|(i, s)| Some((i, s.buffer.as_ref()?, s.fence, s.number)))
            .min_by_key(|(_, _, _, n)| *n)
            .map(|(i, b, f, _)| (i, b, f))
            .ok_or(Error::NoMemory)
    }
    pub fn detach_next(&mut self) -> Result<(GraphicBuffer, Fence)> {
        let (slot, _, fence) = self.next_detachable()?;
        let s = &mut self.slots[slot];
        let b = s.buffer.take().ok_or(Error::NoMemory)?;
        s.free_buffer();
        Ok((b, fence))
    }
    pub fn queue(&mut self, i: usize, input: QueueInput, now_ns: i64) -> Result<QueueOutput> {
        input.validate_flags()?;
        check((0..=4).contains(&input.swap_interval))?;
        let s = self.owned(i, State::Dequeued)?;
        check(s.requested)?;
        let b = s.buffer.as_ref().ok_or(Error::NoMemory)?;
        input.crop.validate(b.header.width, b.header.height)?;
        let number = self.counter.checked_add(1).ok_or(Error::Overflow)?;
        let frame = Frame {
            id: FrameId { slot: i, number },
            buffer: b.clone(),
            input,
            queue_time: now_ns,
            droppable: self.cannot_block || input.asynchronous,
            previously_acquired: s.acquired_before,
        };
        self.counter = number;
        let s = &mut self.slots[i];
        s.state = State::Queued;
        s.number = number;
        s.fence = input.fence;
        s.queue_time = now_ns;
        s.presentation_time = 0;
        self.history_pos = (self.history_pos + 1) % HISTORY_SIZE;
        self.history[self.history_pos] = BufferInfo {
            frame_number: number,
            queue_time: now_ns,
            presentation_time: 0,
            state: State::Queued,
        };
        if self.pending.front().is_some_and(|f| f.droppable) {
            if let Some(old) = self.pending.pop_front() {
                let s = &mut self.slots[old.id.slot];
                if s.state == State::Queued
                    && s.number == old.id.number
                    && s.buffer
                        .as_ref()
                        .is_some_and(|b| b.primary().nv_map_handle == old.primary().nv_map_handle)
                {
                    s.state = State::Free;
                    s.number = 0;
                    // The old producer fence remains on its freed slot.
                }
            }
            self.pending.push_front(frame);
        } else {
            self.pending.push_back(frame);
        }
        self.has_queued = true;
        Ok(self.output((input.sticky_transform & 8 != 0).then_some(number)))
    }
    pub fn acquire(&mut self, expected_present: u64) -> Result<Frame> {
        self.live()?;
        // Original uses >, permitting one extra acquisition.
        if self.acquired_count() > self.max_acquired {
            return Err(Error::InvalidOperation);
        }
        let f = self.pending.front().ok_or(Error::NoBufferAvailable)?;
        if expected_present != 0 {
            return Err(Error::Unsupported);
        }
        let s = &mut self.slots[f.id.slot];
        if s.state != State::Queued
            || s.number != f.id.number
            || !s
                .buffer
                .as_ref()
                .is_some_and(|b| b.primary().nv_map_handle == f.primary().nv_map_handle)
        {
            return Err(Error::StaleBufferSlot);
        }
        s.acquired_before = true;
        s.cleanup = true;
        s.state = State::Acquired;
        s.fence = Fence::default();
        if let Some(h) = self
            .history
            .iter_mut()
            .find(|h| h.frame_number == f.id.number)
        {
            h.state = State::Acquired;
        }
        self.pending.pop_front().ok_or(Error::NoBufferAvailable)
    }
    pub fn release(&mut self, id: FrameId, fence: Fence) -> Result<()> {
        if self.slot(id.slot)?.number != id.number {
            return Err(Error::StaleBufferSlot);
        }
        check(!self.pending.iter().any(|f| f.id.slot == id.slot))?;
        let s = &mut self.slots[id.slot];
        if s.state == State::Acquired {
            s.state = State::Free;
            s.fence = fence;
            Ok(())
        } else if std::mem::take(&mut s.cleanup) {
            Err(Error::StaleBufferSlot)
        } else {
            Err(Error::BadValue)
        }
    }
    pub fn set_present_time(&mut self, id: FrameId, ns: i64) -> Result<()> {
        if self.slot(id.slot)?.number != id.number {
            return Err(Error::StaleBufferSlot);
        }
        let s = &mut self.slots[id.slot];
        if s.presentation_time == 0 {
            s.presentation_time = ns;
        }
        if let Some(h) = self
            .history
            .iter_mut()
            .find(|h| h.frame_number == id.number)
        {
            h.presentation_time = ns;
        }
        Ok(())
    }
    /// Presentation can be confirmed after the producer has reused the slot.
    /// Only the matching history record can be updated in that case.
    pub fn record_presented(&mut self, id: FrameId, ns: i64) {
        if ns <= 0 || id.number == 0 {
            return;
        }
        if let Some(slot) = self.slots.get_mut(id.slot)
            && slot.state == State::Free
            && slot.number == id.number
            && slot.presentation_time == 0
        {
            slot.presentation_time = ns;
        }
        if let Some(info) = self
            .history
            .iter_mut()
            .find(|h| h.frame_number == id.number)
            && info.presentation_time == 0
        {
            info.presentation_time = ns;
        }
    }
    pub fn slot_info(&self, i: usize) -> Result<BufferInfo> {
        let s = self.slot(i)?;
        Ok(BufferInfo {
            frame_number: s.number,
            queue_time: s.queue_time,
            presentation_time: s.presentation_time,
            state: s.state,
        })
    }
    /// Preserve GetBufferHistory's double decrement, including repeated entries.
    pub fn history(&self, count: usize) -> Result<Vec<BufferInfo>> {
        check(count != 0)?;
        Ok((0..count.min(HISTORY_SIZE))
            .map(|i| self.history[self.history_pos.wrapping_sub(2 * i) % HISTORY_SIZE])
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(d: &mut [u8], at: usize, v: u32) {
        d[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn blob(handle: u32) -> [u8; GRAPHIC_SIZE] {
        let mut d = [0; GRAPHIC_SIZE];
        for (at, v) in [
            (4, 3),
            (8, 2),
            (12, 4),
            (16, 1),
            (20, 7),
            (36, 81),
            (0x2c, 9),
            (0x40, 7),
            (0x4c, 4),
            (0x50, 32),
            (0x54, 1),
            (0x5c, 3),
            (0x60, 2),
            (0x70, 16),
            (0x74, handle),
            (0x78, 64),
            (0x94, 32),
        ] {
            put(&mut d, at, v);
        }
        d
    }
    fn queue_with(n: usize) -> BufferQueue {
        let mut q = BufferQueue::new();
        q.connect_consumer(false).unwrap();
        q.connect(Api::Nvn, false).unwrap();
        for i in 0..n {
            q.preallocate(i, Some(GraphicBuffer::parse(&blob(i as u32 + 10)).unwrap()))
                .unwrap();
        }
        q
    }
    fn submit(q: &mut BufferQueue, asynchronous: bool, time: i64) -> usize {
        let i = q.dequeue(DequeueInput::default()).unwrap().slot;
        q.request(i).unwrap();
        let input = QueueInput {
            asynchronous,
            timestamp: -7,
            transform: 13,
            sticky_transform: 8,
            crop: Rect {
                left: 0,
                top: 0,
                right: 3,
                bottom: 2,
            },
            ..QueueInput::default()
        };
        let out = q.queue(i, input, time).unwrap();
        assert_eq!(out.frame_number, Some(q.frame_counter()));
        assert_eq!(out.transform_hint, 0x20);
        i
    }

    #[test]
    fn metadata_and_bounds() {
        let mut d = blob(17);
        let b = GraphicBuffer::parse(&d).unwrap();
        assert_eq!(b.nv().nv_map_id, 9);
        assert_eq!(b.primary().nv_map_handle, 17);
        assert_eq!(b.primary().mapped_range(96), Ok(64..96));
        // Two 12-byte rows, one 16-byte pitch, starting at 64.
        assert_eq!(b.primary().linear_range(b.header().format, 96), Ok(64..92));
        assert!(b.primary().mapped_range(95).is_err());
        assert!(GraphicBuffer::parse(&d[..GRAPHIC_SIZE - 1]).is_err());
        put(&mut d, 36, 80);
        assert!(GraphicBuffer::parse(&d).is_err());
        put(&mut d, 36, 81);
        put(&mut d, 0x54, 4);
        assert!(GraphicBuffer::parse(&d).is_err());
        put(&mut d, 0x54, 1);
        put(&mut d, 0x78, u32::MAX);
        assert!(GraphicBuffer::parse(&d).is_err());
    }

    #[test]
    fn parcel_and_input() {
        let mut d = [0; 16 + 8 + INPUT_SIZE];
        put(&mut d, 0, 92);
        put(&mut d, 4, 16);
        put(&mut d, 12, 108);
        put(&mut d, 16, 84);
        put(&mut d, 24 + 28, 4);
        put(&mut d, 24 + 48, 1);
        put(&mut d, 24 + 52, 19);
        put(&mut d, 24 + 56, 123);
        let mut p = Parcel::parse(&d).unwrap();
        let input = p.queue_input().unwrap();
        assert_eq!(input.scaling, Scaling::NoScaleCrop);
        assert_eq!(input.fence.points(), &[SyncPoint { id: 19, value: 123 }]);
        p.finish().unwrap();
        for (at, bad) in [(28, 5), (32, 64), (40, 2), (48, 5)] {
            let mut corrupt = d;
            put(&mut corrupt, 24 + at, bad);
            assert!(Parcel::parse(&corrupt).unwrap().queue_input().is_err());
        }
        put(&mut d, 16, 83);
        assert!(Parcel::parse(&d).unwrap().queue_input().is_err());
        put(&mut d, 4, u32::MAX - 3);
        assert!(Parcel::parse(&d).is_err());
    }

    #[test]
    fn ownership_limit_and_reuse() {
        let mut q = queue_with(3);
        let d = q.dequeue(DequeueInput::default()).unwrap();
        assert_eq!(d.slot, 0);
        assert_eq!(q.queue(0, QueueInput::default(), 0), Err(Error::BadValue));
        q.request(0).unwrap();
        let mut bad = QueueInput::default();
        bad.crop.right = 4;
        assert_eq!(q.queue(0, bad, 0), Err(Error::BadValue));
        assert_eq!(q.frame_counter(), 0);
        q.cancel(0, Fence::default()).unwrap();
        assert_eq!(submit(&mut q, false, 100), 0);
        assert_eq!(submit(&mut q, false, 200), 1);
        assert_eq!(q.dequeue(DequeueInput::default()), Err(Error::WouldBlock));
        assert_eq!(q.acquire(1), Err(Error::Unsupported));
        let a = q.acquire(0).unwrap();
        assert_eq!(a.id, FrameId { slot: 0, number: 1 });
        assert_eq!(a.input.timestamp, -7);
        assert!(a.inverse_display());
        assert_eq!(a.primary().nv_map_handle, 10);
        assert_eq!(submit(&mut q, false, 300), 2);
        let b = q.acquire(0).unwrap();
        assert_eq!(q.acquire(0), Err(Error::InvalidOperation));
        let fence = Fence::new(&[SyncPoint { id: 5, value: 99 }]).unwrap();
        q.set_present_time(a.id, 350).unwrap();
        q.release(a.id, fence).unwrap();
        let d = q.dequeue(DequeueInput::default()).unwrap();
        assert_eq!((d.slot, d.fence), (0, fence));
        // RequestBufferCalled persists on ordinary reuse.
        q.queue(0, QueueInput::default(), 400).unwrap();
        assert_eq!(q.release(a.id, fence), Err(Error::StaleBufferSlot));
        q.release(b.id, Fence::default()).unwrap();
        let c = q.acquire(0).unwrap();
        assert_eq!(c.id.number, 3);
        let reused = q.acquire(0).unwrap();
        assert!(reused.previously_acquired);
        assert_eq!(reused.id.number, 4);
        assert_eq!(q.history(2).unwrap()[1].frame_number, 2);
    }

    #[test]
    fn sparse_preallocation_uses_backed_slots_even_after_removal() {
        let mut q = queue_with(0);
        let add = |id| Some(GraphicBuffer::parse(&blob(id)).unwrap());
        q.preallocate(7, add(17)).unwrap();
        let d = q.dequeue(DequeueInput::default()).unwrap();
        assert_eq!(d.slot, 7);
        assert!(q.dequeue(DequeueInput::default()).is_err());
        q.cancel(7, Fence::default()).unwrap();
        q.preallocate(1, add(11)).unwrap();
        assert_eq!(q.dequeue(DequeueInput::default()).unwrap().slot, 1);
        q.cancel(1, Fence::default()).unwrap();
        q.preallocate(1, None).unwrap();
        assert_eq!(q.dequeue(DequeueInput::default()).unwrap().slot, 7);
    }
    #[test]
    fn a_display_receipt_during_dequeue_updates_only_history() {
        let mut q = queue_with(1);
        submit(&mut q, false, 100);
        let old = q.acquire(0).unwrap();
        q.release(old.id, Fence::default()).unwrap();
        let next = q.dequeue(DequeueInput::default()).unwrap();
        assert_eq!(next.slot, old.id.slot);
        q.record_presented(old.id, 201);
        assert_eq!(q.slot_info(next.slot).unwrap().presentation_time, 0);
        assert_eq!(q.history(1).unwrap()[0].presentation_time, 201);
    }
    #[test]
    fn a_late_display_receipt_cannot_stamp_the_next_picture() {
        let mut q = queue_with(2);
        let before = q.free_mask();
        let i = q.dequeue(DequeueInput::default()).unwrap().slot;
        assert_eq!(q.free_mask(), before & !(1 << i));
        q.cancel(i, Fence::default()).unwrap();
        assert_eq!(q.free_mask(), before);
        assert_eq!(q.backing_ids().collect::<Vec<_>>(), [10, 11]);
        submit(&mut q, false, 100);
        let first = q.acquire(0).unwrap();
        q.release(first.id, Fence::default()).unwrap();
        q.record_presented(first.id, 120);
        q.record_presented(first.id, 125);
        assert_eq!(q.slot_info(first.id.slot).unwrap().presentation_time, 120);
        for n in 1..=2 {
            submit(&mut q, false, 150 + n);
            let f = q.acquire(0).unwrap();
            q.release(f.id, Fence::default()).unwrap();
        }
        q.record_presented(first.id, 300);
        assert_eq!(q.slot_info(first.id.slot).unwrap().presentation_time, 0);
    }
    #[test]
    fn drop_front_and_reset_same_handle() {
        let mut q = queue_with(2);
        submit(&mut q, true, 10);
        submit(&mut q, false, 20);
        assert_eq!(q.pending(), 1);
        assert_eq!(q.state(0), Ok(State::Free));
        assert_eq!(q.state(1), Ok(State::Queued));
        let frame = q.acquire(0).unwrap();
        assert_eq!(frame.id.number, 2);
        q.preallocate(1, Some(GraphicBuffer::parse(&blob(11)).unwrap()))
            .unwrap();
        assert_eq!(
            q.release(frame.id, Fence::default()),
            Err(Error::StaleBufferSlot)
        );
        submit(&mut q, true, 30);
        q.preallocate(0, Some(GraphicBuffer::parse(&blob(10)).unwrap()))
            .unwrap();
        assert_eq!(q.acquire(0), Err(Error::NoBufferAvailable));
        assert_eq!(q.state(NUM_SLOTS), Err(Error::BadValue));
        assert!(q.set_buffer_count(65).is_err());
    }
}
