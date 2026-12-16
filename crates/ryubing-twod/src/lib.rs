#![forbid(unsafe_code)]
//! Ryubing 2D guest-memory transfers.
//!
//! Register offsets are byte offsets. Addresses are 40-bit GPU virtual
//! addresses. GuestMemory supplies mapping, permissions and coherency.
//!
//! Ported from the Ryujinx MIT reference source.
//! Copyright (c) Ryujinx Team and Contributors.

use ryubing_dma::{Access, GuestMemory, swizzle_gob};

pub const REGISTER_BYTES: u32 = 0x3800;
const MAX: u64 = i32::MAX as u64;
const VA_END: u64 = 1 << 40;
const CHUNK: usize = 1024;

/// TwodClassState method byte offsets.
pub mod reg {
    pub const DST_FORMAT: u32 = 0x200;
    pub const DST_LAYOUT: u32 = 0x204;
    pub const DST_BLOCK: u32 = 0x208;
    pub const DST_DEPTH: u32 = 0x20c;
    pub const DST_LAYER: u32 = 0x210;
    pub const DST_PITCH: u32 = 0x214;
    pub const DST_WIDTH: u32 = 0x218;
    pub const DST_HEIGHT: u32 = 0x21c;
    pub const DST_UPPER: u32 = 0x220;
    pub const DST_LOWER: u32 = 0x224;
    pub const SRC_FORMAT: u32 = 0x230;
    pub const SRC_LAYOUT: u32 = 0x234;
    pub const SRC_BLOCK: u32 = 0x238;
    pub const SRC_DEPTH: u32 = 0x23c;
    pub const INVALIDATE: u32 = 0x240;
    pub const SRC_PITCH: u32 = 0x244;
    pub const SRC_WIDTH: u32 = 0x248;
    pub const SRC_HEIGHT: u32 = 0x24c;
    pub const SRC_UPPER: u32 = 0x250;
    pub const SRC_LOWER: u32 = 0x254;
    pub const OPERATION: u32 = 0x2ac;
    pub const SAMPLE_MODE: u32 = 0x88c;
    pub const DST_X: u32 = 0x8b0;
    pub const DST_Y: u32 = 0x8b4;
    pub const WIDTH: u32 = 0x8b8;
    pub const HEIGHT: u32 = 0x8bc;
    pub const DU_FRAC: u32 = 0x8c0;
    pub const DU_INT: u32 = 0x8c4;
    pub const DV_FRAC: u32 = 0x8c8;
    pub const DV_INT: u32 = 0x8cc;
    pub const SRC_X_FRAC: u32 = 0x8d0;
    pub const SRC_X_INT: u32 = 0x8d4;
    pub const SRC_Y_FRAC: u32 = 0x8d8;
    /// Writing this register launches the transfer.
    pub const SRC_Y_INT: u32 = 0x8dc;
}

use reg::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Register(u32),
    UnknownMethod(u32),
    UnsupportedMethod(u32),
    Flags { offset: u32, value: u32 },
    UnknownFormat(u32),
    UnverifiedFormat(u32),
    AcceleratedOnly(&'static str),
    Unsupported(&'static str),
    Size,
    Pitch,
    Address,
    Bounds,
    Limit,
    Overlap,
    Memory(ryubing_dma::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<ryubing_dma::Error> for Error {
    fn from(e: ryubing_dma::Error) -> Self {
        Self::Memory(e)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

// ColorFormat.Convert, including X formats sharing a GAL format.
// Never infer a pixel size from FormatInfo.Default.
fn format(code: u32) -> Result<(u32, u64)> {
    let bytes = match code {
        0xc0..=0xc5 => 16,
        0xc6..=0xce => 8,
        0xcf..=0xd2 | 0xd5..=0xe0 | 0xe3..=0xe7 | 0xf9..=0xfa => 4,
        0xe8..=0xf2 | 0xf8 => 2,
        0xf3..=0xf6 => 1,
        0x1c | 0x1d | 0xf7 | 0xfb..=0xff => {
            return Err(Error::UnverifiedFormat(code));
        }
        _ => return Err(Error::UnknownFormat(code)),
    };

    // Canonical identifiers represent equality of converted GAL formats.
    let id = match code {
        0xc3..=0xc5 => code - 3,
        0xce => 0xca,
        0xe6 => 0xcf,
        0xe7 => 0xd0,
        0xf8 => 0xe9,
        0xf9 => 0xd5,
        0xfa => 0xd6,
        _ => code,
    };
    Ok((id, bytes))
}

fn size(n: u32) -> Result<u64> {
    if n == 0 || n > i32::MAX as u32 {
        return Err(Error::Size);
    }
    Ok(u64::from(n))
}

#[derive(Clone, Copy)]
struct Rect {
    x: u64,
    y: u64,
    w: u64,
    h: u64,
}

#[derive(Clone, Copy)]
struct Texture {
    base: u64,
    format: u32,
    bpp: u64,
    pitch: u64,
    linear: bool,
    block: u32,
    depth: u32,
    width: u64,
    height: u64,
}

impl Texture {
    // TwodClass.IsDataCompatible compares pixel sizes independently
    // of the color interpretation.
    fn compatible(self, other: Self) -> bool {
        self.bpp == other.bpp
            && self.height == other.height
            && self.depth == other.depth
            && self.linear == other.linear
            && self.block == other.block
            && if self.linear {
                self.pitch == other.pitch
            } else {
                self.width == other.width
            }
    }

    fn complete(self, r: Rect) -> bool {
        if r.x != 0 || r.y != 0 || r.h != self.height {
            return false;
        }
        if self.linear {
            r.w == self.pitch / self.bpp
        } else {
            (r.w * self.bpp).div_ceil(64) * 64 == self.width * self.bpp
        }
    }

    fn view(self, r: Rect, direct: bool) -> Result<View> {
        // A complete pitched copy uses the stride-derived width.
        let bound = if direct && self.linear {
            self.pitch / self.bpp
        } else {
            self.width
        };
        if r.x + r.w > bound || r.y + r.h > self.height {
            return Err(Error::Bounds);
        }

        let width = self.width * self.bpp;
        let (layout, span) = if self.linear {
            if width > self.pitch {
                return Err(Error::Pitch);
            }
            (Layout::Pitch(self.pitch), self.pitch * self.height)
        } else {
            let bh = 1u64 << ((self.block >> 4) & 7);
            let bd = 1u64 << ((self.block >> 8) & 7);
            let block = 512 * bh * bd;
            let rob = width.div_ceil(64) * block;
            let slice = self
                .height
                .div_ceil(8 * bh)
                .checked_mul(rob)
                .ok_or(Error::Size)?;
            (Layout::Block { bh, block, rob }, slice)
        };

        // OffsetCalculator uses signed 32-bit sizes. Within this span
        // the x and y contributions are monotone and their sum fits.
        if span > MAX {
            return Err(Error::Size);
        }
        let v = View {
            base: self.base,
            layout,
            x: r.x * self.bpp,
            y: r.y,
        };
        if v.addr(r.w * self.bpp - 1, r.h - 1) >= VA_END {
            return Err(Error::Address);
        }
        Ok(v)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Layout {
    Pitch(u64),
    Block { bh: u64, block: u64, rob: u64 },
}

#[derive(Clone, Copy)]
struct View {
    base: u64,
    layout: Layout,
    x: u64, // Bytes.
    y: u64, // Rows.
}

impl View {
    fn flat(base: u64) -> Self {
        Self {
            base,
            layout: Layout::Pitch(0),
            x: 0,
            y: 0,
        }
    }

    // Called only inside a validated rectangle or flattened span.
    fn addr(self, dx: u64, dy: u64) -> u64 {
        let (x, y) = (self.x + dx, self.y + dy);
        self.base
            + match self.layout {
                Layout::Pitch(p) => y * p + x,
                Layout::Block { bh, block, rob } => {
                    // BlockLinearLayout.GetOffsetWithLineOffset at z = 0.
                    let gy = y / 8;
                    (gy / bh) * rob
                        + (x / 64) * block
                        + (gy % bh) * 512
                        + swizzle_gob((y % 8) * 64 + x % 64)
                }
            }
    }

    // Tiled bytes are contiguous only within a 16-byte sector.
    fn run(self, dx: u64) -> u64 {
        match self.layout {
            Layout::Pitch(_) => CHUNK as u64,
            Layout::Block { .. } => 16 - ((self.x + dx) & 15),
        }
    }
}

#[derive(Clone, Copy)]
struct CopyPlan {
    src: View,
    dst: View,
    row: u64,
    rows: u64,
}

impl CopyPlan {
    fn walk(self, mut emit: impl FnMut(u64, u64, usize) -> Result<()>) -> Result<()> {
        for y in 0..self.rows {
            let mut x = 0;
            while x < self.row {
                let n = (self.row - x).min(self.src.run(x)).min(self.dst.run(x));
                emit(self.src.addr(x, y), self.dst.addr(x, y), n as usize)?;
                x += n;
            }
        }
        Ok(())
    }

    fn execute(self, limit: u64, mem: &mut dyn GuestMemory) -> Result<()> {
        let Self {
            src: a,
            dst: b,
            row,
            rows,
        } = self;
        let bytes = row.checked_mul(rows).ok_or(Error::Size)?;
        if bytes > limit {
            return Err(Error::Limit);
        }
        if bytes > MAX {
            return Err(Error::Size);
        }

        // Equal mappings permit disjoint rectangles even when the
        // enclosing address ranges intersect.
        let last = |v: View| v.addr(row - 1, rows - 1);
        let separate = a.base == b.base
            && a.layout == b.layout
            && (a.x.abs_diff(b.x) >= row || a.y.abs_diff(b.y) >= rows);
        if !separate && a.addr(0, 0) <= last(b) && b.addr(0, 0) <= last(a) {
            return Err(Error::Overlap);
        }

        if !separate {
            mem.check_copy(a.addr(0, 0)..last(a) + 1, b.addr(0, 0)..last(b) + 1)?;
        } else {
            // Both rectangles use the same layout in one contiguous
            // mapping. Checking the common span rules out boundary aliases.
            let start = a.addr(0, 0).min(b.addr(0, 0));
            let end = last(a).max(last(b)) + 1;
            mem.check(
                start,
                usize::try_from(end - start).map_err(|_| Error::Size)?,
                Access::Read,
            )?;
        }
        // Validate every actual interval before the first read or write.
        self.walk(|src, dst, n| {
            mem.check(src, n, Access::Read)?;
            mem.check(dst, n, Access::Write)?;
            Ok(())
        })?;

        let mut scratch = [0; CHUNK];
        self.walk(|src, dst, n| {
            mem.read(src, &mut scratch[..n])?;
            mem.write(dst, &scratch[..n])?;
            Ok(())
        })
    }
}

/// Synchronous, single-sample guest surfaces with fast 2D copy enabled
/// and no cached host textures.
///
/// The per-launch byte limit applies independently to each endpoint.
/// Direct copies count physical padding copied inside the source range.
/// GuestMemory must keep mappings stable and prevent physical aliasing
/// between disjoint virtual ranges. Late I/O errors can leave writes visible.
pub struct TwoD {
    words: [u32; REGISTER_BYTES as usize / 4],
    max_bytes: u64,
}

impl TwoD {
    pub const fn new(max_bytes: u64) -> Self {
        Self {
            words: [0; REGISTER_BYTES as usize / 4],
            max_bytes,
        }
    }

    fn index(o: u32) -> Result<usize> {
        if o & 3 != 0 || o >= REGISTER_BYTES {
            return Err(Error::Register(o));
        }

        match o {
            0 | 0x100 | 0x200..=0x260 | 0x270..=0x2e4 | 0x870 | 0x880..=0x88c | 0x8b0..=0x8dc => {
                Ok((o / 4) as usize)
            }

            0x104..=0x124
            | 0x130..=0x140
            | 0x150
            | 0x154
            | 0x1ec
            | 0x264..=0x26c
            | 0x2e8..=0x574
            | 0x580..=0x58c
            | 0x5e0
            | 0x600..=0x81c
            | 0x838..=0x860
            | 0x8e0..=0x95c
            | 0xdec
            | 0x3400..=0x37fc => Err(Error::UnsupportedMethod(o)),

            _ => Err(Error::UnknownMethod(o)),
        }
    }

    pub fn read(&self, offset: u32) -> Result<u32> {
        Ok(self.words[Self::index(offset)?])
    }

    /// Latch before dispatch, including on a failed launch. Parameter
    /// registers may be programmed in any order and are checked at launch.
    pub fn write(&mut self, offset: u32, value: u32, mem: &mut dyn GuestMemory) -> Result<()> {
        self.words[Self::index(offset)?] = value;
        if offset == SRC_Y_INT {
            self.plan()?.execute(self.max_bytes, mem)?;
        }
        Ok(())
    }

    // Only called with internal aligned register offsets.
    fn get(&self, o: u32) -> u32 {
        self.words[(o / 4) as usize]
    }

    fn field(&self, o: u32, mask: u32, max: u32) -> Result<u32> {
        let v = self.get(o);
        if v & !mask != 0 || v > max {
            return Err(Error::Flags {
                offset: o,
                value: v,
            });
        }
        Ok(v)
    }

    fn controls(&self) -> Result<()> {
        for (o, mask) in [
            (0, 0x1fffff),
            (0x228, 1),
            (0x258, 3),
            (0x260, 1),
            (0x2a0, 255),
            (0x2b0, 0x3f3f),
            (0x2b4, 3),
            (0x884, 0x3ff),
            (0x888, 1),
            (SAMPLE_MODE, 0x11),
        ] {
            self.field(o, mask, mask)?;
        }

        // Cache and scheduling hints have no callbacks in TwodClass.
        self.field(INVALIDATE, 3, 2)?;
        self.field(0x294, 7, 6)?;
        self.field(0x880, 7, 2)?;

        let dir = self.field(0x2e0, 0x33, 0x22)?;
        if dir & 3 == 3 {
            return Err(Error::Flags {
                offset: 0x2e0,
                value: dir,
            });
        }
        if self.field(0x2dc, 3, 2)? == 2 {
            return Err(Error::Unsupported("conditional rendering"));
        }

        for (o, name) in [
            (0x290, "clip"),
            (0x29c, "color key"),
            (0x2b8, "zeta"),
            (0x2d4, "compression"),
        ] {
            if self.field(o, 1, 1)? != 0 {
                return Err(Error::Unsupported(name));
            }
        }

        if self.field(0x870, 0x1fff_ffff, 0x1fff_ffff)? != 0 {
            return Err(Error::Unsupported("byte swapping"));
        }

        // The extracted callback copies in reset state and with SRCCOPY.
        if !matches!(self.field(OPERATION, 7, 6)?, 0 | 3) {
            return Err(Error::Unsupported("raster or blend operation"));
        }
        Ok(())
    }

    fn texture(&self, o: u32) -> Result<Texture> {
        let (format, bpp) = format(self.field(o, 255, 255)?)?;
        let linear = self.field(o + 4, 1, 1)? == 1;
        let block = self.field(o + 8, 0x770, 0x550)?;
        if ((block >> 4) & 7) > 5 {
            return Err(Error::Flags {
                offset: o + 8,
                value: block,
            });
        }

        // Reset depth zero and depth one both select the 2D z=0 path.
        // The source word at +16 is texture-cache invalidation control.
        let depth = self.get(o + 12);
        if depth > 1 || (o == DST_FORMAT && self.get(DST_LAYER) != 0) {
            return Err(Error::Unsupported("volume or layer"));
        }

        let pitch = u64::from(self.get(o + 20));
        if pitch > MAX || (linear && pitch == 0) {
            return Err(Error::Pitch);
        }

        let width = size(self.get(o + 24))?;
        let height = size(self.get(o + 28))?;
        if width * bpp > MAX {
            return Err(Error::Size);
        }

        let hi = self.get(o + 32);
        if hi > 255 {
            return Err(Error::Address);
        }
        let base = (u64::from(hi) << 32) | u64::from(self.get(o + 36));

        Ok(Texture {
            base,
            format,
            bpp,
            pitch,
            linear,
            block,
            depth,
            width,
            height,
        })
    }

    // Signed 32.32 integer and unsigned fractional word.
    fn fixed(&self, lo: u32) -> i64 {
        (i64::from(self.get(lo + 4) as i32) << 32) | i64::from(self.get(lo))
    }

    fn axis(&self, coord: u32, delta: u32, n: u64) -> Result<(u64, u64)> {
        let mut start = self.fixed(coord);
        let step = self.fixed(delta);

        if step < 0 {
            return Err(Error::AcceleratedOnly("flipped source"));
        }
        if step == 0 {
            return Err(Error::Size);
        }

        if self.get(SAMPLE_MODE) & 1 != 0 {
            // Corner origin removes the whole-pixel portion of step/2.
            start = start.checked_sub((step >> 33) << 32).ok_or(Error::Size)?;
        }

        // The callback discards the fractional origin before computing
        // the exclusive endpoint using ceil(step * destination_size).
        let x = u64::try_from(start >> 32).map_err(|_| Error::Bounds)?;
        let span = step
            .checked_mul(n as i64)
            .and_then(|v| v.checked_add(i64::from(u32::MAX)))
            .ok_or(Error::Size)?
            >> 32;
        let span = u64::try_from(span).map_err(|_| Error::Size)?;
        if span == 0 || x + span > MAX {
            return Err(Error::Bounds);
        }
        Ok((x, span))
    }

    fn plan(&self) -> Result<CopyPlan> {
        self.controls()?;

        let mut src = self.texture(SRC_FORMAT)?;
        let dst = self.texture(DST_FORMAT)?;
        let d = Rect {
            x: u64::from(self.get(DST_X)),
            y: u64::from(self.get(DST_Y)),
            w: size(self.get(WIDTH))?,
            h: size(self.get(HEIGHT))?,
        };

        let (x, w) = self.axis(SRC_X_FRAC, DU_FRAC, d.w)?;
        let (y, h) = self.axis(SRC_Y_FRAC, DV_FRAC, d.h)?;
        let mut s = Rect { x, y, w, h };

        // Proprietary guest OpenGL driver pitch-wrap workaround.
        let mut shift = 0;
        if src.linear && src.width == x + w && x + w > src.pitch / src.bpp && x > 0 {
            shift = x * src.bpp;
            src.width -= x;
            s.x = 0;
        }

        let direct =
            src.compatible(dst) && w == d.w && h == d.h && src.complete(s) && dst.complete(d);

        // Only FindOrCreateTexture receives the wrap offset. The CPU
        // fallback packs the original address from the descriptor.
        if !direct {
            src.base = src.base.checked_add(shift).ok_or(Error::Address)?;
        }

        let a = src.view(s, direct)?;
        let b = dst.view(d, direct)?;

        if !direct {
            if self.get(SAMPLE_MODE) & 16 != 0 {
                return Err(Error::AcceleratedOnly("bilinear"));
            }
            if w != d.w || h != d.h {
                return Err(Error::AcceleratedOnly("scaling"));
            }
            if src.format != dst.format {
                return Err(Error::AcceleratedOnly("format conversion"));
            }
        }

        let row = w * src.bpp;
        if direct && (src.linear || w == src.width) {
            // UnscaledFullCopy uses GetRectangleRange. This includes
            // internal padding and ends immediately after the last pixel.
            let len = a.addr(row - 1, h - 1) + 1 - a.base;
            return Ok(CopyPlan {
                src: View::flat(a.base),
                dst: View::flat(b.base),
                row: len,
                rows: 1,
            });
        }

        // Block-aligned partial fast copy or a 1:1 point blit.
        // In the partial fast path, alignment guarantees the same
        // GOB column count as a calculator constructed from w.
        Ok(CopyPlan {
            src: a,
            dst: b,
            row,
            rows: h,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_dma::{Error as Fault, Kind, Result as Io};

    const BASE: u64 = 1 << 32;
    const D: usize = 8192;

    struct Ram {
        data: [u8; 16384],
        end: usize,
        reads: usize,
    }

    impl GuestMemory for Ram {
        fn check(&self, address: u64, n: usize, access: Access) -> Io<()> {
            if address >= BASE
                && address
                    .checked_add(n as u64)
                    .is_some_and(|end| end <= BASE + self.end as u64)
            {
                Ok(())
            } else {
                Err(Fault::Memory { address, access })
            }
        }

        fn read(&mut self, a: u64, out: &mut [u8]) -> Io<()> {
            self.check(a, out.len(), Access::Read)?;
            let i = (a - BASE) as usize;
            let end = i + out.len();
            self.reads += 1;
            out.copy_from_slice(&self.data[i..end]);
            Ok(())
        }

        fn write(&mut self, a: u64, data: &[u8]) -> Io<()> {
            self.check(a, data.len(), Access::Write)?;
            let i = (a - BASE) as usize;
            self.data[i..i + data.len()].copy_from_slice(data);
            Ok(())
        }

        fn kind(&self, _: u64) -> Io<Kind> {
            unreachable!("2D uses its descriptor layout")
        }

        fn timestamp(&mut self) -> u64 {
            unreachable!("2D copy has no timestamp callback")
        }
    }

    fn set(e: &mut TwoD, m: &mut Ram, pairs: &[(u32, u32)]) {
        for &(o, v) in pairs {
            e.write(o, v, m).unwrap();
        }
    }

    // Two pitched R8 surfaces, 4x2, with distinct 40-bit addresses.
    fn setup(limit: u64) -> (TwoD, Ram) {
        let mut e = TwoD::new(limit);
        let mut m = Ram {
            data: [0xaa; 16384],
            end: 16384,
            reads: 0,
        };
        m.data[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        set(
            &mut e,
            &mut m,
            &[
                (0x200, 0xf3),
                (0x204, 1),
                (0x208, 0),
                (0x20c, 1),
                (0x210, 0),
                (0x214, 4),
                (0x218, 4),
                (0x21c, 2),
                (0x220, 1),
                (0x224, 8192),
                (0x230, 0xf3),
                (0x234, 1),
                (0x238, 0),
                (0x23c, 1),
                (0x240, 0),
                (0x244, 4),
                (0x248, 4),
                (0x24c, 2),
                (0x250, 1),
                (0x254, 0),
                (0x2ac, 3),
                (0x88c, 0),
                (0x8b0, 0),
                (0x8b4, 0),
                (0x8b8, 4),
                (0x8bc, 2),
                (0x8c0, 0),
                (0x8c4, 1),
                (0x8c8, 0),
                (0x8cc, 1),
                (0x8d0, 0),
                (0x8d4, 0),
                (0x8d8, 0),
            ],
        );
        (e, m)
    }

    #[test]
    fn pitched_rect_latches_y_and_rounds_span() {
        let (mut e, mut m) = setup(4);
        m.data[8..12].copy_from_slice(&[9, 10, 11, 12]);
        set(
            &mut e,
            &mut m,
            &[
                (0x24c, 3),
                (0x214, 6),
                (0x8b0, 2),
                (0x8b8, 2),
                (0x8c0, 0xc0000000),
                (0x8c4, 0),
                (0x8d0, u32::MAX),
                (0x8d4, 1),
                (0x8d8, 0x80000000),
            ],
        );

        // ceil(0.75 * 2) = 2. Source starts at integer (1,1).
        assert_eq!(m.reads, 0);
        e.write(0x8dc, 1, &mut m).unwrap();
        assert_eq!(e.read(0x8dc), Ok(1));
        assert_eq!(
            &m.data[D..D + 10],
            &[170, 170, 6, 7, 170, 170, 170, 170, 10, 11]
        );
    }

    #[test]
    fn wrap_offset_only_reaches_texture_lookup() {
        let (mut e, mut m) = setup(8);
        set(
            &mut e,
            &mut m,
            &[(0x248, 6), (0x8d4, 2), (0x8bc, 1), (0x8dc, 0)],
        );
        assert_eq!(&m.data[D..D + 4], &[3, 4, 5, 6]);

        // Complete compatible copy enters UnscaledFullCopy.
        set(&mut e, &mut m, &[(0x8bc, 2), (0x8dc, 0)]);
        assert_eq!(&m.data[D..D + 8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn tiled_16_bit_pixels_cross_column_and_block_row() {
        let (mut e, mut m) = setup(8);
        set(
            &mut e,
            &mut m,
            &[
                (0x230, 0xee),
                (0x248, 2),
                (0x200, 0xee),
                (0x204, 0),
                (0x208, 0x110),
                (0x218, 33),
                (0x21c, 17),
                (0x8b0, 31),
                (0x8b4, 15),
                (0x8b8, 2),
                (0x8dc, 0),
            ],
        );

        // Two columns, two GOBs high and two GOBs deep.
        // Each block occupies 2048 bytes. The block row occupies 4096.
        // Intra-GOB byte coordinates (62,7) map to byte 510.
        for (i, pair) in [
            (1022, [1, 2]),
            (2768, [3, 4]),
            (4398, [5, 6]),
            (6144, [7, 8]),
        ] {
            assert_eq!(&m.data[D + i..D + i + 2], &pair);
        }
        assert_eq!(m.data[D + 1021], 170);

        // Read those four tiled pixels back into a pitched surface.
        set(
            &mut e,
            &mut m,
            &[
                (0x234, 0),
                (0x238, 0x110),
                (0x248, 33),
                (0x24c, 17),
                (0x254, 8192),
                (0x204, 1),
                (0x208, 0),
                (0x218, 2),
                (0x21c, 2),
                (0x224, 16),
                (0x8b0, 0),
                (0x8b4, 0),
                (0x8d4, 31),
                (0x8dc, 15),
            ],
        );
        assert_eq!(&m.data[16..24], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn full_gob_range_includes_holes_but_partial_preserves_them() {
        let (mut e, mut m) = setup(304);
        m.data[..305].fill(9);
        set(
            &mut e,
            &mut m,
            &[
                (0x204, 0),
                (0x218, 64),
                (0x21c, 1),
                (0x234, 0),
                (0x248, 64),
                (0x24c, 1),
                (0x8bc, 1),
                (0x8b8, 17),
                (0x8dc, 0),
            ],
        );

        // Pixels 0..15 are contiguous. Pixel 16 is at offset 32.
        assert_eq!(
            (m.data[D + 15], m.data[D + 16], m.data[D + 32]),
            (9, 170, 9)
        );

        // Pixel 63 is at 256 + 32 + 15 = 303.
        set(&mut e, &mut m, &[(0x8b8, 64), (0x8dc, 0)]);
        assert_eq!(
            (m.data[D + 16], m.data[D + 303], m.data[D + 304]),
            (9, 9, 170)
        );
    }

    #[test]
    fn no_conversion_on_compatible_raw_copy() {
        let (mut e, mut m) = setup(8);
        set(
            &mut e,
            &mut m,
            &[
                (0x230, 0xcf),
                (0x200, 0xd5),
                (0x218, 1),
                (0x248, 1),
                (0x8b8, 1),
                (0x8dc, 0),
            ],
        );
        assert_eq!(&m.data[D..D + 8], &[1, 2, 3, 4, 5, 6, 7, 8]);

        // A partial blit would require BGRA/RGBA conversion.
        e.write(0x8bc, 1, &mut m).unwrap();
        assert_eq!(
            e.write(0x8dc, 0, &mut m),
            Err(Error::AcceleratedOnly("format conversion"))
        );
    }

    #[test]
    fn direct_pitch_uses_stride_and_checks_va_end() {
        let (mut e, mut m) = setup(8);
        set(&mut e, &mut m, &[(0x218, 3), (0x248, 2), (0x8dc, 0)]);
        assert_eq!(&m.data[D..D + 8], &[1, 2, 3, 4, 5, 6, 7, 8]);

        // Only four bytes remain in the 40-bit address space.
        set(&mut e, &mut m, &[(0x220, 255), (0x224, 0xffff_fffc)]);
        assert_eq!(e.write(0x8dc, 0, &mut m), Err(Error::Address));
    }

    #[test]
    fn errors_precede_io() {
        let (mut e, mut m) = setup(7);
        assert_eq!(e.read(0x201), Err(Error::Register(0x201)));
        assert_eq!(e.read(0x3800), Err(Error::Register(0x3800)));
        assert_eq!(e.read(0x890), Err(Error::UnknownMethod(0x890)));
        assert_eq!(
            e.write(0x860, 0, &mut m),
            Err(Error::UnsupportedMethod(0x860))
        );
        assert_eq!(e.write(0x8dc, 0, &mut m), Err(Error::Limit));

        for (o, v, err) in [
            (
                0x204,
                2,
                Error::Flags {
                    offset: 0x204,
                    value: 2,
                },
            ),
            (
                0x238,
                0x60,
                Error::Flags {
                    offset: 0x238,
                    value: 0x60,
                },
            ),
            (
                0x88c,
                2,
                Error::Flags {
                    offset: 0x88c,
                    value: 2,
                },
            ),
            (0x230, 0xff, Error::UnverifiedFormat(0xff)),
            (0x200, 0xd3, Error::UnknownFormat(0xd3)),
            (0x214, 3, Error::Pitch),
            (0x250, 256, Error::Address),
            (0x8b8, 0, Error::Size),
            (0x8d4, u32::MAX, Error::Bounds),
            (0x8c4, i32::MAX as u32, Error::Size),
            (0x290, 1, Error::Unsupported("clip")),
            (0x210, 1, Error::Unsupported("volume or layer")),
        ] {
            let old = e.read(o).unwrap();
            e.write(o, v, &mut m).unwrap();
            assert_eq!(e.write(0x8dc, 0, &mut m), Err(err));
            e.write(o, old, &mut m).unwrap();
        }
        assert_eq!(m.reads, 0);
        assert_eq!(m.data[D], 170);
    }

    #[test]
    fn corner_and_memory_preflight() {
        let (mut e, mut m) = setup(8);

        // Corner mode subtracts floor(2/2) = 1 from source X.
        set(&mut e, &mut m, &[(0x88c, 1), (0x8b8, 2), (0x8c4, 2)]);
        assert_eq!(e.write(0x8dc, 0, &mut m), Err(Error::Bounds));

        e.write(0x8d4, 1, &mut m).unwrap();
        assert_eq!(
            e.write(0x8dc, 0, &mut m),
            Err(Error::AcceleratedOnly("scaling"))
        );

        set(&mut e, &mut m, &[(0x8c4, 1), (0x88c, 16)]);
        assert_eq!(
            e.write(0x8dc, 0, &mut m),
            Err(Error::AcceleratedOnly("bilinear"))
        );

        set(&mut e, &mut m, &[(0x88c, 0), (0x224, 0)]);
        assert_eq!(e.write(0x8dc, 0, &mut m), Err(Error::Overlap));

        // The first destination row fits. The second row fails.
        e.write(0x224, 8192, &mut m).unwrap();
        m.end = D + 5;
        assert_eq!(
            e.write(0x8dc, 0, &mut m),
            Err(Error::Memory(Fault::Memory {
                address: BASE + 8196,
                access: Access::Write,
            }))
        );
        assert_eq!(m.reads, 0);
        assert_eq!(m.data[D], 170);
    }
}
