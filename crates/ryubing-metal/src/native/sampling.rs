//! Convert checked, tightly packed Maxwell images to a single 2D Metal
//! texture and sampler. Source pixels are always refreshed on a new draw.

use super::*;
use ryubing_draw::bindings::{
    Image,
    sampled::{AddressMode, Filter, Format, MipFilter, Sampled},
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
    texture: Object<dyn MTLTexture>,
    sampler: Object<dyn MTLSamplerState>,
}

impl Source {
    fn new(device: &Device, info: Sampled) -> Result<Self> {
        let format = match info.format {
            Format::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Format::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
        };
        // SAFETY: prepare checked both extents and complete four-byte texels.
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
            texture,
            sampler,
        })
    }

    pub(super) fn prepare(device: &Device, previous: Option<Self>, image: &Image) -> Result<Self> {
        let info = image.description();
        let width = info.width as usize;
        let height = info.height as usize;
        if !(1..=8192).contains(&width)
            || !(1..=8192).contains(&height)
            || width * height * 4 != image.pixels().len()
        {
            return Err(Error::Extent);
        }
        // One image level only. A nonzero LOD bias can affect which
        // minification rule applies even with no additional levels.
        if info.lod_bias_256 != 0 {
            return Err(Error::Format);
        }
        let source = match previous {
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
                .replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, width * 4);
        }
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
