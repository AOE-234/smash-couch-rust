//! Ryubing scanout on a native NSWindow. Bind a Metal layer only for a real,
//! fully copied image. The parent owns no emulator graphics resources.
use super::{Desktop, Result};
use couch_window::{NSView, Retained};
use ryubing_horizon::{
    Process,
    gpu::{Scanout, Ticket},
};
use ryubing_metal::{
    Crop, Format, Frame, Renderer,
    pacing::{Display, Pacing},
};
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};

struct Receipt {
    ticket: Ticket,
    plan: Option<u64>,
    media_time: f64,
}

pub(super) struct Screen {
    renderer: Renderer,
    origin: f64,
    sender: SyncSender<Receipt>,
    feedback: Receiver<Receipt>,
    pacing: Pacing,
    next_sample: f64,
    suspended: bool,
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
            pacing: Pacing::default(),
            next_sample: 0.,
            suspended: false,
            renderer,
            view,
            previous,
        })
    }
    fn sample(&mut self, window: &Desktop, now: f64) {
        let timing = window.screen_timing().map(|screen| Display {
            id: u64::from(screen.id),
            full_screen: screen.full_screen,
            minimum_interval: screen.minimum,
            maximum_interval: screen.maximum,
            granularity: screen.granularity,
        });
        self.pacing.sample(timing, now);
        self.next_sample = now + 0.25;
    }

    pub(super) fn observe(&mut self, window: &Desktop, program: &mut Process, visible: bool) {
        let now = Renderer::media_time();
        if visible {
            if self.suspended {
                self.pacing.transition(now);
            }
            if self.suspended || now >= self.next_sample {
                self.sample(window, now);
            }
        } else if !self.suspended {
            self.renderer.suspend();
            self.pacing.suspend();
        }
        self.suspended = !visible;
        for receipt in self.feedback.try_iter() {
            if let Some(sequence) = receipt.plan {
                self.pacing.feedback(sequence, receipt.media_time, now);
            }
            // A target or an unshown frame must never reach the guest's frame history.
            if let Some(ns) = presentation_ns(receipt.media_time, self.origin, now) {
                program.record_presentation(receipt.ticket, ns);
            }
        }
    }

    pub(super) fn correction(&self, left: Duration) -> i64 {
        if self.suspended {
            return 0;
        }
        self.pacing.correction(Renderer::media_time(), left)
    }

    pub(super) fn ready(&mut self) -> Result<bool> {
        Ok(self.renderer.ready()?)
    }

    pub(super) fn present(&mut self, input: &Scanout, window: &Desktop) -> Result<()> {
        if self.sync != (input.interval != 0) {
            self.sync = input.interval != 0;
            self.renderer.vsync(self.sync);
        }
        let current = size(&self.view);
        if current != self.previous {
            self.renderer.resize(current)?;
            self.previous = current;
            self.pacing.transition(Renderer::media_time());
            self.next_sample = 0.;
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
        let now = Renderer::media_time();
        if now >= self.next_sample {
            self.sample(window, now);
        }
        // CAMetalDisplayLink requires plain present(). The grid can steer
        // guest preparation. It cannot set a timed deadline on this drawable.
        let plan = self
            .pacing
            .plan(now, input.interval)
            .map(|aim| aim.sequence);
        let tx = self.sender.clone();
        let ticket = input.ticket;
        match self.renderer.present(&image, crop, move |media_time| {
            let _ = tx.try_send(Receipt {
                ticket,
                plan,
                media_time,
            });
        }) {
            Ok(()) => Ok(()),
            Err(ryubing_metal::Error::Drawable) => {
                self.pacing.suspend();
                self.next_sample = 0.;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
    pub(super) fn finish(&mut self) -> Result<()> {
        self.renderer.finish()?;
        Ok(())
    }
}

fn presentation_ns(shown: f64, origin: f64, now: f64) -> Option<i64> {
    if !shown.is_finite() || shown <= origin || shown <= 0. || shown > now + 0.001 {
        return None;
    }
    let ns = ((shown - origin) * 1e9) as i64;
    (ns > 0).then_some(ns)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_real_presentation_can_stamp_the_guest_history() {
        assert_eq!(presentation_ns(100.125, 100., 100.5), Some(125_000_000));
        for shown in [0., -1., 99., 100., 101., f64::INFINITY, f64::NAN] {
            assert_eq!(presentation_ns(shown, 100., 100.5), None);
        }
    }
}
