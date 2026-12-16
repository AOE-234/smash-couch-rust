//! Restricted guest draw path following MetalRenderer and Pipeline.
//! Keep its offscreen command queue separate from the window's presentation
//! link. Only the checked Maxwell translator supplies shader text.
use super::*;
use ryubing_draw::render::viewport::Cull;
use ryubing_draw::render::{
    self, Backend, Pass,
    blend::{Equations, Factor, Op},
};

const MAX_PIPELINES: usize = 16;
const VERTEX_STRIDE: usize = 32;
type Pipeline = Object<dyn MTLRenderPipelineState>;

struct Cached {
    source: String,
    bgra: bool,
    mask: u8,
    blend: Option<Equations>,
    pipeline: Pipeline,
}

#[derive(Default)]
struct Raster {
    device: Option<Device>,
    pipelines: VecDeque<Cached>,
    // A shared texture returns here only after confirmed GPU completion.
    target: Option<Object<dyn MTLTexture>>,
    sampled: Option<sampling::Source>,
}
/// Construction is lazy. Programs that only copy images never pay for
/// a second Metal queue, nor do they submit a guest draw.
pub fn guest_graphics() -> Box<dyn Backend> {
    Box::new(Raster::default())
}

fn format(pass: &Pass<'_>) -> MTLPixelFormat {
    if pass.bgra() {
        MTLPixelFormat::BGRA8Unorm
    } else {
        MTLPixelFormat::RGBA8Unorm
    }
}
fn write_mask(value: u8) -> MTLColorWriteMask {
    let mut mask = MTLColorWriteMask::empty();
    for (bit, channel) in [
        MTLColorWriteMask::Red,
        MTLColorWriteMask::Green,
        MTLColorWriteMask::Blue,
        MTLColorWriteMask::Alpha,
    ]
    .into_iter()
    .enumerate()
    {
        if value & (1 << bit) != 0 {
            mask |= channel;
        }
    }
    mask
}
fn operation(op: Op) -> MTLBlendOperation {
    match op {
        Op::Add => MTLBlendOperation::Add,
        Op::Subtract => MTLBlendOperation::Subtract,
        Op::ReverseSubtract => MTLBlendOperation::ReverseSubtract,
        Op::Minimum => MTLBlendOperation::Min,
        Op::Maximum => MTLBlendOperation::Max,
    }
}
fn factor(value: Factor) -> MTLBlendFactor {
    match value {
        Factor::Zero => MTLBlendFactor::Zero,
        Factor::One => MTLBlendFactor::One,
        Factor::SrcColor => MTLBlendFactor::SourceColor,
        Factor::OneMinusSrcColor => MTLBlendFactor::OneMinusSourceColor,
        Factor::SrcAlpha => MTLBlendFactor::SourceAlpha,
        Factor::OneMinusSrcAlpha => MTLBlendFactor::OneMinusSourceAlpha,
        Factor::DstColor => MTLBlendFactor::DestinationColor,
        Factor::OneMinusDstColor => MTLBlendFactor::OneMinusDestinationColor,
        Factor::DstAlpha => MTLBlendFactor::DestinationAlpha,
        Factor::OneMinusDstAlpha => MTLBlendFactor::OneMinusDestinationAlpha,
        Factor::SrcAlphaSaturated => MTLBlendFactor::SourceAlphaSaturated,
        Factor::ConstantColor => MTLBlendFactor::BlendColor,
        Factor::OneMinusConstantColor => MTLBlendFactor::OneMinusBlendColor,
        Factor::ConstantAlpha => MTLBlendFactor::BlendAlpha,
        Factor::OneMinusConstantAlpha => MTLBlendFactor::OneMinusBlendAlpha,
    }
}

fn pipeline(device: &Device, pass: &Pass<'_>) -> Result<Pipeline> {
    let program = pass.program();
    let options = MTLCompileOptions::new();
    if objc2::available!(macos = 15.0) {
        options.setMathMode(MTLMathMode::Safe);
    } else {
        // The minimum supported Mac system (14) predates setMathMode.
        #[allow(deprecated)]
        options.setFastMathEnabled(false);
    }
    let library = device
        .native
        .newLibraryWithSource_options_error(&NSString::from_str(program.source()), Some(&options))
        .map_err(|_| Error::Shader)?;
    let vertex = library
        .newFunctionWithName(&NSString::from_str("vertexMain"))
        .ok_or(Error::Shader)?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str("fragmentMain"))
        .ok_or(Error::Shader)?;
    let desc = MTLRenderPipelineDescriptor::new();
    desc.setVertexFunction(Some(&vertex));
    desc.setFragmentFunction(Some(&fragment));
    // SAFETY: Only color attachment zero is selected.
    let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(format(pass));
    color.setWriteMask(write_mask(pass.mask()));
    if let Some(eq) = pass.blend().equations {
        color.setBlendingEnabled(true);
        color.setRgbBlendOperation(operation(eq.rgb.op));
        color.setSourceRGBBlendFactor(factor(eq.rgb.src));
        color.setDestinationRGBBlendFactor(factor(eq.rgb.dst));
        color.setAlphaBlendOperation(operation(eq.alpha.op));
        color.setSourceAlphaBlendFactor(factor(eq.alpha.src));
        color.setDestinationAlphaBlendFactor(factor(eq.alpha.dst));
    }
    if program.needs_position() || program.needs_color() {
        let layout = MTLVertexDescriptor::new();
        // SAFETY: Attributes 0 and 1 are disjoint float4 values within each
        // validated 32-byte vertex in buffer zero. No indexing or instancing.
        unsafe {
            let buffer = layout.layouts().objectAtIndexedSubscript(0);
            buffer.setStride(VERTEX_STRIDE);
            buffer.setStepFunction(MTLVertexStepFunction::PerVertex);
            buffer.setStepRate(1);
            for (i, active) in [program.needs_position(), program.needs_color()]
                .into_iter()
                .enumerate()
            {
                if active {
                    let attr = layout.attributes().objectAtIndexedSubscript(i);
                    attr.setFormat(MTLVertexFormat::Float4);
                    attr.setOffset(i * 16);
                    attr.setBufferIndex(0);
                }
            }
        }
        desc.setVertexDescriptor(Some(&layout));
    }
    device
        .native
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|_| Error::Shader)
}

fn vertex_bytes(pass: &Pass<'_>) -> Result<Vec<u8>> {
    let verts = pass.vertices();
    if verts.is_empty()
        || !verts.len().is_multiple_of(3)
        || verts.len() > ryubing_draw::MAX_OUTPUT_VERTICES as usize
    {
        return Err(Error::Extent);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(verts.len() * VERTEX_STRIDE)
        .map_err(|_| Error::Allocation)?;
    for vertex in verts {
        for n in vertex.position.into_iter().chain(vertex.color) {
            data.extend_from_slice(&n.to_le_bytes());
        }
    }
    Ok(data)
}

impl Raster {
    fn prepared(&mut self, pass: &Pass<'_>) -> Result<Pipeline> {
        if let Some(i) = self.pipelines.iter().position(|p| {
            p.bgra == pass.bgra()
                && p.mask == pass.mask()
                && p.blend == pass.blend().equations
                && p.source == pass.program().source()
        }) {
            let entry = self.pipelines.remove(i).ok_or(Error::Shader)?;
            let pipeline = entry.pipeline.clone();
            self.pipelines.push_front(entry);
            return Ok(pipeline);
        }
        if self.device.is_none() {
            self.device = Some(Device::open()?);
        }
        let pipeline = pipeline(self.device.as_ref().ok_or(Error::Device)?, pass)?;
        if self.pipelines.len() == MAX_PIPELINES {
            self.pipelines.pop_back();
        }
        self.pipelines.push_front(Cached {
            source: pass.program().source().into(),
            bgra: pass.bgra(),
            mask: pass.mask(),
            blend: pass.blend().equations,
            pipeline: pipeline.clone(),
        });
        Ok(pipeline)
    }

    fn submit(&mut self, job: &Pass<'_>, pixels: &mut [u8]) -> Result<()> {
        let [width, height] = job.extent().map(|v| v as usize);
        let [x, y, w, h] = job.scissor().map(|v| v as usize);
        if pixels.len() != job.target_size()
            || pixels.is_empty()
            || w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|r| r > width)
            || y.checked_add(h).is_none_or(|b| b > height)
        {
            return Err(Error::Extent);
        }
        let vs = job.words(render::Stage::Vertex);
        let fs = job.words(render::Stage::Fragment);
        if [vs, fs]
            .iter()
            .any(|words| words.len() > render::MAX_STAGE_WORDS)
            || vs.len() != job.program().constants(render::Stage::Vertex).len()
            || fs.len() != job.program().constants(render::Stage::Fragment).len()
        {
            return Err(Error::Shader);
        }
        let state = self.prepared(job)?;
        let device = self.device.as_ref().ok_or(Error::Device)?;
        let fmt = format(job);
        if job.image().is_some() != job.program().texture_word().is_some() {
            return Err(Error::Shader);
        }
        let sampled = job
            .image()
            .map(|image| sampling::Source::prepare(device, self.sampled.take(), image))
            .transpose()?;
        let texture = if let Some(previous) = self.target.take()
            && previous.width() == width
            && previous.height() == height
            && previous.pixelFormat() == fmt
        {
            previous
        } else {
            // SAFETY: The checked attachment uses a single 2D color surface
            // with one RGBA or BGRA texel per four bytes.
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    fmt, width, height, false,
                )
            };
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setUsage(MTLTextureUsage::RenderTarget);
            device
                .native
                .newTextureWithDescriptor(&desc)
                .ok_or(Error::Allocation)?
        };
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        let ptr = NonNull::new(pixels.as_mut_ptr().cast::<c_void>()).ok_or(Error::Short)?;
        // SAFETY: The slice is the complete width * height * 4 linear
        // staging buffer and remains alive through the immediate copy.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, job.row_bytes())
        }
        let vertices = if job.program().needs_position() || job.program().needs_color() {
            Some(device.make_buffer(&vertex_bytes(job)?)?)
        } else {
            None
        };
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: Index zero is always present on a color pass descriptor.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(&texture));
        color.setLoadAction(MTLLoadAction::Load);
        color.setStoreAction(MTLStoreAction::Store);
        let command = device.command()?;
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or(Error::Command)?;
        encoder.setRenderPipelineState(&state);
        if let Some(source) = &sampled {
            source.bind(&encoder);
        }
        if job.blend().equations.is_some() {
            let [r, g, b, a] = job.blend().constant();
            encoder.setBlendColorRed_green_blue_alpha(r, g, b, a);
        }
        let viewport = job.viewport();
        let [origin_x, origin_y, w_px, h_px, near, far] = viewport.region();
        encoder.setViewport(MTLViewport {
            originX: origin_x,
            originY: origin_y,
            width: w_px,
            height: h_px,
            znear: near,
            zfar: far,
        });
        encoder.setCullMode(match viewport.cull {
            Cull::None => MTLCullMode::None,
            Cull::Front => MTLCullMode::Front,
            Cull::Back => MTLCullMode::Back,
        });
        encoder.setFrontFacingWinding(if viewport.clockwise {
            MTLWinding::Clockwise
        } else {
            MTLWinding::CounterClockwise
        });
        let transform = viewport.transform();
        // SAFETY: Metal copies exactly 32 bytes during this call. Buffer
        // one is the vertex translator's two float4 viewport constants.
        unsafe {
            encoder.setVertexBytes_length_atIndex(
                NonNull::from(&transform).cast(),
                std::mem::size_of_val(&transform),
                1,
            );
        }
        // SAFETY: The translator reserves index 2 independently in each
        // stage, separate from the vertex stream and viewport. Metal copies
        // these initialized, nonempty slices (at most 3840 bytes) inline.
        unsafe {
            if let Some(first) = vs.first() {
                encoder.setVertexBytes_length_atIndex(
                    NonNull::from(first).cast(),
                    std::mem::size_of_val(vs),
                    2,
                );
            }
            if let Some(first) = fs.first() {
                encoder.setFragmentBytes_length_atIndex(
                    NonNull::from(first).cast(),
                    std::mem::size_of_val(fs),
                    2,
                );
            }
        }
        encoder.setScissorRect(MTLScissorRect {
            x,
            y,
            width: w,
            height: h,
        });
        // SAFETY: The buffer, when requested by this shader, contains an
        // exact record for every vertex. The command retains its resources.
        unsafe {
            if let Some(buffer) = vertices.as_ref() {
                encoder.setVertexBuffer_offset_atIndex(Some(buffer), 0, 0);
            }
            encoder.drawPrimitives_vertexStart_vertexCount(
                MTLPrimitiveType::Triangle,
                0,
                job.vertices().len(),
            );
        }
        encoder.endEncoding();
        // The following guest command may immediately read or reuse the
        // target. Do not expose an uncompleted render or spin on the CPU.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let completion = RcBlock::new(
            move |_command: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                let _ = tx.try_send(());
            },
        );
        // SAFETY: Metal retains a copied block whose only capture is a
        // thread-safe sender. No pointer to the guest or pixels escapes.
        unsafe {
            command.addCompletedHandler(RcBlock::as_ptr(&completion));
        }
        command.commit();
        if rx.recv_timeout(std::time::Duration::from_secs(2)).is_err()
            || command.status() != MTLCommandBufferStatus::Completed
        {
            return Err(Error::Command);
        }
        // SAFETY: The CPU now has exclusive access to the completed shared
        // texture. The checked output region and row stride are unchanged.
        unsafe {
            texture.getBytes_bytesPerRow_fromRegion_mipmapLevel(ptr, job.row_bytes(), region, 0)
        }
        self.target = Some(texture);
        if let Some(source) = sampled {
            self.sampled = Some(source);
        }
        Ok(())
    }
}
impl Backend for Raster {
    fn triangles(&mut self, pass: &Pass<'_>, pixels: &mut [u8]) -> render::Result<()> {
        self.submit(pass, pixels).map_err(|e| match e {
            Error::Shader => "Metal could not compile this game’s graphics program.",
            Error::Device => "A Metal device is required to draw this image.",
            _ => "The graphics operation did not complete. The game image was left unchanged.",
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn color_channels_use_the_metal_bit_order() {
        for mask in 0..16u8 {
            assert_eq!(
                write_mask(mask).bits(),
                usize::from(mask.reverse_bits() >> 4)
            );
        }
    }
}
