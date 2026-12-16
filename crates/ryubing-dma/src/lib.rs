#![forbid(unsafe_code)]
//! Register-backed Ryubing DMA and InlineToMemory engines.
//!
//! All method offsets are byte offsets. All guest addresses are GPU virtual
//! addresses. The caller supplies translation, access validation, coherency,
//! timestamps and any resource tracking required by its memory implementation.
//!
//! DMA uses fixed-size scratch space. InlineToMemory gets staging storage
//! from its caller and never allocates storage based on guest registers.
//!
//! Ported from the Ryujinx MIT reference source.
//! Copyright (c) Ryujinx Team and Contributors.

use std::ops::Range;

/// Both supplied class state structures occupy 0x3800 bytes.
pub const REGISTER_BYTES: u32 = 0x3800;
const WORDS: usize = REGISTER_BYTES as usize / 4;
const VA_END: u64 = 1 << 40;
const CHUNK: usize = 1024;

/// DMA method byte offsets.
pub mod dma {
    pub const NOP: u32 = 0x100;
    pub const PM_TRIGGER: u32 = 0x140;
    pub const SEMAPHORE_A: u32 = 0x240;
    pub const SEMAPHORE_B: u32 = 0x244;
    pub const SEMAPHORE_PAYLOAD: u32 = 0x248;
    pub const RENDER_ENABLE_A: u32 = 0x254;
    pub const RENDER_ENABLE_B: u32 = 0x258;
    pub const RENDER_ENABLE_C: u32 = 0x25c;
    pub const SRC_PHYS_MODE: u32 = 0x260;
    pub const DST_PHYS_MODE: u32 = 0x264;
    pub const LAUNCH: u32 = 0x300;
    pub const IN_UPPER: u32 = 0x400;
    pub const IN_LOWER: u32 = 0x404;
    pub const OUT_UPPER: u32 = 0x408;
    pub const OUT_LOWER: u32 = 0x40c;
    pub const PITCH_IN: u32 = 0x410;
    pub const PITCH_OUT: u32 = 0x414;
    pub const LINE_LENGTH: u32 = 0x418;
    pub const LINE_COUNT: u32 = 0x41c;
    pub const CONST_A: u32 = 0x700;
    pub const CONST_B: u32 = 0x704;
    pub const REMAP: u32 = 0x708;
    pub const DST_BLOCK: u32 = 0x70c;
    pub const DST_WIDTH: u32 = 0x710;
    pub const DST_HEIGHT: u32 = 0x714;
    pub const DST_DEPTH: u32 = 0x718;
    pub const DST_LAYER: u32 = 0x71c;
    pub const DST_ORIGIN: u32 = 0x720;
    pub const SRC_BLOCK: u32 = 0x728;
    pub const SRC_WIDTH: u32 = 0x72c;
    pub const SRC_HEIGHT: u32 = 0x730;
    pub const SRC_DEPTH: u32 = 0x734;
    pub const SRC_LAYER: u32 = 0x738;
    pub const SRC_ORIGIN: u32 = 0x73c;
    pub const PM_TRIGGER_END: u32 = 0x1114;

    pub const SRC_LINEAR: u32 = 1 << 7;
    pub const DST_LINEAR: u32 = 1 << 8;
    pub const MULTI_LINE: u32 = 1 << 9;
    pub const REMAP_ENABLE: u32 = 1 << 10;
    pub const RELEASE_ONE: u32 = 1 << 3;
    pub const RELEASE_FOUR: u32 = 2 << 3;
}

/// InlineToMemory method byte offsets.
pub mod inline {
    pub const SET_OBJECT: u32 = 0;
    pub const NOP: u32 = 0x100;
    pub const LINE_LENGTH: u32 = 0x180;
    pub const LINE_COUNT: u32 = 0x184;
    pub const OUT_UPPER: u32 = 0x188;
    pub const OUT_LOWER: u32 = 0x18c;
    pub const PITCH_OUT: u32 = 0x190;
    pub const DST_BLOCK: u32 = 0x194;
    pub const DST_WIDTH: u32 = 0x198;
    pub const DST_HEIGHT: u32 = 0x19c;
    pub const DST_DEPTH: u32 = 0x1a0;
    pub const DST_LAYER: u32 = 0x1a4;
    pub const DST_X: u32 = 0x1a8;
    pub const DST_Y: u32 = 0x1ac;
    pub const LAUNCH: u32 = 0x1b0;
    pub const DATA: u32 = 0x1b4;
    pub const SEMAPHORE_A: u32 = 0x1dc;
    pub const SEMAPHORE_B: u32 = 0x1e0;
    pub const SEMAPHORE_C: u32 = 0x1e4;

    pub const LINEAR: u32 = 1;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Pitch,
    BlockLinear,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Register(u32),
    Flags(u32),
    Address,
    Size,
    Limit,
    Bounds,
    Pitch,
    Layout,
    Remap,
    Overlap,
    NoLaunch,
    StagingTooSmall { required: usize },
    Unsupported(&'static str),
    Memory { address: u64, access: Access },
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

/// Guest-memory integration point.
///
/// `check` must validate the complete requested interval without reading or
/// modifying guest data. Keep mappings stable throughout an engine call.
/// `read` and `write` must transfer exactly the slice or return an
/// error. The caller must prevent physical aliasing between disjoint source
/// and destination virtual ranges when their contents could overlap.
///
/// A late backend failure can leave earlier writes visible. No rollback is
/// attempted. Completion is issued only after successful data transfer.
pub trait GuestMemory {
    /// Linear memory has no aliases. A virtual memory backend must also
    /// validate both translated spans before the first chunk is written.
    fn check_copy(&self, _source: Range<u64>, _target: Range<u64>) -> Result<()> {
        Ok(())
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<()>;
    fn read(&mut self, address: u64, out: &mut [u8]) -> Result<()>;
    fn write(&mut self, address: u64, data: &[u8]) -> Result<()>;

    /// Return the mapping kind for a one-dimensional DMA endpoint.
    fn kind(&self, address: u64) -> Result<Kind>;

    /// Supply the GPU timestamp in the caller's native GPU clock units.
    fn timestamp(&mut self) -> u64;

    /// Override when the backend distinguishes tracked resource writes.
    fn write_tracked(&mut self, address: u64, data: &[u8]) -> Result<()> {
        self.write(address, data)
    }

    /// Called once after a successful inline memory transfer.
    fn advance_sequence(&mut self) {}
}

struct Registers([u32; WORDS]);

impl Registers {
    const fn new() -> Self {
        Self([0; WORDS])
    }

    fn index(offset: u32) -> Result<usize> {
        if offset & 3 != 0 || offset >= REGISTER_BYTES {
            return Err(Error::Register(offset));
        }
        Ok((offset / 4) as usize)
    }

    fn read(&self, offset: u32) -> Result<u32> {
        Ok(self.0[Self::index(offset)?])
    }

    fn set(&mut self, offset: u32, value: u32) -> Result<()> {
        self.0[Self::index(offset)?] = value;
        Ok(())
    }

    // Only called with internal, aligned register constants.
    fn get(&self, offset: u32) -> u32 {
        self.0[(offset / 4) as usize]
    }

    fn address(&self, upper: u32) -> Result<u64> {
        let hi = self.get(upper);
        if hi > 0xff {
            return Err(Error::Address);
        }
        Ok((u64::from(hi) << 32) | u64::from(self.get(upper + 4)))
    }
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or(Error::Size)
}

fn mul(a: u64, b: u64) -> Result<u64> {
    a.checked_mul(b).ok_or(Error::Size)
}

fn span(start: u64, len: u64) -> Result<Range<u64>> {
    let end = start.checked_add(len).ok_or(Error::Address)?;
    if start >= VA_END || end > VA_END {
        return Err(Error::Address);
    }
    Ok(start..end)
}

fn disjoint(a: &Range<u64>, b: &Range<u64>) -> Result<()> {
    if a.start < b.end && b.start < a.end {
        return Err(Error::Overlap);
    }
    Ok(())
}

fn dimension(value: u32) -> Result<u64> {
    if value > i32::MAX as u32 {
        return Err(Error::Size);
    }
    Ok(u64::from(value))
}

/// Permute only the low nine bits, retaining the absolute GOB base.
pub const fn swizzle_gob(address: u64) -> u64 {
    (address & !0x1f0)
        | ((address & 0x40) >> 2)
        | ((address & 0x10) << 1)
        | ((address & 0x180) >> 1)
        | ((address & 0x20) << 3)
}

#[derive(Clone, Copy)]
enum Layout {
    Pitch(i64),
    Block { bh: u64, bd: u64, columns: u64 },
}

#[derive(Clone, Copy)]
struct Surface {
    base: u64,
    x: u64, // Byte coordinate.
    y: u64,
    layout: Layout,
}

impl Surface {
    fn pitch(base: u64, stride: i32, x: u64, y: u64) -> Result<Self> {
        if stride == i32::MIN {
            return Err(Error::Pitch);
        }
        Ok(Self {
            base,
            x,
            y,
            layout: Layout::Pitch(i64::from(stride)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn block(
        base: u64,
        flags: u32,
        width: u64,
        height: u64,
        x: u64,
        y: u64,
        row: u64,
        rows: u64,
        is_inline: bool,
    ) -> Result<Self> {
        let allowed = if is_inline { 0xfff } else { 0x1fff };
        if flags & !allowed != 0 {
            return Err(Error::Layout);
        }
        if flags & 15 != 0 {
            return Err(Error::Unsupported("non-unit GOB width"));
        }
        let h = (flags >> 4) & 15;
        let d = (flags >> 8) & 15;
        if h > 5 || d > 5 {
            return Err(Error::Layout);
        }
        if is_inline && d != 0 {
            return Err(Error::Unsupported("inline GOB depth"));
        }
        if width == 0 || height == 0 || add(x, row)? > width || add(y, rows)? > height {
            return Err(Error::Bounds);
        }
        // The extracted CPU calculator always uses 64-byte, eight-line
        // GOBs. DMA's GOB-height field is not consulted by that calculator.
        let bh = 1u64 << h;
        let bd = 1u64 << d;
        let columns = width.div_ceil(64);
        let rob = mul(mul(512, bh * bd)?, columns)?;
        let slice = mul(height.div_ceil(8 * bh), rob)?;
        if slice > i32::MAX as u64 {
            return Err(Error::Size);
        }
        Ok(Self {
            base,
            x,
            y,
            layout: Layout::Block { bh, bd, columns },
        })
    }

    fn address(self, dx: u64, dy: u64) -> Result<u64> {
        let x = add(self.x, dx)?;
        let y = add(self.y, dy)?;
        match self.layout {
            Layout::Pitch(stride) => {
                let delta = mul(y, stride.unsigned_abs())?;
                let row = if stride < 0 {
                    self.base.checked_sub(delta).ok_or(Error::Address)?
                } else {
                    add(self.base, delta)?
                };
                add(row, x)
            }
            Layout::Block { bh, bd, columns } => {
                let yh = y / 8;
                let group = add(mul(yh / bh, columns)?, x / 64)?;
                let gob = add(mul(group, bh * bd)?, yh % bh)?;
                let inner = swizzle_gob((y % 8) * 64 + x % 64);
                add(self.base, add(mul(gob, 512)?, inner)?)
            }
        }
    }

    /// Validate both extrema before issuing any guest access.
    fn bounds(self, row: u64, rows: u64) -> Result<Range<u64>> {
        if row == 0 || rows == 0 {
            return Err(Error::Size);
        }
        let last = rows - 1;
        match self.layout {
            Layout::Pitch(stride) => {
                let pitch = stride.unsigned_abs();
                if rows > 1 && pitch < add(self.x, row)? {
                    return Err(Error::Pitch);
                }
                let extent = add(mul(last, pitch)?, row)?;
                if extent > i32::MAX as u64 {
                    return Err(Error::Size);
                }
                let first = self.address(0, if stride < 0 { last } else { 0 })?;
                span(first, extent)
            }
            Layout::Block { .. } => {
                let first = self.address(0, 0)?;
                let end = add(self.address(row - 1, last)?, 1)?;
                span(first, end.checked_sub(first).ok_or(Error::Bounds)?)
            }
        }
    }

    /// A run never crosses a block-linear 16-byte permutation boundary.
    fn run(self, dx: u64, remaining: u64) -> u64 {
        match self.layout {
            Layout::Pitch(_) => remaining.min(CHUNK as u64),
            Layout::Block { .. } => remaining.min(16 - ((self.x + dx) & 15)),
        }
    }
}

#[derive(Clone, Copy)]
struct Remap {
    bytes: u64,
    src: u64,
    dst: u64,
    lanes: [u8; 4],
    constants: [[u8; 4]; 2],
    identity: bool,
}

impl Remap {
    fn decode(r: &Registers, enabled: bool) -> Result<Self> {
        let v = if enabled { r.get(dma::REMAP) } else { 0 };
        if v & !0x0333_7777 != 0 {
            return Err(Error::Remap);
        }
        let bytes = u64::from(((v >> 16) & 3) + 1);
        let src = u64::from(((v >> 20) & 3) + 1);
        let dst = u64::from(((v >> 24) & 3) + 1);
        let mut lanes = [0; 4];
        let mut identity = true;
        for (i, lane) in lanes.iter_mut().enumerate() {
            *lane = ((v >> (4 * i)) & 7) as u8;
            if *lane == 7 {
                return Err(Error::Remap);
            }
            if (i as u64) < dst {
                if *lane < 4 && u64::from(*lane) >= src {
                    return Err(Error::Remap);
                }
                identity &= *lane == i as u8;
            }
        }
        if identity && src != dst {
            return Err(Error::Unsupported("unequal-width identity copy"));
        }
        if identity && !matches!(src * bytes, 1 | 2 | 4 | 8 | 12 | 16) {
            return Err(Error::Unsupported("identity pixel size"));
        }
        Ok(Self {
            bytes,
            src,
            dst,
            lanes,
            constants: [
                r.get(dma::CONST_A).to_le_bytes(),
                r.get(dma::CONST_B).to_le_bytes(),
            ],
            identity,
        })
    }

    fn reads_source(self) -> bool {
        self.lanes[..self.dst as usize].iter().any(|&v| v < 4)
    }
}

#[derive(Clone, Copy)]
enum Input {
    Guest(u64),
    Constant([u8; 4]),
}

#[derive(Clone, Copy)]
enum Transfer {
    Empty,
    Buffer {
        src: u64,
        dst: u64,
        len: u64,
        swizzle_src: bool,
        swizzle_dst: bool,
    },
    Clear {
        dst: u64,
        len: u64,
        value: [u8; 4],
    },
    Rect {
        src: Surface,
        dst: Surface,
        pixels: u64,
        rows: u64,
        map: Remap,
    },
}

impl Transfer {
    /// Enumerate exactly the bytes being transferred. This same traversal
    /// is used for permission validation and execution.
    fn walk(self, mut emit: impl FnMut(Input, u64, usize) -> Result<()>) -> Result<()> {
        match self {
            Self::Empty => {}
            Self::Buffer {
                src,
                dst,
                len,
                swizzle_src,
                swizzle_dst,
            } => {
                let mut pos = 0;
                while pos < len {
                    let mut a = src + pos;
                    let mut b = dst + pos;
                    let mut n = (len - pos).min(CHUNK as u64);
                    if swizzle_src {
                        n = n.min(16 - (a & 15));
                        a = swizzle_gob(a);
                    }
                    if swizzle_dst {
                        n = n.min(16 - (b & 15));
                        b = swizzle_gob(b);
                    }
                    emit(Input::Guest(a), b, n as usize)?;
                    pos += n;
                }
            }
            Self::Clear { dst, len, value } => {
                let mut pos = 0;
                while pos < len {
                    let n = (len - pos).min(CHUNK as u64);
                    emit(Input::Constant(value), dst + pos, n as usize)?;
                    pos += n;
                }
            }
            Self::Rect {
                src,
                dst,
                pixels,
                rows,
                map,
            } => {
                let sb = map.src * map.bytes;
                let db = map.dst * map.bytes;
                if map.identity {
                    let row = mul(pixels, sb)?;
                    for y in 0..rows {
                        let mut x = 0;
                        while x < row {
                            let n = src.run(x, row - x).min(dst.run(x, row - x));
                            emit(
                                Input::Guest(src.address(x, y)?),
                                dst.address(x, y)?,
                                n as usize,
                            )?;
                            x += n;
                        }
                    }
                } else {
                    // The original shuffle visits destination components
                    // in order. NoWrite issues no destination access.
                    for i in 0..map.dst {
                        let lane = map.lanes[i as usize];
                        if lane == 6 {
                            continue;
                        }
                        for y in 0..rows {
                            for x in 0..pixels {
                                let input = match lane {
                                    0..=3 => Input::Guest(
                                        src.address(x * sb + u64::from(lane) * map.bytes, y)?,
                                    ),
                                    4 | 5 => Input::Constant(map.constants[(lane - 4) as usize]),
                                    _ => return Err(Error::Remap),
                                };
                                let out = dst.address(x * db + i * map.bytes, y)?;
                                emit(input, out, map.bytes as usize)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn execute(self, mem: &mut dyn GuestMemory) -> Result<()> {
        self.walk(|input, out, n| {
            if let Input::Guest(a) = input {
                mem.check(a, n, Access::Read)?;
            }
            mem.check(out, n, Access::Write)
        })?;

        let mut scratch = [0u8; CHUNK];
        self.walk(|input, out, n| {
            let data = &mut scratch[..n];
            match input {
                Input::Guest(a) => mem.read(a, data)?,
                Input::Constant(value) => {
                    for (i, b) in data.iter_mut().enumerate() {
                        *b = value[i & 3];
                    }
                }
            }
            mem.write(out, data)
        })
    }
}

#[derive(Clone, Copy)]
enum Completion {
    None,
    One(u64, u32),
    Four(u64, u32),
}

impl Completion {
    fn decode(r: &Registers, flags: u32) -> Result<Self> {
        let mode = (flags >> 3) & 3;
        if mode == 0 {
            return Ok(Self::None);
        }
        let address = r.address(dma::SEMAPHORE_A)?;
        let payload = r.get(dma::SEMAPHORE_PAYLOAD);
        match mode {
            1 => {
                span(address, 4)?;
                Ok(Self::One(address, payload))
            }
            2 => {
                span(address, 16)?;
                Ok(Self::Four(address, payload))
            }
            _ => Err(Error::Flags(flags)),
        }
    }

    fn check(self, mem: &dyn GuestMemory) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::One(a, _) => mem.check(a, 4, Access::Write),
            Self::Four(a, _) => {
                mem.check(a + 8, 8, Access::Write)?;
                mem.check(a, 8, Access::Write)
            }
        }
    }

    fn release(self, mem: &mut dyn GuestMemory) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::One(a, v) => mem.write(a, &v.to_le_bytes()),
            Self::Four(a, v) => {
                let ticks = mem.timestamp();
                mem.write(a + 8, &ticks.to_le_bytes())?;
                mem.write(a, &u64::from(v).to_le_bytes())
            }
        }
    }
}

/// DMA engine. The caller selects a per-launch logical byte limit.
///
/// The limit applies independently to the source and destination. It also
/// bounds guest-controlled iteration counts, including constant fills.
pub struct Dma {
    regs: Registers,
    max_bytes: u64,
}

impl Dma {
    pub const fn new(max_bytes: u64) -> Self {
        Self {
            regs: Registers::new(),
            max_bytes,
        }
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        self.regs.read(offset)
    }

    /// Register writes are latched before method callbacks run.
    pub fn write(&mut self, offset: u32, value: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        self.regs.set(offset, value)?;
        if offset == dma::LAUNCH {
            self.launch(value, mem)?;
        }
        Ok(())
    }

    fn limit(&self, bytes: u64) -> Result<()> {
        if bytes > self.max_bytes {
            return Err(Error::Limit);
        }
        if bytes > i32::MAX as u64 {
            return Err(Error::Size);
        }
        Ok(())
    }

    fn launch(&self, flags: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        // Transfer type, flush, semaphore, layout, multiline and remap.
        // The supplied synchronous path ignores transfer type and flush.
        if flags & !0x79f != 0 || flags & 3 == 3 || (flags >> 3) & 3 == 3 {
            return Err(Error::Flags(flags));
        }
        let completion = Completion::decode(&self.regs, flags)?;
        let transfer = self.plan(flags, mem)?;
        completion.check(mem)?;
        transfer.execute(mem)?;
        completion.release(mem)
    }

    fn plan(&self, flags: u32, mem: &dyn GuestMemory) -> Result<Transfer> {
        use dma::*;
        let r = &self.regs;
        let pixels = dimension(r.get(LINE_LENGTH))?;
        if pixels == 0 {
            return Ok(Transfer::Empty);
        }
        let remap = flags & REMAP_ENABLE != 0;
        let dst = r.address(OUT_UPPER)?;
        if flags & MULTI_LINE == 0 {
            if remap {
                // All four selectors must be ConstA, with one four-byte
                // component at both endpoints.
                if r.get(REMAP) != 0x0003_4444 {
                    return Err(Error::Unsupported("one-dimensional remap"));
                }
                let len = mul(pixels, 4)?;
                self.limit(len)?;
                span(dst, len)?;
                return Ok(Transfer::Clear {
                    dst,
                    len,
                    value: r.get(CONST_A).to_le_bytes(),
                });
            }
            self.limit(pixels)?;
            let src = r.address(IN_UPPER)?;
            let mut a = span(src, pixels)?;
            let mut b = span(dst, pixels)?;
            let sk = mem.kind(src)?;
            let dk = mem.kind(dst)?;
            let swizzle_src = sk == Kind::BlockLinear && dk == Kind::Pitch;
            let swizzle_dst = sk == Kind::Pitch && dk == Kind::BlockLinear;
            // A swizzled byte stays in its original 512-byte GOB.
            // Expand only the conservative overlap envelope.
            if swizzle_src {
                a.start &= !511;
                a.end = a.end.div_ceil(512) * 512;
            }
            if swizzle_dst {
                b.start &= !511;
                b.end = b.end.div_ceil(512) * 512;
            }
            disjoint(&a, &b)?;
            mem.check_copy(a, b)?;
            return Ok(Transfer::Buffer {
                src,
                dst,
                len: pixels,
                swizzle_src,
                swizzle_dst,
            });
        }

        let rows = dimension(r.get(LINE_COUNT))?;
        if rows == 0 {
            return Err(Error::Size);
        }
        let map = Remap::decode(r, remap)?;
        let sb = map.bytes * map.src;
        let db = map.bytes * map.dst;
        let sr = mul(pixels, sb)?;
        let dr = mul(pixels, db)?;
        self.limit(mul(sr, rows)?)?;
        self.limit(mul(dr, rows)?)?;

        let sl = flags & SRC_LINEAR != 0;
        let dl = flags & DST_LINEAR != 0;
        if sl && dl && sb == db && !map.identity && map.reads_source() {
            // CopyShuffle<T> calls the whole-row Copy<T> optimization
            // with component-shifted slices for this combination.
            return Err(Error::Unsupported("equal-width pitched shuffle"));
        }
        let src = self.surface(true, sl, sb, sr, rows)?;
        let dst = self.surface(false, dl, db, dr, rows)?;
        let a = src.bounds(sr, rows)?;
        let b = dst.bounds(dr, rows)?;
        if map.reads_source() {
            disjoint(&a, &b)?;
            mem.check_copy(a, b)?;
        }
        Ok(Transfer::Rect {
            src,
            dst,
            pixels,
            rows,
            map,
        })
    }

    fn surface(
        &self,
        source: bool,
        linear: bool,
        bpp: u64,
        row: u64,
        rows: u64,
    ) -> Result<Surface> {
        use dma::*;
        let r = &self.regs;
        let (upper, pitch, block) = if source {
            (IN_UPPER, PITCH_IN, SRC_BLOCK)
        } else {
            (OUT_UPPER, PITCH_OUT, DST_BLOCK)
        };
        let base = r.address(upper)?;
        if linear {
            // DMA ignores the packed texture origin on pitch endpoints.
            return Surface::pitch(base, r.get(pitch) as i32, 0, 0);
        }
        if !bpp.is_power_of_two() {
            return Err(Error::Unsupported("non-power-of-two tiled pixel"));
        }
        if r.get(block + 16) != 0 || r.get(block + 12) > 1 {
            return Err(Error::Unsupported("DMA layers or volume texture"));
        }
        let width = mul(dimension(r.get(block + 4))?, bpp)?;
        let height = dimension(r.get(block + 8))?;
        let origin = r.get(block + 20);
        Surface::block(
            base,
            r.get(block),
            width,
            height,
            mul(u64::from(origin & 0xffff), bpp)?,
            u64::from(origin >> 16),
            row,
            rows,
            false,
        )
    }
}

#[derive(Clone, Copy)]
struct Upload {
    dst: Surface,
    row: u64,
    rows: u64,
    padded: usize,
    size: usize,
    tracked: bool,
}

impl Upload {
    fn decode(r: &Registers, flags: u32, capacity: usize) -> Result<Self> {
        use inline::*;
        // FlushOnly has no additional action in the extracted memory path.
        if flags & !0x11 != 0 {
            return Err(Error::Flags(flags));
        }
        let linear = flags & LINEAR != 0;
        let row = dimension(r.get(LINE_LENGTH))?;
        let rows = dimension(r.get(LINE_COUNT))?;
        if row == 0 || rows == 0 {
            return Err(Error::Size);
        }
        let padded = add(row, 3)? & !3;
        let size = mul(padded, rows)?;
        if size > i32::MAX as u64 {
            return Err(Error::Size);
        }
        let size = usize::try_from(size).map_err(|_| Error::Size)?;
        if size > capacity {
            return Err(Error::StagingTooSmall { required: size });
        }
        let base = r.address(OUT_UPPER)?;
        let tracked = linear && rows == 1;
        let dst = if tracked {
            // This fast path writes directly to the base, ignoring origin.
            Surface::pitch(base, 0, 0, 0)?
        } else {
            let x = r.get(DST_X);
            let y = r.get(DST_Y);
            if x > 0xfffff || y > 0xffff {
                return Err(Error::Bounds);
            }
            let x = u64::from(x);
            let y = u64::from(y);
            let width = dimension(r.get(DST_WIDTH))?;
            let height = dimension(r.get(DST_HEIGHT))?;
            if r.get(DST_LAYER) != 0 || r.get(DST_DEPTH) > 1 {
                return Err(Error::Unsupported("inline layers or volume texture"));
            }
            if linear {
                let pitch = r.get(PITCH_OUT) as i32;
                if pitch <= 0 {
                    return Err(Error::Pitch);
                }
                if (width != 0 && add(x, row)? > width) || (height != 0 && add(y, rows)? > height) {
                    return Err(Error::Bounds);
                }
                let last = add(y, rows - 1)?;
                if add(mul(last, pitch as u64)?, add(x, row)?)? > i32::MAX as u64 {
                    return Err(Error::Size);
                }
                Surface::pitch(base, pitch, x, y)?
            } else {
                Surface::block(base, r.get(DST_BLOCK), width, height, x, y, row, rows, true)?
            }
        };
        dst.bounds(row, rows)?;
        Ok(Self {
            dst,
            row,
            rows,
            padded: padded as usize,
            size,
            tracked,
        })
    }

    fn walk(self, mut emit: impl FnMut(u64, Range<usize>) -> Result<()>) -> Result<()> {
        if self.tracked {
            return emit(self.dst.base, 0..self.row as usize);
        }
        for y in 0..self.rows {
            let start = y as usize * self.padded;
            let mut x = 0;
            while x < self.row {
                let n = self.dst.run(x, self.row - x);
                let i = start + x as usize;
                emit(self.dst.address(x, y)?, i..i + n as usize)?;
                x += n;
            }
        }
        Ok(())
    }

    fn finish(self, staging: &[u8], mem: &mut dyn GuestMemory) -> Result<()> {
        self.walk(|a, range| mem.check(a, range.len(), Access::Write))?;
        self.walk(|a, range| {
            let data = &staging[range];
            if self.tracked {
                mem.write_tracked(a, data)
            } else {
                mem.write(a, data)
            }
        })?;
        mem.advance_sequence();
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum UploadState {
    Idle,
    Receiving(Upload, usize),
    Finished,
}

/// Inline engine with caller-owned staging storage.
///
/// Launch snapshots the registers. A new launch discards an incomplete
/// upload. A failed launch or failed final write leaves the engine idle,
/// requiring a fresh launch. Successful completion ignores further data
/// until the next launch, as in the extracted implementation.
pub struct InlineToMemory<S> {
    regs: Registers,
    staging: S,
    state: UploadState,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> InlineToMemory<S> {
    pub fn new(staging: S) -> Self {
        Self {
            regs: Registers::new(),
            staging,
            state: UploadState::Idle,
        }
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        self.regs.read(offset)
    }

    pub fn write(&mut self, offset: u32, value: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        self.regs.set(offset, value)?;
        match offset {
            inline::LAUNCH => {
                self.state = UploadState::Idle;
                let upload = Upload::decode(&self.regs, value, self.staging.as_ref().len())?;
                self.state = UploadState::Receiving(upload, 0);
                Ok(())
            }
            inline::DATA => self.load_inline_data(&[value], mem).map(|_| ()),
            _ => Ok(()),
        }
    }

    pub fn remaining_words(&self) -> usize {
        match self.state {
            UploadState::Receiving(upload, used) => (upload.size - used) / 4,
            _ => 0,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, UploadState::Finished)
    }

    /// Bulk FIFO data path. Returns the number of accepted words.
    /// Excess words are ignored and never copied into spare staging space.
    /// This bypasses register readback, like the source's span overload.
    pub fn load_inline_data(&mut self, words: &[u32], mem: &mut dyn GuestMemory) -> Result<usize> {
        let (upload, mut used) = match self.state {
            UploadState::Idle => return Err(Error::NoLaunch),
            UploadState::Finished => return Ok(0),
            UploadState::Receiving(upload, used) => (upload, used),
        };
        let count = words.len().min((upload.size - used) / 4);
        for &word in &words[..count] {
            self.staging.as_mut()[used..used + 4].copy_from_slice(&word.to_le_bytes());
            used += 4;
        }
        if used == upload.size {
            self.state = UploadState::Idle;
            upload.finish(&self.staging.as_ref()[..used], mem)?;
            self.state = UploadState::Finished;
        } else {
            self.state = UploadState::Receiving(upload, used);
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram {
        bytes: [u8; 4096],
        tiled: Option<u64>,
        writes: Vec<(u64, usize)>,
        reads: usize,
        sequences: usize,
        tracked: usize,
        ticks: usize,
        deny: Option<u64>,
    }

    impl Ram {
        fn new() -> Self {
            Self {
                bytes: [0xcc; 4096],
                tiled: None,
                writes: Vec::new(),
                reads: 0,
                sequences: 0,
                tracked: 0,
                ticks: 0,
                deny: None,
            }
        }
    }

    impl GuestMemory for Ram {
        fn check(&self, a: u64, n: usize, access: Access) -> Result<()> {
            let end = a.checked_add(n as u64).ok_or(Error::Address)?;
            if end > self.bytes.len() as u64 || self.deny.is_some_and(|p| a <= p && p < end) {
                return Err(Error::Memory { address: a, access });
            }
            Ok(())
        }

        fn read(&mut self, a: u64, out: &mut [u8]) -> Result<()> {
            self.check(a, out.len(), Access::Read)?;
            self.reads += 1;
            let i = a as usize;
            out.copy_from_slice(&self.bytes[i..i + out.len()]);
            Ok(())
        }

        fn write(&mut self, a: u64, data: &[u8]) -> Result<()> {
            self.check(a, data.len(), Access::Write)?;
            self.writes.push((a, data.len()));
            let i = a as usize;
            self.bytes[i..i + data.len()].copy_from_slice(data);
            Ok(())
        }

        fn kind(&self, a: u64) -> Result<Kind> {
            Ok(if self.tiled == Some(a) {
                Kind::BlockLinear
            } else {
                Kind::Pitch
            })
        }

        fn timestamp(&mut self) -> u64 {
            self.ticks += 1;
            0x1122_3344_5566_7788
        }

        fn write_tracked(&mut self, a: u64, data: &[u8]) -> Result<()> {
            self.tracked += 1;
            self.write(a, data)
        }

        fn advance_sequence(&mut self) {
            self.sequences += 1;
        }
    }

    fn dma_setup(d: &mut Dma, m: &mut Ram, pairs: &[(u32, u32)]) {
        for &(o, v) in pairs {
            d.write(o, v, m).unwrap();
        }
    }

    fn inline_setup<S: AsRef<[u8]> + AsMut<[u8]>>(
        d: &mut InlineToMemory<S>,
        m: &mut Ram,
        pairs: &[(u32, u32)],
    ) {
        for &(o, v) in pairs {
            d.write(o, v, m).unwrap();
        }
    }

    #[test]
    fn byte_offsets_and_zero_length_completion() {
        use dma::*;
        let mut m = Ram::new();
        let mut d = Dma::new(64);
        assert_eq!(d.read(3), Err(Error::Register(3)));
        assert_eq!(d.read(0x3800), Err(Error::Register(0x3800)));
        dma_setup(
            &mut d,
            &mut m,
            &[
                (0x240, 0),
                (0x244, 128),
                (0x248, 0xaabb_ccdd),
                (0x300, RELEASE_FOUR),
            ],
        );
        assert_eq!(d.read(LAUNCH), Ok(RELEASE_FOUR));
        assert_eq!(m.writes, [(136, 8), (128, 8)]);
        assert_eq!(
            &m.bytes[128..144],
            &[
                0xdd, 0xcc, 0xbb, 0xaa, 0, 0, 0, 0, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
            ]
        );
        assert_eq!((m.reads, m.ticks), (0, 1));
        d.write(LAUNCH, RELEASE_ONE, &mut m).unwrap();
        assert_eq!(m.writes.last(), Some(&(128, 4)));
        assert_eq!(m.ticks, 1);
    }

    #[test]
    fn exact_clear_and_rejected_remap() {
        use dma::*;
        let mut d = Dma::new(8);
        let mut m = Ram::new();
        dma_setup(
            &mut d,
            &mut m,
            &[
                (OUT_LOWER, 17),
                (LINE_LENGTH, 2),
                (REMAP, 0x34444),
                (CONST_A, 0x1234_5678),
                (LAUNCH, REMAP_ENABLE),
            ],
        );
        assert_eq!(
            &m.bytes[16..26],
            &[0xcc, 0x78, 0x56, 0x34, 0x12, 0x78, 0x56, 0x34, 0x12, 0xcc,]
        );
        assert_eq!(m.reads, 0);
        d.write(REMAP, 0x34445, &mut m).unwrap();
        assert!(d.write(LAUNCH, REMAP_ENABLE, &mut m).is_err());
        assert_eq!(m.writes.len(), 1);
    }

    #[test]
    fn absolute_gob_permutation_and_unaligned_buffer() {
        for (a, b) in [
            (0, 0),
            (15, 15),
            (16, 32),
            (32, 256),
            (64, 16),
            (128, 64),
            (256, 128),
            (511, 511),
            (528, 544),
        ] {
            assert_eq!(swizzle_gob(a), b);
        }
        let mut d = Dma::new(64);
        let mut m = Ram::new();
        m.bytes[0..4].copy_from_slice(&[1, 2, 3, 4]);
        m.tiled = Some(527);
        dma_setup(
            &mut d,
            &mut m,
            &[
                (dma::OUT_LOWER, 527),
                (dma::LINE_LENGTH, 4),
                (dma::LAUNCH, 1),
            ],
        );
        assert_eq!(m.bytes[527], 1);
        assert_eq!(&m.bytes[544..547], &[2, 3, 4]);
        assert_eq!(m.bytes[528], 0xcc);
        dma_setup(
            &mut d,
            &mut m,
            &[
                (dma::IN_LOWER, 527),
                (dma::OUT_LOWER, 1024),
                (dma::LAUNCH, 2),
            ],
        );
        assert_eq!(&m.bytes[1024..1028], &[1, 2, 3, 4]);
    }

    #[test]
    fn negative_pitch_and_untouched_padding() {
        use dma::*;
        let mut d = Dma::new(32);
        let mut m = Ram::new();
        m.bytes[8..10].copy_from_slice(&[3, 4]);
        m.bytes[12..14].copy_from_slice(&[1, 2]);
        dma_setup(
            &mut d,
            &mut m,
            &[
                (IN_LOWER, 12),
                (OUT_LOWER, 64),
                (PITCH_IN, (-4i32) as u32),
                (PITCH_OUT, 5),
                (LINE_LENGTH, 2),
                (LINE_COUNT, 2),
                (SRC_ORIGIN, 0x10001),
                (DST_ORIGIN, 0x10001),
                (LAUNCH, MULTI_LINE | SRC_LINEAR | DST_LINEAR),
            ],
        );
        assert_eq!(&m.bytes[64..71], &[1, 2, 0xcc, 0xcc, 0xcc, 3, 4]);
        assert_eq!(m.writes, [(64, 2), (69, 2)]);
    }

    #[test]
    fn tiled_origin_and_block_height() {
        use dma::*;
        let mut d = Dma::new(64);
        let mut m = Ram::new();
        m.bytes[..2].copy_from_slice(&[0x12, 0x34]);
        // x=64, y=8, bh=2. Column contributes 1024, second GOB 512.
        dma_setup(
            &mut d,
            &mut m,
            &[
                (OUT_LOWER, 512),
                (PITCH_IN, 2),
                (LINE_LENGTH, 2),
                (LINE_COUNT, 1),
                (DST_BLOCK, 0x1010),
                (DST_WIDTH, 128),
                (DST_HEIGHT, 16),
                (DST_ORIGIN, (8 << 16) | 64),
                (LAUNCH, MULTI_LINE | SRC_LINEAR),
            ],
        );
        assert_eq!(&m.bytes[2048..2050], &[0x12, 0x34]);
        assert_eq!(m.writes, [(2048, 2)]);
    }

    #[test]
    fn shuffle_constants_and_no_write() {
        use dma::*;
        let mut d = Dma::new(64);
        let mut m = Ram::new();
        m.bytes[..4].copy_from_slice(&[1, 2, 3, 4]);
        // Two input components, four output components. Y, A, B, NoWrite.
        dma_setup(
            &mut d,
            &mut m,
            &[
                (OUT_LOWER, 128),
                (PITCH_IN, 4),
                (PITCH_OUT, 8),
                (LINE_LENGTH, 2),
                (LINE_COUNT, 1),
                (REMAP, 0x0310_6541),
                (CONST_A, 0x99),
                (CONST_B, 0x77),
                (LAUNCH, MULTI_LINE | SRC_LINEAR | DST_LINEAR | REMAP_ENABLE),
            ],
        );
        assert_eq!(
            &m.bytes[128..136],
            &[2, 0x99, 0x77, 0xcc, 4, 0x99, 0x77, 0xcc]
        );
        assert_eq!(m.reads, 2);
        assert_eq!(m.writes.len(), 6);
    }

    #[test]
    fn inline_padding_snapshot_and_excess() {
        use inline::*;
        let mut m = Ram::new();
        let mut buf = [0; 12];
        let mut d = InlineToMemory::new(&mut buf);
        inline_setup(
            &mut d,
            &mut m,
            &[
                (LINE_LENGTH, 3),
                (LINE_COUNT, 2),
                (OUT_LOWER, 32),
                (PITCH_OUT, 8),
                (DST_X, 2),
                (DST_Y, 1),
                (LAUNCH, LINEAR),
                (DATA, 0xff03_0201),
                (OUT_LOWER, 100),
            ],
        );
        assert!(m.writes.is_empty());
        assert_eq!(d.remaining_words(), 1);
        assert_eq!(d.load_inline_data(&[0xee06_0504, 99], &mut m), Ok(1));
        assert_eq!(&m.bytes[42..46], &[1, 2, 3, 0xcc]);
        assert_eq!(&m.bytes[50..54], &[4, 5, 6, 0xcc]);
        assert_eq!((m.sequences, m.tracked), (1, 0));
        assert!(d.is_finished());
        d.write(DATA, 100, &mut m).unwrap();
        assert_eq!(m.writes.len(), 2);
        assert_eq!(d.read(DATA), Ok(100));
    }

    #[test]
    fn inline_single_line_and_tiled_boundary() {
        use inline::*;
        let mut m = Ram::new();
        let mut buf = [0; 8];
        let mut d = InlineToMemory::new(&mut buf);
        inline_setup(
            &mut d,
            &mut m,
            &[
                (LINE_LENGTH, 3),
                (LINE_COUNT, 1),
                (OUT_LOWER, 64),
                (DST_X, 15),
                (LAUNCH, LINEAR),
                (DATA, 0xff03_0201),
            ],
        );
        assert_eq!(&m.bytes[64..68], &[1, 2, 3, 0xcc]);
        assert_eq!(m.tracked, 1);
        inline_setup(
            &mut d,
            &mut m,
            &[
                (OUT_LOWER, 512),
                (DST_WIDTH, 64),
                (DST_HEIGHT, 8),
                (DST_Y, 1),
                (LAUNCH, 0),
                (DATA, 0xff06_0504),
            ],
        );
        // x=15,y=1 -> 31. x=16,y=1 -> 48.
        assert_eq!(m.bytes[543], 4);
        assert_eq!(&m.bytes[560..562], &[5, 6]);
        assert_eq!(m.sequences, 2);
    }

    #[test]
    fn malformed_launch_has_no_data_or_completion_writes() {
        use dma::*;
        let mut m = Ram::new();
        let mut d = Dma::new(16);
        dma_setup(
            &mut d,
            &mut m,
            &[(LINE_LENGTH, 4), (OUT_LOWER, 64), (SEMAPHORE_B, 200)],
        );
        for f in [3, 0x18, 0x20, 0x1000, 0x80000, 0x8000_0000] {
            assert_eq!(d.write(LAUNCH, f, &mut m), Err(Error::Flags(f)));
        }
        d.write(OUT_UPPER, 256, &mut m).unwrap();
        assert_eq!(d.write(LAUNCH, 1, &mut m), Err(Error::Address));
        dma_setup(&mut d, &mut m, &[(OUT_UPPER, 0), (LINE_LENGTH, 17)]);
        assert_eq!(d.write(LAUNCH, 1, &mut m), Err(Error::Limit));
        dma_setup(&mut d, &mut m, &[(LINE_LENGTH, 4), (OUT_LOWER, 2)]);
        assert_eq!(d.write(LAUNCH, 1, &mut m), Err(Error::Overlap));
        dma_setup(
            &mut d,
            &mut m,
            &[
                (OUT_LOWER, 64),
                (LINE_COUNT, 2),
                (PITCH_IN, 4),
                (PITCH_OUT, 8),
            ],
        );
        m.deny = Some(72);
        assert!(
            d.write(
                LAUNCH,
                MULTI_LINE | SRC_LINEAR | DST_LINEAR | RELEASE_ONE,
                &mut m
            )
            .is_err()
        );
        assert!(m.writes.is_empty());
        assert_eq!(m.reads, 0);
    }

    #[test]
    fn inline_rejects_bad_sizes_and_invalid_state() {
        use inline::*;
        let mut m = Ram::new();
        let mut buf = [0; 4];
        let mut d = InlineToMemory::new(&mut buf);
        assert_eq!(d.write(DATA, 1, &mut m), Err(Error::NoLaunch));
        assert_eq!(d.write(LAUNCH, LINEAR, &mut m), Err(Error::Size));
        inline_setup(&mut d, &mut m, &[(LINE_LENGTH, 5), (LINE_COUNT, 1)]);
        assert_eq!(
            d.write(LAUNCH, LINEAR, &mut m),
            Err(Error::StagingTooSmall { required: 8 })
        );
        d.write(LINE_LENGTH, u32::MAX, &mut m).unwrap();
        assert_eq!(d.write(LAUNCH, LINEAR, &mut m), Err(Error::Size));
        d.write(LINE_LENGTH, 4, &mut m).unwrap();
        assert_eq!(d.write(LAUNCH, 0x21, &mut m), Err(Error::Flags(0x21)));
        inline_setup(
            &mut d,
            &mut m,
            &[(DST_WIDTH, 64), (DST_HEIGHT, 8), (DST_X, 63)],
        );
        assert_eq!(d.write(LAUNCH, 0, &mut m), Err(Error::Bounds));
        assert!(m.writes.is_empty());
        assert_eq!(m.sequences, 0);
    }
}
