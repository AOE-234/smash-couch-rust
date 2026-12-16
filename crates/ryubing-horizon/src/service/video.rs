//! NvDrv IPC bridge. The GPU and the VI consumer see the same driver's
//! object table for the lifetime of this process.
use super::*;
use crate::{
    Process,
    gpu::{self, Channel, Scanout},
};
use ryubing_nvdrv::{self as nv, Nv, NvResult};
use ryubing_nvmap::{Backing, Driver, GpfifoEntry};
use std::num::NonZeroU64;

#[derive(Default)]
pub(crate) struct Video {
    device: nv::NvDrv,
    channel: Option<Channel>,
}
struct Context<'a> {
    transfer: Option<u64>,
    memory: &'a mut AddressSpace,
    channel: &'a mut Option<Channel>,
    counter: u64,
    failure: Option<gpu::Error>,
    work: gpu::Work,
}
impl nv::Host for Context<'_> {
    fn initialize(&mut self, size: u32) -> Nv<NonZeroU64> {
        if size == 0 || self.transfer.is_none_or(|n| n != u64::from(size)) {
            return Err(NvResult::InvalidSize);
        }
        NonZeroU64::new(crate::PROCESS_ID).ok_or(NvResult::InvalidState)
    }
    fn valid(&self, b: Backing) -> bool {
        gpu::authorized(self.memory, b)
    }
    fn close_channel(&mut self) {
        *self.channel = None;
    }
    fn submit(&mut self, driver: &Driver, entry: GpfifoEntry) -> Nv<()> {
        if self.channel.is_none() {
            *self.channel = Some(Channel::new().map_err(|_| NvResult::InsufficientMemory)?)
        }
        let channel = self.channel.as_mut().ok_or(NvResult::InvalidState)?;
        channel
            .submit(driver, self.memory, entry, self.counter, &mut self.work)
            .map_err(|e| {
                self.failure = Some(e);
                NvResult::NotSupported
            })
    }
}

impl Services {
    pub(super) fn video(
        &mut self,
        call: &mut Call<'_>,
        objects: &Handles<Object>,
    ) -> Result<Answer> {
        let size = match call.cmd {
            0 => 0,
            1 | 11 | 12 => 8,
            2 | 3 => 4,
            _ => return Err(Error::Service("GPU driver", call.cmd)),
        };
        let transfer = if call.cmd == 3 {
            let h = call.req.descriptors.handles.as_ref().ok_or(Error::Ipc)?;
            let [CURRENT_PROCESS, handle] = h.copy.as_slice() else {
                return Err(Error::Ipc);
            };
            let Some(Object::Transfer { size, .. }) = objects.get(*handle) else {
                return Err(Error::Ipc);
            };
            if !h.moved.is_empty() {
                return Err(Error::Ipc);
            }
            Some(*size)
        } else {
            None
        };
        let input = call.input(0, 0x4000)?.unwrap_or_default();
        let extra = call.input(1, 1024 * 1024)?.unwrap_or_default();
        let args = call.inline(size)?.to_vec();
        let buffers = nv::Buffers {
            input: &input,
            output_capacity: call.capacity(0, 0x4000)?,
            extra_input: &extra,
            extra_capacity: call.capacity(1, 1024 * 1024)?,
        };
        let mut host = Context {
            transfer,
            memory: call.memory,
            channel: &mut self.video.channel,
            counter: call.counter,
            failure: None,
            work: gpu::Work::default(),
        };
        let result = self
            .video
            .device
            .dispatch(call.cmd, &args, buffers, &mut host);
        if let Some(reason) = host.failure {
            return Err(Error::Graphics(reason));
        }
        call.put(0, &result.output)?;
        call.put(1, &result.extra)?;
        Ok(Answer::value(result.inline))
    }
}

impl Process {
    pub fn picture(&mut self) -> Result<Option<Scanout>> {
        let host = &mut self.services.applet.host;
        if !host.active {
            return Ok(None);
        }
        let Some(queue) = host.display.queue_mut() else {
            return Ok(None);
        };
        let frame = Scanout::take(queue, self.services.video.device.driver(), &mut self.memory)?;
        if frame.is_some() {
            host.buffer_free = true
        }
        Ok(frame)
    }
}
