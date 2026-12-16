#![forbid(unsafe_code)]

//! Pure Maxwell 2D sampled texture descriptor decoding and pool lookup.
//! All guest descriptor words are little-endian.
//!
//! Derived from the Ryujinx MIT reference source.
//! Copyright (c) Ryujinx Team and Contributors.

const ADDRESS_LIMIT: u64 = 1 << 40;
const DESCRIPTOR_SIZE: u64 = 32;
pub use ryubing_texture::bc::Bc;
mod blocks;
pub use blocks::Blocks;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Rgba8Unorm,
    Bgra8Unorm,
    Native(Blocks),
    Bc { codec: Bc, blue_first: bool },
}

impl Format {
    pub fn codec(self) -> Option<Bc> {
        match self {
            Self::Bc { codec, .. } => Some(codec),
            _ => None,
        }
    }
    fn allows_srgb(self) -> bool {
        match self {
            Self::Native(kind) => kind.srgb(),
            Self::Bc { codec, .. } => codec.channels() == 4,
            Self::Rgba8Unorm | Self::Bgra8Unorm => true,
        }
    }
    fn block(self) -> [u32; 3] {
        match self {
            Self::Native(n) => n.geometry(),
            Self::Bc { codec, .. } => [4, 4, codec.block_bytes() as u32],
            Self::Rgba8Unorm | Self::Bgra8Unorm => [1, 1, 4],
        }
    }
    fn storage(self, width: u32, height: u32) -> [u32; 3] {
        let [x, y, unit] = self.block();
        [width.div_ceil(x), height.div_ceil(y), unit]
    }
    fn tiled(
        self,
        width: u32,
        height: u32,
        gob_blocks_y: u32,
    ) -> Result<ryubing_texture::Layout, Error> {
        let [x, y, unit] = self.block();
        let mut texture =
            ryubing_texture::Texture::new(width as usize, height as usize, unit as usize);
        texture.block_width = x as usize;
        texture.block_height = y as usize;
        texture.gob_y = gob_blocks_y as usize;
        texture.layout().map_err(|_| Error::InvalidTextureSpan)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Linear { pitch: u32 },
    BlockLinear { gob_blocks_y: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MipFilter {
    None,
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressMode {
    Repeat,
    MirroredRepeat,
    ClampToEdge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sampled {
    pub base: u64,
    pub width: u32,
    pub height: u32,
    pub layout: Layout,
    /// Effective channel order after the descriptor swizzle.
    pub format: Format,
    /// The texture and its sampler must both request conversion.
    pub srgb: bool,
    pub min_filter: Filter,
    pub mag_filter: Filter,
    pub mip_filter: MipFilter,
    pub address_u: AddressMode,
    pub address_v: AddressMode,
    pub address_p: AddressMode,
    /// Signed fixed-point LOD bias, in units of 1/256.
    pub lod_bias_256: i16,
    /// Unsigned fixed-point LOD bounds, in units of 1/256.
    pub min_lod_256: u16,
    pub max_lod_256: u16,
    /// Validated allocation span including layout padding.
    pub span_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pool {
    pub base: u64,
    /// Inclusive maximum descriptor ID.
    pub maximum_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SamplerIndex {
    Independently = 0,
    ViaHeaderIndex = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorAddresses {
    pub texture: u64,
    pub sampler: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolKind {
    Texture,
    Sampler,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    U,
    V,
    P,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidSamplerIndex(u32),
    InvalidPoolSpan(PoolKind),
    IdOutOfBounds {
        pool: PoolKind,
        id: u32,
        maximum_id: u32,
    },
    UnsupportedFormat(u32),
    UnsupportedSwizzle([u32; 4]),
    UnsupportedDescriptorType(u32),
    UnsupportedTarget(u32),
    UnsupportedDepth(u32),
    UnnormalizedCoordinates,
    Srgb,
    MultipleMipLevels,
    UnsupportedMsaa(u32),
    InvalidPitch(u32),
    InvalidGobLayout,
    InvalidTextureSpan,
    CompareEnabled,
    UnsupportedAnisotropy(u32),
    UnsupportedReduction(u32),
    InvalidMagFilter(u32),
    InvalidMinFilter(u32),
    InvalidMipFilter(u32),
    UnsupportedAddressMode {
        axis: Axis,
        value: u32,
    },
    InvalidLodRange,
}

impl TryFrom<u32> for SamplerIndex {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Independently),
            1 => Ok(Self::ViaHeaderIndex),
            _ => Err(Error::InvalidSamplerIndex(value)),
        }
    }
}

/// Validate a nonempty half-open guest address range.
fn valid_span(base: u64, size: u64) -> bool {
    size != 0
        && base < ADDRESS_LIMIT
        && base
            .checked_add(size)
            .is_some_and(|end| end <= ADDRESS_LIMIT)
}

impl Pool {
    fn address(self, kind: PoolKind, id: u32) -> Result<u64, Error> {
        // Widen before adding one so maximum_id == u32::MAX cannot wrap.
        let count = u64::from(self.maximum_id) + 1;
        let size = count
            .checked_mul(DESCRIPTOR_SIZE)
            .ok_or(Error::InvalidPoolSpan(kind))?;

        if !valid_span(self.base, size) {
            return Err(Error::InvalidPoolSpan(kind));
        }

        if id > self.maximum_id {
            return Err(Error::IdOutOfBounds {
                pool: kind,
                id,
                maximum_id: self.maximum_id,
            });
        }

        let offset = u64::from(id)
            .checked_mul(DESCRIPTOR_SIZE)
            .ok_or(Error::InvalidPoolSpan(kind))?;

        self.base
            .checked_add(offset)
            .filter(|&address| valid_span(address, DESCRIPTOR_SIZE))
            .ok_or(Error::InvalidPoolSpan(kind))
    }
}

/// Resolve a real packed shader handle to guest descriptor addresses.
///
/// Bits 0..19 contain the texture ID. Bits 20..31 contain the independent
/// sampler ID. Header indexing instead uses the complete texture ID.
pub fn lookup(
    handle: u32,
    mode: SamplerIndex,
    textures: Pool,
    samplers: Pool,
) -> Result<DescriptorAddresses, Error> {
    let texture_id = handle & 0x000f_ffff;
    let sampler_id = match mode {
        SamplerIndex::Independently => handle >> 20,
        SamplerIndex::ViaHeaderIndex => texture_id,
    };

    Ok(DescriptorAddresses {
        texture: textures.address(PoolKind::Texture, texture_id)?,
        sampler: samplers.address(PoolKind::Sampler, sampler_id)?,
    })
}

fn words(bytes: &[u8; 32]) -> [u32; 8] {
    std::array::from_fn(|i| {
        let p = i * 4;
        u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]])
    })
}

fn decode_format(word: u32) -> Result<Format, Error> {
    // FormatTable and TextureDescriptor.UnpackFormat. Packed aliases with
    // bit 31 set and other component types remain distinct.
    let encoded = word & 0x8007_ffff;
    let channels = [
        (word >> 19) & 7,
        (word >> 22) & 7,
        (word >> 25) & 7,
        (word >> 28) & 7,
    ];
    let codec = match encoded {
        0x24908 => None,
        0x24924 => Some(Bc::Bc1),
        0x24925 => Some(Bc::Bc2),
        0x24926 => Some(Bc::Bc3),
        0x24927 => Some(Bc::Bc4),
        0x124a7 => Some(Bc::Bc4Signed),
        0x24928 => Some(Bc::Bc5),
        0x124a8 => Some(Bc::Bc5Signed),
        _ => return Blocks::parse(encoded, channels),
    };

    if let Some(codec) = codec {
        let blue_first = match (codec.channels(), channels) {
            (_, [2, 3, 4, 5]) | (1, [2, 0, 0, 7]) | (2, [2, 3, 0, 7]) => false,
            (4, [4, 3, 2, 5]) => true,
            _ => return Err(Error::UnsupportedSwizzle(channels)),
        };
        return Ok(Format::Bc { codec, blue_first });
    }
    match channels {
        [2, 3, 4, 5] => Ok(Format::Rgba8Unorm),
        [4, 3, 2, 5] => Ok(Format::Bgra8Unorm),
        _ => Err(Error::UnsupportedSwizzle(channels)),
    }
}

pub fn tiled_layout(
    width: u32,
    height: u32,
    gob_blocks_y: u32,
) -> Result<ryubing_texture::Layout, Error> {
    Format::Rgba8Unorm.tiled(width, height, gob_blocks_y)
}

impl Sampled {
    /// Encoded row size without pitch padding, and the number of block rows.
    pub fn stored_rows(self) -> (usize, usize) {
        let [width, height, unit] = self.format.storage(self.width, self.height);
        (width as usize * unit as usize, height as usize)
    }
    pub fn tiled_layout(self, gob_blocks_y: u32) -> Result<ryubing_texture::Layout, Error> {
        self.format.tiled(self.width, self.height, gob_blocks_y)
    }
    pub fn upload_stride(self) -> Result<usize, Error> {
        if matches!(self.format, Format::Native(_)) {
            return Ok(self.stored_rows().0);
        }
        if let Some(c) = self.format.codec() {
            c.stride(self.width as usize)
                .map_err(|_| Error::InvalidTextureSpan)
        } else {
            (self.width as usize)
                .checked_mul(4)
                .ok_or(Error::InvalidTextureSpan)
        }
    }
    pub fn upload_bytes(self) -> Result<usize, Error> {
        let rows = if matches!(self.format, Format::Native(_)) {
            self.stored_rows().1
        } else {
            self.height as usize
        };
        self.upload_stride()?
            .checked_mul(rows)
            .ok_or(Error::InvalidTextureSpan)
    }
}

fn decode_layout(
    descriptor_type: u32,
    word3: u32,
    width: u32,
    height: u32,
    format: Format,
) -> Result<(Layout, u64), Error> {
    let [columns, rows, unit] = format.storage(width, height);
    let row_bytes = columns.checked_mul(unit).ok_or(Error::InvalidTextureSpan)?;

    match descriptor_type {
        2 => {
            let pitch = (word3 & 0xffff) << 5;
            if pitch < row_bytes {
                return Err(Error::InvalidPitch(pitch));
            }

            let size = u64::from(pitch)
                .checked_mul(u64::from(rows))
                .ok_or(Error::InvalidTextureSpan)?;

            Ok((Layout::Linear { pitch }, size))
        }
        3 => {
            let x_log2 = word3 & 7;
            let y_log2 = (word3 >> 3) & 7;
            let z_log2 = (word3 >> 6) & 7;
            let tile_x_log2 = (word3 >> 10) & 7;

            if x_log2 != 0 || y_log2 > 5 || z_log2 != 0 || tile_x_log2 != 0 {
                return Err(Error::InvalidGobLayout);
            }

            let gob_blocks_y = 1u32 << y_log2;
            // SizeCalculator shortens level zero for small sampled images.
            // Presentation surfaces follow a different, fixed-height rule.
            let size = format.tiled(width, height, gob_blocks_y)?.guest_size() as u64;
            Ok((Layout::BlockLinear { gob_blocks_y }, size))
        }
        other => Err(Error::UnsupportedDescriptorType(other)),
    }
}

fn address_mode(axis: Axis, value: u32) -> Result<AddressMode, Error> {
    match value {
        0 => Ok(AddressMode::Repeat),
        1 => Ok(AddressMode::MirroredRepeat),
        2 => Ok(AddressMode::ClampToEdge),
        _ => Err(Error::UnsupportedAddressMode { axis, value }),
    }
}

fn filter(value: u32, error: fn(u32) -> Error) -> Result<Filter, Error> {
    match value {
        1 => Ok(Filter::Nearest),
        2 => Ok(Filter::Linear),
        _ => Err(error(value)),
    }
}

/// Decode one normalized, single-level, non-array 2D color texture.
///
/// The inputs are exactly one texture descriptor and one sampler descriptor.
/// This function performs no guest memory reads.
pub fn decode(texture: &[u8; 32], sampler: &[u8; 32]) -> Result<Sampled, Error> {
    let t = words(texture);
    let s = words(sampler);

    let format = decode_format(t[0])?;

    // TexturePool.GetForBinding uses a linear view when the sampler
    // disables sRGB. Single and dual channel formats have no sRGB view.
    let srgb = t[4] & (1 << 22) != 0 && s[0] & (1 << 13) != 0;
    if srgb && !format.allows_srgb() {
        return Err(Error::Srgb);
    }

    let target = (t[4] >> 23) & 0xf;
    if target != 1 {
        return Err(Error::UnsupportedTarget(target));
    }

    let depth = ((t[5] >> 16) & 0x3fff) + 1;
    if depth != 1 {
        return Err(Error::UnsupportedDepth(depth));
    }

    if t[5] & (1 << 31) == 0 {
        return Err(Error::UnnormalizedCoordinates);
    }

    // Level count minus one, base level, and inclusive maximum level.
    if t[3] >> 28 != 0 || t[7] & 0xff != 0 {
        return Err(Error::MultipleMipLevels);
    }

    let msaa = (t[7] >> 8) & 0xf;
    if msaa != 0 {
        return Err(Error::UnsupportedMsaa(msaa));
    }

    // Preserve all sixteen extracted high address bits before checking VA.
    let base = u64::from(t[1]) | (u64::from(t[2] & 0xffff) << 32);
    let width = (t[4] & 0xffff) + 1;
    let height = (t[5] & 0xffff) + 1;
    let descriptor_type = (t[2] >> 21) & 7;

    let (layout, span_bytes) = decode_layout(descriptor_type, t[3], width, height, format)?;

    if !valid_span(base, span_bytes) {
        return Err(Error::InvalidTextureSpan);
    }

    if s[0] & (1 << 9) != 0 {
        return Err(Error::CompareEnabled);
    }

    // SamplerDescriptor's anisotropy LUT maps index zero to 1x.
    let anisotropy = (s[0] >> 20) & 7;
    if anisotropy != 0 {
        return Err(Error::UnsupportedAnisotropy(anisotropy));
    }

    let reduction = (s[1] >> 10) & 3;
    if reduction != 0 {
        return Err(Error::UnsupportedReduction(reduction));
    }

    let address_u = address_mode(Axis::U, s[0] & 7)?;
    let address_v = address_mode(Axis::V, (s[0] >> 3) & 7)?;
    let address_p = address_mode(Axis::P, (s[0] >> 6) & 7)?;

    let mag_filter = filter(s[1] & 3, Error::InvalidMagFilter)?;
    let min_filter = filter((s[1] >> 4) & 3, Error::InvalidMinFilter)?;
    let mip_filter = match (s[1] >> 6) & 3 {
        1 => MipFilter::None,
        2 => MipFilter::Nearest,
        3 => MipFilter::Linear,
        value => return Err(Error::InvalidMipFilter(value)),
    };

    // Sign-extend the original 13-bit fixed-point field.
    let raw_bias = ((s[1] >> 12) & 0x1fff) as i16;
    let lod_bias_256 = (raw_bias << 3) >> 3;
    let min_lod_256 = (s[2] & 0xfff) as u16;
    let max_lod_256 = ((s[2] >> 12) & 0xfff) as u16;

    if min_lod_256 > max_lod_256 {
        return Err(Error::InvalidLodRange);
    }

    Ok(Sampled {
        base,
        width,
        height,
        layout,
        format,
        srgb,
        min_filter,
        mag_filter,
        mip_filter,
        address_u,
        address_v,
        address_p,
        lod_bias_256,
        min_lod_256,
        max_lod_256,
        span_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic 16x8 RGBA8, 64-byte pitch, guest VA 0x12_3456_7800.
    const LINEAR: [u32; 8] = [
        0x58d2_4908,
        0x3456_7800,
        0x0040_0012,
        0x0000_0002,
        0x0080_000f,
        0x8000_0007,
        0,
        0,
    ];

    // Synthetic 17x9 BGRA8, four GOBs vertically per block.
    const BLOCK: [u32; 8] = [
        0x54e2_4908,
        0x0000_4000,
        0x0060_0000,
        0x0000_0010,
        0x0080_0010,
        0x8000_0008,
        0,
        0,
    ];

    // Clamp U, mirrored repeat V, repeat P, nearest, no mip filtering.
    const POINT: [u32; 8] = [0x0a, 0x51, 0, 0, 0, 0, 0, 0];

    // Clamp all axes, linear min/mag, linear mip filtering, max LOD 15.
    const LINEAR_SAMPLER: [u32; 8] = [0x92, 0xe2, 0x00f0_0000, 0, 0, 0, 0, 0];

    fn bytes(words: [u32; 8]) -> [u8; 32] {
        std::array::from_fn(|i| words[i / 4].to_le_bytes()[i % 4])
    }

    fn sample(t: [u32; 8], s: [u32; 8]) -> Result<Sampled, Error> {
        decode(&bytes(t), &bytes(s))
    }

    #[test]
    fn native_formats_transfer_every_edge_block_at_the_encoded_pitch() {
        let mut sampler = POINT;
        sampler[0] |= 1 << 13;
        for (code, x, y, n) in [
            (0x7ff90, 4, 4, 16),
            (0x7ff91, 4, 4, 16),
            (0x24917, 4, 4, 16),
            (0x24906, 4, 4, 8),
            (0x2490a, 4, 4, 8),
            (0x24940, 4, 4, 16),
            (0x24950, 5, 4, 16),
            (0x24941, 5, 5, 16),
            (0x24951, 6, 5, 16),
            (0x24942, 6, 6, 16),
            (0x24955, 8, 5, 16),
            (0x24952, 8, 6, 16),
            (0x24944, 8, 8, 16),
            (0x24956, 10, 5, 16),
            (0x24957, 10, 6, 16),
            (0x24953, 10, 8, 16),
            (0x24945, 10, 10, 16),
            (0x24954, 12, 10, 16),
            (0x24946, 12, 12, 16),
        ] {
            for (w, h, cols, rows) in [
                (1, 1, 1, 1),
                (x, y, 1, 1),
                (x * 4 + 1, y * 3 + 1, 5, 4),
                (x * 16, y * 2, 16, 2),
            ] {
                let mut t = LINEAR;
                t[0] = 0x58d00000 | code;
                t[3] = 8;
                t[4] = 0x00800000 | (w - 1);
                t[5] = 0x80000000 | (h - 1);
                let linear = sample(t, POINT).unwrap();
                assert_eq!(linear.span_bytes as usize, 256 * rows);
                assert_eq!(linear.stored_rows(), (n * cols, rows));
                assert_eq!(linear.upload_stride().unwrap(), n * cols);
                assert_eq!(linear.upload_bytes().unwrap(), n * cols * rows);
                t[2] = 0x00600000;
                t[3] = 0x10;
                let tiled = sample(t, POINT).unwrap();
                assert_eq!(tiled.stored_rows(), linear.stored_rows());
                assert_eq!(tiled.upload_bytes(), linear.upload_bytes());
                let lay = tiled.tiled_layout(4).unwrap();
                let bytes = (0..rows * n * cols).map(|i| i as u8).collect::<Vec<_>>();
                let mut packed = vec![0xa5; lay.guest_size()];
                assert_eq!(tiled.span_bytes as usize, packed.len());
                lay.swizzle_into(&bytes, &mut packed).unwrap();
                assert_eq!(lay.unswizzle(&packed).unwrap(), bytes);
                t[4] |= 1 << 22;
                if code == 0x7ff90 || code == 0x7ff91 {
                    assert_eq!(sample(t, sampler), Err(Error::Srgb));
                } else {
                    assert!(sample(t, sampler).unwrap().srgb);
                }
                t[0] = 0x54e00000 | code;
                assert!(matches!(
                    sample(t, POINT),
                    Err(Error::UnsupportedSwizzle(_))
                ));
            }
        }
    }

    #[test]
    fn linear_example() {
        let d = sample(LINEAR, POINT).unwrap();
        assert_eq!(d.base, 0x12_3456_7800);
        assert_eq!((d.width, d.height), (16, 8));
        assert_eq!(d.layout, Layout::Linear { pitch: 64 });
        assert_eq!(d.span_bytes, 512);
        assert_eq!(d.format, Format::Rgba8Unorm);
        assert_eq!(d.min_filter, Filter::Nearest);
        assert_eq!(d.mag_filter, Filter::Nearest);
        assert_eq!(d.mip_filter, MipFilter::None);
        assert_eq!(d.address_u, AddressMode::ClampToEdge);
        assert_eq!(d.address_v, AddressMode::MirroredRepeat);
        assert_eq!(d.address_p, AddressMode::Repeat);
    }

    #[test]
    fn block_example() {
        let d = sample(BLOCK, LINEAR_SAMPLER).unwrap();
        assert_eq!(d.format, Format::Bgra8Unorm);
        assert_eq!((d.width, d.height), (17, 9));
        assert_eq!(d.layout, Layout::BlockLinear { gob_blocks_y: 4 });
        // The 9-row texture uses two GOBs per column at this level.
        assert_eq!(d.span_bytes, 128 * 16);
        assert_eq!(d.min_filter, Filter::Linear);
        assert_eq!(d.mag_filter, Filter::Linear);
        assert_eq!(d.mip_filter, MipFilter::Linear);
        assert_eq!(d.max_lod_256, 3840);
    }

    #[test]
    fn short_tiled_images_shrink_the_base_level_before_rounding() {
        for (h, padded) in [
            (1, 8),
            (8, 8),
            (9, 16),
            (16, 16),
            (17, 32),
            (31, 32),
            (33, 64),
        ] {
            let mut tic = BLOCK;
            tic[5] = 0x8000_0000 | (h - 1);
            assert_eq!(sample(tic, POINT).unwrap().span_bytes, 128 * padded);
        }
    }

    #[test]
    fn independent_filters_and_signed_bias() {
        let mut s = POINT;
        s[1] = 0x01f0_0061;
        let d = sample(LINEAR, s).unwrap();
        assert_eq!(d.min_filter, Filter::Linear);
        assert_eq!(d.mag_filter, Filter::Nearest);
        assert_eq!(d.lod_bias_256, -256);
    }

    #[test]
    fn srgb_needs_both_permissions_and_a_matching_color_format() {
        for texture in [false, true] {
            for sampler in [false, true] {
                let mut tic = LINEAR;
                let mut tsc = POINT;
                tic[4] |= u32::from(texture) << 22;
                tsc[0] |= u32::from(sampler) << 13;
                for fmt in [0x24908, 0x24924, 0x24925, 0x24926] {
                    tic[0] = 0x58d00000 | fmt;
                    assert_eq!(sample(tic, tsc).unwrap().srgb, texture && sampler);
                }
                tic[0] = 0x58d24927;
                assert_eq!(sample(tic, tsc).is_err(), texture && sampler);
            }
        }
    }

    #[test]
    fn one_level_compressed_layouts_use_blocks_for_size_and_pixels_for_output() {
        use Bc::*;
        for (id, c) in [
            (0x24924, Bc1),
            (0x24925, Bc2),
            (0x24926, Bc3),
            (0x24927, Bc4),
            (0x124a7, Bc4Signed),
            (0x24928, Bc5),
            (0x124a8, Bc5Signed),
        ] {
            let mut t = LINEAR;
            t[0] = 0x58d00000 | id;
            t[3] = 3;
            t[4] = 0x0080_0010;
            t[5] = 0x8000_0008;
            let desc = sample(t, POINT).unwrap();
            assert_eq!(desc.format.codec(), Some(c));
            assert_eq!(desc.stored_rows(), (5 * c.block_bytes(), 3));
            assert_eq!(desc.span_bytes, 3 * 96);
            assert_eq!(
                desc.upload_bytes().unwrap(),
                (17 * c.channels()).next_multiple_of(4) * 9
            );
            t[3] = 1;
            assert_eq!(sample(t, POINT), Err(Error::InvalidPitch(32)));
            t[2] = 0x0060_0000;
            t[3] = 0x10;
            let tiled = sample(t, POINT).unwrap();
            assert_eq!(
                tiled.span_bytes,
                if c.block_bytes() == 8 { 512 } else { 1024 }
            );
        }
    }

    #[test]
    fn swizzle_masks_remain_format_specific() {
        for (id, canonical) in [(0x24927, 0x70100000), (0x24928, 0x70d00000)] {
            let mut t = LINEAR;
            t[0] = canonical | id;
            assert!(sample(t, POINT).is_ok());
            t[0] = 0x54e00000 | id;
            assert!(matches!(
                sample(t, POINT),
                Err(Error::UnsupportedSwizzle(_))
            ));
        }
    }

    #[test]
    fn malformed_textures() {
        for (index, mask) in [
            (0, 1),
            (0, 1 << 31),
            (0, 1 << 19),
            (2, 1 << 8),
            (2, 1 << 22),
            (3, 1 << 28),
            (4, 1 << 23),
            (5, 1 << 16),
            (5, 1 << 31),
            (7, 1),
            (7, 0x10),
            (7, 0x100),
        ] {
            let mut t = LINEAR;
            t[index] ^= mask;
            assert!(sample(t, POINT).is_err(), "word {index}, mask {mask:#x}");
        }

        for pitch in [0, 1] {
            let mut t = LINEAR;
            t[3] = pitch;
            assert_eq!(sample(t, POINT), Err(Error::InvalidPitch(pitch * 32)));
        }

        for flags in [1, 6 << 3, 7 << 3, 1 << 6, 1 << 10] {
            let mut t = BLOCK;
            t[3] = flags;
            assert_eq!(sample(t, POINT), Err(Error::InvalidGobLayout));
        }
    }

    #[test]
    fn malformed_samplers() {
        for (index, value) in [
            (0, 3),
            (0, 3 << 3),
            (0, 3 << 6),
            (0, 1 << 9),
            (0, 1 << 20),
            (1, 0x50),
            (1, 0x53),
            (1, 0x41),
            (1, 0x71),
            (1, 0x11),
            (1, 0x451),
            (2, 1),
        ] {
            let mut s = POINT;
            s[index] = value;
            assert!(sample(LINEAR, s).is_err(), "word {index}, value {value:#x}");
        }
    }

    #[test]
    fn texture_address_boundary() {
        let mut t = LINEAR;
        t[2] = 0x0040_00ff;
        t[1] = 0xffff_fe00;
        assert_eq!(sample(t, POINT).unwrap().span_bytes, 512);
        t[1] += 1;
        assert_eq!(sample(t, POINT), Err(Error::InvalidTextureSpan));

        let mut t = BLOCK;
        t[2] = 0x0060_00ff;
        t[1] = 0xffff_f801;
        assert_eq!(sample(t, POINT), Err(Error::InvalidTextureSpan));
    }

    #[test]
    fn packed_handle_and_inclusive_bounds() {
        let t = Pool {
            base: 0x1000,
            maximum_id: 0x12345,
        };
        let s = Pool {
            base: 0x8000,
            maximum_id: 0xabc,
        };
        let handle = 0xabc1_2345;

        let d = lookup(handle, SamplerIndex::Independently, t, s).unwrap();
        assert_eq!(d.texture, 0x2478a0);
        assert_eq!(d.sampler, 0x1d780);

        let mode = SamplerIndex::ViaHeaderIndex;
        assert!(matches!(
            lookup(handle, mode, t, s),
            Err(Error::IdOutOfBounds {
                pool: PoolKind::Sampler,
                ..
            })
        ));

        let linked = Pool {
            maximum_id: 0x12345,
            ..s
        };
        assert_eq!(lookup(handle, mode, t, linked).unwrap().sampler, 0x24e8a0);
        assert_eq!(
            SamplerIndex::try_from(2),
            Err(Error::InvalidSamplerIndex(2))
        );
    }

    #[test]
    fn pool_address_boundary() {
        let p = Pool {
            base: ADDRESS_LIMIT - 32,
            maximum_id: 0,
        };
        let mode = SamplerIndex::Independently;
        assert_eq!(lookup(0, mode, p, p).unwrap().texture, ADDRESS_LIMIT - 32);
        assert!(lookup(1, mode, p, p).is_err());

        for bad in [
            Pool {
                base: ADDRESS_LIMIT - 31,
                maximum_id: 0,
            },
            Pool {
                base: u64::MAX,
                maximum_id: 0,
            },
            Pool {
                base: ADDRESS_LIMIT - 32,
                maximum_id: 1,
            },
            Pool {
                base: ADDRESS_LIMIT - 32,
                maximum_id: u32::MAX,
            },
        ] {
            assert_eq!(
                lookup(0, mode, bad, p),
                Err(Error::InvalidPoolSpan(PoolKind::Texture))
            );
        }
    }
}
