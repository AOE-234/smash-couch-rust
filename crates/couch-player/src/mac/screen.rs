//! Ryubing scanout on a native NSWindow. Bind a Metal layer only for a real,
//! fully copied image. The parent owns no emulator graphics resources.
use super::{Desktop, Result};
use couch_window::{NSView, Retained};
use ryubing_horizon::gpu::Scanout;
use ryubing_metal::{Crop, Format, Frame, Renderer};

pub(super) struct Screen {
    renderer: Renderer,
    view: Retained<NSView>,
    previous: [u32; 2],
}

fn size(view: &NSView) -> [u32; 2] {
    let rect = view.convertRectToBacking(view.bounds());
    [rect.size.width, rect.size.height].map(|v| v.round().clamp(1., 8192.) as u32)
}
impl Screen {
    pub(super) fn open(w: &Desktop) -> Result<Self> {
        let view = w.root();
        let previous = size(&view);
        let renderer = Renderer::open(w.main, previous)?;
        view.setLayer(Some(renderer.layer()));
        view.setWantsLayer(true);
        w.attach(&view);
        Ok(Self {
            renderer,
            view,
            previous,
        })
    }
    pub(super) fn present(&mut self, input: &Scanout) -> Result<()> {
        let current = size(&self.view);
        if current != self.previous {
            self.renderer.resize(current)?;
            self.previous = current;
        }
        let format = if input.bgra {
            Format::B8G8R8A8Unorm
        } else {
            Format::R8G8B8A8Unorm
        };
        let image = if let Some(gob) = input.gob_y {
            Frame::block_linear(input.width, input.height, format, gob, &input.pixels)?
        } else {
            Frame::linear(
                input.width,
                input.height,
                format,
                input.pitch,
                &input.pixels,
            )?
        };
        let mut crop = Crop {
            flip_x: input.flip_x,
            flip_y: input.flip_y,
            ..Default::default()
        };
        if !input.crop.is_empty() {
            crop.left = input.crop.left as u32;
            crop.right = input.crop.right as u32;
            crop.top = input.crop.top as u32;
            crop.bottom = input.crop.bottom as u32;
        }
        // A drawable can be unavailable while macOS changes displays or
        // moves the window. Drop this frame and keep the guest alive.
        match self.renderer.present(&image, crop) {
            Ok(()) | Err(ryubing_metal::Error::Drawable) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub(super) fn finish(&mut self) -> Result<()> {
        self.renderer.finish()?;
        Ok(())
    }
}
