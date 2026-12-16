//! Automatic audio rendering in guest time. QuerySystemEvent follows the
//! 5 ms renderer cadence, independent of host device priming and callbacks.
use super::*;
use ryubing_audio_renderer::{self as render, Engine};
use std::collections::VecDeque;

const PERIOD: u64 = crate::COUNTER_HZ / 200;
const PENDING: usize = 4 * render::SAMPLES;
const MAX_UPDATE: usize = 512 * 1024;
const MAX_REPLY: usize = 32 * 1024;

impl render::Memory for AddressSpace {
    fn readable(&self, r: render::GuestRange) -> bool {
        usize::try_from(r.size).is_ok_and(|n| self.check(r.address, n, Permissions::Read).is_ok())
    }
    fn read(&mut self, addr: u64, out: &mut [u8]) -> bool {
        ryubing_cpu::Memory::read(self, addr, out).is_ok()
    }
}

pub(super) struct Session {
    id: u64,
    work: (u64, u64),
    event: Rc<Cell<bool>>,
    engine: Engine,
    time_limit: u32,
    voice_drop: f32,
    next: Option<u64>,
    pending: VecDeque<i16>,
}

fn session_error(e: render::Error) -> Answer {
    failure(match e {
        render::Error::Unsupported => ResultCode::UnsupportedOperation,
        render::Error::Memory => ResultCode::InvalidAddressInfo,
        render::Error::Output | render::Error::Update => ResultCode::InvalidUpdateInfo,
        render::Error::Capacity | render::Error::Audio => ResultCode::OperationFailed,
    })
}

impl Renderer {
    pub(in crate::service) fn open(
        &mut self,
        call: &Call<'_>,
        objects: &Handles<Object>,
    ) -> Result<Answer> {
        // One mixer per guest process. Additional sessions remain unsupported.
        if self.session.is_some() || self.released.is_some() {
            return Ok(failure(ResultCode::OperationFailed));
        }
        let data = call.fixed::<72>()?;
        let Some(&handle) = call
            .req
            .descriptors
            .handles
            .as_ref()
            .and_then(|h| h.copy.first())
        else {
            return Err(Error::Ipc);
        };
        let Some(&Object::Transfer { start, size }) = objects.get(handle) else {
            return Ok(failure(ResultCode::InvalidAddressInfo));
        };
        let Ok(config) = config::Config::parse(&data[..0x34]) else {
            return Ok(failure(ResultCode::InvalidUpdateInfo));
        };
        let Ok(required) = config.work_buffer_size() else {
            return Ok(failure(ResultCode::InvalidUpdateInfo));
        };
        let provided = u64::from_le_bytes(data[56..64].try_into().map_err(|_| Error::Ipc)?);
        if provided < required || provided > size {
            return Ok(failure(ResultCode::WorkBufferTooSmall));
        }
        let engine = match Engine::new(config) {
            Ok(v) => v,
            Err(e) => return Ok(session_error(e)),
        };
        self.serial = self.serial.checked_add(1).ok_or(Error::Resource)?;
        let id = self.serial;
        self.session = Some(Session {
            id,
            work: (start, size),
            event: Rc::new(Cell::new(false)),
            engine,
            time_limit: 100,
            voice_drop: 1.0,
            next: None,
            pending: VecDeque::with_capacity(PENDING),
        });
        Ok(Answer::child(Service::AudioRenderer(id)))
    }
    pub(in crate::service) fn close_session(&mut self, id: u64) {
        if self.session.as_ref().is_some_and(|s| s.id == id)
            && let Some(s) = self.session.take()
        {
            s.event.set(false);
            self.released = Some(s.work);
        }
    }
    pub(in crate::service) fn command(&mut self, id: u64, call: &mut Call<'_>) -> Result<Answer> {
        let s = self
            .session
            .as_mut()
            .filter(|s| s.id == id)
            .ok_or(Error::Ipc)?;
        Ok(match call.cmd {
            0 => Answer::value(s.engine.config().sample_rate.to_le_bytes()),
            1 => Answer::value(s.engine.config().sample_count.to_le_bytes()),
            2 => Answer::value(s.engine.config().mix_buffer_count.to_le_bytes()),
            3 => Answer::value(u32::from(s.next.is_none()).to_le_bytes()),
            4 | 10 => {
                // The performance buffer is unused for this configuration.
                // Extra input capacity is legal. Never parse beyond TotalSize.
                let Some(input) = call.input(0, MAX_UPDATE)? else {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                };
                let Some(total) = input
                    .get(60..64)
                    .and_then(|v| v.try_into().ok())
                    .map(u32::from_le_bytes)
                else {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                };
                let Some(bytes) = input.get(..total as usize) else {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                };
                let capacity = call.capacity(0, MAX_REPLY)?;
                match s.engine.update(bytes, capacity, call.memory) {
                    Ok(response) => {
                        call.put(0, &response)?;
                        Answer::default()
                    }
                    Err(e) => session_error(e),
                }
            }
            5 => {
                if s.next.is_none() {
                    self.serial = self.serial.checked_add(1).ok_or(Error::Resource)?;
                    s.event.set(false);
                    s.next = Some(call.counter.saturating_add(PERIOD));
                }
                Answer::default()
            }
            6 => {
                s.next = None;
                s.event.set(false);
                s.pending.clear();
                Answer::default()
            }
            7 => Answer::signal(Signal::Local(s.event.clone())),
            8 => {
                let limit = call.scalar()?;
                if limit > 100 {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                }
                s.time_limit = limit;
                Answer::default()
            }
            9 => Answer::value(s.time_limit.to_le_bytes()),
            12 => {
                let v = f32::from_bits(call.scalar()?);
                if !v.is_finite() {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                }
                s.voice_drop = v.clamp(0., 2.);
                Answer::default()
            }
            13 => Answer::value(s.voice_drop.to_le_bytes()),
            _ => failure(ResultCode::UnsupportedOperation),
        })
    }
    pub(in crate::service) fn stream(&self) -> Option<u64> {
        self.session.as_ref()?.next.map(|_| self.serial)
    }
    pub(in crate::service) fn mix(&mut self, out: &mut [i16]) -> usize {
        let Some(s) = &mut self.session else {
            return 0;
        };
        let n = out.len().min(s.pending.len());
        for (dst, sample) in out.iter_mut().zip(s.pending.drain(..n)) {
            *dst = dst.saturating_add(sample);
        }
        n / 2
    }
}

impl Services {
    pub(crate) fn audio_deadline(&self) -> Option<u64> {
        self.renderer.session.as_ref()?.next
    }
    pub(crate) fn render_audio(&mut self, now: u64) -> Result<bool> {
        let Some(session) = self.renderer.session.as_mut() else {
            return Ok(false);
        };
        let Some(mut due) = session.next else {
            return Ok(false);
        };
        if now < due {
            return Ok(false);
        }
        // Limit catch-up after a suspended window or a long host stall. Keep
        // the most recent audio and never issue an unbounded burst of events.
        for _ in 0..2 {
            let data = session
                .engine
                .render()
                .map_err(|_| Error::Service("sound rendering", 4))?;
            if session.pending.len() + data.len() > PENDING {
                let drop = session.pending.len() + data.len() - PENDING;
                session.pending.drain(..drop);
            }
            session.pending.extend(data);
            due = due.saturating_add(PERIOD);
            if due > now {
                break;
            }
        }
        if due <= now {
            due = now.saturating_add(PERIOD);
        }
        session.next = Some(due);
        session.event.set(true);
        Ok(true)
    }
    pub(crate) fn audio_pins(&self, start: u64, size: u64) -> bool {
        self.renderer.session.as_ref().is_some_and(|s| {
            let (addr, len) = s.work;
            addr < start.saturating_add(size) && start < addr.saturating_add(len)
        })
    }
    // Closing a client's original transfer handle must not release a buffer
    // still owned by an open renderer or a duplicate service handle.
    pub(crate) fn release_audio(
        &mut self,
        objects: &Handles<Object>,
        mem: &mut AddressSpace,
    ) -> Result<()> {
        if let Some((addr, len)) = self.renderer.released.take()
            && !objects
                .values()
                .any(|o| matches!(o,Object::Transfer{start,size} if (*start,*size)==(addr,len)))
        {
            mem.protect(addr, len, Permissions::ReadWrite)?;
        }
        Ok(())
    }
}
