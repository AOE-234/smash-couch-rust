//! Convert checked, four-byte aligned Maxwell images to a single 2D Metal
//! texture and sampler. Reuse requires an exact guest comparison on this draw.

use super::*;
use ryubing_draw::bindings::{
    Image, UploadKey,
    sampled::{AddressMode, Bc, Filter, Format, MipFilter, Sampled},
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

fn pixel_format(format: Format, srgb: bool) -> Result<MTLPixelFormat> {
    use MTLPixelFormat as Pixel;
    let blue = match format {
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
        // SAFETY: prepare checked both dimensions and the full decoded span.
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
            || stride.checked_mul(height) != Some(image.pixels().len())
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
