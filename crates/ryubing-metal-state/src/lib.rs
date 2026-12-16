#![forbid(unsafe_code)]
//! Pure state and transfer helpers for ryubing-metal-state.
//! Ported from the Smash Couch 59.0.0 extract, MIT.
//! Copyright (c) Ryujinx Team and Contributors

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRange,
    Overflow,
    InvalidStride,
    InsufficientSpace,
    Allocation,
    Unsupported3D,
    UnsupportedTexelSize,
    UnsupportedAttachment,
    UnsupportedStencil148,
    InvalidPattern,
    InvalidDepth,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

fn add(a: i32, b: i32) -> Result<i32> {
    a.checked_add(b).ok_or(Error::Overflow)
}

fn mul(a: i32, b: i32) -> Result<i32> {
    a.checked_mul(b).ok_or(Error::Overflow)
}

fn ceil_div(n: i32, d: i32) -> i32 {
    n / d + (n % d != 0) as i32
}

pub mod constants {
    pub const MAX_SHADER_STAGES: i32 = 5;
    pub const MAX_VERTEX_BUFFERS: i32 = 16;
    pub const MAX_UNIFORM_BUFFERS_PER_STAGE: i32 = 18;
    pub const MAX_STORAGE_BUFFERS_PER_STAGE: i32 = 16;
    pub const MAX_TEXTURES_PER_STAGE: i32 = 64;
    pub const MAX_IMAGES_PER_STAGE: i32 = 16;
    pub const MAX_UNIFORM_BUFFER_BINDINGS: i32 = MAX_UNIFORM_BUFFERS_PER_STAGE * MAX_SHADER_STAGES;
    pub const MAX_STORAGE_BUFFER_BINDINGS: i32 = MAX_STORAGE_BUFFERS_PER_STAGE * MAX_SHADER_STAGES;
    pub const MAX_TEXTURE_BINDINGS: i32 = MAX_TEXTURES_PER_STAGE * MAX_SHADER_STAGES;
    pub const MAX_IMAGE_BINDINGS: i32 = MAX_IMAGES_PER_STAGE * MAX_SHADER_STAGES;
    pub const MAX_COLOR_ATTACHMENTS: i32 = 8;
    pub const MAX_VIEWPORTS: i32 = 16;
    pub const MAX_VERTEX_ATTRIBUTES: i32 = 31;
    pub const MIN_RESOURCE_ALIGNMENT: i32 = 16;
    pub const ZERO_BUFFER_INDEX: u32 = MAX_VERTEX_BUFFERS as u32;
    pub const BASE_SET_INDEX: u32 = ZERO_BUFFER_INDEX + 1;
    pub const CONSTANT_BUFFERS_INDEX: u32 = BASE_SET_INDEX;
    pub const STORAGE_BUFFERS_INDEX: u32 = BASE_SET_INDEX + 1;
    pub const TEXTURES_INDEX: u32 = BASE_SET_INDEX + 2;
    pub const IMAGES_INDEX: u32 = BASE_SET_INDEX + 3;
    pub const CONSTANT_BUFFERS_SET_INDEX: u32 = 0;
    pub const STORAGE_BUFFERS_SET_INDEX: u32 = 1;
    pub const TEXTURES_SET_INDEX: u32 = 2;
    pub const IMAGES_SET_INDEX: u32 = 3;
    pub const MAXIMUM_BUFFER_ARGUMENT_TABLE_ENTRIES: u32 = 31;
    pub const MAXIMUM_EXTRA_SETS: u32 = MAXIMUM_BUFFER_ARGUMENT_TABLE_ENTRIES - IMAGES_INDEX;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Texture1D,
    Texture2D,
    Texture3D,
    Texture1DArray,
    Texture2DArray,
    Texture2DMultisample,
    Texture2DMultisampleArray,
    Cubemap,
    CubemapArray,
    TextureBuffer,
}

impl Target {
    pub fn is_multisample(self) -> bool {
        matches!(
            self,
            Self::Texture2DMultisample | Self::Texture2DMultisampleArray
        )
    }

    pub fn has_depth_or_layers(self) -> bool {
        matches!(
            self,
            Self::Texture3D
                | Self::Texture1DArray
                | Self::Texture2DArray
                | Self::Texture2DMultisampleArray
                | Self::Cubemap
                | Self::CubemapArray
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DepthStencilMode {
    Depth,
    Stencil,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Swizzle {
    Red,
    Green,
    Blue,
    Alpha,
    Zero,
    One,
}

pub const IDENTITY: [Swizzle; 4] = [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::Alpha];
pub const CANONICAL_DEPTH: [Swizzle; 4] = [Swizzle::Red, Swizzle::Red, Swizzle::Red, Swizzle::One];

/// F is the renderer's exact guest format identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextureShape<F> {
    pub width: i32,
    pub height: i32,
    pub depth: i32,
    pub levels: i32,
    pub samples: i32,
    pub block_width: i32,
    pub block_height: i32,
    pub bytes_per_pixel: i32,
    pub format: F,
    pub mode: DepthStencilMode,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextureInfo<F> {
    pub shape: TextureShape<F>,
    pub swizzle: [Swizzle; 4],
}

impl<F> TextureInfo<F> {
    pub fn same_allocation_shape(&self, sampled: &Self) -> bool
    where
        F: Eq,
    {
        self.shape.validate().is_ok() && self.shape == sampled.shape
    }

    pub fn has_identity_swizzle(&self) -> bool {
        self.swizzle == IDENTITY
    }

    pub fn has_canonical_depth_swizzle(&self) -> bool {
        self.shape.mode == DepthStencilMode::Depth && self.swizzle == CANONICAL_DEPTH
    }

    pub fn has_admitted_sample_swizzle(&self) -> bool {
        self.has_identity_swizzle() || self.has_canonical_depth_swizzle()
    }
}

impl<F> TextureShape<F> {
    pub fn validate(&self) -> Result<()> {
        if self.width <= 0
            || self.height <= 0
            || self.depth <= 0
            || self.samples <= 0
            || self.block_width <= 0
            || self.block_height <= 0
            || self.bytes_per_pixel <= 0
            || !(1..=32).contains(&self.levels)
        {
            return Err(Error::InvalidRange);
        }
        Ok(())
    }

    pub fn is_compressed(&self) -> bool {
        (self.block_width | self.block_height) != 1
    }

    pub fn layers(&self) -> Result<i32> {
        self.validate()?;
        Ok(match self.target {
            Target::Texture2DArray | Target::Texture2DMultisampleArray | Target::CubemapArray => {
                self.depth
            }
            Target::Cubemap => 6,
            _ => 1,
        })
    }

    pub fn depth_or_layers(&self) -> Result<i32> {
        let layers = self.layers()?;
        Ok(if self.target == Target::Texture3D {
            self.depth
        } else {
            layers
        })
    }

    pub fn mip_extent(&self, level: i32) -> Result<(i32, i32, i32)> {
        let layers = self.layers()?;
        if !(0..self.levels).contains(&level) {
            return Err(Error::InvalidRange);
        }
        let dim = |n: i32| (n >> level).max(1);
        let z = if self.target == Target::Texture3D {
            dim(self.depth)
        } else {
            layers
        };
        Ok((dim(self.width), dim(self.height), z))
    }

    pub fn mip_stride(&self, level: i32) -> Result<i32> {
        let (width, _, _) = self.mip_extent(level)?;
        let raw = mul(ceil_div(width, self.block_width), self.bytes_per_pixel)?;
        mul(ceil_div(raw, 4), 4)
    }

    pub fn mip_size_2d(&self, level: i32) -> Result<i32> {
        let (_, height, _) = self.mip_extent(level)?;
        mul(self.mip_stride(level)?, ceil_div(height, self.block_height))
    }

    pub fn mip_size(&self, level: i32) -> Result<i32> {
        let (_, _, z) = self.mip_extent(level)?;
        mul(self.mip_size_2d(level)?, z)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Transfer {
    pub layer: i32,
    pub level: i32,
    pub layers: i32,
    pub levels: i32,
    /// Capacity starting at offset, in interleaved staging bytes.
    pub available_bytes: i32,
    pub offset: i32,
    /// Guest bytes per row across all selected mips. Zero selects each mip's stride.
    pub stride: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DepthStencilSlice {
    pub layer: i32,
    pub level: i32,
    pub width: i32,
    pub height: i32,
    pub offset: i32,
    pub row_bytes: i32,
    pub bytes: i32,
    /// Relative to the start of the selected guest data.
    pub guest_offset: i32,
    pub guest_row_bytes: i32,
    pub guest_bytes: i32,
}

#[derive(Debug)]
pub struct DepthStencilLayout {
    first: Vec<DepthStencilSlice>,
    layers: i32,
    staging_bytes: i32,
    guest_bytes: i32,
}

impl DepthStencilLayout {
    pub fn new<F>(info: &TextureShape<F>, t: Transfer) -> Result<Self> {
        if info.target == Target::Texture3D {
            return Err(Error::Unsupported3D);
        }
        if t.layer < 0
            || t.level < 0
            || t.layers <= 0
            || t.levels <= 0
            || t.available_bytes < 0
            || t.offset < 0
            || t.stride < 0
            || add(t.layer, t.layers)? > info.layers()?
            || add(t.level, t.levels)? > info.levels
        {
            return Err(Error::InvalidRange);
        }
        let scale = match info.bytes_per_pixel {
            4 => 2,
            8 => 1,
            _ => return Err(Error::UnsupportedTexelSize),
        };
        let mut first = Vec::new();
        first
            .try_reserve_exact(t.levels as usize)
            .map_err(|_| Error::Allocation)?;
        let mut used = 0;
        for level in t.level..t.level + t.levels {
            let (width, height, _) = info.mip_extent(level)?;
            let stride = if t.stride == 0 {
                info.mip_stride(level)?
            } else {
                t.stride
            };
            let row_bytes = mul(stride, scale)?;
            if row_bytes < mul(width, 8)? || row_bytes % 8 != 0 {
                return Err(Error::InvalidStride);
            }
            let bytes = mul(row_bytes, height)?;
            let end = add(used, mul(bytes, t.layers)?)?;
            if end > t.available_bytes {
                return Err(Error::InsufficientSpace);
            }
            add(t.offset, end)?;
            first.push(DepthStencilSlice {
                layer: t.layer,
                level,
                width,
                height,
                offset: add(t.offset, used)?,
                row_bytes,
                bytes,
                guest_offset: used / scale,
                guest_row_bytes: stride,
                guest_bytes: bytes / scale,
            });
            used = end;
        }
        Ok(Self {
            first,
            layers: t.layers,
            staging_bytes: used,
            guest_bytes: used / scale,
        })
    }

    pub fn staging_bytes(&self) -> i32 {
        self.staging_bytes
    }
    pub fn guest_bytes(&self) -> i32 {
        self.guest_bytes
    }

    pub fn slices(&self) -> impl Iterator<Item = DepthStencilSlice> + '_ {
        self.first.iter().copied().flat_map(move |s| {
            (0..self.layers).map(move |i| DepthStencilSlice {
                layer: s.layer + i,
                offset: s.offset + i * s.bytes,
                guest_offset: s.guest_offset + i * s.guest_bytes,
                ..s
            })
        })
    }
}

/// Logical word operations only. The caller supplies the bit order and byte order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum D24Packing {
    DepthLow,
    DepthHigh,
}

impl D24Packing {
    pub const MAX: u32 = 0x00ff_ffff;

    pub fn split(self, word: u32) -> (u32, u8) {
        match self {
            Self::DepthLow => (word & Self::MAX, (word >> 24) as u8),
            Self::DepthHigh => (word >> 8, (word & 0xff) as u8),
        }
    }

    pub fn pack(self, depth: u32, stencil: u8) -> Result<u32> {
        if depth > Self::MAX {
            return Err(Error::InvalidDepth);
        }
        let s = u32::from(stencil);
        Ok(match self {
            Self::DepthLow => depth | (s << 24),
            Self::DepthHigh => (depth << 8) | s,
        })
    }

    pub fn unpack_unorm(self, word: u32) -> (f32, u8) {
        let (d, s) = self.split(word);
        (d as f32 / Self::MAX as f32, s)
    }

    /// The extract supplies no float-to-D24 quantization rule.
    pub fn pack_unorm(
        self,
        depth: f32,
        stencil: u8,
        quantize: impl FnOnce(f32) -> u32,
    ) -> Result<u32> {
        if !(0.0..=1.0).contains(&depth) {
            return Err(Error::InvalidDepth);
        }
        self.pack(quantize(depth), stencil)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PixelFormat {
    Invalid,
    Depth16Unorm,
    Depth32Float,
    Stencil8,
    Depth24UnormStencil8,
    Depth32FloatStencil8,
    Other(u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DepthStencilState<S> {
    pub depth_compare: Compare,
    pub depth_write: bool,
    pub stencil_test: bool,
    pub front: S,
    pub back: S,
}

impl<S: Copy> DepthStencilState<S> {
    pub fn effective(&self, format: PixelFormat) -> Result<Self> {
        use PixelFormat::*;
        let (depth, stencil) = match format {
            Invalid => (false, false),
            Depth16Unorm | Depth32Float => (true, false),
            Stencil8 => (false, true),
            Depth24UnormStencil8 | Depth32FloatStencil8 => (true, true),
            Other(_) => return Err(Error::UnsupportedAttachment),
        };
        let mut state = *self;
        if !stencil {
            state.stencil_test = false;
        }
        if !depth {
            state.depth_compare = Compare::Always;
            state.depth_write = false;
        }
        Ok(state)
    }
}

/// Only construct from complete observations. A missing native handle is zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeTexture {
    pub handle: u64,
    pub format: PixelFormat,
    pub is_2d: bool,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
    pub samples: u64,
    pub levels: u64,
    pub array_length: u64,
    pub storage_mode: u64,
    pub hazard_tracking_mode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SnapshotExtent {
    width: i32,
    height: i32,
    pixels: i64,
    guest_bytes: i64,
    native_bytes: i64,
}

impl SnapshotExtent {
    pub const MAX_WIDTH: i32 = 1920;
    pub const MAX_HEIGHT: i32 = 1080;
    pub const NATIVE_BYTES_PER_PIXEL: i64 = 8;
    pub const MEMORYLESS: u64 = 3;
    pub const TRACKED: u64 = 2;

    pub fn new(width: i32, height: i32, guest_bytes_per_pixel: i32) -> Result<Self> {
        if width <= 0 || height <= 0 || guest_bytes_per_pixel <= 0 {
            return Err(Error::InvalidRange);
        }
        let pixels = i64::from(width)
            .checked_mul(i64::from(height))
            .ok_or(Error::Overflow)?;
        let bytes = |bpp| pixels.checked_mul(bpp).ok_or(Error::Overflow);
        let guest_bytes = bytes(i64::from(guest_bytes_per_pixel))?;
        let native_bytes = bytes(Self::NATIVE_BYTES_PER_PIXEL)?;
        if width > Self::MAX_WIDTH || height > Self::MAX_HEIGHT {
            return Err(Error::InvalidRange);
        }
        Ok(Self {
            width,
            height,
            pixels,
            guest_bytes,
            native_bytes,
        })
    }

    pub fn width(self) -> i32 {
        self.width
    }
    pub fn height(self) -> i32 {
        self.height
    }
    pub fn pixel_count(self) -> i64 {
        self.pixels
    }
    pub fn guest_bytes(self) -> i64 {
        self.guest_bytes
    }
    pub fn native_bytes(self) -> i64 {
        self.native_bytes
    }

    pub fn matches_native_extent(self, width: u64, height: u64) -> bool {
        width == self.width as u64 && height == self.height as u64
    }

    pub fn matches_native_depth_texture(self, t: &NativeTexture, expected: PixelFormat) -> bool {
        t.handle != 0
            && expected != PixelFormat::Invalid
            && t.format == expected
            && t.is_2d
            && self.matches_native_extent(t.width, t.height)
            && t.depth == 1
            && t.samples == 1
            && t.levels == 1
            && t.array_length == 1
            && t.storage_mode != Self::MEMORYLESS
            && t.hazard_tracking_mode == Self::TRACKED
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShaderStage {
    Vertex,
    Fragment,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    Msl,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShaderSource<'a> {
    pub stage: ShaderStage,
    pub language: Language,
    pub code: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ResourceType {
    UniformBuffer,
    StorageBuffer,
    Texture,
    Sampler,
    TextureAndSampler,
    Image,
    BufferTexture,
    BufferImage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Stages(pub u8);

impl Stages {
    pub const NONE: Self = Self(0);
    pub const COMPUTE: Self = Self(1);
    pub const VERTEX: Self = Self(2);
    pub const TESSELLATION_CONTROL: Self = Self(4);
    pub const TESSELLATION_EVALUATION: Self = Self(8);
    pub const GEOMETRY: Self = Self(16);
    pub const FRAGMENT: Self = Self(32);

    pub fn allows_uniform(self) -> bool {
        let graphics = Self::VERTEX.0 | Self::FRAGMENT.0;
        self.0 & graphics != 0 && self.0 & !(graphics | Self::COMPUTE.0) == 0
    }
}

impl std::ops::BitOr for Stages {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceUsage {
    pub binding: i32,
    pub array_length: i32,
    pub kind: ResourceType,
    pub stages: Stages,
    pub write: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceCounts {
    pub sets: usize,
    pub uniforms: usize,
    pub storage: usize,
    pub textures: usize,
    pub images: usize,
}

impl ResourceCounts {
    pub fn from_sets(sets: &[&[ResourceUsage]]) -> Option<Self> {
        let [u, s, t, i] = sets else { return None };
        Some(Self {
            sets: sets.len(),
            uniforms: u.len(),
            storage: s.len(),
            textures: t.len(),
            images: i.len(),
        })
    }
}

pub fn allows_program(shaders: &[ShaderSource<'_>], sets: &[&[ResourceUsage]]) -> bool {
    use constants::{MAX_TEXTURES_PER_STAGE, MAX_UNIFORM_BUFFER_BINDINGS};
    let [v, f] = shaders else { return false };
    let [uniforms, storage, textures, images] = sets else {
        return false;
    };
    if v.stage != ShaderStage::Vertex
        || f.stage != ShaderStage::Fragment
        || shaders
            .iter()
            .any(|s| s.language != Language::Msl || s.code.trim().is_empty())
        || !(1..=MAX_UNIFORM_BUFFER_BINDINGS as usize).contains(&uniforms.len())
        || !storage.is_empty()
        || !images.is_empty()
        || !(1..=2 * MAX_TEXTURES_PER_STAGE as usize).contains(&textures.len())
    {
        return false;
    }
    let mut previous = -1;
    for u in uniforms.iter() {
        if u.binding <= previous
            || u.binding >= MAX_UNIFORM_BUFFER_BINDINGS
            || u.array_length != 1
            || u.kind != ResourceType::UniformBuffer
            || u.write
            || !u.stages.allows_uniform()
            || (u.stages.0 & Stages::COMPUTE.0 != 0 && u.binding != 0)
        {
            return false;
        }
        previous = u.binding;
    }
    let (mut vertex, mut fragment) = (0, 0);
    for u in textures.iter() {
        if u.array_length != 1 || u.kind != ResourceType::TextureAndSampler || u.write {
            return false;
        }
        match u.stages {
            Stages::VERTEX
                if fragment == 0 && vertex < MAX_TEXTURES_PER_STAGE && u.binding == vertex =>
            {
                vertex += 1
            }
            Stages::FRAGMENT
                if fragment < MAX_TEXTURES_PER_STAGE && u.binding == 128 + fragment =>
            {
                fragment += 1
            }
            _ => return false,
        }
    }
    true
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingEvidence {
    pub set: i32,
    pub segment_binding: i32,
    pub count: i32,
    pub is_array: bool,
    pub kind: ResourceType,
    pub stages: Stages,
    pub actual_binding: i32,
    pub grouped_offset: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeedbackFailure<'a> {
    pub potential_alias: bool,
    pub binding: BindingEvidence,
    pub attachment_role: Option<&'a str>,
}

impl FeedbackFailure<'_> {
    /// Diagnostic filter only. The alternate stencil-148 matcher was omitted.
    pub fn recovered_depth_alias(&self) -> Result<bool> {
        let b = self.binding;
        if !self.potential_alias
            || b.set != 2
            || b.segment_binding != 128
            || !matches!(b.count, 2 | 3)
            || b.is_array
            || b.kind != ResourceType::TextureAndSampler
            || b.stages != Stages::FRAGMENT
            || !self
                .attachment_role
                .is_some_and(|r| r.starts_with("depth/stencil:"))
            || !(0..b.count).contains(&b.grouped_offset)
            || b.actual_binding != 128 + b.grouped_offset
        {
            return Ok(false);
        }
        if b.grouped_offset == b.count - 1 {
            Ok(true)
        } else {
            Err(Error::UnsupportedStencil148)
        }
    }
}

#[derive(Debug, Default)]
pub struct SnapshotEvidence {
    rejection: AtomicBool,
    encoded: AtomicBool,
}

pub static SNAPSHOT_EVIDENCE: SnapshotEvidence = SnapshotEvidence {
    rejection: AtomicBool::new(false),
    encoded: AtomicBool::new(false),
};

impl SnapshotEvidence {
    fn claim(flag: &AtomicBool) -> bool {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn try_claim_rejection(
        &self,
        configured: &str,
        program_present: bool,
        failure: Option<&FeedbackFailure<'_>>,
    ) -> Result<bool> {
        if configured.trim().is_empty() || !program_present {
            return Ok(false);
        }
        let Some(failure) = failure else {
            return Ok(false);
        };
        Ok(failure.recovered_depth_alias()? && Self::claim(&self.rejection))
    }

    pub fn encoded_pending(&self, configured: &str) -> bool {
        !self.encoded.load(Ordering::SeqCst) && !configured.trim().is_empty()
    }

    /// Call only after the renderer actually encoded the admitted draw.
    pub fn try_claim_encoded(&self, configured: &str) -> bool {
        !configured.trim().is_empty() && Self::claim(&self.encoded)
    }
}

#[derive(Debug)]
pub struct IndexBufferPattern<'a> {
    primitive_vertices: i32,
    primitive_vertices_out: i32,
    base: i32,
    offsets: &'a [i32],
    stride: i32,
    repeat_start: bool,
    cache: Vec<i32>,
}

#[derive(Debug)]
pub struct IndexExpansion<'a> {
    pub index_count: i32,
    pub indices: &'a [i32],
    pub upload_offset: i32,
    pub appended: &'a [i32],
}

impl<'a> IndexBufferPattern<'a> {
    pub fn new(
        primitive_vertices: i32,
        primitive_vertices_out: i32,
        base: i32,
        offsets: &'a [i32],
        stride: i32,
        repeat_start: bool,
    ) -> Result<Self> {
        let width = i32::try_from(offsets.len()).map_err(|_| Error::Overflow)?;
        if primitive_vertices <= 0
            || !(1..=width).contains(&primitive_vertices_out)
            || base < 0
            || stride <= 0
        {
            return Err(Error::InvalidPattern);
        }
        Ok(Self {
            primitive_vertices,
            primitive_vertices_out,
            base,
            offsets,
            stride,
            repeat_start,
            cache: Vec::new(),
        })
    }

    pub fn primitive_vertices(&self) -> i32 {
        self.primitive_vertices
    }
    pub fn primitive_vertices_out(&self) -> i32 {
        self.primitive_vertices_out
    }
    pub fn cached_indices(&self) -> &[i32] {
        &self.cache
    }

    pub fn primitive_count(&self, vertex_count: i32) -> Result<i32> {
        if vertex_count < 0 {
            return Err(Error::InvalidRange);
        }
        Ok(((vertex_count - self.base) / self.stride).max(0))
    }

    pub fn converted_count(&self, index_count: i32) -> Result<i32> {
        mul(
            self.primitive_count(index_count)?,
            self.offsets.len() as i32,
        )
    }

    pub fn expand(&mut self, vertex_count: i32, capacity_bytes: i32) -> Result<IndexExpansion<'_>> {
        if capacity_bytes < 0 {
            return Err(Error::InvalidRange);
        }
        let count = self.primitive_count(vertex_count)?;
        let index_count = mul(count, self.primitive_vertices_out)?;
        let needed = self.converted_count(vertex_count)?;
        if mul(needed, 4)? > capacity_bytes {
            return Err(Error::InsufficientSpace);
        }

        let offsets = &self.offsets[(self.repeat_start as usize)..];
        if count != 0 {
            let last = add(self.base, mul(count - 1, self.stride)?)?;
            for &delta in offsets {
                if add(self.base, delta)? < 0 || add(last, delta)? >= vertex_count {
                    return Err(Error::InvalidPattern);
                }
            }
        }

        let needed = needed as usize;
        let old = self.cache.len();
        let start = old.min(needed);
        let upload_offset = mul(start as i32, 4)?;
        if needed > old {
            self.cache
                .try_reserve_exact(needed - old)
                .map_err(|_| Error::Allocation)?;
            let old_count = (old / self.offsets.len()) as i32;
            for i in old_count..count {
                let index = self.base + i * self.stride;
                if self.repeat_start {
                    self.cache.push(0);
                }
                for &delta in offsets {
                    self.cache.push(index + delta);
                }
            }
        }
        Ok(IndexExpansion {
            index_count,
            indices: &self.cache[..needed],
            upload_offset,
            appended: &self.cache[start..needed],
        })
    }
}

#[derive(Debug)]
pub struct BitMap {
    bits: i32,
    words: Vec<u64>,
}

impl BitMap {
    pub const WORD_BITS: i32 = 64;

    pub fn new(bits: i32) -> Result<Self> {
        if bits < 0 {
            return Err(Error::InvalidRange);
        }
        let len = ceil_div(bits, Self::WORD_BITS) as usize;
        let mut words = Vec::new();
        words
            .try_reserve_exact(len)
            .map_err(|_| Error::Allocation)?;
        words.resize(len, 0);
        Ok(Self { bits, words })
    }

    fn bit(&self, bit: i32) -> Result<(usize, u64)> {
        if !(0..self.bits).contains(&bit) {
            return Err(Error::InvalidRange);
        }
        Ok(((bit / 64) as usize, 1u64 << (bit % 64)))
    }

    fn masks(bits: i32, start: i32, end: i32) -> Result<impl Iterator<Item = (usize, u64)>> {
        if start < 0 || start > end || end >= bits {
            return Err(Error::InvalidRange);
        }
        let (a, b) = ((start / 64) as usize, (end / 64) as usize);
        let left = u64::MAX << (start % 64);
        let right = u64::MAX >> (63 - end % 64);
        Ok((a..=b).map(move |i| {
            let lo = if i == a { left } else { u64::MAX };
            let hi = if i == b { right } else { u64::MAX };
            (i, lo & hi)
        }))
    }

    pub fn any_set(&self) -> bool {
        self.words.iter().any(|&w| w != 0)
    }

    pub fn is_set(&self, bit: i32) -> Result<bool> {
        let (i, mask) = self.bit(bit)?;
        Ok(self.words[i] & mask != 0)
    }

    /// Both endpoints are inclusive.
    pub fn any_in_range(&self, start: i32, end: i32) -> Result<bool> {
        Ok(Self::masks(self.bits, start, end)?.any(|(i, mask)| self.words[i] & mask != 0))
    }

    pub fn set(&mut self, bit: i32) -> Result<bool> {
        let (i, mask) = self.bit(bit)?;
        let changed = self.words[i] & mask == 0;
        self.words[i] |= mask;
        Ok(changed)
    }

    pub fn set_range(&mut self, start: i32, end: i32) -> Result<()> {
        for (i, mask) in Self::masks(self.bits, start, end)? {
            self.words[i] |= mask;
        }
        Ok(())
    }

    pub fn clear(&mut self, bit: i32) -> Result<()> {
        let (i, mask) = self.bit(bit)?;
        self.words[i] &= !mask;
        Ok(())
    }

    pub fn clear_all(&mut self) {
        self.words.fill(0);
    }

    pub fn clear_words(&mut self, start: i32, end: i32) -> Result<()> {
        if start < 0 || start > end || end as usize >= self.words.len() {
            return Err(Error::InvalidRange);
        }
        self.words[start as usize..=end as usize].fill(0);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Debug)]
pub struct BufferUsageBitmap {
    bitmap: BitMap,
    size: i32,
    granularity: i32,
    write_offset: i32,
    bits_per_cb: i32,
    slots: i32,
}

impl BufferUsageBitmap {
    pub fn new(size: i32, granularity: i32, slots: i32) -> Result<Self> {
        if size < 0 || granularity <= 0 || slots <= 0 {
            return Err(Error::InvalidRange);
        }
        let write_offset = ceil_div(size, granularity);
        let bits_per_cb = mul(ceil_div(mul(write_offset, 2)?, 64), 64)?;
        let bitmap = BitMap::new(mul(bits_per_cb, slots)?)?;
        Ok(Self {
            bitmap,
            size,
            granularity,
            write_offset,
            bits_per_cb,
            slots,
        })
    }

    pub fn write_bit_offset(&self) -> i32 {
        self.write_offset
    }
    pub fn bits_per_command_buffer(&self) -> i32 {
        self.bits_per_cb
    }

    fn base(&self, cb: i32) -> Result<i32> {
        if !(0..self.slots).contains(&cb) {
            return Err(Error::InvalidRange);
        }
        mul(cb, self.bits_per_cb)
    }

    fn range(&self, offset: i32, size: i32, access: Access) -> Result<Option<(i32, i32)>> {
        if offset < 0 || size < 0 {
            return Err(Error::InvalidRange);
        }
        if size == 0 {
            return Ok(None);
        }
        let end = add(offset, size)?;
        if end > self.size {
            return Err(Error::InvalidRange);
        }
        let plane = if access == Access::Write {
            self.write_offset
        } else {
            0
        };
        Ok(Some((
            plane + offset / self.granularity,
            plane + (end - 1) / self.granularity,
        )))
    }

    pub fn add(&mut self, cb: i32, offset: i32, size: i32, access: Access) -> Result<()> {
        let base = self.base(cb)?;
        if offset < 0 || size < 0 {
            return Err(Error::InvalidRange);
        }
        if offset >= self.size || size == 0 {
            return Ok(());
        }
        let size = size.min(self.size - offset);
        if let Some((a, b)) = self.range(offset, size, access)? {
            self.bitmap.set_range(base + a, base + b)?;
        }
        Ok(())
    }

    pub fn overlaps(&self, cb: i32, offset: i32, size: i32, access: Access) -> Result<bool> {
        let base = self.base(cb)?;
        let Some((a, b)) = self.range(offset, size, access)? else {
            return Ok(false);
        };
        self.bitmap.any_in_range(base + a, base + b)
    }

    pub fn overlaps_any(&self, offset: i32, size: i32, access: Access) -> Result<bool> {
        let Some((a, b)) = self.range(offset, size, access)? else {
            return Ok(false);
        };
        for cb in 0..self.slots {
            let base = self.base(cb)?;
            if self.bitmap.any_in_range(base + a, base + b)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn clear(&mut self, cb: i32) -> Result<()> {
        let start = self.base(cb)? / 64;
        let words = self.bits_per_cb / 64;
        if words != 0 {
            self.bitmap.clear_words(start, start + words - 1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape() -> TextureShape<u8> {
        TextureShape {
            width: 9,
            height: 5,
            depth: 3,
            levels: 4,
            samples: 1,
            block_width: 1,
            block_height: 1,
            bytes_per_pixel: 4,
            format: 7,
            mode: DepthStencilMode::Depth,
            target: Target::Texture2DArray,
        }
    }

    fn transfer() -> Transfer {
        Transfer {
            layer: 1,
            level: 1,
            layers: 2,
            levels: 3,
            available_bytes: 176,
            offset: 11,
            stride: 0,
        }
    }

    #[test]
    fn gal_blocks_and_targets() -> Result<()> {
        let mut s = TextureShape {
            block_width: 4,
            block_height: 4,
            bytes_per_pixel: 3,
            ..shape()
        };
        assert_eq!(s.mip_stride(0)?, 12);
        assert_eq!(s.mip_size_2d(0)?, 24);
        assert_eq!(s.mip_size(0)?, 72);
        s.target = Target::Texture3D;
        assert_eq!(s.mip_extent(1)?, (4, 2, 1));
        assert_eq!(s.mip_size(1)?, 4);
        s.target = Target::Cubemap;
        assert_eq!(s.layers()?, 6);
        s.target = Target::CubemapArray;
        assert_eq!(s.layers()?, 3);
        s.target = Target::Texture1DArray;
        assert_eq!(s.layers()?, 1);
        assert!(s.mip_stride(-1).is_err());
        s.block_width = 0;
        assert!(s.mip_stride(0).is_err());
        Ok(())
    }

    #[test]
    fn mip_major_scaled_and_padded() -> Result<()> {
        let t = transfer();
        let p = DepthStencilLayout::new(&shape(), t)?;
        assert_eq!((p.staging_bytes(), p.guest_bytes()), (176, 88));
        let got: Vec<_> = p
            .slices()
            .map(|s| {
                (
                    s.level,
                    s.layer,
                    s.offset,
                    s.row_bytes,
                    s.bytes,
                    s.guest_offset,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (1, 1, 11, 32, 64, 0),
                (1, 2, 75, 32, 64, 32),
                (2, 1, 139, 16, 16, 64),
                (2, 2, 155, 16, 16, 72),
                (3, 1, 171, 8, 8, 80),
                (3, 2, 179, 8, 8, 84),
            ]
        );
        let padded = Transfer {
            stride: 20,
            available_bytes: 320,
            ..t
        };
        let a = DepthStencilLayout::new(&shape(), padded)?;
        let wide = TextureShape {
            bytes_per_pixel: 8,
            ..shape()
        };
        let b = DepthStencilLayout::new(
            &wide,
            Transfer {
                stride: 40,
                ..padded
            },
        )?;
        assert_eq!((a.guest_bytes(), b.guest_bytes()), (160, 320));
        assert_eq!(a.staging_bytes(), 320);
        assert_eq!(b.slices().last().unwrap().offset, 291);
        Ok(())
    }

    #[test]
    fn invalid_transfers() {
        let t = transfer();
        for bad in [
            Transfer { layer: -1, ..t },
            Transfer { layers: 3, ..t },
            Transfer { level: 2, ..t },
            Transfer { levels: 0, ..t },
            Transfer { stride: 12, ..t },
            Transfer { stride: 17, ..t },
            Transfer {
                available_bytes: 175,
                ..t
            },
            Transfer {
                offset: i32::MAX,
                ..t
            },
            Transfer {
                stride: i32::MAX,
                ..t
            },
            Transfer {
                level: i32::MAX,
                ..t
            },
        ] {
            assert!(DepthStencilLayout::new(&shape(), bad).is_err());
        }
        for s in [
            TextureShape {
                target: Target::Texture3D,
                ..shape()
            },
            TextureShape {
                bytes_per_pixel: 2,
                ..shape()
            },
            TextureShape {
                levels: 33,
                ..shape()
            },
            TextureShape {
                width: i32::MAX,
                ..shape()
            },
        ] {
            assert!(DepthStencilLayout::new(&s, t).is_err());
        }
    }

    #[test]
    fn explicit_packing() -> Result<()> {
        use D24Packing::*;
        assert_eq!(DepthLow.split(0xab12_3456), (0x123456, 0xab));
        assert_eq!(DepthHigh.pack(0x123456, 0xab)?, 0x1234_56ab);
        assert_eq!(DepthHigh.unpack_unorm(0xffff_ff03), (1.0, 3));
        assert_eq!(DepthLow.pack_unorm(0.0, 5, |_| 0)?, 0x0500_0000);
        assert!(DepthHigh.pack(1 << 24, 0).is_err());
        assert!(DepthLow.pack_unorm(f32::NAN, 0, |_| 0).is_err());
        Ok(())
    }

    #[test]
    fn attachment_and_snapshot() -> Result<()> {
        use PixelFormat::*;
        let state = DepthStencilState {
            depth_compare: Compare::LessEqual,
            depth_write: true,
            stencil_test: true,
            front: 3,
            back: 8,
        };
        let s = state.effective(Stencil8)?;
        assert!(s.stencil_test && !s.depth_write && s.depth_compare == Compare::Always);
        assert!(!state.effective(Depth16Unorm)?.stencil_test);
        assert_eq!(state.effective(Depth32FloatStencil8)?, state);
        assert!(state.effective(Other(7)).is_err());

        let info = TextureInfo {
            shape: shape(),
            swizzle: IDENTITY,
        };
        let mut view = TextureInfo {
            swizzle: CANONICAL_DEPTH,
            ..info
        };
        assert!(info.same_allocation_shape(&view) && view.has_admitted_sample_swizzle());
        view.shape.mode = DepthStencilMode::Stencil;
        assert!(!view.has_admitted_sample_swizzle() && !info.same_allocation_shape(&view));

        let e = SnapshotExtent::new(1920, 1080, 4)?;
        assert_eq!(
            (e.pixel_count(), e.guest_bytes(), e.native_bytes()),
            (2_073_600, 8_294_400, 16_588_800)
        );
        assert!(SnapshotExtent::new(1921, 1, 4).is_err());
        assert!(SnapshotExtent::new(1, 1081, 4).is_err());
        assert!(SnapshotExtent::new(1, 1, 0).is_err());
        assert!(SnapshotExtent::new(i32::MAX, i32::MAX, 8).is_err());
        let t = NativeTexture {
            handle: 1,
            format: Depth32FloatStencil8,
            is_2d: true,
            width: 1920,
            height: 1080,
            depth: 1,
            levels: 1,
            samples: 1,
            array_length: 1,
            storage_mode: 2,
            hazard_tracking_mode: 2,
        };
        assert!(e.matches_native_depth_texture(&t, t.format));
        for bad in [
            NativeTexture { handle: 0, ..t },
            NativeTexture { samples: 2, ..t },
            NativeTexture {
                storage_mode: 3,
                ..t
            },
            NativeTexture {
                hazard_tracking_mode: 0,
                ..t
            },
            NativeTexture { levels: 2, ..t },
            NativeTexture {
                array_length: 2,
                ..t
            },
        ] {
            assert!(!e.matches_native_depth_texture(&bad, t.format));
        }
        Ok(())
    }

    #[test]
    fn usage_filters() {
        let v = ShaderSource {
            stage: ShaderStage::Vertex,
            language: Language::Msl,
            code: "v",
        };
        let shaders = [
            v,
            ShaderSource {
                stage: ShaderStage::Fragment,
                code: "f",
                ..v
            },
        ];
        let u = ResourceUsage {
            binding: 0,
            array_length: 1,
            kind: ResourceType::UniformBuffer,
            stages: Stages::VERTEX | Stages::COMPUTE,
            write: false,
        };
        let a = ResourceUsage {
            kind: ResourceType::TextureAndSampler,
            stages: Stages::VERTEX,
            ..u
        };
        let b = ResourceUsage {
            binding: 128,
            stages: Stages::FRAGMENT,
            ..a
        };
        let allowed = |us: &[ResourceUsage], ts: &[ResourceUsage]| {
            allows_program(&shaders, &[us, &[], ts, &[]])
        };
        let counts = ResourceCounts::from_sets(&[&[u], &[], &[a, b], &[]]).unwrap();
        assert_eq!((counts.sets, counts.uniforms, counts.textures), (4, 1, 2));
        assert!(ResourceCounts::from_sets(&[&[u], &[], &[a]]).is_none());
        assert!(allowed(
            &[
                u,
                ResourceUsage {
                    binding: 89,
                    stages: Stages::FRAGMENT,
                    ..u
                }
            ],
            &[a, b]
        ));
        assert!(allowed(&[u], &[a]) && allowed(&[u], &[b]));
        assert!(!allowed(&[u, u], &[a]));
        assert!(!allowed(&[ResourceUsage { binding: 1, ..u }], &[a]));
        assert!(!allowed(&[ResourceUsage { write: true, ..u }], &[b]));
        assert!(!allowed(&[u], &[b, a]));
        assert!(!allowed(&[u], &[ResourceUsage { write: true, ..a }]));
        assert!(!allowed(&[u], &[ResourceUsage { binding: 129, ..b }]));
        assert!(!Stages::COMPUTE.allows_uniform());
        assert!(!(Stages(128) | Stages::VERTEX).allows_uniform());
        let mut ts: Vec<_> = (0..64)
            .map(|binding| ResourceUsage { binding, ..a })
            .collect();
        assert!(allowed(&[u], &ts));
        ts.push(ResourceUsage { binding: 64, ..a });
        assert!(!allowed(&[u], &ts));
    }

    #[test]
    fn separate_evidence_claims() -> Result<()> {
        let evidence = SnapshotEvidence::default();
        let mut failure = FeedbackFailure {
            potential_alias: true,
            attachment_role: Some("depth/stencil:0"),
            binding: BindingEvidence {
                set: 2,
                segment_binding: 128,
                count: 3,
                is_array: false,
                kind: ResourceType::TextureAndSampler,
                stages: Stages::FRAGMENT,
                actual_binding: 130,
                grouped_offset: 2,
            },
        };
        assert!(!evidence.try_claim_rejection(" ", true, Some(&failure))?);
        assert!(!evidence.try_claim_rejection("on", false, Some(&failure))?);
        let alternate = FeedbackFailure {
            binding: BindingEvidence {
                actual_binding: 129,
                grouped_offset: 1,
                ..failure.binding
            },
            ..failure
        };
        assert_eq!(
            alternate.recovered_depth_alias(),
            Err(Error::UnsupportedStencil148)
        );
        failure.binding.is_array = true;
        assert!(!evidence.try_claim_rejection("on", true, Some(&failure))?);
        failure.binding.is_array = false;
        assert!(evidence.try_claim_rejection("on", true, Some(&failure))?);
        assert!(!evidence.try_claim_rejection("on", true, Some(&failure))?);
        assert!(!evidence.try_claim_encoded(""));
        assert!(evidence.encoded_pending("on"));
        assert!(evidence.try_claim_encoded("on"));
        assert!(!evidence.encoded_pending("on") && !evidence.try_claim_encoded("on"));
        Ok(())
    }

    #[test]
    fn incremental_patterns() -> Result<()> {
        let mut fan = IndexBufferPattern::new(3, 3, 2, &[99, -1, 0], 1, true)?;
        assert_eq!(fan.primitive_count(1)?, 0);
        assert_eq!(fan.expand(4, 24)?.indices, &[0, 1, 2, 0, 2, 3]);
        let next = fan.expand(5, 36)?;
        assert_eq!((next.index_count, next.upload_offset), (9, 24));
        assert_eq!(next.appended, &[0, 3, 4]);
        assert!(fan.expand(3, 12)?.appended.is_empty());
        assert_eq!(fan.cached_indices().len(), 9);
        assert!(fan.expand(6, 47).is_err());
        assert!(fan.converted_count(i32::MAX).is_err());
        let mut p = IndexBufferPattern::new(4, 3, 0, &[0, 1, 2, 2, 3, 0], 4, false)?;
        let q = p.expand(4, 24)?;
        assert_eq!((q.index_count, q.indices.len()), (3, 6));
        assert!(IndexBufferPattern::new(3, 3, 0, &[0, 1, 2], 0, false).is_err());
        assert!(
            IndexBufferPattern::new(1, 1, 0, &[-1], 1, false)?
                .expand(1, 4)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn inclusive_ranges_and_slot_padding() -> Result<()> {
        let mut bits = BitMap::new(130)?;
        assert!(bits.set(63)? && !bits.set(63)?);
        bits.set_range(64, 128)?;
        assert!(bits.any_in_range(63, 63)? && bits.is_set(128)?);
        assert!(!bits.any_in_range(0, 62)? && !bits.is_set(129)?);
        bits.clear_words(1, 1)?;
        assert!(!bits.any_in_range(64, 127)?);
        assert!(bits.set_range(4, 3).is_err() && bits.set(130).is_err());
        bits.clear_all();
        assert!(!bits.any_set());

        use Access::*;
        let mut m = BufferUsageBitmap::new(129, 4, 2)?;
        assert_eq!(
            (m.write_bit_offset(), m.bits_per_command_buffer()),
            (33, 128)
        );
        m.add(0, 127, 10, Write)?;
        m.add(1, 3, 2, Read)?;
        assert!(m.overlaps(0, 124, 1, Write)? && m.overlaps(0, 128, 1, Write)?);
        assert!(!m.overlaps(0, 128, 1, Read)?);
        assert!(m.overlaps_any(7, 1, Read)? && !m.overlaps_any(8, 1, Read)?);
        assert!(!m.overlaps_any(0, 0, Write)?);
        m.clear(0)?;
        assert!(!m.overlaps_any(0, 129, Write)? && m.overlaps(1, 0, 1, Read)?);
        assert!(m.add(2, 0, 1, Read).is_err());
        assert!(m.overlaps(0, 128, 2, Read).is_err());
        assert!(BufferUsageBitmap::new(8, 0, 1).is_err());
        assert!(BufferUsageBitmap::new(i32::MAX, 1, 2).is_err());
        Ok(())
    }
}
