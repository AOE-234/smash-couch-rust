//! Guest GPU bus. The driver stores guest addresses only. Translate and check
//! every transfer against the current process mappings, including scanout.
//! Unsupported engines stop the batch rather than claiming a completed draw.
use super::memory::{AddressSpace, Permissions, State};
use ryubing_cpu::Memory;
use ryubing_dma::{self as dma, GuestMemory};
use ryubing_draw::{
    State as DrawState,
    bindings::Bindings,
    render::{Backend, Cache, Job, MAX_PROGRAM_BYTES},
};
use ryubing_fifo::{self as fifo, Bus, Engine};
use ryubing_nvmap::{Backing, Driver, GpfifoEntry};
use ryubing_surface::{BufferQueue, Frame, Rect, transform};
use ryubing_sync as sync;
use ryubing_texture::scanout_layout;

const MAX_TRANSFER: usize = 32 * 1024 * 1024;
const MAX_INLINE: usize = 4 * 1024 * 1024;
const MAX_SCANOUT: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("The program requested GPU memory outside its writable heap.")]
    Memory,
    #[error("The program requested a GPU operation that is not supported yet.")]
    Unsupported,
    #[error("The graphics request exceeds this preview’s memory limit.")]
    Limit,
    #[error("The program requested a picture format this preview cannot show yet.")]
    Format,
    #[error("The display queue could not provide a complete picture.")]
    Queue,
    #[error("The graphics command could not be processed. {0}")]
    Fifo(#[from] fifo::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

/// Restrict the first driver to ordinary writable guest heap storage. Check
/// the entire object as well as the requested subrange. No code or read-only
/// device mappings qualify, even if the guest selects a different heap flag.
pub fn authorized(memory: &AddressSpace, b: Backing) -> bool {
    let Some(end) = b.object_base.checked_add(u64::from(b.object_size)) else {
        return false;
    };
    // nvMapCreate uses heap zero and the low bit for CPU cacheability.
    // Guest pages are always coherent in this interpreter.
    if b.heap_mask != 0
        || b.flags & !1 != 0
        || b.size == 0
        || b.address < b.object_base
        || b.address.checked_add(b.size).is_none_or(|p| p > end)
    {
        return false;
    }
    let block = memory.query(b.object_base);
    matches!(block.state, State::Heap)
        && block.permissions == Permissions::ReadWrite
        && block
            .start
            .checked_add(block.size)
            .is_some_and(|limit| end <= limit)
        && memory
            .check(
                b.object_base,
                b.object_size as usize,
                Permissions::ReadWrite,
            )
            .is_ok()
}

/// Every entry in the same submission draws from the same finite budget.
pub(crate) struct Work {
    steps: usize,
    transfers: std::cell::Cell<usize>,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            steps: fifo::MAX_BATCH_STEPS,
            transfers: std::cell::Cell::new(96 * 1024 * 1024),
        }
    }
}
struct Mmu<'a> {
    transfers: &'a std::cell::Cell<usize>,
    driver: &'a Driver,
    memory: &'a mut AddressSpace,
    timestamp: u64,
}
impl Mmu<'_> {
    /// Read only a bounded shader window within one current GPU mapping.
    /// Re-read on subsequent draws so code replacement invalidates a hit.
    fn program(&mut self, addr: u64) -> fifo::Result<Vec<u8>> {
        let fail = fifo::Error::Bus("The shader is not mapped in graphics memory.");
        if addr & 7 != 0 {
            return Err(fail);
        }
        let Some(view) = self.driver.mapping(addr) else {
            return Err(fail);
        };
        let Some(length) = view
            .offset
            .checked_add(view.size)
            .and_then(|end| end.checked_sub(addr))
        else {
            return Err(fail);
        };
        let n = length.min(MAX_PROGRAM_BYTES as u64) as usize;
        self.check(addr, n, dma::Access::Read).map_err(convert)?;
        let mut data = vec![0; n];
        self.read(addr, &mut data).map_err(convert)?;
        Ok(data)
    }
    fn access(&self, gpu: u64, n: usize, how: dma::Access) -> dma::Result<u64> {
        self.driver
            .translate(gpu, n as u64, |b| authorized(self.memory, b))
            .map(|v| v.cpu_address)
            .map_err(|_| dma::Error::Memory {
                address: gpu,
                access: how,
            })
    }
}
impl dma::GuestMemory for Mmu<'_> {
    fn check(&self, address: u64, len: usize, access: dma::Access) -> dma::Result<()> {
        // Each fragment also carries a small fixed translation cost. The
        // checks are done before a transfer mutates any guest page.
        self.transfers.set(
            self.transfers
                .get()
                .checked_sub(len.saturating_add(16))
                .ok_or(dma::Error::Limit)?,
        );
        self.access(address, len, access).map(|_| ())
    }
    fn check_copy(&self, src: std::ops::Range<u64>, dst: std::ops::Range<u64>) -> dma::Result<()> {
        let mapped = |r: std::ops::Range<u64>, access| {
            let size = r.end.checked_sub(r.start).ok_or(dma::Error::Address)?;
            let start = self.access(
                r.start,
                usize::try_from(size).map_err(|_| dma::Error::Size)?,
                access,
            )?;
            Ok::<_, dma::Error>(start..start.checked_add(size).ok_or(dma::Error::Address)?)
        };
        let a = mapped(src, dma::Access::Read)?;
        let b = mapped(dst, dma::Access::Write)?;
        if a.start < b.end && b.start < a.end {
            return Err(dma::Error::Overlap);
        }
        Ok(())
    }
    fn read(&mut self, address: u64, out: &mut [u8]) -> dma::Result<()> {
        let at = self.access(address, out.len(), dma::Access::Read)?;
        self.memory.read(at, out).map_err(|_| dma::Error::Memory {
            address,
            access: dma::Access::Read,
        })
    }
    fn write(&mut self, address: u64, data: &[u8]) -> dma::Result<()> {
        let at = self.access(address, data.len(), dma::Access::Write)?;
        self.memory.write(at, data).map_err(|_| dma::Error::Memory {
            address,
            access: dma::Access::Write,
        })
    }
    fn kind(&self, address: u64) -> dma::Result<dma::Kind> {
        let kind = self
            .driver
            .translate(address, 1, |b| authorized(self.memory, b))
            .map_err(|_| dma::Error::Address)?
            .kind;
        // Ryujinx.Graphics.Gpu/Memory/PteKind.cs
        Ok(match kind {
            0 | 0xfd => dma::Kind::Pitch,
            _ => dma::Kind::BlockLinear,
        })
    }
    fn timestamp(&mut self) -> u64 {
        self.timestamp
    }
}

type Upload = dma::InlineToMemory<Box<[u8]>>;
struct Drawing {
    registers: DrawState,
    bindings: Bindings,
    programs: Cache,
    host: Option<Box<dyn Backend>>,
}
impl Drawing {
    fn issue(
        &mut self,
        offset: u32,
        value: u32,
        color: &ryubing_color::ThreeD,
        mmu: &mut Mmu<'_>,
    ) -> fifo::Result<()> {
        let Some(draw) = self
            .registers
            .write(offset, value)
            .map_err(|_| fifo::Error::Bus("Unsupported vertex or draw configuration."))?
        else {
            return Ok(());
        };
        let Some(target) = color.draw_target().map_err(convert)? else {
            return Ok(());
        };
        let host = self.host.as_mut().ok_or(fifo::Error::Bus(
            "Drawing needs the native graphics backend.",
        ))?;
        let vertex = mmu.program(draw.vertex_shader)?;
        let fragment = mmu.program(draw.fragment_shader)?;
        self.programs
            .execute(
                Job {
                    draw: &draw,
                    target,
                    vertex: &vertex,
                    fragment: &fragment,
                    bindings: &self.bindings,
                },
                mmu,
                host.as_mut(),
            )
            .map_err(fifo::Error::Bus)
    }
}
struct Devices<'a> {
    draw: &'a mut Drawing,
    mmu: Mmu<'a>,
    transfer: &'a mut dma::Dma,
    copy: &'a mut ryubing_twod::TwoD,
    color: &'a mut ryubing_color::ThreeD,
    inline: &'a mut Upload,
    control: &'a mut sync::State,
    points: &'a mut sync::Syncpoints,
}
fn sync_error(e: sync::Error) -> fifo::Error {
    match e {
        sync::Error::WouldBlock(_) => {
            fifo::Error::Bus("A pending GPU wait needs asynchronous dispatch.")
        }
        _ => fifo::Error::Bus("The GPU synchronization command is unsupported or invalid."),
    }
}
fn host_command(c: sync::Command) -> sync::Result<()> {
    // Draw and transfer backends finish writing the checked guest pages
    // before returning. There are no pending host mirrors to flush.
    match c {
        sync::Command::SetShadowRamControl(mode) if mode != 2 => Err(sync::Error::Host(
            "MME shadow recording or replay is unavailable.",
        )),
        _ => Ok(()),
    }
}
fn convert(_: dma::Error) -> fifo::Error {
    fifo::Error::Bus("Invalid GPU transfer or unsupported memory layout.")
}
impl Bus for Devices<'_> {
    fn read(&mut self, engine: Engine, offset: u32) -> fifo::Result<u32> {
        match engine {
            Engine::Dma => self.transfer.read(offset).map_err(convert),
            Engine::TwoD => self
                .copy
                .read(offset)
                .map_err(|_| fifo::Error::Bus("Unsupported 2D register.")),
            Engine::ThreeD
                if DrawState::handles(offset) && offset != ryubing_color::reg::RENDER_CONDITION =>
            {
                self.draw
                    .registers
                    .read(offset)
                    .ok_or(fifo::Error::Bus("The draw register is unavailable."))
            }
            Engine::ThreeD if Bindings::handles(offset) => {
                self.draw.bindings.read(offset).map_err(convert)
            }
            Engine::ThreeD => self.color.read(offset).map_err(convert),
            Engine::InlineToMemory => self.inline.read(offset).map_err(convert),
            Engine::Fifo => self.control.read(offset).map_err(sync_error),
            _ => Err(fifo::Error::Bus("Unknown GPU read.")),
        }
    }
    fn write(&mut self, engine: Engine, offset: u32, value: u32) -> fifo::Result<()> {
        match engine {
            Engine::Dma => self
                .transfer
                .write(offset, value, &mut self.mmu)
                .map_err(convert),
            Engine::InlineToMemory => self
                .inline
                .write(offset, value, &mut self.mmu)
                .map_err(convert),
            Engine::Fifo => self
                .control
                .write(offset, value, &mut self.mmu, self.points, &mut host_command)
                .map_err(sync_error),
            Engine::ThreeD
                if DrawState::handles(offset) && offset != ryubing_color::reg::RENDER_CONDITION =>
            {
                self.draw.issue(offset, value, self.color, &mut self.mmu)
            }
            Engine::ThreeD if Bindings::handles(offset) => self
                .draw
                .bindings
                .write(offset, value, &mut self.mmu)
                .map_err(convert),
            Engine::ThreeD => self.color.write(offset, value, &mut self.mmu).map_err(|_| {
                fifo::Error::Bus("The requested 3D operation or color target is unavailable.")
            }),
            Engine::Compute => Err(fifo::Error::Bus("Compute dispatch is incomplete.")),
            Engine::TwoD => self
                .copy
                .write(offset, value, &mut self.mmu)
                .map_err(|_| fifo::Error::Bus("Unsupported 2D copy or surface layout.")),
        }
    }
    fn uniform_data(&mut self, words: &[u32]) -> fifo::Result<()> {
        self.draw
            .bindings
            .upload(words, &mut self.mmu)
            .map_err(convert)
    }
    fn inline_data(&mut self, engine: Engine, words: &[u32]) -> fifo::Result<()> {
        // Both the scalar DATA method and the original span upload ignore
        // trailing words after completing the configured transfer. Propagate
        // actual engine errors without failing an already committed upload.
        match engine {
            Engine::InlineToMemory => self.inline.load_inline_data(words, &mut self.mmu),
            Engine::ThreeD => self.color.load_inline_data(words, &mut self.mmu),
            _ => return Err(fifo::Error::Bus("This engine cannot stream data yet.")),
        }
        .map(|_| ())
        .map_err(convert)
    }
}

/// Long-lived method state. Allocate only when a channel first submits work.
pub struct Channel {
    draw: Drawing,
    processor: fifo::Processor,
    transfer: dma::Dma,
    copy: ryubing_twod::TwoD,
    color: ryubing_color::ThreeD,
    inline: Upload,
    control: sync::State,
}
fn bytes(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::Limit)?;
    v.resize(n, 0);
    Ok(v)
}
impl Channel {
    pub fn new() -> Result<Self> {
        Ok(Self {
            draw: Drawing {
                registers: DrawState::at_reset(),
                bindings: Bindings::default(),
                programs: Cache::default(),
                host: None,
            },
            processor: fifo::Processor::new()?,
            copy: ryubing_twod::TwoD::new(MAX_TRANSFER as u64),
            color: ryubing_color::ThreeD::new(MAX_TRANSFER as u64),
            transfer: dma::Dma::new(MAX_TRANSFER as u64),
            inline: Upload::new(bytes(MAX_INLINE)?.into_boxed_slice()),
            control: sync::State::new(),
        })
    }
    pub(crate) fn graphics(&mut self, backend: Box<dyn Backend>) {
        self.draw.host = Some(backend);
    }
    pub(crate) fn submit(
        &mut self,
        driver: &Driver,
        memory: &mut AddressSpace,
        entry: GpfifoEntry,
        counter: u64,
        work: &mut Work,
        points: &mut sync::Syncpoints,
    ) -> Result<()> {
        if entry.words() as usize > fifo::MAX_BATCH_WORDS {
            return Err(Error::Limit);
        }
        let mapped = entry
            .translate(driver, |b| authorized(memory, b))
            .map_err(|_| Error::Memory)?;
        let mut raw = bytes(entry.byte_len() as usize)?;
        memory
            .read(mapped.cpu_address, &mut raw)
            .map_err(|_| Error::Memory)?;
        let words: Vec<_> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        // The 19.2 MHz kernel clock times 32 matches GpuContext's 384/625
        // ticks per nanosecond. The optional fast-GPU-time mode is off.
        let mmu = Mmu {
            transfers: &work.transfers,
            driver,
            memory,
            timestamp: counter.saturating_mul(32),
        };
        let mut bus = Devices {
            draw: &mut self.draw,
            mmu,
            transfer: &mut self.transfer,
            color: &mut self.color,
            copy: &mut self.copy,
            inline: &mut self.inline,
            control: &mut self.control,
            points,
        };
        self.processor
            .process_bounded(&mut bus, entry.gpu_address(), &words, &mut work.steps)?;
        self.control
            .create_pending_syncs(&mut host_command)
            .map_err(sync_error)?;
        Ok(())
    }
}

/// A read-only copy detached from the queue slot. The guest can reuse its
/// buffer after a successful copy, before a potentially slow drawable arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub(crate) binder: i32,
    pub(crate) id: ryubing_surface::FrameId,
}
pub struct Scanout {
    pub ticket: Ticket,
    pub interval: i32,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
    pub pitch: usize,
    pub gob_y: Option<usize>,
    pub pixels: Vec<u8>,
    pub crop: Rect,
    pub flip_x: bool,
    pub flip_y: bool,
}

// ColorSpace.LinearRGBA | swizzle | X8Y8Z8W8 | ColorDataType.Integer.
const fn rgba(swizzle: u64) -> u64 {
    (1 << 32) | (swizzle << 16) | (0x21 << 8) | 32
}
const RGBA: u64 = rgba(0x053);
const RGBX: u64 = rgba(0xa53);
const BGRA: u64 = rgba(0x0d1);

impl Scanout {
    fn capture(
        memory: &mut AddressSpace,
        driver: &Driver,
        frame: &Frame,
        binder: i32,
    ) -> Result<Self> {
        let nv = frame.buffer.nv();
        let s = frame.primary();
        let flags = frame.input.transform;
        if nv.surfaces().len() != 1 || s.scan_format != 0 || flags & transform::ROTATE_90 != 0 {
            return Err(Error::Format);
        }
        let bgra = match s.color_format {
            RGBA | RGBX => false,
            BGRA => true,
            _ => return Err(Error::Format),
        };
        let (width, height) = (s.width, s.height);
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(Error::Limit);
        }
        let crop = frame.input.crop;
        crop.validate(width, height).map_err(|_| Error::Format)?;
        let pitch = s.pitch as usize;
        let (gob_y, size) = match s.layout {
            1 if pitch >= width as usize * 4 => (
                None,
                pitch.checked_mul(height as usize).ok_or(Error::Limit)?,
            ),
            3 if s.block_height_log2 <= 5 => {
                let n = 1usize << s.block_height_log2;
                let bytes = scanout_layout(width, height, n)
                    .map_err(|_| Error::Format)?
                    .guest_size();
                (Some(n), bytes)
            }
            _ => return Err(Error::Format),
        };
        if size > MAX_SCANOUT || size as u64 > s.size {
            return Err(Error::Limit);
        }
        let handle = if s.nv_map_handle != 0 {
            s.nv_map_handle
        } else {
            nv.nv_map_id
        };
        let at = driver
            .object_address(handle, u64::from(s.offset), size as u64, |b| {
                authorized(memory, b)
            })
            .map_err(|_| Error::Memory)?;
        let mut pixels = bytes(size)?;
        memory.read(at, &mut pixels).map_err(|_| Error::Memory)?;
        Ok(Self {
            ticket: Ticket {
                binder,
                id: frame.id,
            },
            interval: frame.input.swap_interval,
            width,
            height,
            bgra,
            pitch,
            gob_y,
            pixels,
            crop,
            flip_x: flags & transform::FLIP_X != 0,
            flip_y: flags & transform::FLIP_Y != 0,
        })
    }
    pub fn take(
        queue: &mut BufferQueue,
        binder: i32,
        points: &sync::Syncpoints,
        driver: &Driver,
        memory: &mut AddressSpace,
    ) -> Result<Option<Self>> {
        if queue.pending() == 0 {
            return Ok(None);
        }
        let front = queue.front().ok_or(Error::Queue)?;
        for point in front.input.fence.points() {
            if point.id == u32::MAX {
                continue;
            }
            if !points
                .reached(point.id, point.value)
                .map_err(|_| Error::Queue)?
            {
                return Ok(None);
            }
        }
        let frame = queue.acquire(0).map_err(|_| Error::Queue)?;
        let result = Self::capture(memory, driver, &frame, binder);
        // The queue is used synchronously. On error preserve the producer's
        // original fence and propagate the fault, never mark it signaled.
        let release = if result.is_err() {
            frame.input.fence
        } else {
            Default::default()
        };
        queue.release(frame.id, release).map_err(|_| Error::Queue)?;
        result.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::PAGE;

    #[test]
    fn display_pins_only_the_backing_pages_until_release() {
        use ryubing_nvmap::Allocation;
        let mut memory = AddressSpace::new();
        memory.resize_heap(PAGE, 0, 4 * PAGE).unwrap();
        let mut driver = Driver::new();
        let handle = driver.create((2 * PAGE) as u32).unwrap();
        let valid = |b| authorized(&memory, b);
        driver
            .alloc(
                Allocation {
                    handle,
                    heap_mask: 0,
                    flags: 0,
                    align: 0,
                    kind: 0,
                    address: 2 * PAGE,
                },
                valid,
            )
            .unwrap();
        driver.set_display_objects(&[handle], valid).unwrap();
        driver.free(handle).unwrap();
        assert!(!driver.overlaps_pinned(PAGE, PAGE));
        assert!(!driver.overlaps_pinned(4 * PAGE, PAGE));
        assert!(!driver.overlaps_pinned(3 * PAGE, 0));
        assert!(driver.overlaps_pinned(u64::MAX, PAGE));
        assert!(driver.overlaps_pinned(PAGE, 2 * PAGE));
        assert!(driver.overlaps_pinned(3 * PAGE, 2 * PAGE));
        assert!(driver.overlaps_pinned(PAGE, 4 * PAGE));
        driver.set_display_objects(&[], valid).unwrap();
        assert!(!driver.overlaps_pinned(3 * PAGE, 2 * PAGE));
        memory.resize_heap(PAGE, 4 * PAGE, 2 * PAGE).unwrap();
    }

    #[test]
    fn overlapping_translated_mappings_cannot_corrupt_a_copy() {
        use dma::dma::*;
        use ryubing_nvmap::{Allocation, MapRequest};
        let mut m = AddressSpace::new();
        m.map(PAGE, PAGE * 2, State::Heap, Permissions::ReadWrite)
            .unwrap();
        m.write(PAGE, &[3; 4096]).unwrap();
        let mut d = Driver::new();
        let handle = d.create((PAGE * 2) as u32).unwrap();
        let valid = |b| authorized(&m, b);
        d.alloc(
            Allocation {
                handle,
                heap_mask: 0,
                flags: 0,
                align: 0,
                kind: 0,
                address: PAGE,
            },
            valid,
        )
        .unwrap();
        let r = MapRequest {
            flags: 0,
            kind: 0,
            handle,
            page_size: 4096,
            buffer_offset: 0,
            mapping_size: 2 * PAGE,
            offset: 0,
        };
        let a = d.map(r, valid).unwrap();
        let b = d.map(r, valid).unwrap() + 8;
        assert!(a + PAGE <= b);
        let work = Work::default();
        let mut mem = Mmu {
            driver: &d,
            memory: &mut m,
            timestamp: 0,
            transfers: &work.transfers,
        };
        let mut dev = dma::Dma::new(PAGE);
        for (index, v) in [
            (IN_UPPER, (a >> 32) as u32),
            (IN_LOWER, a as u32),
            (OUT_UPPER, (b >> 32) as u32),
            (OUT_LOWER, b as u32),
            (LINE_LENGTH, PAGE as u32),
        ] {
            dev.write(index, v, &mut mem).unwrap();
        }
        assert_eq!(dev.write(LAUNCH, 1, &mut mem), Err(dma::Error::Overlap));
        assert_eq!(m.bytes::<1>(2 * PAGE).unwrap(), [0]);
    }
    fn mapped_fixture(total: u64) -> (AddressSpace, Driver, u64) {
        use ryubing_nvmap::{Allocation, MapRequest};
        let mut memory = AddressSpace::new();

        memory
            .map(PAGE, total, State::Heap, Permissions::ReadWrite)
            .unwrap();
        let mut driver = Driver::new();
        let handle = driver.create(total as u32).unwrap();
        let valid = |b| authorized(&memory, b);
        driver
            .alloc(
                Allocation {
                    handle,
                    heap_mask: 0,
                    flags: 1,
                    align: 0,
                    kind: 0,
                    address: PAGE,
                },
                valid,
            )
            .unwrap();
        let base = driver
            .map(
                MapRequest {
                    flags: 0,
                    kind: 0,
                    handle,
                    page_size: 4096,
                    buffer_offset: 0,
                    mapping_size: total,
                    offset: 0,
                },
                valid,
            )
            .unwrap();
        (memory, driver, base)
    }

    // A deterministic recorder, not a GPU. Verify the actual request that
    // reaches the native boundary and exercise texture round-trip separately.
    struct Recorder {
        sampled: bool,
        calls: std::rc::Rc<std::cell::Cell<usize>>,
        fail: bool,
    }
    impl Backend for Recorder {
        fn triangles(
            &mut self,
            pass: &ryubing_draw::render::Pass<'_>,
            bytes: &mut [u8],
        ) -> ryubing_draw::render::Result<()> {
            self.calls.set(self.calls.get() + 1);
            assert_eq!(pass.extent(), [32, 8]);
            if self.sampled {
                let image = pass
                    .image()
                    .expect("a sampled draw must bind the guest texture");
                let desc = image.description();
                assert_eq!((desc.width, desc.height), (4, 2));
                assert_eq!(pass.program().texture_word(), Some(3));
                assert!(
                    pass.program()
                        .source()
                        .contains("image0.sample(sampler0, float2(in.color.x, in.color.y))")
                );
                let mut expected = (0u8..32).collect::<Vec<_>>();
                if self.calls.get() == 3 {
                    expected[0] = 77;
                }
                assert_eq!(image.pixels(), expected);
            } else {
                assert!(pass.image().is_none());
            }
            assert_eq!(pass.scissor(), [0, 0, 32, 8]);
            assert_eq!(pass.vertices().len(), 3);
            assert_eq!(pass.vertices()[2].position, [0., 1., 0., 1.]);
            assert_eq!(pass.vertices()[1].color, [0., 1., 0., 1.]);
            assert_eq!(pass.mask(), 15);
            let viewport = pass.viewport();
            assert_eq!(viewport.region(), [0., 0., 32., 8., 0., 1.]);
            assert_eq!(viewport.transform(), [1., 1., 1., 0., 0., 0., 0., 0.]);
            assert_eq!(viewport.cull, ryubing_color::viewport::Cull::Back);
            let blend = pass.blend();
            let rules = blend.equations.unwrap();
            use ryubing_color::blend::{Factor, Op};
            assert_eq!(rules.rgb.op, Op::Add);
            assert_eq!(rules.rgb.src, Factor::SrcAlpha);
            assert_eq!(rules.rgb.dst, Factor::OneMinusSrcAlpha);
            assert_eq!(rules.alpha.src, Factor::One);
            assert_eq!(rules.alpha.dst, Factor::Zero);
            assert_eq!(blend.constant(), [0.0, 0.75, 0.0, 0.25]);
            use ryubing_draw::render::Stage;
            if self.sampled {
                assert_eq!(pass.program().lengths(), [144, 136]);
                // Each stage uses word 1 of slot 2 with different bindings.
                let latest = self.calls.get() == 3;
                assert_eq!(
                    pass.words(Stage::Vertex),
                    &[if latest { 0.25f32 } else { 0.5f32 }.to_bits()]
                );
                assert_eq!(
                    pass.words(Stage::Fragment),
                    &[if latest { 0.75f32 } else { 1.0f32 }.to_bits()]
                );
            } else {
                assert_eq!(pass.program().lengths(), [136, 136]);
                assert!(pass.words(Stage::Vertex).is_empty());
                assert!(pass.words(Stage::Fragment).is_empty());
            }
            assert!(
                pass.program()
                    .source()
                    .contains("fragment FragmentOut fragmentMain")
            );
            assert_eq!(bytes.len(), 32 * 8 * 4);
            bytes[64..68].copy_from_slice(&[17, 34, 51, 68]);
            if self.fail {
                return Err("Stopped in test backend.");
            }
            Ok(())
        }
    }
    fn shader<const N: usize>(stage: u32, words: [u64; N]) -> Vec<u8> {
        let mut b = vec![0; 80];
        b[0..4].copy_from_slice(&(stage << 10).to_le_bytes());
        if stage == 5 {
            b[72] = 0xf;
        }
        for packet in words.chunks(3) {
            b.extend_from_slice(&0u64.to_le_bytes());
            for &word in packet {
                b.extend_from_slice(&word.to_le_bytes());
            }
        }
        b
    }
    #[test]
    fn real_fifo_registers_fetch_checked_shaders_vertices_and_tiled_pixels() {
        render_triangle(false, None);
    }

    #[test]
    fn indexed_fifo_draw_uses_the_bound_table_to_reorder_real_vertices() {
        render_triangle(true, None);
    }

    #[test]
    fn a_padded_texture_uses_the_bound_uniform_and_ignores_row_padding() {
        render_triangle(true, Some(false));
    }
    #[test]
    fn a_tiled_texture_uses_the_header_index_for_its_sampler() {
        render_triangle(false, Some(true));
    }
    fn render_triangle(indexed: bool, tiled: Option<bool>) {
        let (mut memory, driver, base) = mapped_fixture(5 * PAGE);
        let target = base + 4 * PAGE;
        let vb = base + 3 * PAGE;
        let vertex = if tiled.is_some() {
            shader(
                1,
                [
                    0xefd9_ff80_0807_ff04,
                    0x4c58_0008_0017_0404, // FADD R4,R4,c[2][4]
                    0xeff1_ff80_0707_ff04,
                    0xefd9_ff80_0907_ff04,
                    0xeff1_ff80_0807_ff04,
                    0xe300_0000_0007_000f,
                ],
            )
        } else {
            shader(
                1,
                [
                    0xefd9_ff80_0807_ff04,
                    0xeff1_ff80_0707_ff04,
                    0xefd9_ff80_0907_ff04,
                    0xeff1_ff80_0807_ff04,
                    0xe300_0000_0007_000f,
                ],
            )
        };
        let fragment = shader(
            5,
            if tiled.is_some() {
                [
                    0xe003_ff88_0ff7_ff00,
                    0xe003_ff88_4ff7_ff01,
                    0xc038_0037_aff7_0000,
                    0x4c68_0008_0017_0000, // FMUL R0,R0,c[2][4]
                    0xe300_0000_0007_000f,
                ]
            } else {
                [
                    0xe003_ff88_0ff7_ff00,
                    0xe003_ff88_4ff7_ff01,
                    0xe003_ff88_8ff7_ff02,
                    0xe003_ff88_cff7_ff03,
                    0xe300_0000_0007_000f,
                ]
            },
        );
        memory.write(2 * PAGE, &vertex).unwrap();
        memory.write(3 * PAGE, &fragment).unwrap();
        let verts: [f32; 18] = [
            -1., -1., 1., 0., 0., 1., 1., -1., 0., 1., 0., 1., 0., 1., 0., 0., 1., 1.,
        ];
        let mut bytes: Vec<_> = verts.into_iter().flat_map(f32::to_le_bytes).collect();
        let ib = vb + 0x100;
        if indexed {
            // Rotate the physical order. Only [2,0,1] reconstructs the
            // original positions and colors used by the recording backend.
            bytes.rotate_left(24);
            memory.write(4 * PAGE + 0x100, &[0xff, 3, 1, 2]).unwrap();
        }
        memory.write(4 * PAGE, &bytes).unwrap();
        let mut bindings = Vec::new();
        if let Some(tiled) = tiled {
            let (tic, tsc, cbuf, tex) = (vb + 0x1e0, vb + 0x2e0, vb + 0x180, vb + 0x500);
            let descriptor = [
                0x58d2_4908,
                tex as u32,
                ((tex >> 32) as u32) | if tiled { 0x0060_0000 } else { 0x0040_0000 },
                if tiled { 0x10 } else { 1 },
                0x0080_0003,
                0x8000_0001,
                0,
                0,
            ];
            let sampler: [u32; 8] = [0x0a, 0x51, 0, 0, 0, 0, 0, 0];
            let words = |a: [u32; 8]| a.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
            memory.write(4 * PAGE + 0x200, &words(descriptor)).unwrap();
            memory.write(4 * PAGE + 0x300, &words(sampler)).unwrap();
            // Maxwell within-GOB byte addresses for the first 16 columns
            // of rows zero and one are 0..16 and 16..32 respectively.
            memory.write(4 * PAGE + 0x500, &[0xa5; 512]).unwrap();
            memory
                .write(4 * PAGE + 0x500, &(0..16).collect::<Vec<_>>())
                .unwrap();
            memory
                .write(
                    4 * PAGE + if tiled { 0x510 } else { 0x520 },
                    &(16..32).collect::<Vec<_>>(),
                )
                .unwrap();
            let vertex_buffer = vb + 0x1a0;
            memory
                .write(4 * PAGE + 0x1a4, &0.5f32.to_le_bytes())
                .unwrap();
            memory
                .write(4 * PAGE + 0x184, &1.0f32.to_le_bytes())
                .unwrap();
            bindings.extend([
                (0x2380, 16),
                (0x2384, (vertex_buffer >> 32) as u32),
                (0x2388, vertex_buffer as u32),
                (0x2410, 0x21),
                (0x2380, 16),
                (0x2384, (cbuf >> 32) as u32),
                (0x2388, cbuf as u32),
                (0x238c, 12),
                (0x2390, if tiled { 0x5550_0001 } else { 0x0010_0001 }),
                (0x2490, 0x21),
                (0x2608, 2),
                (0x1234, u32::from(tiled)),
                (0x155c, (tsc >> 32) as u32),
                (0x1560, tsc as u32),
                (0x1564, u32::from(!tiled)),
                (0x1574, (tic >> 32) as u32),
                (0x1578, tic as u32),
                (0x157c, 1),
            ]);
        }
        // The marker is padding, outside the visible rows of the first GOB.
        memory.write(5 * PAGE + 512, &[0xab; 4]).unwrap();
        let mut words = Vec::new();
        for (reg, value) in [
            (0x37cu32, 1),
            (0x800, (target >> 32) as u32),
            (0x804, target as u32),
            (0x808, 32),
            (0x80c, 8),
            (0x810, 0xd5),
            (0x814, 0x20),
            (0x818, 1),
            (0xff4, 32 << 16),
            (0xff8, 8 << 16),
            (0x121c, 1),
            (0x1a00, 0x1111),
            (0x192c, 1),
            (0x0a00, 16f32.to_bits()),
            (0x0a04, (-4f32).to_bits()),
            (0x0a08, 1f32.to_bits()),
            (0x0a0c, 16f32.to_bits()),
            (0x0a10, 4f32.to_bits()),
            (0x0a18, 0x6420),
            (0x0c0c, 1f32.to_bits()),
            (0x1918, 1),
            (0x191c, 0x901),
            (0x1920, 0x405),
            (0x1360, 1),
            (0x1340, 1),
            (0x1344, 0x4302),
            (0x1348, 0x4303),
            (0x134c, 1),
            (0x1350, 2),
            (0x1358, 1),
            (0x1320, 0.75f32.to_bits()),
            (0x1328, 0.25f32.to_bits()),
            (0x1608, (base >> 32) as u32),
            (0x160c, base as u32),
            (0x2044, PAGE as u32),
            (0x2140, 1),
            (0x2144, 2 * PAGE as u32),
            (0x1160, 0x3880_0000),
            (0x1164, 0x3820_0400),
            (0x1c00, 0x1018),
            (0x1c04, (vb >> 32) as u32),
            (0x1c08, vb as u32),
            (0x1c0c, 0),
            (0x1f00, ((vb + 71) >> 32) as u32),
            (0x1f04, (vb + 71) as u32),
        ]
        .into_iter()
        .chain(bindings)
        .chain(if indexed {
            vec![
                (0x17c8, (ib >> 32) as u32),
                (0x17cc, ib as u32),
                (0x17d0, ((ib + 3) >> 32) as u32),
                (0x17d4, (ib + 3) as u32),
                (0x17d8, 0),
                (0x17dc, 1),
                (0x1434, u32::MAX),
                (0x1618, 4),
                (0x17e0, 3),
                (0x1614, 0),
            ]
        } else {
            vec![(0x1618, 4), (0xd74, 0), (0xd78, 3), (0x1614, 0)]
        }) {
            words.extend_from_slice(&((1u32 << 29) | (1 << 16) | (reg >> 2)).to_le_bytes());
            words.extend_from_slice(&value.to_le_bytes());
        }
        memory.write(PAGE, &words).unwrap();
        let entry = GpfifoEntry(base | ((words.len() as u64 / 4) << 42));
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut channel = Channel::new().unwrap();
        let run = |ch: &mut Channel, mem: &mut AddressSpace| {
            ch.submit(
                &driver,
                mem,
                entry,
                0,
                &mut Work::default(),
                &mut sync::Syncpoints::new(),
            )
        };
        channel.graphics(Box::new(Recorder {
            sampled: tiled.is_some(),
            calls: count.clone(),
            fail: true,
        }));
        assert!(run(&mut channel, &mut memory).is_err());
        assert_eq!(count.get(), 1);
        assert_eq!(memory.bytes::<4>(5 * PAGE + 2048).unwrap(), [0; 4]);
        let mut channel = Channel::new().unwrap();
        channel.graphics(Box::new(Recorder {
            sampled: tiled.is_some(),
            calls: count.clone(),
            fail: false,
        }));
        run(&mut channel, &mut memory).unwrap();
        if tiled.is_some() {
            // Keep the descriptor, shader and guest address intact.
            // The next call must still see the new first texel.
            memory.write(4 * PAGE + 0x500, &[77]).unwrap();
            memory
                .write(4 * PAGE + 0x1a4, &0.25f32.to_le_bytes())
                .unwrap();
            memory
                .write(4 * PAGE + 0x184, &0.75f32.to_le_bytes())
                .unwrap();
        }
        run(&mut channel, &mut memory).unwrap();
        assert_eq!(count.get(), 3);
        assert_eq!(
            memory.bytes::<4>(5 * PAGE + 2048).unwrap(),
            [17, 34, 51, 68]
        );
        assert_eq!(memory.bytes::<4>(5 * PAGE + 512).unwrap(), [0xab; 4]);
        if tiled.is_some() {
            // A warm program must re-read its texture metadata. Redirect
            // to the current render target and require a clean rejection.
            memory
                .write(4 * PAGE + 0x204, &(target as u32).to_le_bytes())
                .unwrap();
            assert!(run(&mut channel, &mut memory).is_err());
            assert_eq!(count.get(), 3);
            memory
                .write(4 * PAGE + 0x204, &((vb + 0x500) as u32).to_le_bytes())
                .unwrap();
        }
        // Same address, different shader. It must not reuse the old program.
        memory.write(3 * PAGE + 88, &[0; 8]).unwrap();
        assert!(run(&mut channel, &mut memory).is_err());
        assert_eq!(count.get(), 3);
    }

    #[test]
    fn fifo_clears_and_copies_rgba_without_accessing_a_host_device() {
        let (mut memory, driver, base) = mapped_fixture(3 * PAGE);
        let src = base + PAGE;
        let dst = base + 2 * PAGE;
        let mut words = Vec::new();
        let mut packet = |sub: u32, offset: u32, value: u32| {
            words.extend_from_slice(
                &((1u32 << 29) | (1 << 16) | (sub << 13) | (offset >> 2)).to_le_bytes(),
            );
            words.extend_from_slice(&value.to_le_bytes());
        };
        // One RGBA8 pixel, guest 3D clear on subchannel zero.
        for (reg, value) in [
            (0x37c, 1),
            (0x800, (src >> 32) as u32),
            (0x804, src as u32),
            (0x808, 4),
            (0x80c, 1),
            (0x810, 0xd5),
            (0x814, 0x1000),
            (0x818, 1),
            (0xd80, 1f32.to_bits()),
            (0xd84, 0.5f32.to_bits()),
            (0xd88, 0.25f32.to_bits()),
            (0xd8c, 1f32.to_bits()),
            (0xff4, 1 << 16),
            (0xff8, 1 << 16),
            (0x19d0, 0x3c),
        ] {
            packet(0, reg, value)
        }
        // The 2D engine sees four R8 bytes and moves them to page three.
        for (reg, value) in [
            (0x200, 0xf3),
            (0x204, 1),
            (0x20c, 1),
            (0x214, 4),
            (0x218, 4),
            (0x21c, 1),
            (0x220, (dst >> 32) as u32),
            (0x224, dst as u32),
            (0x230, 0xf3),
            (0x234, 1),
            (0x23c, 1),
            (0x244, 4),
            (0x248, 4),
            (0x24c, 1),
            (0x250, (src >> 32) as u32),
            (0x254, src as u32),
            (0x2ac, 3),
            (0x8b8, 4),
            (0x8bc, 1),
            (0x8c4, 1),
            (0x8cc, 1),
            (0x8dc, 0),
        ] {
            packet(3, reg, value)
        }
        // Scalar and batched inline writes must have the same visible result
        // when a packet contains surplus data. Each destination is four bytes.
        for delta in [16, 24] {
            use dma::inline::*;
            let target = dst + delta;
            for (reg, value) in [
                (LINE_LENGTH, 4),
                (LINE_COUNT, 1),
                (OUT_UPPER, (target >> 32) as u32),
                (OUT_LOWER, target as u32),
                (PITCH_OUT, 4),
                (LAUNCH, LINEAR),
            ] {
                packet(2, reg, value);
            }
            if delta == 16 {
                packet(2, DATA, 0x44332211);
                packet(2, DATA, 0xaabbccdd);
            }
        }
        for word in [
            (3u32 << 29) | (2 << 16) | (2 << 13) | (dma::inline::DATA >> 2),
            0x44332211,
            0xaabbccdd,
        ] {
            words.extend_from_slice(&word.to_le_bytes());
        }
        memory.write(PAGE, &words).unwrap();
        let entry = GpfifoEntry(base | ((words.len() as u64 / 4) << 42));
        let mut channel = Channel::new().unwrap();
        let mut work = Work {
            steps: words.len() / 4,
            ..Work::default()
        };
        channel
            .submit(
                &driver,
                &mut memory,
                entry,
                0,
                &mut work,
                &mut sync::Syncpoints::new(),
            )
            .unwrap();
        assert_eq!(memory.bytes::<4>(2 * PAGE).unwrap(), [255, 128, 64, 255]);
        assert_eq!(memory.bytes::<4>(3 * PAGE).unwrap(), [255, 128, 64, 255]);
        for delta in [16, 24] {
            assert_eq!(
                memory.bytes::<8>(3 * PAGE + delta).unwrap(),
                [0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0]
            );
        }
        assert!(matches!(
            channel.submit(
                &driver,
                &mut memory,
                entry,
                0,
                &mut work,
                &mut sync::Syncpoints::new()
            ),
            Err(Error::Fifo(fifo::Error::InstructionLimit))
        ));
    }
    #[test]
    fn authorizes_whole_writable_objects_only() {
        let mut memory = AddressSpace::new();
        memory
            .map(PAGE, PAGE * 2, State::Heap, Permissions::ReadWrite)
            .unwrap();
        let b = Backing {
            handle: 4,
            object_base: PAGE,
            object_size: (PAGE * 2) as u32,
            address: PAGE + 1,
            size: 1,
            heap_mask: 0,
            flags: 0,
        };
        assert!(authorized(&memory, b));
        assert!(authorized(&memory, Backing { flags: 1, ..b }));
        assert!(!authorized(&memory, Backing { flags: 2, ..b }));
        assert!(!authorized(&memory, Backing { heap_mask: 1, ..b }));
        memory.protect(PAGE * 2, PAGE, Permissions::Read).unwrap();
        assert!(!authorized(&memory, b));
        assert!(!authorized(
            &memory,
            Backing {
                object_base: u64::MAX - 1,
                ..b
            }
        ));
    }
}
