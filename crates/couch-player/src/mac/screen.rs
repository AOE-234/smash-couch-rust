//! Ryubing scanout on a native NSWindow. Bind a Metal layer only for a real,
//! fully copied image. The parent owns no emulator graphics resources.
use super::{Desktop, Result};
use couch_window::{NSView, Pointer, Retained};
use ryubing_hid::TouchEvent;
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

#[derive(Clone, Copy)]
struct PictureArea {
    size: [u32; 2],
    viewport: [u32; 4],
}
impl PictureArea {
    /// Ryubing IMouse.GetScreenPosition for the 16:9 panel. The black
    /// borders have no coordinates. Leaving the picture ends a contact.
    fn point(&self, [x, y]: [f64; 2]) -> Option<[u32; 2]> {
        let [left, top, width, height] = self.viewport;
        if !x.is_finite() || !y.is_finite() || x < 0. || y < 0. {
            return None;
        }
        let dx = (x as u32).checked_sub(left)?;
        let dy = (y as u32).checked_sub(top)?;
        if dx >= width || dy >= height {
            return None;
        }
        Some([
            (u64::from(dx) * 1280 / u64::from(width)) as u32,
            (u64::from(dy) * 720 / u64::from(height)) as u32,
        ])
    }

    fn event(&self, action: Pointer) -> TouchEvent {
        match action {
            Pointer::Down(p) => self
                .point(p)
                .map_or(TouchEvent::End(None), TouchEvent::Begin),
            Pointer::Drag(p) => self
                .point(p)
                .map_or(TouchEvent::End(None), TouchEvent::Move),
            Pointer::Up(p) => TouchEvent::End(self.point(p)),
        }
    }
}

struct Receipt {
    area: PictureArea,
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
    last_shown: Option<(f64, PictureArea)>,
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
            last_shown: None,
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
            self.last_shown = None;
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
                if visible
                    && receipt.area.size == self.previous
                    && self
                        .last_shown
                        .is_none_or(|(latest, _)| receipt.media_time > latest)
                {
                    self.last_shown = Some((receipt.media_time, receipt.area));
                }
            }
        }
    }

    pub(super) fn input(
        &self,
        window: &Desktop,
        program: &mut Process,
        wait: Duration,
    ) -> Result<()> {
        let active = || window.is_front() && window.can_draw();
        let Some((_, area)) = self
            .last_shown
            .filter(|(_, a)| active() && a.size == size(&self.view))
        else {
            program.touch(TouchEvent::End(None))?;
            window.events(wait);
            return Ok(());
        };
        let events = window.player_events(wait, &self.view);
        if !active() || size(&self.view) != area.size {
            program.touch(TouchEvent::End(None))?;
        } else {
            for event in events {
                program.touch(area.event(event))?;
            }
        }
        Ok(())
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
            self.last_shown = None;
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
        let area = PictureArea {
            size: current,
            viewport: crop.plan(image.dimensions(), current)?.viewport,
        };
        let tx = self.sender.clone();
        let ticket = input.ticket;
        match self.renderer.present(&image, crop, move |media_time| {
            let _ = tx.try_send(Receipt {
                area,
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
    fn pointer_coordinates_use_the_visible_picture_and_never_the_black_borders() {
        let area = |size| PictureArea {
            size,
            viewport: Crop::default().plan([1280, 720], size).unwrap().viewport,
        };
        let tall = area([1280, 1024]);
        assert_eq!(tall.point([0., 152.]), Some([0, 0]));
        assert_eq!(tall.point([1279.99, 871.5]), Some([1279, 719]));
        assert_eq!(tall.point([640., 512.]), Some([640, 360]));
        for p in [
            [640., 151.99],
            [1279., 872.],
            [1280., 300.],
            [-0.1, 300.],
            [f64::NAN, 200.],
            [1., f64::INFINITY],
        ] {
            assert_eq!(tall.event(Pointer::Drag(p)), TouchEvent::End(None));
        }
        let wide = area([3200, 1440]);
        assert_eq!(
            wide.event(Pointer::Down([1600., 720.])),
            TouchEvent::Begin([640, 360])
        );
        assert_eq!(
            wide.event(Pointer::Drag([2879.5, 1439.])),
            TouchEvent::Move([1279, 719])
        );
        assert_eq!(
            wide.event(Pointer::Up([320., 0.])),
            TouchEvent::End(Some([0, 0]))
        );
        assert!(wide.point([319., 720.]).is_none());
        assert!(wide.point([2880., 720.]).is_none());
    }

    #[test]
    fn only_a_real_presentation_can_stamp_the_guest_history() {
        assert_eq!(presentation_ns(100.125, 100., 100.5), Some(125_000_000));
        for shown in [0., -1., 99., 100., 101., f64::INFINITY, f64::NAN] {
            assert_eq!(presentation_ns(shown, 100., 100.5), None);
        }
    }
}
