//! Convert checked, four-byte aligned Maxwell images to a single 2D Metal
//! texture and sampler. Reuse requires an exact guest comparison on this draw.

use super::*;
use ryubing_draw::bindings::{
    Image, UploadKey,
    sampled::{AddressMode, Bc, Blocks, Filter, Format, MipFilter, Sampled},
};

fn address(value: AddressMode) -> MTLSamplerAddressMode {
    match value {
        AddressMode::Repeat => MTLSamplerAddressMode::Repeat,
        AddressMode::MirroredRepeat => MTLSamplerAddressMode::MirrorRepeat,
        AddressMode::ClampToEdge => MTLSamplerAddressMode::ClampToEdge,
    }
}
fn filter(value: Filter) -> MTLSamplerMinMagFilter {
    match value {
        Filter::Nearest => MTLSamplerMinMagFilter::Nearest,
        Filter::Linear => MTLSamplerMinMagFilter::Linear,
    }
}

pub(super) struct Source {
    info: Sampled,
    uploaded: UploadKey,
    texture: Object<dyn MTLTexture>,
    sampler: Object<dyn MTLSamplerState>,
}

fn native_format(blocks: Blocks, srgb: bool) -> Result<MTLPixelFormat> {
    use Blocks::*;
    use MTLPixelFormat as M;
    let (linear, color) = match blocks {
        Bc6Signed | Bc6Unsigned if srgb => return Err(Error::Format),
        Bc6Signed => return Ok(M::BC6H_RGBFloat),
        Bc6Unsigned => return Ok(M::BC6H_RGBUfloat),
        Bc7 => (M::BC7_RGBAUnorm, M::BC7_RGBAUnorm_sRGB),
        Etc2Rgb => (M::ETC2_RGB8, M::ETC2_RGB8_sRGB),
        Etc2RgbA1 => (M::ETC2_RGB8A1, M::ETC2_RGB8A1_sRGB),
        Astc4x4 => (M::ASTC_4x4_LDR, M::ASTC_4x4_sRGB),
        Astc5x4 => (M::ASTC_5x4_LDR, M::ASTC_5x4_sRGB),
        Astc5x5 => (M::ASTC_5x5_LDR, M::ASTC_5x5_sRGB),
        Astc6x5 => (M::ASTC_6x5_LDR, M::ASTC_6x5_sRGB),
        Astc6x6 => (M::ASTC_6x6_LDR, M::ASTC_6x6_sRGB),
        Astc8x5 => (M::ASTC_8x5_LDR, M::ASTC_8x5_sRGB),
        Astc8x6 => (M::ASTC_8x6_LDR, M::ASTC_8x6_sRGB),
        Astc8x8 => (M::ASTC_8x8_LDR, M::ASTC_8x8_sRGB),
        Astc10x5 => (M::ASTC_10x5_LDR, M::ASTC_10x5_sRGB),
        Astc10x6 => (M::ASTC_10x6_LDR, M::ASTC_10x6_sRGB),
        Astc10x8 => (M::ASTC_10x8_LDR, M::ASTC_10x8_sRGB),
        Astc10x10 => (M::ASTC_10x10_LDR, M::ASTC_10x10_sRGB),
        Astc12x10 => (M::ASTC_12x10_LDR, M::ASTC_12x10_sRGB),
        Astc12x12 => (M::ASTC_12x12_LDR, M::ASTC_12x12_sRGB),
    };
    Ok(if srgb { color } else { linear })
}

fn pixel_format(format: Format, srgb: bool) -> Result<MTLPixelFormat> {
    use MTLPixelFormat as Pixel;
    let blue = match format {
        Format::Native(kind) => return native_format(kind, srgb),
        Format::Rgba8Unorm => false,
        Format::Bgra8Unorm => true,
        Format::Bc {
            codec: Bc::Bc1 | Bc::Bc2 | Bc::Bc3,
            blue_first,
        } => blue_first,
        Format::Bc {
            codec,
            blue_first: false,
        } if !srgb => {
            return Ok(match codec {
                Bc::Bc4 => Pixel::R8Unorm,
                Bc::Bc4Signed => Pixel::R8Snorm,
                Bc::Bc5 => Pixel::RG8Unorm,
                Bc::Bc5Signed => Pixel::RG8Snorm,
                _ => return Err(Error::Format),
            });
        }
        _ => return Err(Error::Format),
    };
    Ok(match (blue, srgb) {
        (false, false) => Pixel::RGBA8Unorm,
        (false, true) => Pixel::RGBA8Unorm_sRGB,
        (true, false) => Pixel::BGRA8Unorm,
        (true, true) => Pixel::BGRA8Unorm_sRGB,
    })
}

impl Source {
    fn new(device: &Device, info: Sampled) -> Result<Self> {
        let format = pixel_format(info.format, info.srgb)?;
        if let Format::Native(kind) = info.format {
            let available = if kind.requires_bc() {
                device.native.supportsBCTextureCompression()
            } else {
                device.native.supportsFamily(MTLGPUFamily::Apple2)
            };
            if !available {
                return Err(Error::Format);
            }
        }
        // SAFETY: prepare checked both dimensions and the full transfer span.
        let td = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                info.width as usize,
                info.height as usize,
                false,
            )
        };
        td.setStorageMode(MTLStorageMode::Shared);
        td.setUsage(MTLTextureUsage::ShaderRead);
        let texture = device
            .native
            .newTextureWithDescriptor(&td)
            .ok_or(Error::Allocation)?;

        let sd = MTLSamplerDescriptor::new();
        sd.setNormalizedCoordinates(true);
        sd.setSAddressMode(address(info.address_u));
        sd.setTAddressMode(address(info.address_v));
        sd.setRAddressMode(address(info.address_p));
        sd.setMinFilter(filter(info.min_filter));
        sd.setMagFilter(filter(info.mag_filter));
        sd.setMipFilter(match info.mip_filter {
            MipFilter::None => MTLSamplerMipFilter::NotMipmapped,
            MipFilter::Nearest => MTLSamplerMipFilter::Nearest,
            MipFilter::Linear => MTLSamplerMipFilter::Linear,
        });
        sd.setLodMinClamp(f32::from(info.min_lod_256) / 256.);
        sd.setLodMaxClamp(f32::from(info.max_lod_256) / 256.);
        let sampler = device
            .native
            .newSamplerStateWithDescriptor(&sd)
            .ok_or(Error::Allocation)?;
        Ok(Self {
            info,
            uploaded: UploadKey::default(),
            texture,
            sampler,
        })
    }

    pub(super) fn prepare(device: &Device, previous: Option<Self>, image: &Image) -> Result<Self> {
        let info = image.description();
        let width = info.width as usize;
        let height = info.height as usize;
        let stride = info.upload_stride().map_err(|_| Error::Extent)?;
        if !(1..=8192).contains(&width)
            || !(1..=8192).contains(&height)
            || info.upload_bytes().map_err(|_| Error::Extent)? != image.pixels().len()
        {
            return Err(Error::Extent);
        }
        // One image level only. A nonzero LOD bias can affect which
        // minification rule applies even with no additional levels.
        if info.lod_bias_256 != 0 {
            return Err(Error::Format);
        }
        let mut source = match previous {
            Some(s) if s.info == info && s.uploaded.matches(image) => return Ok(s),
            Some(s) if s.info == info => s,
            _ => Self::new(device, info)?,
        };
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        let ptr = NonNull::from(&image.pixels()[0]).cast::<c_void>();
        // Write a full image. For native compression, stride includes the
        // whole last block and the source spans ceil(height/blockHeight) rows.
        // SAFETY: replaceRegion copies the entire slice before returning.
        // previous is only placed back in the cache after GPU completion.
        unsafe {
            source
                .texture
                .replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, stride);
        }
        source.uploaded = image.upload_key();
        Ok(source)
    }

    pub(super) fn bind(&self, encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>) {
        // SAFETY: The checked translator declares one fragment texture and
        // sampler, both at index zero. The command buffer retains both.
        unsafe {
            encoder.setFragmentTexture_atIndex(Some(&self.texture), 0);
            encoder.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_compression_matches_the_sdk_format_numbers_without_a_device() {
        use Blocks::*;
        // Keep the holes in the ASTC ranges. Iterating consecutive enum
        // values would silently mislabel the 8x5 and larger block sizes.
        for (codec, linear, srgb) in [
            (Bc6Signed, 150, None),
            (Bc6Unsigned, 151, None),
            (Bc7, 152, Some(153)),
            (Etc2Rgb, 180, Some(181)),
            (Etc2RgbA1, 182, Some(183)),
            (Astc4x4, 204, Some(186)),
            (Astc5x4, 205, Some(187)),
            (Astc5x5, 206, Some(188)),
            (Astc6x5, 207, Some(189)),
            (Astc6x6, 208, Some(190)),
            (Astc8x5, 210, Some(192)),
            (Astc8x6, 211, Some(193)),
            (Astc8x8, 212, Some(194)),
            (Astc10x5, 213, Some(195)),
            (Astc10x6, 214, Some(196)),
            (Astc10x8, 215, Some(197)),
            (Astc10x10, 216, Some(198)),
            (Astc12x10, 217, Some(199)),
            (Astc12x12, 218, Some(200)),
        ] {
            let format = Format::Native(codec);
            assert_eq!(pixel_format(format, false).unwrap().0, linear);
            assert_eq!(pixel_format(format, true).ok().map(|v| v.0), srgb);
            assert_eq!(codec.requires_bc(), linear < 160);
        }
    }

    #[test]
    fn decoded_color_and_single_or_dual_channels_select_the_matching_metal_view() {
        use MTLPixelFormat as P;
        for codec in [Bc::Bc1, Bc::Bc2, Bc::Bc3] {
            for (blue_first, srgb, expected) in [
                (false, false, P::RGBA8Unorm),
                (true, false, P::BGRA8Unorm),
                (false, true, P::RGBA8Unorm_sRGB),
                (true, true, P::BGRA8Unorm_sRGB),
            ] {
                assert_eq!(
                    pixel_format(Format::Bc { codec, blue_first }, srgb).unwrap(),
                    expected
                );
            }
        }
        for (codec, want) in [
            (Bc::Bc4, P::R8Unorm),
            (Bc::Bc4Signed, P::R8Snorm),
            (Bc::Bc5, P::RG8Unorm),
            (Bc::Bc5Signed, P::RG8Snorm),
        ] {
            let fmt = Format::Bc {
                codec,
                blue_first: false,
            };
            assert_eq!(pixel_format(fmt, false).unwrap(), want);
            assert_eq!(pixel_format(fmt, true), Err(Error::Format));
            assert_eq!(
                pixel_format(
                    Format::Bc {
                        codec,
                        blue_first: true
                    },
                    false
                ),
                Err(Error::Format)
            );
        }
    }
}
