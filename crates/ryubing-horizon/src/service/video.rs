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

type CreateBackend = fn() -> Box<dyn ryubing_draw::render::Backend>;
#[derive(Default)]
pub(crate) struct Video {
    graphics: Option<CreateBackend>,
    pub(super) device: nv::NvDrv,
    points: ryubing_sync::Syncpoints,
    pub(super) refreshes: u64,
    last_refresh: u64,
    channel: Option<Channel>,
}
impl Video {
    /// The CPU and GPU share the same backing. A guest cannot replace
    /// writable storage while a mapping or a displayed buffer owns it.
    pub(crate) fn pins(&self, start: u64, size: u64) -> bool {
        self.device.driver().overlaps_pinned(start, size)
    }
}
struct Context<'a> {
    graphics: Option<CreateBackend>,
    transfer: Option<u64>,
    memory: &'a mut AddressSpace,
    channel: &'a mut Option<Channel>,
    counter: u64,
    failure: Option<gpu::Error>,
    work: gpu::Work,
    points: &'a mut ryubing_sync::Syncpoints,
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
            let mut channel = Channel::new().map_err(|_| NvResult::InsufficientMemory)?;
            if let Some(create) = self.graphics {
                channel.graphics(create());
            }
            *self.channel = Some(channel);
        }
        let channel = self.channel.as_mut().ok_or(NvResult::InvalidState)?;
        channel
            .submit(
                driver,
                self.memory,
                entry,
                self.counter,
                &mut self.work,
                self.points,
            )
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
            graphics: self.video.graphics,
            transfer,
            memory: call.memory,
            channel: &mut self.video.channel,
            counter: call.counter,
            failure: None,
            work: gpu::Work::default(),
            points: &mut self.video.points,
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

fn due(input: &ryubing_surface::QueueInput, now_ns: u64, elapsed_refreshes: u64) -> bool {
    if !input.auto_timestamp && input.timestamp > 0 && input.timestamp as u64 > now_ns {
        return false;
    }
    input.swap_interval <= 0 || elapsed_refreshes >= input.swap_interval as u64
}

impl Process {
    /// Install a lazy backend factory before guest execution. Constructing
    /// a guest does not open a graphics device.
    pub fn install_graphics(&mut self, create: CreateBackend) -> Result<()> {
        let video = &mut self.services.video;
        if video.channel.is_some() || video.graphics.is_some() {
            return Err(Error::Resource);
        }
        video.graphics = Some(create);
        Ok(())
    }
    pub fn picture(&mut self) -> Result<Option<Scanout>> {
        let host = &mut self.services.applet.host;
        if !host.active {
            return Ok(None);
        }
        let Some(binder) = host.display.binder_id() else {
            return Ok(None);
        };
        let Some(queue) = host.display.queue_mut() else {
            return Ok(None);
        };
        let Some(front) = queue.front() else {
            return Ok(None);
        };
        let now_ns = (u128::from(self.counter) * 1_000_000_000 / u128::from(crate::COUNTER_HZ))
            .min(u64::MAX as u128) as u64;
        let renderer = &mut self.services.video;
        if !due(
            &front.input,
            now_ns,
            renderer.refreshes.saturating_sub(renderer.last_refresh),
        ) {
            return Ok(None);
        }
        let frame = Scanout::take(
            queue,
            binder,
            &renderer.points,
            renderer.device.driver(),
            &mut self.memory,
        )?;
        if frame.is_some() {
            renderer.last_refresh = renderer.refreshes;
            host.buffer_free = true;
            self.poll_waits();
        }
        Ok(frame)
    }
    pub fn record_presentation(&mut self, ticket: gpu::Ticket, ns: i64) {
        let display = &mut self.services.applet.host.display;
        if display.binder_id() == Some(ticket.binder)
            && let Some(q) = display.queue_mut()
        {
            q.record_presented(ticket.id, ns);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn active_gpu_backing_survives_cpu_permissions_and_heap_shrink() {
        use crate::{
            HEAP,
            memory::{PAGE, Permissions},
            scheduling,
        };
        use ryubing_nvmap::ioctl;
        let mut guest = scheduling::load(&[0xd503_201f]);
        let invoke = |p: &mut Process, svc: u16, args: [u64; 4]| {
            p.threads[0].cpu.x[..4].copy_from_slice(&args);
            p.supervise(0, svc).unwrap();
            p.threads[0].cpu.x[0]
        };
        let size = 2 * 1024 * 1024;
        assert_eq!(invoke(&mut guest, 1, [0, size, 0, 0]), 0);
        let video = &mut guest.services.video;
        let dev = &mut video.device;
        let mut context = Context {
            graphics: None,
            transfer: Some(PAGE),
            memory: &mut guest.memory,
            channel: &mut video.channel,
            counter: 0,
            failure: None,
            work: gpu::Work::default(),
            points: &mut video.points,
        };
        let le = |words: &[u32]| {
            words
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let init = dev.dispatch(3, &le(&[PAGE as u32]), nv::Buffers::default(), &mut context);
        assert_eq!(init.inline, [0; 4]);
        let open = dev.dispatch(
            0,
            &[],
            nv::Buffers {
                input: b"/dev/nvmap\0",
                ..Default::default()
            },
            &mut context,
        );
        let fd = u32::from_le_bytes(open.inline[..4].try_into().unwrap());
        let mut call = |op: u32, args: &[u32]| {
            let input = le(args);
            let r = dev.dispatch(
                1,
                &le(&[fd, op]),
                nv::Buffers {
                    input: &input,
                    output_capacity: input.len(),
                    ..Default::default()
                },
                &mut context,
            );
            assert_eq!(r.inline, [0; 4]);
            r.output
        };
        let created = call(ioctl::CREATE, &[PAGE as u32, 0]);
        let h = u32::from_le_bytes(created[4..8].try_into().unwrap());
        call(
            ioctl::ALLOC,
            &[h, 0, 0, 0, 0, 0, HEAP as u32, (HEAP >> 32) as u32],
        );
        dev.set_display_objects(&[h], |b| gpu::authorized(&guest.memory, b))
            .unwrap();
        assert_ne!(invoke(&mut guest, 1, [0, 0, 0, 0]), 0);
        assert_ne!(invoke(&mut guest, 2, [HEAP, PAGE, 1, 0]), 0);
        assert_ne!(invoke(&mut guest, 0x15, [0, HEAP, PAGE, 0]), 0);
        assert_eq!(guest.memory.query(HEAP).permissions, Permissions::ReadWrite);
        assert_eq!(invoke(&mut guest, 2, [HEAP + PAGE, PAGE, 1, 0]), 0);
        guest
            .services
            .video
            .device
            .set_display_objects(&[], |_| true)
            .unwrap();
        assert_eq!(invoke(&mut guest, 2, [HEAP, PAGE, 1, 0]), 0);
        assert_eq!(invoke(&mut guest, 1, [0, 0, 0, 0]), 0);
    }
    #[test]
    fn presentation_waits_for_both_the_timestamp_and_swap_interval() {
        let mut q = ryubing_surface::QueueInput {
            timestamp: 300,
            swap_interval: 2,
            ..Default::default()
        };
        assert!(!due(&q, 299, 3));
        assert!(!due(&q, 300, 1));
        assert!(due(&q, 300, 2));
        q.auto_timestamp = true;
        assert!(due(&q, 0, 2));
        q.swap_interval = 0;
        assert!(due(&q, 0, 0));
    }
}
