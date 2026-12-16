//! Ryubing scanout on a native NSWindow. Bind a Metal layer only for a real,
//! fully copied image. The parent owns no emulator graphics resources.
use super::{Desktop, Result};
use couch_window::{NSView, Retained};
use ryubing_horizon::{
    Process,
    gpu::{Scanout, Ticket},
};
use ryubing_metal::{Crop, Format, Frame, Renderer};
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::Instant,
};

pub(super) struct Screen {
    renderer: Renderer,
    origin: f64,
    sender: SyncSender<(Ticket, i64)>,
    feedback: Receiver<(Ticket, i64)>,
    sync: bool,
    view: Retained<NSView>,
    previous: [u32; 2],
}

fn size(view: &NSView) -> [u32; 2] {
    let rect = view.convertRectToBacking(view.bounds());
    [rect.size.width, rect.size.height].map(|v| v.round().clamp(1., 8192.) as u32)
}
impl Screen {
    pub(super) fn open(w: &Desktop, start: Instant) -> Result<Self> {
        let origin = Renderer::media_time() - start.elapsed().as_secs_f64();
        let (sender, feedback) = mpsc::sync_channel(16);
        let view = w.root();
        let previous = size(&view);
        let renderer = Renderer::open(w.main, previous)?;
        view.setLayer(Some(renderer.layer()));
        view.setWantsLayer(true);
        w.attach(&view);
        Ok(Self {
            origin,
            sender,
            feedback,
            sync: true,
            renderer,
            view,
            previous,
        })
    }
    pub(super) fn ready(&mut self, program: &mut Process, visible: bool) -> Result<bool> {
        for (ticket, ns) in self.feedback.try_iter() {
            program.record_presentation(ticket, ns);
        }
        if !visible {
            self.renderer.suspend();
            return Ok(false);
        }
        Ok(self.renderer.ready()?)
    }
    pub(super) fn present(&mut self, input: &Scanout) -> Result<()> {
        if self.sync != (input.interval != 0) {
            self.sync = input.interval != 0;
            self.renderer.vsync(self.sync);
        }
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
        // Only an actual presentation callback can stamp this frame as shown.
        // A skipped frame has no receipt, even if its texture was staged.
        let origin = self.origin;
        let tx = self.sender.clone();
        let id = input.ticket;
        match self.renderer.present(&image, crop, move |t| {
            let ns = ((t - origin) * 1_000_000_000.) as i64;
            if ns > 0 {
                let _ = tx.try_send((id, ns));
            }
        }) {
            Ok(()) | Err(ryubing_metal::Error::Drawable) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    pub(super) fn finish(&mut self) -> Result<()> {
        self.renderer.finish()?;
        Ok(())
    }
}
