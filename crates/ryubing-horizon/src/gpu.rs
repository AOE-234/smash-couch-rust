//! Guest GPU bus. The driver stores guest addresses only. Translate and check
//! every transfer against the current process mappings, including scanout.
//! Unsupported engines stop the batch rather than claiming a completed draw.
use super::memory::{AddressSpace, Permissions, State};
use ryubing_cpu::Memory;
use ryubing_dma as dma;
use ryubing_fifo::{self as fifo, Bus, Engine};
use ryubing_nvmap::{Backing, Driver, GpfifoEntry};
use ryubing_surface::{BufferQueue, Frame, Rect, transform};
use ryubing_texture::Texture;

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
    if b.size == 0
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

struct Mmu<'a> {
    driver: &'a Driver,
    memory: &'a mut AddressSpace,
    timestamp: u64,
}
impl Mmu<'_> {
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
        self.access(address, len, access).map(|_| ())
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
struct Devices<'a> {
    mmu: Mmu<'a>,
    transfer: &'a mut dma::Dma,
    inline: &'a mut Upload,
    classes: &'a mut [u32; 8],
}
fn convert(_: dma::Error) -> fifo::Error {
    fifo::Error::Bus("Invalid GPU transfer or unsupported memory layout.")
}
impl Bus for Devices<'_> {
    fn read(&mut self, engine: Engine, offset: u32) -> fifo::Result<u32> {
        match engine {
            Engine::Dma => self.transfer.read(offset).map_err(convert),
            Engine::InlineToMemory => self.inline.read(offset).map_err(convert),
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
            Engine::Fifo if offset == 0 => {
                // Store the object class on the host. Dispatch still follows
                // the fixed Ryubing DMA/inline subchannel assignment.
                self.classes[0] = value;
                Ok(())
            }
            Engine::Fifo if offset == 0x100 => Ok(()), // NoOperation
            Engine::ThreeD => Err(fifo::Error::Bus("The 3D draw engine is incomplete.")),
            Engine::Compute => Err(fifo::Error::Bus("Compute dispatch is incomplete.")),
            Engine::TwoD => Err(fifo::Error::Bus("The 2D engine is incomplete.")),
            _ => Err(fifo::Error::Bus(
                "That FIFO synchronization command is not available.",
            )),
        }
    }
    fn inline_data(&mut self, engine: Engine, words: &[u32]) -> fifo::Result<()> {
        if engine != Engine::InlineToMemory {
            return Err(fifo::Error::Bus("This engine cannot stream data yet."));
        }
        self.inline
            .load_inline_data(words, &mut self.mmu)
            .map(|_| ())
            .map_err(convert)
    }
}

/// Long-lived method state. Allocate only when a channel first submits work.
pub struct Channel {
    processor: fifo::Processor,
    transfer: dma::Dma,
    inline: Upload,
    classes: [u32; 8],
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
            processor: fifo::Processor::new()?,
            transfer: dma::Dma::new(MAX_TRANSFER as u64),
            inline: Upload::new(bytes(MAX_INLINE)?.into_boxed_slice()),
            classes: [0; 8],
        })
    }
    pub fn submit(
        &mut self,
        driver: &Driver,
        memory: &mut AddressSpace,
        entry: GpfifoEntry,
        counter: u64,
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
            driver,
            memory,
            timestamp: counter.saturating_mul(32),
        };
        let mut bus = Devices {
            mmu,
            transfer: &mut self.transfer,
            inline: &mut self.inline,
            classes: &mut self.classes,
        };
        self.processor
            .process(&mut bus, entry.gpu_address(), &words)?;
        Ok(())
    }
}

/// A read-only copy detached from the queue slot. The guest can reuse its
/// buffer after a successful copy, before a potentially slow drawable arrives.
pub struct Scanout {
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
    fn capture(memory: &mut AddressSpace, driver: &Driver, frame: &Frame) -> Result<Self> {
        let nv = frame.buffer.nv();
        let s = frame.primary();
        let flags = frame.input.transform;
        if nv.surfaces().len() != 1 || s.scan_format != 0 || flags & transform::ROTATE_90 != 0 {
            return Err(Error::Format);
        }
        // Never read an unfinished image. The first implementation supports
        // CPU-complete buffers only, not deferred wait fences.
        if !frame.input.fence.points().is_empty() {
            return Err(Error::Unsupported);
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
                let mut tex = Texture::new(width as usize, height as usize, 4);
                tex.gob_y = n;
                let bytes = tex.layout().map_err(|_| Error::Format)?.guest_size();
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
        driver: &Driver,
        memory: &mut AddressSpace,
    ) -> Result<Option<Self>> {
        if queue.pending() == 0 {
            return Ok(None);
        }
        let frame = queue.acquire(0).map_err(|_| Error::Queue)?;
        let result = Self::capture(memory, driver, &frame);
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
