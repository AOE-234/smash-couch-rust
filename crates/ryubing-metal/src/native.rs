//! Native Metal implementation of the screen-copy path in MetalRenderer,
//! Window, Pipeline and Blit.metal. No host graphics backend is substituted.
mod sampling;
mod triangles;
use crate::{Crop, Error, Frame, Result};
use block2::RcBlock;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained, runtime::ProtocolObject,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSDefaultRunLoopMode, NSObject, NSObjectProtocol, NSRunLoop, NSString};
use objc2_metal::*;
use objc2_quartz_core::{
    CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate, CAMetalDrawable,
    CAMetalLayer,
};
use std::cell::RefCell;
use std::{collections::VecDeque, ffi::c_void, ptr::NonNull};
pub use triangles::guest_graphics;

type Object<T> = Retained<ProtocolObject<T>>;
type Command = Object<dyn MTLCommandBuffer>;
const MAX_COMMAND_BUFFERS: usize = 16;
const BUFFERED_FRAMES: usize = 3;
// The shader runs on the GPU. The CPU side and binding logic are Rust.
// Equivalent to the original four-vertex blit with a direct texture binding.
const BLIT: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct ScreenPoint { float4 position [[position]]; float2 uv; };
vertex ScreenPoint vertexMain(uint vid [[vertex_id]], constant float4 &coords [[buffer(0)]]) {
    uint x=vid&1, y=vid>>1;
    ScreenPoint v;
    v.position=float4(float(x)*2.0f-1.0f,1.0f-float(y)*2.0f,0.0f,1.0f);
    v.uv=float2(coords[x],coords[2+y]);
    return v;
}
fragment float4 fragmentMain(ScreenPoint v [[stage_in]],texture2d<float> image [[texture(0)]]) {
    constexpr sampler s(coord::normalized, address::clamp_to_edge, filter::linear);
    return image.sample(s,v.uv);
}
"#;

pub struct Device {
    native: Object<dyn MTLDevice>,
    queue: Object<dyn MTLCommandQueue>,
}
impl Device {
    pub fn open() -> Result<Self> {
        let native = MTLCreateSystemDefaultDevice().ok_or(Error::Device)?;
        let queue = native
            .newCommandQueueWithMaxCommandBufferCount(MAX_COMMAND_BUFFERS)
            .ok_or(Error::Allocation)?;
        Ok(Self { native, queue })
    }
    pub fn supports_depth24(&self) -> bool {
        self.native.isDepth24Stencil8PixelFormatSupported()
    }
    pub fn make_buffer(&self, bytes: &[u8]) -> Result<Object<dyn MTLBuffer>> {
        if bytes.is_empty() || bytes.len() > self.native.maxBufferLength().min(256 * 1024 * 1024) {
            return Err(Error::Extent);
        }
        let ptr = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()).ok_or(Error::Short)?;
        // Metal copies the complete, initialized input slice before returning.
        unsafe {
            self.native.newBufferWithBytes_length_options(
                ptr,
                bytes.len(),
                MTLResourceOptions::StorageModeShared,
            )
        }
        .ok_or(Error::Allocation)
    }
    fn upload(
        &self,
        image: &Frame<'_>,
        old: Option<Object<dyn MTLTexture>>,
    ) -> Result<Object<dyn MTLTexture>> {
        let [w, h] = image.dimensions().map(|v| v as usize);
        let fmt = image.format().metal(self.supports_depth24())?;
        // A recycled texture was removed from a completed command. Never
        // replace pixels still being sampled by another command buffer.
        let tex = if let Some(t) = old
            && t.width() == w
            && t.height() == h
            && t.pixelFormat() == fmt
        {
            t
        } else {
            // SAFETY: Frame has nonzero, bounded 2D dimensions and a validated format.
            let desc = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    fmt, w, h, false,
                )
            };
            desc.setStorageMode(MTLStorageMode::Shared);
            desc.setUsage(MTLTextureUsage::ShaderRead);
            self.native
                .newTextureWithDescriptor(&desc)
                .ok_or(Error::Allocation)?
        };
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: w,
                height: h,
                depth: 1,
            },
        };
        let ptr = NonNull::new(image.pixels().as_ptr().cast_mut().cast::<c_void>())
            .ok_or(Error::Short)?;
        // Pitch, height, and the last byte of each row were checked before
        // exposing this Frame. replaceRegion copies synchronously.
        unsafe {
            tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, ptr, image.row_bytes())
        };
        Ok(tex)
    }
    fn command(&self) -> Result<Command> {
        self.queue.commandBuffer().ok_or(Error::Command)
    }
    fn blit_pipeline(&self) -> Result<Object<dyn MTLRenderPipelineState>> {
        let lib = self
            .native
            .newLibraryWithSource_options_error(&NSString::from_str(BLIT), None)
            .map_err(|_| Error::Shader)?;
        let vertex = lib
            .newFunctionWithName(&NSString::from_str("vertexMain"))
            .ok_or(Error::Shader)?;
        let fragment = lib
            .newFunctionWithName(&NSString::from_str("fragmentMain"))
            .ok_or(Error::Shader)?;
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(&vertex));
        descriptor.setFragmentFunction(Some(&fragment));
        // Attachment zero is the sole CAMetalLayer color target.
        unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) }
            .setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        self.native
            .newRenderPipelineStateWithDescriptor_error(&descriptor)
            .map_err(|_| Error::Shader)
    }
}
struct Picture {
    source: Object<dyn MTLTexture>,
    size: [u32; 2],
    crop: Crop,
    report: Box<dyn Fn(f64) + Send + Sync>,
}

struct Commands {
    device: Device,
    pipeline: Object<dyn MTLRenderPipelineState>,
    in_flight: VecDeque<(Command, Object<dyn MTLTexture>)>,
    spare: Vec<Object<dyn MTLTexture>>,
    pending: Option<Picture>,
    failure: Option<Error>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind=MainThreadOnly]
    #[name="CouchMetalPresentation"]
    #[ivars=RefCell<Commands>]
    struct Presentation;

    unsafe impl NSObjectProtocol for Presentation {}
    // SAFETY: The only display link for this delegate is registered on
    // the main run loop. Its callback is never moved to another thread.
    unsafe impl CAMetalDisplayLinkDelegate for Presentation {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn draw_update(&self, link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            let Ok(mut commands) = self.ivars().try_borrow_mut() else { return };
            let Some(picture) = commands.pending.take() else { return };
            link.setPaused(true);
            // Commit and present now, using exactly this callback's drawable.
            // No drawable is requested or retained while the guest runs.
            if let Err(failure) = commands.submit(update.drawable(), picture) {
                commands.failure = Some(failure);
            }
        }
    }
);

pub struct Renderer {
    layer: Retained<CAMetalLayer>,
    link: Retained<CAMetalDisplayLink>,
    presenter: Retained<Presentation>,
    closed: bool,
}
impl Renderer {
    pub fn open(main: MainThreadMarker, size: [u32; 2]) -> Result<Self> {
        let device = Device::open()?;
        let pipeline = device.blit_pipeline()?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device.native));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setMaximumDrawableCount(BUFFERED_FRAMES);
        layer.setDisplaySyncEnabled(true);
        let object = Presentation::alloc(main).set_ivars(RefCell::new(Commands {
            device,
            pipeline,
            in_flight: VecDeque::with_capacity(BUFFERED_FRAMES),
            spare: Vec::with_capacity(BUFFERED_FRAMES),
            pending: None,
            failure: None,
        }));
        // SAFETY: The superclass is NSObject, initialized once on main.
        let presenter: Retained<Presentation> = unsafe { msg_send![super(object), init] };
        let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), &layer);
        link.setPaused(true);
        link.setDelegate(Some(ProtocolObject::from_ref(&*presenter)));
        let r = Self {
            layer,
            link,
            presenter,
            closed: false,
        };
        r.resize(size)?;
        // SAFETY: All link and delegate use is confined to this main run
        // loop. The renderer keeps the weak delegate alive until invalidate.
        unsafe {
            r.link
                .addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSDefaultRunLoopMode)
        };
        Ok(r)
    }
    pub fn layer(&self) -> &CAMetalLayer {
        &self.layer
    }
    pub fn resize(&self, size: [u32; 2]) -> Result<()> {
        if size.into_iter().any(|v| !(1..=16384).contains(&v)) {
            return Err(Error::Extent);
        }
        self.layer
            .setDrawableSize(CGSize::new(size[0] as f64, size[1] as f64));
        Ok(())
    }
    pub fn vsync(&self, enabled: bool) {
        self.layer.setDisplaySyncEnabled(enabled)
    }
    pub fn ready(&mut self) -> Result<bool> {
        if self.closed {
            return Ok(false);
        }
        let mut state = self
            .presenter
            .ivars()
            .try_borrow_mut()
            .map_err(|_| Error::Command)?;
        if let Some(e) = state.failure.take() {
            return Err(e);
        }
        state.retire(false)?;
        Ok(state.pending.is_none() && state.in_flight.len() < BUFFERED_FRAMES)
    }
    pub fn media_time() -> f64 {
        objc2_quartz_core::CACurrentMediaTime()
    }
    /// An occluded window must not keep an old picture for redisplay.
    pub fn suspend(&mut self) {
        self.link.setPaused(true);
        if let Ok(mut state) = self.presenter.ivars().try_borrow_mut()
            && let Some(frame) = state.pending.take()
        {
            state.spare.push(frame.source);
        }
    }
    pub fn finish(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            self.suspend();
            self.link.invalidate();
            self.link.setDelegate(None);
        }
        let mut state = self
            .presenter
            .ivars()
            .try_borrow_mut()
            .map_err(|_| Error::Command)?;
        state.retire(true)?;
        state.failure.take().map_or(Ok(()), Err)
    }
    /// Stage one image. The main-thread display link presents it when a
    /// drawable becomes available. The guest never waits for a drawable.
    pub fn present(
        &mut self,
        image: &Frame<'_>,
        crop: Crop,
        report: impl Fn(f64) + Send + Sync + 'static,
    ) -> Result<()> {
        if !self.ready()? {
            return Err(Error::Drawable);
        }
        {
            let mut state = self
                .presenter
                .ivars()
                .try_borrow_mut()
                .map_err(|_| Error::Command)?;
            let reuse = state.spare.pop();
            let source = state.device.upload(image, reuse)?;
            state.pending = Some(Picture {
                source,
                size: image.dimensions(),
                crop,
                report: Box::new(report),
            });
        }
        self.link.setPaused(false);
        Ok(())
    }
}
impl Commands {
    fn retire(&mut self, wait: bool) -> Result<()> {
        while let Some((front, _)) = self.in_flight.front() {
            if wait {
                front.waitUntilCompleted()
            }
            let state = front.status();
            if state == MTLCommandBufferStatus::Error {
                self.in_flight.pop_front();
                return Err(Error::Command);
            }
            if state != MTLCommandBufferStatus::Completed {
                break;
            }
            if let Some((_, texture)) = self.in_flight.pop_front() {
                self.spare.push(texture);
            }
        }
        Ok(())
    }
    fn submit(&mut self, drawable: Object<dyn CAMetalDrawable>, picture: Picture) -> Result<()> {
        let Picture {
            source,
            size,
            crop,
            report,
        } = picture;
        let destination = drawable.texture();
        let dst = [destination.width() as u32, destination.height() as u32];
        let plan = crop.plan(size, dst)?;
        let pass = MTLRenderPassDescriptor::new();
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        color.setTexture(Some(&destination));
        color.setLoadAction(MTLLoadAction::Clear);
        color.setStoreAction(MTLStoreAction::Store);
        color.setClearColor(MTLClearColor {
            red: 0.,
            green: 0.,
            blue: 0.,
            alpha: 1.,
        });
        let command = self.device.command()?;
        let encoder = command
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or(Error::Command)?;
        let [origin_x, origin_y, width, height] = plan.viewport.map(|v| v as f64);
        encoder.setViewport(MTLViewport {
            originX: origin_x,
            originY: origin_y,
            width,
            height,
            znear: 0.,
            zfar: 1.,
        });
        encoder.setRenderPipelineState(&self.pipeline);
        let coords = NonNull::from(&plan.texcoords).cast::<c_void>();
        // Four f32 values at vertex buffer 0 and a sampled 2D texture at
        // fragment slot 0 match the two declarations in BLIT.
        unsafe {
            encoder.setVertexBytes_length_atIndex(coords, size_of::<[f32; 4]>(), 0);
            encoder.setFragmentTexture_atIndex(Some(&source), 0);
            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
        }
        encoder.endEncoding();
        let target: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);
        let expected = target.drawableID();
        let receipt = RcBlock::new(move |value: NonNull<ProtocolObject<dyn MTLDrawable>>| {
            // SAFETY: The system supplies a live drawable for this callback.
            // A zero timestamp counts as skipped for the timing model.
            // Only the main thread can add a verified time to guest history.
            let shown = unsafe { value.as_ref() };
            if shown.drawableID() == expected {
                report(shown.presentedTime());
            }
        });
        // SAFETY: Metal copies the typed block. It captures a thread-safe
        // sender and identifiers only. It never borrows the screen or guest.
        unsafe {
            target.addPresentedHandler(RcBlock::as_ptr(&receipt));
        }
        command.commit();
        target.present();
        self.in_flight.push_back((command, source));
        Ok(())
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
