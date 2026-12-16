use super::*;
use crate::{COUNTER_HZ, Process};
use am::{Focus, Input, Notice, Output};

/// One foreground application, one managed layer, and one display.
/// No guest-supplied PID or service handle crosses the host boundary.
const PID: u64 = crate::PROCESS_ID;
const LAYER: u64 = 1;
pub(crate) struct Host {
    pub display: vi::State,
    pub active: bool,
    pub exit: bool,
    pub vsync: bool,
    pub buffer_free: bool,
}
impl Host {
    pub(super) fn signaled(&self, e: vi::Event) -> bool {
        match e {
            vi::Event::DisplayVsync(id) => id == vi::DISPLAY_ID && self.vsync,
            vi::Event::BufferFree(b) => self.display.binder_id() == Some(b) && self.buffer_free,
        }
    }
    pub(super) fn clear(&mut self, e: vi::Event) {
        match e {
            vi::Event::DisplayVsync(_) => self.vsync = false,
            vi::Event::BufferFree(_) => self.buffer_free = false,
        }
    }
}
impl am::Host for Host {
    fn add_resource_user_id(&mut self, pid: u64) -> am::AmResult<i64> {
        if pid != PID {
            return Err(am::INVALID_PARAMETERS);
        }
        Ok(pid as i64)
    }
    fn create_layer(&mut self, pid: u64) -> am::AmResult<i64> {
        if pid != PID {
            return Err(am::INVALID_PARAMETERS);
        }
        self.display
            .grant_managed_layer(LAYER)
            .map_err(|_| am::NOT_AVAILABLE)?;
        Ok(LAYER as i64)
    }
    fn set_render_layer(&mut self, id: i64) -> am::AmResult<()> {
        if self.display.managed_layer_id() != u64::try_from(id).ok() {
            return Err(am::OBJECT_INVALID);
        }
        self.active = true;
        Ok(())
    }
    fn performance_mode(&mut self) -> am::AmResult<u32> {
        // This guest is configured for docked mode.
        Ok(1)
    }
}
pub(super) fn new() -> am::Applet<Host> {
    let host = Host {
        display: vi::State::new(),
        active: false,
        exit: false,
        vsync: false,
        buffer_free: false,
    };
    let mut a = am::Applet::new(host, Focus::In, true);
    a.resolution = Some((1280, 720));
    a.language = Some(am::Language {
        desired: *b"en-US\0\0\0",
        desired_title: 0,
        supported: 0,
        codes: vec![*b"en-US\0\0\0"],
    });
    let _ = a.notify(Notice::FocusChanged(Focus::In));
    a
}
impl Services {
    /// The point-in-time notification belongs to the returned readable
    /// event. A duplicated handle or active waiter can outlive its creator.
    fn applet_signal(&mut self, event: am::Event) -> Signal {
        if !matches!(event, am::Event::Local(..)) {
            return Signal::Applet(event);
        }
        let latch = self
            .copied_events
            .get(&event)
            .and_then(std::rc::Weak::upgrade)
            .unwrap_or_else(|| Rc::new(Cell::new(false)));
        if self.applet.signaled(event) {
            self.applet.clear(event);
            latch.set(true);
        }
        self.copied_events.insert(event, Rc::downgrade(&latch));
        Signal::Local(latch)
    }
    pub(super) fn application(&mut self, id: am::Service, call: &mut Call<'_>) -> Result<Answer> {
        let cmd = call.cmd;
        let n = self.applet.inline_size(id, cmd);
        let incoming = call.input(0, am::MAX_BUFFER)?;
        let capacity = call.capacity(0, am::MAX_BUFFER)?;
        let how = if id == am::ROOT {
            let wire = call.req.descriptors.handles.as_ref().ok_or(Error::Ipc)?;
            if wire.pid.is_none()
                || wire.copy.as_slice() != [CURRENT_PROCESS]
                || !wire.moved.is_empty()
            {
                return Err(Error::Ipc);
            }
            Input::Open { pid: PID }
        } else if let Some(bytes) = &incoming {
            Input::Send(bytes)
        } else if capacity != 0 {
            Input::Receive(capacity as u64)
        } else {
            Input::None
        };
        let exiting = cmd == 0 && self.applet.controller(id).is_some();
        let result = self.applet.dispatch_guest(id, cmd, call.inline(n)?, how);
        if exiting && result.code == 0 {
            self.applet.host.exit = true;
        }
        let mut answer = Answer {
            code: result.code,
            data: result.data,
            ..Answer::default()
        };
        match result.output {
            Some(Output::Child(c)) => answer.child = Some(Object::Channel(Service::Application(c))),
            Some(Output::Readable(e)) => answer.child = Some(Object::Signal(self.applet_signal(e))),
            Some(Output::Buffer(b)) => call.put(0, &b)?,
            None => {}
        }
        Ok(answer)
    }
    pub(super) fn display(&mut self, service: vi::Service, call: &mut Call<'_>) -> Result<Answer> {
        let cmd = call.cmd;
        let n = wire::display_size(service, cmd);
        let input = call.input(0, vi::MAX_PARCEL_SIZE)?;
        let room = call.capacity(0, vi::MAX_PARCEL_SIZE)?;
        let ns = (u128::from(call.counter) * 1_000_000_000 / u128::from(COUNTER_HZ))
            .min(i64::MAX as u128) as i64;
        // Stage producer operations. A bad guest handle must not replace a
        // live layer, free its backing or make a slot look available.
        let mut proposed = self.applet.host.display.clone();
        let before = proposed.queue().map_or(0, |q| q.free_mask());
        let result = proposed.dispatch(service, cmd, call.inline(n)?, input.as_deref(), room, ns);
        if result.failure.is_some() {
            return Err(Error::Service("display", cmd));
        }
        let after = proposed.queue().map_or(0, |q| q.free_mask());
        let ids: Vec<_> = proposed
            .queue()
            .into_iter()
            .flat_map(|q| q.backing_ids())
            .collect();
        if self
            .video
            .device
            .set_display_objects(&ids, |b| crate::gpu::authorized(call.memory, b))
            .is_err()
        {
            return Ok(Answer {
                code: vi::result::INVALID_ARGUMENTS,
                ..Default::default()
            });
        }
        self.applet.host.display = proposed;
        self.applet.host.buffer_free |= (after & !before) != 0;
        call.put(0, &result.output)?;
        let child = match (result.service, result.event) {
            (Some(s), None) => Some(Object::Channel(Service::Display(s))),
            (None, Some(e)) => Some(Object::Signal(Signal::Display(e))),
            (None, None) => None,
            _ => return Err(Error::Ipc),
        };
        Ok(Answer {
            code: result.result,
            data: result.inline,
            child,
        })
    }
}

impl Process {
    pub fn set_foreground(&mut self, foreground: bool) -> Result<()> {
        if !foreground {
            self.touch(ryubing_hid::TouchEvent::End(None))?;
        }
        let focus = if foreground { Focus::In } else { Focus::Out };
        self.services
            .applet
            .notify(Notice::FocusChanged(focus))
            .map_err(|_| Error::Resource)?;
        self.poll_waits();
        Ok(())
    }
    pub fn request_exit(&mut self) -> Result<()> {
        self.services
            .applet
            .notify(Notice::Exit)
            .map_err(|_| Error::Resource)?;
        self.poll_waits();
        Ok(())
    }
    pub fn display_refresh(&mut self) {
        self.services.video.refreshes = self.services.video.refreshes.saturating_add(1);
        self.services.applet.host.vsync = true;
        self.poll_waits();
    }
    pub fn update_controllers(
        &mut self,
        hid: &mut ryubing_hid::Hid,
        pads: &[ryubing_hid::Pad; 8],
    ) -> Result<()> {
        hid.docked = true;
        hid.supported_styles = self.services.style;
        for (i, enabled) in hid.supported_players.iter_mut().enumerate() {
            let id = if i < 8 { i as u32 } else { 0x20 };
            *enabled = self.services.active && self.services.ids.contains(&id);
        }
        hid.update(pads).map_err(|_| Error::Ipc)?;
        self.set_input(hid.bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn child(reply: am::Reply) -> am::Service {
        match reply.output {
            Some(Output::Child(id)) => id,
            _ => panic!("expected child"),
        }
    }
    #[test]
    fn copied_events_remain_readable_after_controller_close() {
        let mut s = Services::new();
        let proxy = child(
            s.applet
                .dispatch_guest(am::ROOT, 0, &[0; 8], Input::Open { pid: PID }),
        );
        let controller = child(s.applet.dispatch_guest(proxy, 1, &[], Input::None));
        let result = s.applet.dispatch_guest(controller, 9, &[], Input::None);
        let Some(Output::Readable(id)) = result.output else {
            panic!("expected readable event")
        };
        let waiter = s.applet_signal(id);
        let copy = s.applet_signal(id);
        let table = Handles::new(8).unwrap();
        s.dispose(&table, Service::Application(controller));
        assert!(s.signaled(&waiter));
        s.clear(&copy);
        assert!(!s.signaled(&waiter));
    }
}
