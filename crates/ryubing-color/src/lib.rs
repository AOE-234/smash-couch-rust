#![forbid(unsafe_code)]
//! Portable Maxwell color clears in guest memory, at guest resolution.
//! Derived from Ryujinx (MIT), copyright (c) Ryujinx Team and Contributors.
//!
//! This backend implements memory operations only. It has no host GPU,
//! draw submission, texture cache, shader execution or synchronization.
//!
//! Method offsets are bytes. Program RasterizeEnable (bit 0), a single-layer
//! target (Depth = 1), screen scissor and float clear colors before CLEAR.
//! The caller supplies stable mappings and coherency as in ryubing_dma.
//! Access checks precede transfers. A late I/O failure can leave partial writes.

pub mod blend;
pub mod viewport;
use std::ops::Range;

use ryubing_dma::{Access, GuestMemory, InlineToMemory, swizzle_gob};
pub use ryubing_dma::{Error, Result};

/// ThreedClassState shares these 14 words with InlineToMemoryClassState.
/// The standalone engine's semaphore registers are reserved in 3D.
pub mod inline {
    pub use ryubing_dma::inline::{
        DATA, DST_BLOCK, DST_DEPTH, DST_HEIGHT, DST_LAYER, DST_WIDTH, DST_X, DST_Y, LAUNCH,
        LINE_COUNT, LINE_LENGTH, LINEAR, OUT_LOWER, OUT_UPPER, PITCH_OUT,
    };
}

/// Byte offsets derived from ThreedClassState.cs. Each hexadecimal anchor
/// names a Reserved field. Array lengths count 32-bit words unless noted.
pub mod reg {
    pub const NOP: u32 = 0x04 + 63 * 4;
    pub const RASTERIZE_ENABLE: u32 = 0x33c + 16 * 4;

    pub const RT_COLOR: u32 = 0x748 + 46 * 4;
    pub const RT_STRIDE: u32 = 16 * 4;

    /// Relative offsets in each RtColorState, starting with GpuVa.
    pub mod rt {
        pub const HIGH: u32 = 0;
        pub const LOW: u32 = 4;
        pub const WIDTH_OR_STRIDE: u32 = 8;
        pub const HEIGHT: u32 = 12;
        pub const FORMAT: u32 = 16;
        pub const LAYOUT: u32 = 20;
        pub const DEPTH: u32 = 24;
        pub const LAYER_SIZE: u32 = 28;
        pub const BASE_LAYER: u32 = 32;
    }

    // Skip VertexBufferDrawState and DepthMode.
    pub const CLEAR_RED: u32 = 0xd00 + (29 + 2 + 1) * 4;
    pub const CLEAR_GREEN: u32 = CLEAR_RED + 4;
    pub const CLEAR_BLUE: u32 = CLEAR_RED + 8;
    pub const CLEAR_ALPHA: u32 = CLEAR_RED + 12;

    pub const SCISSOR_ENABLE: u32 = 0xdf8 + 2 * 4;
    pub const SCISSOR_X: u32 = SCISSOR_ENABLE + 4;
    pub const SCISSOR_Y: u32 = SCISSOR_ENABLE + 8;
    pub const SCISSOR_STRIDE: u32 = 4 * 4;
    pub const MASK_SHARED: u32 = 0xf80 + 4 * 4;

    // Skip the five words of RtDepthStencilState.
    pub const SCREEN_X: u32 = 0xf94 + (19 + 5) * 4;
    pub const SCREEN_Y: u32 = SCREEN_X + 4;

    pub const CLEAR_FLAGS: u32 = 0x10b0 + 18 * 4;
    pub const RT_CONTROL: u32 = 0x11e0 + (13 + 2) * 4;
    pub const Y_CONTROL: u32 = 0x13a0 + 3 * 4;
    pub const MULTISAMPLE_ENABLE: u32 = 0x1524 + (3 + 1) * 4;
    pub const MULTISAMPLE_CONTROL: u32 = MULTISAMPLE_ENABLE + 8;

    pub const RENDER_HIGH: u32 = 0x1540 + 4 * 4;
    pub const RENDER_LOW: u32 = RENDER_HIGH + 4;
    pub const RENDER_CONDITION: u32 = RENDER_HIGH + 8;
    pub const RT_MSAA_MODE: u32 = 0x15c0 + 4 * 4;

    pub const CLEAR: u32 = 0x19cc + 4;
    pub const RT_COLOR_MASK: u32 = 0x19d4 + 11 * 4;

    // Reserved2A00[640], followed by Array256<uint> SetMmeShadowScratch.
    pub const REGISTER_BYTES: u32 = 0x2a00 + (640 + 256) * 4;
}

use reg::*;

// Cross-check independent layout anchors and the shared inline register ABI.
const _: () = {
    let start = 0x158 + 10 * 4;
    let offsets = [
        inline::LINE_LENGTH,
        inline::LINE_COUNT,
        inline::OUT_UPPER,
        inline::OUT_LOWER,
        inline::PITCH_OUT,
        inline::DST_BLOCK,
        inline::DST_WIDTH,
        inline::DST_HEIGHT,
        inline::DST_DEPTH,
        inline::DST_LAYER,
        inline::DST_X,
        inline::DST_Y,
        inline::LAUNCH,
        inline::DATA,
    ];
    let mut i = 0;
    while i < offsets.len() {
        assert!(offsets[i] == start + i as u32 * 4);
        i += 1;
    }
    assert!(inline::DATA + 4 == 0x1b8);
    assert!(RASTERIZE_ENABLE + 4 + 4 * 32 == 0x400);
    assert!(RT_COLOR + 8 * RT_STRIDE + 16 * (32 + 16) == 0xd00);
    assert!(CLEAR_ALPHA + 8 == 0xd94);
    assert!(SCISSOR_ENABLE + 16 * SCISSOR_STRIDE == 0xf00);
    assert!(SCREEN_Y + 4 == 0xffc);
    assert!(CLEAR_FLAGS + 4 == 0x10fc);
    assert!(RT_CONTROL + 4 == 0x1220);
    assert!(RENDER_CONDITION + 4 + 12 == 0x1568);
    assert!(CLEAR + 4 == 0x19d4);
    assert!(RT_COLOR_MASK + 8 * 4 == 0x1a20);
    assert!(REGISTER_BYTES == 0x3800);
};

/// MemoryLayout.UnpackIsLinear().
pub const PITCH: u32 = 0x1000;

/// R8G8B8A8Unorm, little-endian word A8B8G8R8.
pub const RGBA8_UNORM: u32 = 0xd5;
pub const BGRA8_UNORM: u32 = 0xcf;
pub const RG8_UNORM: u32 = 0xea;
pub const R8_UNORM: u32 = 0xf3;

/// Portable backend ceilings, independent of the caller-supplied limit.
pub const MAX_CLEAR_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_INLINE_BYTES: u64 = 256 * 1024;

const CHUNK: usize = 1024;
const VA_END: u64 = 1 << 40;
const WORDS: usize = (REGISTER_BYTES / 4) as usize;

fn slot(offset: u32) -> Result<usize> {
    if offset & 3 != 0 || offset >= REGISTER_BYTES {
        return Err(Error::Register(offset));
    }

    // Only explicitly supported state fields and commands are accessible.
    // Unknown methods, padding and unsupported callbacks fail closed.
    let known = match offset {
        o if blend::handles(o) || viewport::handles(o) => true,
        NOP | RASTERIZE_ENABLE | MASK_SHARED | SCREEN_X | SCREEN_Y | CLEAR_FLAGS | RT_CONTROL
        | Y_CONTROL | MULTISAMPLE_ENABLE | MULTISAMPLE_CONTROL | RENDER_HIGH | RENDER_LOW
        | RENDER_CONDITION | RT_MSAA_MODE | CLEAR => true,

        inline::LINE_LENGTH..=inline::DATA | CLEAR_RED..=CLEAR_ALPHA => true,

        o if (RT_COLOR..RT_COLOR + 8 * RT_STRIDE).contains(&o) => {
            (o - RT_COLOR) % RT_STRIDE <= rt::BASE_LAYER
        }

        o if (SCISSOR_ENABLE..SCISSOR_ENABLE + 16 * SCISSOR_STRIDE).contains(&o) => {
            (o - SCISSOR_ENABLE) % SCISSOR_STRIDE < 12
        }

        o => (RT_COLOR_MASK..RT_COLOR_MASK + 8 * 4).contains(&o),
    };

    if !known {
        return Err(Error::Register(offset));
    }

    Ok((offset / 4) as usize)
}

/// Register snapshot only. No pending upload data or guest memory is copied.
#[derive(Clone)]
pub struct State([u32; WORDS]);

impl State {
    // Internal offsets come from constants and range-checked target indices.
    fn get(&self, offset: u32) -> u32 {
        self.0[(offset / 4) as usize]
    }

    /// The latched condition, distinct from the Zero read callback.
    pub fn render_condition(&self) -> u32 {
        self.get(RENDER_CONDITION)
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        let i = slot(offset)?;
        Ok(if offset == RENDER_CONDITION {
            0
        } else {
            self.0[i]
        })
    }
}

/// Observable result of a supported clear command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClearOutcome {
    ConditionFalse,
    RasterizerDiscard,
    NoComponents,
    Empty,
    Written { target: u32, pixels: u64 },
}

/// Register-backed Maxwell 3D subset with a portable color-clear backend.
pub struct ThreeD {
    state: State,
    inline: InlineToMemory<Vec<u8>>,
    inline_enabled: bool,
    limit: u64,
    last: Option<ClearOutcome>,
}

/// Checked single-attachment state shared by CPU clears and native drawing.
/// The pitch is implicit for block-linear images. Color masks are RGBA bits
/// in channel order, independent of the texture's byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorTarget {
    pub base: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
    pub gob_y: Option<usize>,
    pub write_mask: u8,
    pub blend: blend::Blend,
    pub viewport: viewport::Viewport,
    /// Top-left origin followed by size, in guest pixels.
    pub scissor: [u32; 4],
}

impl ThreeD {
    /// Translate the draw state separately from Clear, which has its own
    /// target selection and component mask. Masked or empty draws are no-ops.
    pub fn draw_target(&self) -> Result<Option<ColorTarget>> {
        let s = &self.state;
        match s.render_condition() {
            0 => return Ok(None),
            1 => {}
            _ => return Err(Error::Unsupported("conditional rendering")),
        }
        if s.get(RASTERIZE_ENABLE) & 1 == 0 {
            return Ok(None);
        }
        if s.get(RT_MSAA_MODE) != 0
            || s.get(MULTISAMPLE_ENABLE) & 1 != 0
            || s.get(MULTISAMPLE_CONTROL) != 0
        {
            return Err(Error::Unsupported("multisampling"));
        }
        let Some(viewport) = s.viewport()? else {
            return Ok(None);
        };
        let control = s.get(RT_CONTROL);
        if control & 15 != 1 {
            return Err(Error::Unsupported("multiple color targets"));
        }
        let target = (control >> 4) & 7;
        // StateUpdater selects the physical attachment by permutation, but
        // color masks follow the shader output index. Output 0 always reads
        // mask 0, with or without sharing.
        let raw_mask = s.get(RT_COLOR_MASK);
        let write_mask = (0..4).fold(0, |m, i| m | (((raw_mask >> (i * 4)) & 1) as u8) << i);
        if write_mask == 0 {
            return Ok(None);
        }
        let descriptor = RT_COLOR + target * RT_STRIDE;
        let bgra = match s.get(descriptor + rt::FORMAT) {
            RGBA8_UNORM => false,
            BGRA8_UNORM => true,
            _ => return Err(Error::Unsupported("draw target format")),
        };
        let surface = Surface::decode(s, descriptor, 4)?;
        if surface.width > 8192
            || surface.height > 8192
            || surface.width * surface.height * 4 > self.limit
        {
            return Err(Error::Size);
        }
        let gob_y = match surface.layout {
            Layout::Pitch(_) => None,
            Layout::Block { bh, .. } => Some(bh as usize),
        };
        let clip = |screen: u32, pair: u32, limit: u64| -> Result<Range<u64>> {
            let lo = u64::from(screen & 0xffff);
            let mut start = lo.min(limit);
            let mut end = (lo + u64::from(screen >> 16)).min(limit);
            if s.get(SCISSOR_ENABLE) & 1 != 0 {
                let a = u64::from(pair & 0xffff);
                let b = u64::from(pair >> 16);
                if a > b {
                    return Err(Error::Bounds);
                }
                start = start.max(a);
                end = end.min(b);
            }
            Ok(start..end)
        };
        let x = clip(s.get(SCREEN_X), s.get(SCISSOR_X), surface.width)?;
        let y = clip(s.get(SCREEN_Y), s.get(SCISSOR_Y), surface.height)?;
        if x.is_empty() || y.is_empty() {
            return Ok(None);
        }
        Ok(Some(ColorTarget {
            base: surface.base,
            width: surface.width as u32,
            height: surface.height as u32,
            write_mask,
            blend: s.blend()?,
            viewport,
            bgra,
            gob_y,
            scissor: [
                x.start as u32,
                y.start as u32,
                (x.end - x.start) as u32,
                (y.end - y.start) as u32,
            ],
        }))
    }
    /// Limit per clear in clipped pixel bytes, and per upload including
    /// four-byte row padding. Only the upload staging buffer allocates.
    ///
    /// The effective limits are capped by MAX_CLEAR_BYTES and
    /// MAX_INLINE_BYTES respectively.
    pub fn new(max_bytes: u64) -> Self {
        let mut state = State([0; WORDS]);

        // ThreedClass initializes Condition.Always even without a write.
        state.0[(RENDER_CONDITION / 4) as usize] = 1;

        let capacity = max_bytes.min(MAX_INLINE_BYTES) as usize;
        Self {
            state,
            inline: InlineToMemory::new(vec![0; capacity]),
            inline_enabled: false,
            limit: max_bytes.min(MAX_CLEAR_BYTES),
            last: None,
        }
    }

    pub fn snapshot(&self) -> State {
        self.state.clone()
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        self.state.read(offset)
    }

    /// None before the first clear or if the latest clear failed.
    pub fn last_clear(&self) -> Option<ClearOutcome> {
        self.last
    }

    /// State words latch before callbacks. Descriptors are validated on use,
    /// preserving register programming order and repeated command writes.
    ///
    /// Unsupported register offsets are rejected before latching.
    pub fn write(&mut self, offset: u32, value: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        self.state.0[slot(offset)?] = value;

        match offset {
            inline::LAUNCH => {
                // A rejected launch also invalidates any prior upload.
                self.inline_enabled = false;

                // Only the layout bit is supported. Reject explicit
                // completion, interrupt, reduction and synchronization modes.
                if value & !inline::LINEAR != 0 {
                    return Err(Error::Flags(value));
                }

                self.inline.write(offset, value, mem)?;
                self.inline_enabled = true;
                Ok(())
            }

            inline::LINE_LENGTH..=inline::DST_Y => self.inline.write(offset, value, mem),

            inline::DATA => self.load_inline_data(&[value], mem).map(|_| ()),

            CLEAR => {
                self.last = None;
                self.last = Some(self.state.clear(value, self.limit, mem)?);
                Ok(())
            }

            // slot() has already excluded all other effectful methods.
            _ => Ok(()),
        }
    }

    /// FIFO span overload. Bypasses DATA readback and returns words consumed.
    /// The inline engine snapshots its descriptor at LAUNCH.
    pub fn load_inline_data(&mut self, words: &[u32], mem: &mut dyn GuestMemory) -> Result<usize> {
        if !self.inline_enabled {
            return Err(Error::NoLaunch);
        }
        self.inline.load_inline_data(words, mem)
    }

    pub fn remaining_words(&self) -> usize {
        if self.inline_enabled {
            self.inline.remaining_words()
        } else {
            0
        }
    }
}

struct Pixel {
    bpp: usize,
    bytes: [u8; 4],
    mask: u8, // Enables in memory order.
}

impl Pixel {
    fn decode(state: &State, format: u32, components: u32) -> Result<Self> {
        // Map each stored byte to its logical RGBA component.
        let order: &[u32] = match format {
            RGBA8_UNORM => &[0, 1, 2, 3],
            BGRA8_UNORM => &[2, 1, 0, 3],
            RG8_UNORM => &[0, 1],
            R8_UNORM => &[0],
            _ => return Err(Error::Unsupported("color format")),
        };

        let mut pixel = Self {
            bpp: order.len(),
            bytes: [0; 4],
            mask: 0,
        };

        for (i, &channel) in order.iter().enumerate() {
            if components & (1 << channel) != 0 {
                let f = f32::from_bits(state.get(CLEAR_RED + channel * 4));

                if !f.is_finite() {
                    return Err(Error::Unsupported("non-finite UNORM clear"));
                }

                // GAL takes floats. This memory backend chooses clamped
                // UNORM conversion with round-to-nearest, ties-to-even.
                pixel.bytes[i] = (f64::from(f.clamp(0.0, 1.0)) * 255.0).round_ties_even() as u8;

                pixel.mask |= 1 << i;
            }
        }

        Ok(pixel)
    }

    fn fill(&self, dst: &mut [u8]) {
        for pixel in dst.chunks_exact_mut(self.bpp) {
            for (i, byte) in pixel.iter_mut().enumerate() {
                if self.mask & (1 << i) != 0 {
                    *byte = self.bytes[i];
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Layout {
    Pitch(u64),
    Block { bh: u64, rob: u64 },
}

struct Surface {
    base: u64,
    width: u64,
    height: u64,
    layout: Layout,
}

fn dimension(word: u32) -> Result<u64> {
    if word == 0 || word > i32::MAX as u32 {
        return Err(Error::Size);
    }
    Ok(u64::from(word))
}

impl Surface {
    fn decode(state: &State, offset: u32, bpp: u64) -> Result<Self> {
        let r = |field| state.get(offset + field);

        // GpuVa.Pack() places High before Low in the register layout.
        let base = (u64::from(r(rt::HIGH)) << 32) | u64::from(r(rt::LOW));

        let w = dimension(r(rt::WIDTH_OR_STRIDE))?;
        let height = dimension(r(rt::HEIGHT))?;

        if r(rt::DEPTH) != 1 || r(rt::BASE_LAYER) != 0 {
            return Err(Error::Unsupported("array or volume target"));
        }

        // LayerSize never contributes an offset for this one base layer.
        if r(rt::LAYER_SIZE) > i32::MAX as u32 {
            return Err(Error::Size);
        }

        let packed = r(rt::LAYOUT);
        let log_h = (packed >> 4) & 15;

        // Unit GOB width/depth, 2D target, 1..32 GOBs per block in Y.
        // Reject the target-3D bit and unknown layout bits.
        if packed & !(PITCH | 0xf0) != 0 || log_h > 5 {
            return Err(Error::Layout);
        }

        let (width, layout, size) = if packed & PITCH != 0 {
            // WidthOrStride is a byte pitch for a linear render target.
            if w % bpp != 0 {
                return Err(Error::Pitch);
            }

            (w / bpp, Layout::Pitch(w), w.checked_mul(height))
        } else {
            // WidthOrStride is a pixel width for a block-linear target.
            // BlockLinearLayout.GetRobAndSliceSizes, depth one.
            let bh = 1u64 << log_h;
            let row_bytes = w.checked_mul(bpp).ok_or(Error::Size)?;
            let columns = row_bytes.div_ceil(64);
            let rob = columns.checked_mul(512 * bh).ok_or(Error::Size)?;
            let rows = height.div_ceil(8 * bh);

            (w, Layout::Block { bh, rob }, rob.checked_mul(rows))
        };

        let size = size.ok_or(Error::Size)?;

        // The source layout calculator uses signed 32-bit offsets.
        if size > i32::MAX as u64 {
            return Err(Error::Size);
        }

        // Match the DMA engine's guest virtual address domain.
        if base >= VA_END || size > VA_END - base {
            return Err(Error::Address);
        }

        Ok(Self {
            base,
            width,
            height,
            layout,
        })
    }

    // The caller clips both axes to the validated surface. X is in bytes.
    // Each run is pixel-aligned since bpp divides both CHUNK and 16.
    //
    // The complete padded surface footprint was checked in decode().
    // Every offset here stays inside that footprint.
    fn walk(
        &self,
        x: &Range<u64>,
        y: &Range<u64>,
        mut visit: impl FnMut(u64, usize) -> Result<()>,
    ) -> Result<()> {
        for row in y.start..y.end {
            let mut col = x.start;

            while col < x.end {
                let (offset, run) = match self.layout {
                    Layout::Pitch(pitch) => (row * pitch + col, CHUNK as u64),

                    Layout::Block { bh, rob } => {
                        // GetOffsetWithLineOffset(col, row, 0).
                        // Only the low four X bits stay consecutive after
                        // the GOB permutation.
                        let yh = row / 8;
                        let block = (yh / bh) * rob + (col / 64) * 512 * bh;
                        let inner = swizzle_gob((row % 8) * 64 + col % 64);

                        (block + (yh % bh) * 512 + inner, 16 - col % 16)
                    }
                };

                let n = run.min(x.end - col);
                visit(self.base + offset, n as usize)?;
                col += n;
            }
        }

        Ok(())
    }

    fn execute(
        &self,
        x: Range<u64>,
        y: Range<u64>,
        pixel: &Pixel,
        mem: &mut dyn GuestMemory,
    ) -> Result<()> {
        let merge = pixel.mask != (1u8 << pixel.bpp) - 1;

        // Preflight exactly the ranges used during execution. In particular,
        // pitch padding and untouched block-linear regions need no mapping.
        self.walk(&x, &y, |a, n| {
            if merge {
                mem.check(a, n, Access::Read)?;
            }
            mem.check(a, n, Access::Write)
        })?;

        let mut scratch = [0u8; CHUNK];

        self.walk(&x, &y, |a, n| {
            let data = &mut scratch[..n];

            if merge {
                mem.read(a, data)?;
            }

            pixel.fill(data);
            mem.write_tracked(a, data)
        })
    }
}

// ScreenScissorState packs origin/extent. ScissorState packs two endpoints.
//
// DrawManager's custom scissor takes the maximum of the origins and the
// minimum of the lengths. With a matching full screen, this also yields
// ordinary scissoring after clipping to the attachment.
//
// All inputs to the final addition are 16-bit.
fn axis(screen: u32, scissor: Option<u32>, bound: u64) -> Result<Range<u64>> {
    let mut start = u64::from(screen & 0xffff);
    let mut len = u64::from(screen >> 16);

    if let Some(pair) = scissor {
        let lo = pair & 0xffff;
        let hi = pair >> 16;
        let extent = hi.checked_sub(lo).ok_or(Error::Bounds)?;

        start = start.max(u64::from(lo));
        len = len.min(u64::from(extent));
    }

    Ok(start.min(bound)..(start + len).min(bound))
}

impl State {
    fn clear(&self, arg: u32, limit: u64, mem: &mut dyn GuestMemory) -> Result<ClearOutcome> {
        use ClearOutcome::*;

        // DrawManager.Clear argument fields occupy bits 0..19.
        if arg & !0x000f_ffff != 0 {
            return Err(Error::Flags(arg));
        }

        // Reject combined color/depth clears before any color write.
        if arg & 3 != 0 {
            return Err(Error::Unsupported("depth or stencil clear"));
        }

        let components = (arg >> 2) & 15;
        let target = (arg >> 6) & 15;
        let layer = (arg >> 10) & 0x3ff;

        if target >= 8 {
            return Err(Error::Bounds);
        }
        if layer != 0 {
            return Err(Error::Unsupported("layered clear"));
        }

        match self.render_condition() {
            0 => return Ok(ConditionFalse),
            1 => {}
            _ => return Err(Error::Unsupported("render predicate")),
        }

        let flags = self.get(CLEAR_FLAGS);
        if flags & !0x101 != 0 {
            return Err(Error::Flags(flags));
        }

        if components == 0 {
            return Ok(NoComponents);
        }

        if self.get(RT_MSAA_MODE) != 0
            || self.get(MULTISAMPLE_ENABLE) & 1 != 0
            || self.get(MULTISAMPLE_CONTROL) != 0
            || self.get(Y_CONTROL) != 0
        {
            return Err(Error::Unsupported("multisampling or Y control"));
        }

        // RenderTargetUpdateFlags.SingleColor without UseControl.
        // DrawManager passes the command's component mask directly to GAL.
        // RtControl and RtColorMask remain separate draw state.
        // ClearFlags bit 0 affects stencil only.
        let descriptor = RT_COLOR + target * RT_STRIDE;
        let pixel = Pixel::decode(self, self.get(descriptor + rt::FORMAT), components)?;
        let bpp = pixel.bpp as u64;
        let surface = Surface::decode(self, descriptor, bpp)?;

        // Boolean32 converts through its low bit.
        let affected = flags & 0x100 != 0 && self.get(SCISSOR_ENABLE) & 1 != 0;

        let x = axis(
            self.get(SCREEN_X),
            affected.then(|| self.get(SCISSOR_X)),
            surface.width,
        )?;

        let y = axis(
            self.get(SCREEN_Y),
            affected.then(|| self.get(SCISSOR_Y)),
            surface.height,
        )?;

        // Rasterizer discard also affects clears.
        if self.get(RASTERIZE_ENABLE) & 1 == 0 {
            return Ok(RasterizerDiscard);
        }

        // A component absent from the selected format has no stored byte.
        if pixel.mask == 0 {
            return Ok(NoComponents);
        }

        if x.is_empty() || y.is_empty() {
            return Ok(Empty);
        }

        // Each clipped extent is at most 65535. Charge whole pixels even
        // for partial masks. A nonempty row costs at least one byte.
        let pixels = (x.end - x.start) * (y.end - y.start);

        if pixels * bpp > limit {
            return Err(Error::Limit);
        }

        surface.execute(x.start * bpp..x.end * bpp, y, &pixel, mem)?;

        Ok(Written { target, pixels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_dma::Kind;

    const OLD: u8 = 0x5a;

    struct Ram {
        base: u64,
        bytes: [u8; 4096],
        readable: bool,
        writes: usize,
        sequences: usize,
    }

    impl Ram {
        fn new() -> Self {
            Self {
                base: 0x1_0000_2000,
                bytes: [OLD; 4096],
                readable: true,
                writes: 0,
                sequences: 0,
            }
        }

        fn range(&self, a: u64, n: usize, access: Access) -> Result<Range<usize>> {
            let err = Error::Memory { address: a, access };
            let delta = a.checked_sub(self.base).ok_or(err)?;
            let start = usize::try_from(delta).map_err(|_| err)?;
            let end = start.checked_add(n).ok_or(err)?;

            if end > self.bytes.len() || (access == Access::Read && !self.readable) {
                return Err(err);
            }

            Ok(start..end)
        }
    }

    impl GuestMemory for Ram {
        fn check(&self, a: u64, n: usize, access: Access) -> Result<()> {
            self.range(a, n, access).map(|_| ())
        }

        fn read(&mut self, a: u64, out: &mut [u8]) -> Result<()> {
            let r = self.range(a, out.len(), Access::Read)?;
            out.copy_from_slice(&self.bytes[r]);
            Ok(())
        }

        fn write(&mut self, a: u64, data: &[u8]) -> Result<()> {
            let r = self.range(a, data.len(), Access::Write)?;
            self.bytes[r].copy_from_slice(data);
            self.writes += 1;
            Ok(())
        }

        fn kind(&self, _: u64) -> Result<Kind> {
            Err(Error::Unsupported("no DMA endpoint query"))
        }

        fn timestamp(&mut self) -> u64 {
            0
        }

        fn advance_sequence(&mut self) {
            self.sequences += 1;
        }
    }

    // Literal register offsets deliberately exercise the public byte ABI
    // independently of the symbolic constants used by the implementation.
    fn setup(g: &mut ThreeD, m: &mut Ram, index: u32, desc: [u32; 4]) {
        let t = 0x800 + 0x40 * index;
        let [w, h, format, layout] = desc;

        for (o, v) in [
            (0x37c, 1),
            (t, 1),
            (t + 4, 0x2000),
            (t + 8, w),
            (t + 12, h),
            (t + 16, format),
            (t + 20, layout),
            (t + 24, 1),
            (0xd80, 1.5f32.to_bits()),
            (0xd84, 0.5f32.to_bits()),
            (0xd88, 0.25f32.to_bits()),
            (0xd8c, (-1.0f32).to_bits()),
            (0xff4, 1 << 16),
            (0xff8, 1 << 16),
        ] {
            g.write(o, v, m).unwrap();
        }
    }

    #[test]
    fn draw_state_selects_the_attachment_mask_and_true_clip_intersection() {
        let mut g = ThreeD::new(1 << 22);
        let mut ram = Ram::new();
        let rt = RT_COLOR + RT_STRIDE;
        for (p, v) in [
            (RASTERIZE_ENABLE, 1),
            (rt + rt::LOW, 0x1000),
            (rt + rt::WIDTH_OR_STRIDE, 16),
            (rt + rt::HEIGHT, 8),
            (rt + rt::DEPTH, 1),
            (rt + rt::FORMAT, BGRA8_UNORM),
            (rt + rt::LAYOUT, 0x20),
            (RT_CONTROL, 0x11),
            (RT_COLOR_MASK, 0x1010),
            (RT_COLOR_MASK + 4, 0x1111),
            (SCISSOR_ENABLE, 1),
            (SCISSOR_X, (13 << 16) | 5),
            (SCISSOR_Y, (7 << 16) | 1),
            (SCREEN_X, (6 << 16) | 2),
            (SCREEN_Y, 8 << 16),
        ] {
            g.write(p, v, &mut ram).unwrap();
        }
        let t = g.draw_target().unwrap().unwrap();
        assert_eq!(t.base, 0x1000);
        assert!(t.bgra);
        assert_eq!(t.gob_y, Some(4));
        assert_eq!(t.write_mask, 0b1010);
        assert_eq!(t.scissor, [5, 1, 3, 6]);
        g.write(MASK_SHARED, 1, &mut ram).unwrap();
        assert_eq!(g.draw_target().unwrap().unwrap().write_mask, 0b1010);
        g.write(RT_COLOR_MASK, 0, &mut ram).unwrap();
        assert!(g.draw_target().unwrap().is_none());
        g.write(RT_CONTROL, 2, &mut ram).unwrap();
        assert!(g.draw_target().is_err());
    }
    #[test]
    fn pitch_mask_and_custom_scissor() {
        let mut g = ThreeD::new(24);
        let mut m = Ram::new();
        setup(&mut g, &mut m, 2, [24, 4, 0xd5, 0x1000]);

        for (o, v) in [
            (0x121c, 1),
            (0xf90, 1),
            (0x1a00, 0),
            (0x1a08, 0),
            (0xff4, 0x0003_0001),
            (0xff8, 3 << 16),
            (0xe00, 1),
            (0xe04, 0x0006_0002),
            (0xe08, 0x0003_0001),
            (0x10f8, 0x101),
            (0x19d0, 0x94),
        ] {
            g.write(o, v, &mut m).unwrap();
        }

        // Target 2, R+B. X = max(1,2), width = min(3,4).
        // Two rows start at 24+8 and 48+8 respectively.
        let mut expected = [OLD; 4096];
        for i in [32, 36, 40, 56, 60, 64] {
            expected[i] = 255;
            expected[i + 2] = 64;
        }

        assert_eq!(m.bytes, expected);
        assert_eq!(
            g.last_clear(),
            Some(ClearOutcome::Written {
                target: 2,
                pixels: 6
            })
        );

        // Identical command arguments must execute again.
        let before = g.snapshot();
        g.write(CLEAR_RED, 0, &mut m).unwrap();
        g.write(CLEAR, 0x94, &mut m).unwrap();

        assert_eq!(m.bytes[32], 0);
        assert_eq!(before.read(CLEAR_RED), Ok(1.5f32.to_bits()));
    }

    #[test]
    fn bgra_clip_and_write_only() {
        let mut g = ThreeD::new(16);
        let mut m = Ram::new();
        setup(&mut g, &mut m, 0, [12, 2, 0xcf, PITCH]);

        m.readable = false;

        g.write(SCREEN_X, 0x0004_0001, &mut m).unwrap();
        g.write(SCREEN_Y, 7 << 16, &mut m).unwrap();

        // The enabled scissor is ignored without ClearFlags bit 8.
        g.write(SCISSOR_ENABLE, 1, &mut m).unwrap();
        g.write(CLEAR, 0x3c, &mut m).unwrap();

        for i in [4, 8, 16, 20] {
            assert_eq!(&m.bytes[i..i + 4], &[64, 128, 255, 0]);
        }
        assert_eq!(&m.bytes[12..16], &[OLD; 4]);

        // A partial mask requires a readable destination.
        assert!(matches!(
            g.write(CLEAR, 4, &mut m),
            Err(Error::Memory {
                access: Access::Read,
                ..
            })
        ));
        assert_eq!(m.writes, 2);

        m.readable = true;
        g.write(CLEAR_RED, 0, &mut m).unwrap();
        g.write(CLEAR, 4, &mut m).unwrap();

        assert_eq!(&m.bytes[4..8], &[64, 128, 0, 0]);
    }

    #[test]
    fn block_linear_crosses_columns_and_block_rows() {
        let mut g = ThreeD::new(16);
        let mut m = Ram::new();
        setup(&mut g, &mut m, 7, [17, 17, 0xd5, 0x10]);

        g.write(SCREEN_X, 0x0002_000f, &mut m).unwrap();
        g.write(SCREEN_Y, 0x0002_000f, &mut m).unwrap();
        g.write(CLEAR, 0x1fc, &mut m).unwrap();

        // Two 1024-byte columns per block row. At (15,15) the
        // second GOB contributes 512 and its last pixel starts at 508.
        // At (16,15) the offset is 1024+512+208.
        // At y=16 the next block row starts at 2048.
        let mut expected = [OLD; 4096];
        for i in [1020, 1744, 2348, 3072] {
            expected[i..i + 4].copy_from_slice(&[255, 128, 64, 0]);
        }

        assert_eq!(m.bytes, expected);
    }

    #[test]
    fn predicates_and_empty_clears() {
        let mut g = ThreeD::new(2);
        let mut m = Ram::new();

        assert_eq!(g.read(0x1558), Ok(0));
        assert_eq!(g.snapshot().render_condition(), 1);

        setup(&mut g, &mut m, 0, [2, 1, 0xea, PITCH]);

        g.write(RENDER_CONDITION, 0, &mut m).unwrap();
        g.write(CLEAR, 0x3c, &mut m).unwrap();
        assert_eq!(g.last_clear(), Some(ClearOutcome::ConditionFalse));

        g.write(RENDER_CONDITION, 1, &mut m).unwrap();
        g.write(RASTERIZE_ENABLE, 0, &mut m).unwrap();
        g.write(CLEAR, 0x3c, &mut m).unwrap();
        assert_eq!(g.last_clear(), Some(ClearOutcome::RasterizerDiscard));

        g.write(RASTERIZE_ENABLE, 1, &mut m).unwrap();
        g.write(CLEAR, 0x30, &mut m).unwrap();
        assert_eq!(g.last_clear(), Some(ClearOutcome::NoComponents));

        g.write(SCREEN_X, 0, &mut m).unwrap();
        g.write(CLEAR, 0x3c, &mut m).unwrap();
        assert_eq!(g.last_clear(), Some(ClearOutcome::Empty));
        assert_eq!(m.writes, 0);

        g.write(SCREEN_X, 1 << 16, &mut m).unwrap();
        g.write(CLEAR, 0x3c, &mut m).unwrap();
        assert_eq!(&m.bytes[..3], &[255, 128, OLD]);
    }

    #[test]
    fn reject_effects_and_malformed_state() {
        let mut g = ThreeD::new(8);
        let mut m = Ram::new();
        setup(&mut g, &mut m, 0, [4, 1, 0xd5, PITCH]);

        for o in [
            1,
            0x110,
            0x1dc,
            0x2c8,
            0x824,
            0xd90,
            0xde0,
            0x10ac,
            0x1214,
            0x1614,
            0x1618,
            0x17e0,
            0x17e4,
            0x1b0c,
            0x2390,
            0x3800,
            u32::MAX,
        ] {
            assert!(g.write(o, 0, &mut m).is_err());
            assert!(g.read(o).is_err());
        }

        // Depth, stencil, target 8, layer 1, reserved high bit.
        for arg in [0x3d, 0x3e, 0x23c, 0x43c, 0x10_003c] {
            assert!(g.write(CLEAR, arg, &mut m).is_err());
        }

        for (o, v) in [
            (0x800, 256),
            (0x808, 0),
            (0x808, 3),
            (0x80c, u32::MAX),
            (0x80c, i32::MAX as u32),
            (0x810, 0xd6),
            (0x814, 1),
            (0x814, 0x60),
            (0x814, 0x10000),
            (0x818, 2),
            (0x820, 1),
            (CLEAR_RED, f32::NAN.to_bits()),
            (CLEAR_FLAGS, 2),
            (RENDER_CONDITION, 2),
            (RT_MSAA_MODE, 1),
            (Y_CONTROL, 1),
        ] {
            let old = g.snapshot().get(o);
            g.write(o, v, &mut m).unwrap();

            assert!(g.write(CLEAR, 0x3c, &mut m).is_err(), "offset {o:#x}");

            g.write(o, old, &mut m).unwrap();
        }

        // A valid 40-bit base whose four-byte surface crosses VA_END.
        g.write(0x800, 255, &mut m).unwrap();
        g.write(0x804, 0xffff_fffe, &mut m).unwrap();
        assert_eq!(g.write(CLEAR, 0x3c, &mut m), Err(Error::Address));
        assert_eq!(m.writes, 0);
    }

    #[test]
    fn preflight_and_limits() {
        let mut g = ThreeD::new(2);
        let mut m = Ram::new();
        setup(&mut g, &mut m, 0, [4096, 3, 0xf3, PITCH]);

        g.write(SCREEN_Y, 3 << 16, &mut m).unwrap();
        assert_eq!(g.write(CLEAR, 4, &mut m), Err(Error::Limit));

        g.write(SCREEN_Y, 2 << 16, &mut m).unwrap();

        // Row zero fits, row one starts beyond the mapping.
        assert!(matches!(
            g.write(CLEAR, 4, &mut m),
            Err(Error::Memory { .. })
        ));

        g.write(CLEAR_FLAGS, 0x100, &mut m).unwrap();
        g.write(SCISSOR_ENABLE, 1, &mut m).unwrap();
        g.write(SCISSOR_X, 0x0001_0002, &mut m).unwrap();

        assert_eq!(g.write(CLEAR, 4, &mut m), Err(Error::Bounds));
        assert_eq!(m.writes, 0);
        assert_eq!(g.last_clear(), None);
    }

    #[test]
    fn inline_register_and_fifo_span_share_one_launch() {
        let mut g = ThreeD::new(8);
        let mut m = Ram::new();

        for (o, v) in [
            (0x180, 5),
            (0x184, 1),
            (0x188, 1),
            (0x18c, 0x2000),
            (0x1b0, 1),
            (0x18c, 0x2010),
            (0x1b4, 0x0403_0201),
        ] {
            g.write(o, v, &mut m).unwrap();
        }

        assert_eq!(g.remaining_words(), 1);
        assert_eq!(g.load_inline_data(&[0x0807_0605, 9], &mut m), Ok(1));
        assert_eq!(g.read(inline::DATA), Ok(0x0403_0201));
        assert_eq!(&m.bytes[..6], &[1, 2, 3, 4, 5, OLD]);
        assert_eq!(m.sequences, 1);

        g.write(inline::LAUNCH, 1, &mut m).unwrap();

        // Reject a completion request and invalidate the pending upload.
        assert_eq!(
            g.write(inline::LAUNCH, 0x11, &mut m),
            Err(Error::Flags(0x11))
        );
        assert_eq!(g.load_inline_data(&[1, 2], &mut m), Err(Error::NoLaunch));

        g.write(inline::LINE_LENGTH, 9, &mut m).unwrap();
        assert_eq!(
            g.write(inline::LAUNCH, 1, &mut m),
            Err(Error::StagingTooSmall { required: 12 })
        );

        assert_eq!(g.write(inline::DATA, 0, &mut m), Err(Error::NoLaunch));
        assert_eq!(g.write(inline::LAUNCH, 2, &mut m), Err(Error::Flags(2)));
    }
}
