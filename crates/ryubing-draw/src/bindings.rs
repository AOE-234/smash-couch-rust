//! Guest constant buffers and descriptor tables from ThreedClassState,
//! ConstantBufferUpdater, StateUpdater and Constants.TotalGpUniformBuffers.
//! Uploads go straight to checked guest memory. Binding snapshots the base
//! and size, not the upload cursor and never a pointer to a host allocation.

use ryubing_dma::{Access, Error, GuestMemory, Result};

pub use ryubing_sampled as sampled;
use std::sync::{Arc, Weak};

/// Immutable pixels with four-byte row alignment. No device sees a guest pointer or
/// uninitialized row padding. Reuse requires a new read of the entire source.
#[derive(Clone)]
pub struct Image {
    pub(crate) description: sampled::Sampled,
    pixels: Arc<Vec<u8>>,
}
impl Image {
    /// Queue completion alone is insufficient to identify which bytes are
    /// already on the device. A weak key never keeps a pixel buffer alive.
    pub fn upload_key(&self) -> UploadKey {
        UploadKey(Arc::downgrade(&self.pixels))
    }
    pub fn description(&self) -> sampled::Sampled {
        self.description
    }
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

#[derive(Default)]
pub struct UploadKey(Weak<Vec<u8>>);
impl UploadKey {
    pub fn matches(&self, image: &Image) -> bool {
        self.0.ptr_eq(&Arc::downgrade(&image.pixels))
    }
}

// Bound retention separately from the per-draw limits. Following
// Texture.SynchronizeFull, never rely just on an address or a digest.
const MAX_RETAINED: usize = 8 * 1024 * 1024;
#[derive(Default)]
pub(crate) struct ImageCache {
    last: Option<(Vec<u8>, Image)>,
}
impl ImageCache {
    fn hit(&self, desc: sampled::Sampled, raw: &[u8]) -> Option<Image> {
        self.last
            .as_ref()
            .filter(|(before, image)| image.description == desc && before == raw)
            .map(|(_, image)| image.clone())
    }
    fn snapshot(&mut self, raw: &[u8], decoded: usize) -> Option<Vec<u8>> {
        self.last = None;
        if raw.len().checked_add(decoded)? > MAX_RETAINED {
            return None;
        }
        let mut saved = Vec::new();
        saved.try_reserve_exact(raw.len()).ok()?;
        saved.extend_from_slice(raw);
        Some(saved)
    }
}

const HEADER: u32 = 0x2380;
const DATA: u32 = 0x2390;
const BIND: u32 = 0x2410;
const SAMPLER_INDEX: u32 = 0x1234;
const SAMPLER_TABLE: u32 = 0x155c;
const TEXTURE_TABLE: u32 = 0x1574;
const TEXTURE_SLOT: u32 = 0x2608;
const SLOTS: usize = 18;
const MAX_BYTES: u32 = 65536;
const MAX_IMAGE: usize = 32 * 1024 * 1024;
const LIMIT: u64 = 1 << 40;

pub use ryubing_shader_msl::Stage;
fn stage_index(stage: Stage) -> usize {
    match stage {
        Stage::Vertex => 0,
        Stage::Fragment => 4,
    }
}
#[derive(Clone, Copy, Default)]
struct Buffer {
    base: u64,
    bytes: u32,
}
impl Buffer {
    fn range(self, offset: u32, len: u32) -> Result<u64> {
        if self.base & 3 != 0
            || self.bytes == 0
            || self.bytes > MAX_BYTES
            || self
                .base
                .checked_add(u64::from(self.bytes))
                .is_none_or(|end| end > LIMIT)
        {
            return Err(Error::Address);
        }
        if offset & 3 != 0 || offset.checked_add(len).is_none_or(|end| end > self.bytes) {
            return Err(Error::Bounds);
        }
        Ok(self.base + u64::from(offset))
    }
}

#[derive(Default)]
pub struct Bindings {
    control: [u32; 4],
    data: [u32; 16],
    stages: [u32; 5],
    slots: [[Option<Buffer>; SLOTS]; 5],
    textures: [u32; 3],
    samplers: [u32; 3],
    mode: u32,
    texture_slot: u32,
}
fn address(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}
fn bind_offset(offset: u32) -> bool {
    (BIND..=BIND + 4 * 32).contains(&offset) && (offset - BIND).is_multiple_of(32)
}
impl Bindings {
    pub fn handles(offset: u32) -> bool {
        offset & 3 == 0
            && (matches!(offset,HEADER..=0x23cc|SAMPLER_INDEX|SAMPLER_TABLE..=0x1564|TEXTURE_TABLE..=0x157c|TEXTURE_SLOT)
                || bind_offset(offset))
    }
    fn selected(&self) -> Buffer {
        Buffer {
            base: address(self.control[1], self.control[2]),
            bytes: self.control[0],
        }
    }
    pub fn read(&self, offset: u32) -> Result<u32> {
        if !Self::handles(offset) {
            return Err(Error::Register(offset));
        }
        Ok(match offset {
            HEADER..=0x238c => self.control[((offset - HEADER) / 4) as usize],
            DATA..=0x23cc => self.data[((offset - DATA) / 4) as usize],
            SAMPLER_TABLE..=0x1564 => self.samplers[((offset - SAMPLER_TABLE) / 4) as usize],
            TEXTURE_TABLE..=0x157c => self.textures[((offset - TEXTURE_TABLE) / 4) as usize],
            SAMPLER_INDEX => self.mode,
            TEXTURE_SLOT => self.texture_slot,
            _ => self.stages[((offset - BIND) / 32) as usize],
        })
    }
    pub fn write(&mut self, offset: u32, value: u32, memory: &mut dyn GuestMemory) -> Result<()> {
        if !Self::handles(offset) {
            return Err(Error::Register(offset));
        }
        match offset {
            HEADER..=0x238c => self.control[((offset - HEADER) / 4) as usize] = value,
            DATA..=0x23cc => {
                self.store(&value.to_le_bytes(), memory)?;
                self.data[((offset - DATA) / 4) as usize] = value;
            }
            SAMPLER_TABLE..=0x1564 => {
                self.samplers[((offset - SAMPLER_TABLE) / 4) as usize] = value
            }
            TEXTURE_TABLE..=0x157c => {
                self.textures[((offset - TEXTURE_TABLE) / 4) as usize] = value
            }
            SAMPLER_INDEX if value <= 1 => self.mode = value,
            TEXTURE_SLOT if value < SLOTS as u32 => self.texture_slot = value,
            SAMPLER_INDEX | TEXTURE_SLOT => return Err(Error::Flags(value)),
            _ => {
                let slot = ((value >> 4) & 31) as usize;
                if value & !0x1f1 != 0 || slot >= SLOTS {
                    return Err(Error::Flags(value));
                }
                let stage = ((offset - BIND) / 32) as usize;
                let buffer = if value & 1 != 0 {
                    let b = self.selected();
                    b.range(0, 4)?;
                    Some(b)
                } else {
                    None
                };
                self.slots[stage][slot] = buffer;
                self.stages[stage] = value;
            }
        }
        Ok(())
    }

    fn store(&mut self, bytes: &[u8], memory: &mut dyn GuestMemory) -> Result<()> {
        let n = u32::try_from(bytes.len()).map_err(|_| Error::Limit)?;
        let base = self.selected().range(self.control[3], n)?;
        memory.check(base, bytes.len(), Access::Write)?;
        memory.write_tracked(base, bytes)?;
        self.control[3] += n;
        Ok(())
    }

    /// The FIFO's non-incrementing upload advances the constant buffer's
    /// cursor once per word. Check the whole span before the first write.
    pub fn upload(&mut self, words: &[u32], memory: &mut dyn GuestMemory) -> Result<()> {
        let Some(&last) = words.last() else {
            return Ok(());
        };
        if words.len() > MAX_BYTES as usize / 4 {
            return Err(Error::Limit);
        }
        let bytes = words
            .iter()
            .copied()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        self.store(&bytes, memory)?;
        self.data[0] = last;
        Ok(())
    }

    pub fn image(
        &self,
        word: u16,
        target: std::ops::Range<u64>,
        memory: &mut dyn GuestMemory,
    ) -> Result<Image> {
        self.image_cached(word, target, memory, None)
    }

    pub(crate) fn image_cached(
        &self,
        word: u16,
        target: std::ops::Range<u64>,
        memory: &mut dyn GuestMemory,
        mut cache: Option<&mut ImageCache>,
    ) -> Result<Image> {
        use sampled::{Layout, Pool, SamplerIndex};
        let handle = self.constant(Stage::Fragment, self.texture_slot, u32::from(word), memory)?;
        let mode = SamplerIndex::try_from(self.mode).map_err(|_| Error::Flags(self.mode))?;
        let pool = |p: [u32; 3]| Pool {
            base: address(p[0], p[1]),
            maximum_id: p[2],
        };
        let textures = pool(self.textures);
        let mut samplers = pool(self.samplers);
        // StateUpdater uses the texture table limit for linked samplers,
        // even when the two tables have different guest addresses.
        if mode == SamplerIndex::ViaHeaderIndex {
            samplers.maximum_id = textures.maximum_id;
        }
        if textures.maximum_id > i32::MAX as u32 || samplers.maximum_id > i32::MAX as u32 {
            return Err(Error::Bounds);
        }
        let indices =
            sampled::lookup(handle, mode, textures, samplers).map_err(|_| Error::Address)?;
        let mut record = |address| -> Result<[u8; 32]> {
            let mut bytes = [0; 32];
            memory.check(address, bytes.len(), Access::Read)?;
            memory.read(address, &mut bytes)?;
            Ok(bytes)
        };
        let texture = record(indices.texture)?;
        let sampler = record(indices.sampler)?;
        let desc = sampled::decode(&texture, &sampler)
            .map_err(|_| Error::Unsupported("2D texture descriptor"))?;
        let decoded = desc.upload_bytes().map_err(|_| Error::Limit)?;
        // Check the expanded allocation before even reading the image. A
        // 32 MiB encoded texture could otherwise expand to 256 MiB.
        if desc.width > 8192
            || desc.height > 8192
            || desc.span_bytes > MAX_IMAGE as u64
            || decoded > MAX_IMAGE
        {
            return Err(Error::Limit);
        }
        let end = desc
            .base
            .checked_add(desc.span_bytes)
            .ok_or(Error::Address)?;
        if target.start >= target.end || target.end > LIMIT {
            return Err(Error::Bounds);
        }
        if desc.base < target.end && target.start < end {
            return Err(Error::Overlap);
        }
        memory.check_copy(desc.base..end, target)?;
        let size = desc.span_bytes as usize;
        memory.check(desc.base, size, Access::Read)?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(size).map_err(|_| Error::Limit)?;
        raw.resize(size, 0);
        memory.read(desc.base, &mut raw)?;
        // The target and current mappings must pass all checks even on a hit.
        if let Some(previous) = cache.as_ref().and_then(|c| c.hit(desc, &raw)) {
            return Ok(previous);
        }
        let saved = cache.as_mut().and_then(|c| c.snapshot(&raw, decoded));
        let (row, rows) = desc.stored_rows();
        let packed = row.checked_mul(rows).ok_or(Error::Size)?;
        let ordered = match desc.layout {
            Layout::Linear { pitch } => {
                let stride = pitch as usize;
                if row > stride || stride.checked_mul(rows) != Some(raw.len()) {
                    return Err(Error::Layout);
                }
                if stride != row {
                    for y in 1..rows {
                        raw.copy_within(y * stride..y * stride + row, y * row);
                    }
                    raw.truncate(packed);
                }
                raw
            }
            Layout::BlockLinear { gob_blocks_y } => {
                let linear = desc
                    .tiled_layout(gob_blocks_y)
                    .map_err(|_| Error::Layout)?
                    .unswizzle(&raw)
                    .map_err(|_| Error::Layout)?;
                drop(raw);
                linear
            }
        };
        if ordered.len() != packed {
            return Err(Error::Size);
        }
        let pixels = if let Some(c) = desc.format.codec() {
            c.decode(
                &ordered,
                desc.width as usize,
                desc.height as usize,
                MAX_IMAGE,
            )
            .map_err(|_| Error::Layout)?
        } else {
            ordered
        };
        if pixels.len() != decoded {
            return Err(Error::Size);
        }
        let image = Image {
            description: desc,
            pixels: Arc::new(pixels),
        };
        // Publish only fully decoded data. No cached object can be mutated by
        // the caller, and the Metal upload key is set after replaceRegion.
        // A pitch-padded Vec can still own its old capacity after truncate.
        if let (Some(cache), Some(raw)) = (cache, saved)
            && raw.capacity().saturating_add(image.pixels.capacity()) <= MAX_RETAINED
        {
            cache.last = Some((raw, image.clone()));
        }
        Ok(image)
    }

    pub fn constant(
        &self,
        stage: Stage,
        slot: u32,
        word: u32,
        memory: &mut dyn GuestMemory,
    ) -> Result<u32> {
        let b = self.slots[stage_index(stage)]
            .get(slot as usize)
            .copied()
            .flatten()
            .ok_or(Error::Address)?;
        let base = b.range(word.checked_mul(4).ok_or(Error::Bounds)?, 4)?;
        let mut bytes = [0; 4];
        memory.check(base, 4, Access::Read)?;
        memory.read(base, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_dma::Kind;

    struct Ram<const N: usize>([u8; N]);
    impl<const N: usize> GuestMemory for Ram<N> {
        fn check(&self, a: u64, n: usize, _: Access) -> Result<()> {
            if a.checked_add(n as u64).is_some_and(|end| end <= N as u64) {
                Ok(())
            } else {
                Err(Error::Bounds)
            }
        }
        fn write(&mut self, a: u64, b: &[u8]) -> Result<()> {
            self.check(a, b.len(), Access::Write)?;
            self.0[a as usize..][..b.len()].copy_from_slice(b);
            Ok(())
        }
        fn read(&mut self, a: u64, b: &mut [u8]) -> Result<()> {
            self.check(a, b.len(), Access::Read)?;
            b.copy_from_slice(&self.0[a as usize..][..b.len()]);
            Ok(())
        }
        fn kind(&self, _: u64) -> Result<Kind> {
            Ok(Kind::Pitch)
        }
        fn timestamp(&mut self) -> u64 {
            0
        }
    }

    #[test]
    fn compressed_samples_ignore_pitch_padding_and_refresh_after_a_write() {
        for tiled in [false, true] {
            let mut b = Bindings {
                textures: [0, 256, 0],
                samplers: [0, 512, 0],
                ..Default::default()
            };
            b.slots[4][0] = Some(Buffer { base: 0, bytes: 16 });
            let mut m = Ram([0; 2048]);
            let words = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
            let layout = if tiled { 0x0060_0000 } else { 0x0040_0000 };
            let pitch = if tiled { 0x10 } else { 1 };
            let descriptor = words([
                0x58d24924, 1024, layout, pitch, 0x00c00002, 0x80000004, 0, 0,
            ]);
            m.write(256, &descriptor).unwrap();
            m.write(512, &words([0x200a, 0x51, 0, 0, 0, 0, 0, 0]))
                .unwrap();
            m.0[1024..1536].fill(0xa5);
            m.write(1024, &[0, 0xf8, 0, 0, 0, 0, 0, 0]).unwrap();
            let second = if tiled { 1040 } else { 1056 };
            m.write(second, &[0x1f, 0, 0, 0, 0, 0, 0, 0]).unwrap();
            let mut cache = ImageCache::default();
            let image = b
                .image_cached(0, 1792..1824, &mut m, Some(&mut cache))
                .unwrap();
            let uploaded = image.upload_key();
            let again = b
                .image_cached(0, 1792..1824, &mut m, Some(&mut cache))
                .unwrap();
            assert!(uploaded.matches(&again));
            assert!(!UploadKey::default().matches(&again));
            assert!(matches!(
                b.image_cached(0, 1024..1100, &mut m, Some(&mut cache)),
                Err(Error::Overlap)
            ));
            // An independent renderer has never uploaded this image.
            assert!(!uploaded.matches(&b.image(0, 1792..1824, &mut m).unwrap()));
            // Identical source bytes with a different sampler need a new view.
            m.write(512, &0x0au32.to_le_bytes()).unwrap();
            let linear = b
                .image_cached(0, 1792..1824, &mut m, Some(&mut cache))
                .unwrap();
            assert!(!uploaded.matches(&linear));
            assert!(!linear.description().srgb);
            assert_eq!(linear.pixels(), image.pixels());
            assert!(image.description().srgb);
            assert_eq!(image.description().stored_rows(), (8, 2));
            assert_eq!(image.pixels().len(), 60);
            assert_eq!(&image.pixels()[..48], &[255, 0, 0, 255].repeat(12));
            assert_eq!(&image.pixels()[48..], &[0, 0, 255, 255].repeat(3));
            m.write(second, &[0xe0, 0x07]).unwrap();
            let next = b
                .image_cached(0, 1792..1824, &mut m, Some(&mut cache))
                .unwrap();
            assert!(!linear.upload_key().matches(&next));
            assert_eq!(&next.pixels()[48..], &[0, 255, 0, 255].repeat(3));
            assert_eq!(&image.pixels()[48..], &[0, 0, 255, 255].repeat(3));
            assert!(matches!(
                b.image(0, 1024..1100, &mut m),
                Err(Error::Overlap)
            ));
        }
    }

    #[test]
    fn native_images_keep_their_blocks_and_drop_only_the_source_padding() {
        for tiled in [false, true] {
            let mut b = Bindings {
                textures: [0, 256, 0],
                samplers: [0, 512, 0],
                ..Default::default()
            };
            b.slots[4][0] = Some(Buffer { base: 0, bytes: 16 });
            let mut m = Ram([0; 2048]);
            let bytes = |a: [u32; 8]| a.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
            let (word2, word3) = if tiled {
                (0x0060_0000, 0x10)
            } else {
                (0x0040_0000, 2)
            };
            // 7x6 ASTC 6x5. Each of the two rows needs two 16-byte blocks.
            m.write(
                256,
                &bytes([0x58d24951, 1024, word2, word3, 0x00800006, 0x80000005, 0, 0]),
            )
            .unwrap();
            m.write(512, &bytes([0x0a, 0x51, 0, 0, 0, 0, 0, 0]))
                .unwrap();
            m.0[1024..1536].fill(0xa5);
            for (i, offset) in if tiled {
                [0, 32, 16, 48]
            } else {
                [0, 16, 64, 80]
            }
            .into_iter()
            .enumerate()
            {
                m.write(1024 + offset, &[i as u8; 16]).unwrap();
            }
            let before = m.0;
            let image = b.image(0, 1792..1824, &mut m).unwrap();
            assert_eq!(
                image.description().format,
                sampled::Format::Native(sampled::Blocks::Astc6x5)
            );
            assert_eq!(image.description().upload_stride().unwrap(), 32);
            assert_eq!(image.pixels().len(), 64);
            assert!(
                image
                    .pixels()
                    .iter()
                    .enumerate()
                    .all(|(i, p)| usize::from(*p) == i / 16)
            );
            assert_eq!(before, m.0);
        }
    }

    #[test]
    fn source_and_pixels_share_the_retention_budget() {
        let mut c = ImageCache::default();
        assert_eq!(c.snapshot(&[8], MAX_RETAINED - 1).unwrap(), &[8]);
        assert!(c.snapshot(&[8], MAX_RETAINED).is_none());
        assert!(c.snapshot(&[8], usize::MAX).is_none());
    }

    #[test]
    fn huge_decompression_stops_before_reading_or_touching_a_destination() {
        let mut b = Bindings {
            textures: [0, 256, 0],
            samplers: [0, 512, 0],
            ..Default::default()
        };
        b.slots[4][0] = Some(Buffer { base: 0, bytes: 16 });
        let mut m = Ram([0; 1024]);
        let words = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
        m.write(
            256,
            &words([
                0x58d24924,
                0x10000,
                0x0040_0000,
                512,
                0x00801fff,
                0x80001fff,
                0,
                0,
            ]),
        )
        .unwrap();
        m.write(512, &words([0x0a, 0x51, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        let before = m.0;
        assert!(matches!(b.image(0, 768..832, &mut m), Err(Error::Limit)));
        assert_eq!(m.0, before);
    }

    #[test]
    fn a_stage_keeps_its_bound_region_after_the_upload_window_moves() {
        let mut b = Bindings::default();
        let mut m = Ram([0; 64]);
        for (at, value) in [
            (0x2380, 16),
            (0x2384, 0),
            (0x2388, 4),
            (0x238c, 4),
            (0x2394, 77),
            (0x2410, 0x31),
        ] {
            b.write(at, value, &mut m).unwrap();
        }
        b.upload(&[2, 3], &mut m).unwrap();
        assert_eq!(b.read(0x238c), Ok(16));
        assert_eq!(b.read(0x2394), Ok(77));
        assert_eq!(b.read(0x2390), Ok(3));
        b.write(0x2388, 32, &mut m).unwrap();
        b.write(0x238c, 0, &mut m).unwrap();
        b.write(0x2490, 0x31, &mut m).unwrap();
        b.upload(&[12, 45, 98], &mut m).unwrap();
        for (i, n) in [0, 77, 2, 3].into_iter().enumerate() {
            assert_eq!(b.constant(Stage::Vertex, 3, i as u32, &mut m), Ok(n));
        }
        assert_eq!(b.constant(Stage::Fragment, 3, 1, &mut m), Ok(45));
        m.0[36] = 9;
        assert_eq!(b.constant(Stage::Fragment, 3, 1, &mut m), Ok(9));
        b.write(0x2490, 0x30, &mut m).unwrap();
        assert!(b.constant(Stage::Fragment, 3, 1, &mut m).is_err());
        assert_eq!(b.constant(Stage::Vertex, 3, 1, &mut m), Ok(77));
    }
    #[test]
    fn bad_uploads_leave_the_cursor_and_memory_intact() {
        let mut b = Bindings::default();
        let mut m = Ram([4; 64]);
        b.write(0x2380, 8, &mut m).unwrap();
        for (hi, lo, pos, n) in [
            (0, 60, 0, 2),
            (0, 0, 4, 2),
            (0, 0, 1, 1),
            (0, 1, 0, 1),
            (0, 4, u32::MAX, 1),
            (255, u32::MAX - 3, 0, 1),
            (256, 0, 0, 1),
        ] {
            for (at, value) in [(0x2384, hi), (0x2388, lo), (0x238c, pos)] {
                b.write(at, value, &mut m).unwrap();
            }
            assert!(b.upload(&[1, 2][..n], &mut m).is_err());
            assert_eq!(b.read(0x238c), Ok(pos));
            assert_eq!(m.0, [4; 64]);
        }
        for (at, value) in [
            (0x2410, 0x121),
            (0x2410, 3),
            (0x2420, 1),
            (0x23d0, 0),
            (0x2608, 18),
            (0x1234, 2),
            (0x2383, 0),
        ] {
            assert!(b.write(at, value, &mut m).is_err());
        }
    }
}
