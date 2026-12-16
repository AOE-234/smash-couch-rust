#![forbid(unsafe_code)]
//! ryubing-display — VI application display and Binder producer dispatch.
//!
//! One instance belongs to one trusted application/session context. The parent
//! authenticates the caller and grants its managed layer explicitly. Service
//! and event identifiers are logical identifiers, never guest handles.
//!
//! The parent owns guest memory, descriptor copies, live kernel events,
//! NvMap references, syncpoint waits, presentation and release fences.
//! All wire integers are little-endian. No host addresses are accepted.
//!
//! Ported from the Ryujinx VI and SurfaceFlinger MIT reference source.

use ryubing_surface::{
    self as surface, Api, BufferQueue, Dequeued, FENCE_SIZE, Fence, GRAPHIC_SIZE, GraphicBuffer,
    NUM_SLOTS, Parcel, QueueOutput, State as SlotState, transform,
};

pub mod result {
    pub const SUCCESS: u32 = 0;
    pub const INVALID_ARGUMENTS: u32 = (1 << 9) | 114;
    pub const INVALID_LAYER_SIZE: u32 = (4 << 9) | 114;
    pub const PERMISSION_DENIED: u32 = (5 << 9) | 114;
    pub const INVALID_SCALING_MODE: u32 = (6 << 9) | 114;
    pub const INVALID_VALUE: u32 = (7 << 9) | 114;
    pub const ALREADY_OPENED: u32 = (9 << 9) | 114;
}

pub mod transaction {
    pub const REQUEST_BUFFER: u32 = 1;
    pub const SET_BUFFER_COUNT: u32 = 2;
    pub const DEQUEUE_BUFFER: u32 = 3;
    pub const DETACH_BUFFER: u32 = 4;
    pub const DETACH_NEXT_BUFFER: u32 = 5;
    pub const ATTACH_BUFFER: u32 = 6;
    pub const QUEUE_BUFFER: u32 = 7;
    pub const CANCEL_BUFFER: u32 = 8;
    pub const QUERY: u32 = 9;
    pub const CONNECT: u32 = 10;
    pub const DISCONNECT: u32 = 11;
    pub const SET_PREALLOCATED_BUFFER: u32 = 14;
    pub const GET_BUFFER_HISTORY: u32 = 17;
}

pub const DISPLAY_ID: u64 = 0;
pub const DISPLAY_NAME: &str = "Default";
pub const DISPLAY_INFO_SIZE: usize = 0x60;
pub const LAYER_PARCEL_SIZE: usize = 0x3c;
pub const PARCEL_HEADER_SIZE: usize = 0x10;
pub const BUFFER_FREE_EVENT_TYPE: u32 = 0x0f;

/// Implementation resource ceiling. The supported messages are much smaller.
pub const MAX_PARCEL_SIZE: usize = 0x10000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Service {
    /// vi:u, IApplicationRootService.
    Root,
    ApplicationDisplay,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    /// The parent's actual display VSync readable event.
    DisplayVsync(u64),
    /// The actual producer wait-buffer-free event for this Binder identity.
    BufferFree(i32),
}

/// Local diagnostics are separate from the guest's VI result and Binder status.
/// Unsupported operations must not be reported as successful transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Malformed,
    OutputTooSmall,
    UnknownMethod,
    UnknownTransaction,
    InvalidBinder,
    UnsupportedFlags,
    UnsupportedListener,
    UnsupportedEvent,
    MissingGraphicBytes,
    UnsupportedQueueFeature,
    Surface(surface::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub result: u32,
    pub inline: Vec<u8>,
    pub output: Vec<u8>,
    pub service: Option<Service>,
    pub event: Option<Event>,
    pub failure: Option<Failure>,
}

impl Reply {
    fn with_result(result: u32) -> Self {
        Self {
            result,
            inline: Vec::new(),
            output: Vec::new(),
            service: None,
            event: None,
            failure: None,
        }
    }

    fn success() -> Self {
        Self::with_result(result::SUCCESS)
    }

    fn object(service: Service) -> Self {
        Self {
            service: Some(service),
            ..Self::success()
        }
    }

    fn event(event: Event) -> Self {
        Self {
            event: Some(event),
            ..Self::success()
        }
    }

    fn number(n: u64) -> Self {
        Self {
            inline: n.to_le_bytes().to_vec(),
            ..Self::success()
        }
    }

    fn failed(failure: Failure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::with_result(result::INVALID_ARGUMENTS)
        }
    }
}

type Checked<T> = Result<T, Failure>;

fn require(ok: bool) -> Checked<()> {
    if ok { Ok(()) } else { Err(Failure::Malformed) }
}

fn capacity(available: usize, required: usize) -> Checked<()> {
    if available >= required {
        Ok(())
    } else {
        Err(Failure::OutputTooSmall)
    }
}

fn bytes(data: &[u8], at: usize, size: usize) -> Checked<&[u8]> {
    let end = at.checked_add(size).ok_or(Failure::Malformed)?;
    data.get(at..end).ok_or(Failure::Malformed)
}

fn read_u32(data: &[u8], at: usize) -> Checked<u32> {
    Ok(u32::from_le_bytes(
        bytes(data, at, 4)?
            .try_into()
            .map_err(|_| Failure::Malformed)?,
    ))
}

fn read_u64(data: &[u8], at: usize) -> Checked<u64> {
    Ok(u64::from_le_bytes(
        bytes(data, at, 8)?
            .try_into()
            .map_err(|_| Failure::Malformed)?,
    ))
}

fn exact(data: &[u8], size: usize) -> Checked<()> {
    require(data.len() == size)
}

fn wire<T>(value: surface::Result<T>) -> Checked<T> {
    value.map_err(|_| Failure::Malformed)
}

fn status(error: surface::Error) -> Checked<i32> {
    error.status().ok_or(Failure::Surface(error))
}

fn operation(value: surface::Result<()>) -> Checked<i32> {
    match value {
        Ok(()) => Ok(0),
        Err(error) => status(error),
    }
}

fn api(value: u32) -> Option<Api> {
    match value {
        1 => Some(Api::Nvn),
        2 => Some(Api::Cpu),
        3 => Some(Api::Media),
        4 => Some(Api::Camera),
        _ => None,
    }
}

fn bad_value() -> Checked<i32> {
    status(surface::Error::BadValue)
}

fn put_u32(data: &mut Vec<u8>, value: u32) {
    data.extend_from_slice(&value.to_le_bytes());
}

fn put_i32(data: &mut Vec<u8>, value: i32) {
    data.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(data: &mut Vec<u8>, value: u64) {
    data.extend_from_slice(&value.to_le_bytes());
}

/// Finished Parcel writer. Payloads are assembled only from bounded fields.
#[derive(Default)]
struct Writer {
    payload: Vec<u8>,
}

impl Writer {
    fn word(&mut self, value: u32) {
        put_u32(&mut self.payload, value);
    }

    fn signed(&mut self, value: i32) {
        put_i32(&mut self.payload, value);
    }

    fn long(&mut self, value: u64) {
        put_u64(&mut self.payload, value);
    }

    fn strong_graphic(&mut self, graphic: Option<&[u8; GRAPHIC_SIZE]>) {
        match graphic {
            Some(raw) => {
                self.word(1);
                self.long(GRAPHIC_SIZE as u64);
                self.payload.extend_from_slice(raw);
            }
            None => self.word(0),
        }
    }

    fn strong_fence(&mut self, fence: &Fence) {
        self.word(1);
        self.long(FENCE_SIZE as u64);

        let points = fence.points();
        self.word(points.len() as u32);

        for point in points {
            self.word(point.id);
            self.word(point.value);
        }

        // Only the first count entries are active. The dependency does not
        // retain unused storage or expose NvFence.InvalidSyncPointId.
        for _ in points.len()..4 {
            self.word(0);
            self.word(0);
        }
    }

    fn queue_output(&mut self, output: Option<QueueOutput>) -> Checked<()> {
        if let Some(output) = output {
            let returns_frame = output.transform_hint & transform::RETURN_FRAME_NUMBER != 0;

            if returns_frame != output.frame_number.is_some() {
                return Err(Failure::UnsupportedQueueFeature);
            }

            self.word(output.width);
            self.word(output.height);
            self.word(output.transform_hint);
            self.word(u32::try_from(output.pending).map_err(|_| Failure::UnsupportedQueueFeature)?);

            if let Some(number) = output.frame_number {
                self.long(number);
            }
        } else {
            // The C# producer initializes QueueBufferOutput to default on error.
            for _ in 0..4 {
                self.word(0);
            }
        }
        Ok(())
    }

    fn finish(self, objects: &[u8], output_capacity: usize) -> Checked<Vec<u8>> {
        let payload_size = self.payload.len();
        require((payload_size | objects.len()) & 3 == 0)?;

        let object_offset = PARCEL_HEADER_SIZE
            .checked_add(payload_size)
            .ok_or(Failure::Malformed)?;

        let total = object_offset
            .checked_add(objects.len())
            .ok_or(Failure::Malformed)?;

        require(total <= MAX_PARCEL_SIZE)?;
        capacity(output_capacity, total)?;

        let mut data = Vec::with_capacity(total);
        put_u32(&mut data, payload_size as u32);
        put_u32(&mut data, PARCEL_HEADER_SIZE as u32);
        put_u32(&mut data, objects.len() as u32);
        put_u32(&mut data, object_offset as u32);
        data.extend_from_slice(&self.payload);
        data.extend_from_slice(objects);
        Ok(data)
    }
}

/// Serialize the FlatBinderObject produced by Parcel.WriteObject.
/// Type and flags occupy eight bytes, followed by binder ID and cookie.
/// Service name begins at offset 0x18 within the object.
fn layer_parcel(binder_id: i32, output_capacity: usize) -> Checked<Vec<u8>> {
    capacity(output_capacity, LAYER_PARCEL_SIZE)?;

    let mut writer = Writer::default();
    writer.word(2);
    writer.word(0);
    writer.long(binder_id as u64);
    writer.long(0);
    writer.payload.extend_from_slice(b"dispdrv\0");
    writer.payload.resize(0x28, 0);

    // The supplied source writes one cleared four-byte object entry.
    writer.finish(&[0; 4], output_capacity)
}

fn display_info() -> Vec<u8> {
    let mut data = vec![0; DISPLAY_INFO_SIZE];
    data[..DISPLAY_NAME.len()].copy_from_slice(DISPLAY_NAME.as_bytes());
    data[0x40] = 1;
    data[0x48..0x50].copy_from_slice(&1u64.to_le_bytes());
    data[0x50..0x58].copy_from_slice(&1920u64.to_le_bytes());
    data[0x58..0x60].copy_from_slice(&1080u64.to_le_bytes());
    data
}

fn default_name(data: &[u8]) -> bool {
    // OpenDisplay examines at most eight printable ASCII bytes.
    data.iter()
        .take(8)
        .copied()
        .filter(|c| (0x20..0x7f).contains(c))
        .eq(DISPLAY_NAME.bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantError {
    InvalidLayer,
    AlreadyGranted,
    BinderIdExhausted,
    Queue(surface::Error),
}

/// Keep original opaque vendor bytes. GraphicBuffer has a checked parser but
/// no lossless serializer, and its private fields omit reserved wire bytes.
#[derive(Debug, Clone)]
struct GraphicBytes {
    raw: Box<[u8; GRAPHIC_SIZE]>,
    preallocated: bool,
}

impl GraphicBytes {
    fn new(data: &[u8], preallocated: bool) -> Checked<Self> {
        let raw: [u8; GRAPHIC_SIZE] = data.try_into().map_err(|_| Failure::Malformed)?;

        Ok(Self {
            raw: Box::new(raw),
            preallocated,
        })
    }

    fn serialize(&self, buffer: &GraphicBuffer) -> Checked<[u8; GRAPHIC_SIZE]> {
        let mut raw = *self.raw;

        // GraphicBuffer.Buffer starts at 0x28. NvGraphicBuffer.Usage is
        // at 0x18 within it. Preallocation masks this inner field only.
        raw[0x40..0x44].copy_from_slice(&buffer.nv().usage.to_le_bytes());

        // Protect against a parent replacing a slot without its wire bytes.
        let parsed = GraphicBuffer::parse(&raw).map_err(Failure::Surface)?;
        if &parsed != buffer {
            return Err(Failure::MissingGraphicBytes);
        }

        Ok(raw)
    }
}

struct IncomingGraphic {
    buffer: GraphicBuffer,
    bytes: GraphicBytes,
}

fn read_graphic(parcel: &mut Parcel<'_>, preallocated: bool) -> Checked<Option<IncomingGraphic>> {
    if !wire(parcel.bool())? {
        return Ok(None);
    }

    require(wire(parcel.u64())? == GRAPHIC_SIZE as u64)?;
    let raw = wire(parcel.take(GRAPHIC_SIZE))?;

    Ok(Some(IncomingGraphic {
        buffer: wire(GraphicBuffer::parse(raw))?,
        bytes: GraphicBytes::new(raw, preallocated)?,
    }))
}

#[derive(Debug, Clone)]
struct Layer {
    id: u64,
    binder_id: i32,
    opened: bool,
    queue: BufferQueue,
    graphics: [Option<GraphicBytes>; NUM_SLOTS],
    consumer_usage: u32,
}

impl Layer {
    fn new(id: u64, binder_id: i32) -> Result<Self, GrantError> {
        let mut queue = BufferQueue::new();
        queue.connect_consumer(false).map_err(GrantError::Queue)?;

        Ok(Self {
            id,
            binder_id,
            opened: false,
            queue,
            graphics: std::array::from_fn(|_| None),
            consumer_usage: 0,
        })
    }

    fn clear_graphics(&mut self) {
        self.graphics.fill_with(|| None);
    }

    fn query(&self, attribute: u32) -> Checked<(i32, i32)> {
        let (width, height, format) = self.queue.defaults();

        let value = match attribute {
            0 => width as i32,
            1 => height as i32,
            2 => format as i32,
            3 => self.queue.min_undequeued() as i32,
            9 => i32::from(self.queue.pending() > 1),
            10 => self.consumer_usage as i32,
            12 => self.queue.max_count() as i32,
            _ => return Ok((0, bad_value()?)),
        };

        Ok((value, 0))
    }

    fn read_request_graphic(&mut self, slot: usize) -> Checked<(Option<[u8; GRAPHIC_SIZE]>, i32)> {
        let saved = self.graphics.get(slot).ok_or(Failure::Malformed)?;

        match self.queue.request(slot) {
            Ok(buffer) => {
                let saved = saved.as_ref().ok_or(Failure::MissingGraphicBytes)?;
                Ok((Some(saved.serialize(buffer)?), 0))
            }
            Err(error) => Ok((None, status(error)?)),
        }
    }

    fn preallocate(&mut self, slot: usize, graphic: Option<IncomingGraphic>) -> Checked<i32> {
        let (buffer, saved) = match graphic {
            Some(graphic) => (Some(graphic.buffer), Some(graphic.bytes)),
            None => (None, None),
        };

        match self.queue.preallocate(slot, buffer) {
            Ok(()) => {
                self.graphics[slot] = saved;
                Ok(0)
            }
            Err(error) => status(error),
        }
    }

    fn set_count(&mut self, count: i32) -> Checked<i32> {
        let Ok(count) = usize::try_from(count) else {
            return bad_value();
        };

        if count > NUM_SLOTS {
            return bad_value();
        }

        let had_preallocated = self
            .graphics
            .iter()
            .flatten()
            .any(|entry| entry.preallocated);

        match self.queue.set_buffer_count(count) {
            Ok(()) => {
                // The dependency clears all buffers only in this case.
                if count != 0 && !had_preallocated {
                    self.clear_graphics();
                }
                Ok(0)
            }
            Err(error) => status(error),
        }
    }

    fn attach(&mut self, graphic: Option<IncomingGraphic>) -> Checked<(i32, i32)> {
        let Some(graphic) = graphic else {
            return Ok((-1, bad_value()?));
        };

        match self.queue.attach(graphic.buffer) {
            Ok(dequeued) => {
                let saved = self
                    .graphics
                    .get_mut(dequeued.slot)
                    .ok_or(Failure::UnsupportedQueueFeature)?;

                *saved = Some(graphic.bytes);
                Ok((dequeued.slot as i32, dequeue_flags(dequeued)))
            }
            Err(error) => Ok((-1, status(error)?)),
        }
    }

    fn detach(&mut self, slot: usize) -> Checked<i32> {
        match self.queue.detach(slot) {
            Ok(_) => {
                self.graphics[slot] = None;
                Ok(0)
            }
            Err(error) => status(error),
        }
    }

    fn disconnect(&mut self, api_value: u32) -> Checked<i32> {
        let Some(api) = api(api_value) else {
            return bad_value();
        };

        match self.queue.disconnect(api) {
            Ok(()) => {
                self.clear_graphics();
                Ok(0)
            }
            Err(error) => status(error),
        }
    }

    fn transact(
        &mut self,
        code: u32,
        data: &[u8],
        output_capacity: usize,
        now_ns: i64,
    ) -> Checked<Vec<u8>> {
        use transaction::*;

        require((PARCEL_HEADER_SIZE..=MAX_PARCEL_SIZE).contains(&data.len()))?;

        let mut input = wire(Parcel::parse(data))?;

        // No supported producer request contains a Binder object table.
        require(input.objects().is_empty())?;
        wire(input.producer_token())?;

        let mut out = Writer::default();

        // Validate all arguments and the reply capacity before mutating the
        // queue. Each size below includes the finished Parcel header.
        match code {
            REQUEST_BUFFER => {
                let slot = wire(input.slot())?;
                wire(input.finish())?;

                // Null strong pointer + status on an unowned slot.
                let owned =
                    self.queue.state(slot).map_err(Failure::Surface)? == SlotState::Dequeued;

                let required = if owned {
                    PARCEL_HEADER_SIZE + 12 + GRAPHIC_SIZE + 4
                } else {
                    PARCEL_HEADER_SIZE + 8
                };

                capacity(output_capacity, required)?;

                let (graphic, rc) = self.read_request_graphic(slot)?;
                out.strong_graphic(graphic.as_ref());
                out.signed(rc);
            }

            SET_BUFFER_COUNT => {
                let count = wire(input.i32())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x14)?;
                out.signed(self.set_count(count)?);
            }

            DEQUEUE_BUFFER => {
                let args = wire(input.dequeue_input())?;
                wire(input.finish())?;

                // slot + strong AndroidFence + status.
                capacity(output_capacity, 0x48)?;

                match self.queue.dequeue(args) {
                    Ok(dequeued) => {
                        out.signed(dequeued.slot as i32);
                        out.strong_fence(&dequeued.fence);
                        out.signed(dequeue_flags(dequeued));
                    }
                    Err(error) => {
                        out.signed(-1);

                        // IGraphicBufferProducer always writes a non-null
                        // StrongPointer<Fence>, including the no-fence case.
                        out.strong_fence(&Fence::default());
                        out.signed(status(error)?);
                    }
                }
            }

            DETACH_BUFFER => {
                let slot = wire(input.slot())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x14)?;
                out.signed(self.detach(slot)?);
            }

            DETACH_NEXT_BUFFER => {
                wire(input.finish())?;

                // IGraphicBufferProducer writes the strong graphic, strong
                // fence and status in that order. A failed request still
                // includes the complete empty fence with a null graphic.
                match self.queue.next_detachable() {
                    Ok((slot, buffer, fence)) => {
                        capacity(
                            output_capacity,
                            PARCEL_HEADER_SIZE + 12 + GRAPHIC_SIZE + 12 + FENCE_SIZE + 4,
                        )?;
                        let graphic = self.graphics[slot]
                            .as_ref()
                            .ok_or(Failure::MissingGraphicBytes)?
                            .serialize(buffer)?;
                        out.strong_graphic(Some(&graphic));
                        out.strong_fence(&fence);
                        out.signed(0);
                        self.queue.detach_next().map_err(Failure::Surface)?;
                        self.graphics[slot] = None;
                    }
                    Err(error) => {
                        capacity(
                            output_capacity,
                            PARCEL_HEADER_SIZE + 4 + 12 + FENCE_SIZE + 4,
                        )?;
                        out.strong_graphic(None);
                        out.strong_fence(&Fence::default());
                        out.signed(status(error)?);
                    }
                }
            }

            ATTACH_BUFFER => {
                let graphic = read_graphic(&mut input, false)?;
                wire(input.finish())?;
                capacity(output_capacity, 0x18)?;

                let (slot, rc) = self.attach(graphic)?;
                out.signed(slot);
                out.signed(rc);
            }

            QUEUE_BUFFER => {
                let slot = wire(input.slot())?;
                let args = wire(input.queue_input())?;
                wire(input.finish())?;

                let returns_frame = args.sticky_transform & 8 != 0;
                capacity(output_capacity, if returns_frame { 0x2c } else { 0x24 })?;

                match self.queue.queue(slot, args, now_ns) {
                    Ok(output) => {
                        out.queue_output(Some(output))?;
                        out.signed(0);
                    }
                    Err(error) => {
                        out.queue_output(None)?;
                        out.signed(status(error)?);
                    }
                }
            }

            CANCEL_BUFFER => {
                let slot = wire(input.slot())?;
                let fence = wire(input.fence())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x14)?;

                // Surface's checked cancel exposes invalid ownership. Do not
                // convert an unsuccessful cancellation into guest success.
                out.signed(operation(self.queue.cancel(slot, fence))?);
            }

            QUERY => {
                let attribute = wire(input.u32())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x18)?;

                let (value, rc) = self.query(attribute)?;
                out.signed(value);
                out.signed(rc);
            }

            CONNECT => {
                if wire(input.bool())? {
                    return Err(Failure::UnsupportedListener);
                }

                let api_value = wire(input.u32())?;
                let controlled = wire(input.bool())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x24)?;

                let connected = match api(api_value) {
                    Some(api) => self.queue.connect(api, controlled),
                    None => Err(surface::Error::BadValue),
                };

                match connected {
                    Ok(output) => {
                        out.queue_output(Some(output))?;
                        out.signed(0);
                    }
                    Err(error) => {
                        out.queue_output(None)?;
                        out.signed(status(error)?);
                    }
                }
            }

            DISCONNECT => {
                let api_value = wire(input.u32())?;
                wire(input.finish())?;
                capacity(output_capacity, 0x14)?;

                out.signed(self.disconnect(api_value)?);
            }

            SET_PREALLOCATED_BUFFER => {
                let slot = wire(input.slot())?;
                let graphic = read_graphic(&mut input, true)?;
                wire(input.finish())?;
                capacity(output_capacity, 0x14)?;

                out.signed(self.preallocate(slot, graphic)?);
            }

            GET_BUFFER_HISTORY => {
                let count = wire(input.i32())?;
                wire(input.finish())?;

                if count <= 0 {
                    capacity(output_capacity, 0x18)?;
                    out.signed(bad_value()?);
                    out.signed(0);
                } else {
                    // SurfaceFlinger/Types/BufferInfo.cs is packed to 28
                    // bytes. Parcel.WriteUnmanagedSpan adds no length prefix.
                    let n = (count as usize).min(surface::HISTORY_SIZE);
                    capacity(output_capacity, 0x18 + 0x1c * n)?;
                    let history = wire(self.queue.history(n))?;
                    out.signed(0);
                    out.word(n as u32);
                    for record in history {
                        out.long(record.frame_number);
                        out.long(record.queue_time as u64);
                        out.long(record.presentation_time as u64);
                        out.word(record.state as u32);
                    }
                }
            }

            _ => return Err(Failure::UnknownTransaction),
        }

        out.finish(&[], output_capacity)
    }
}

fn dequeue_flags(value: Dequeued) -> i32 {
    i32::from(value.needs_reallocation) | (i32::from(value.release_all_buffers) << 1)
}

/// The parent creates one State for each authorized application context.
/// It routes only service identifiers previously returned to that context.
#[derive(Debug, Clone, Default)]
pub struct State {
    display_open: bool,
    vsync_retrieved: bool,
    layer: Option<Layer>,
    last_binder_id: i32,
}

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    /// Grant a managed layer owned by this application's authenticated PID.
    /// The layer ID comes from the parent, never from guest OpenLayer alone.
    ///
    /// Returns the newly registered Binder identity. Registration is unique
    /// for the lifetime of this State, including revoke/grant cycles.
    pub fn grant_managed_layer(&mut self, layer_id: u64) -> Result<i32, GrantError> {
        if layer_id > i64::MAX as u64 {
            return Err(GrantError::InvalidLayer);
        }

        if self.layer.is_some() {
            return Err(GrantError::AlreadyGranted);
        }

        let binder_id = self
            .last_binder_id
            .checked_add(1)
            .ok_or(GrantError::BinderIdExhausted)?;

        let layer = Layer::new(layer_id, binder_id)?;
        self.last_binder_id = binder_id;
        self.layer = Some(layer);

        Ok(binder_id)
    }

    /// Destroy the managed layer and invalidate its Binder identity.
    /// The parent must also retire outstanding mappings and event handles.
    pub fn revoke_managed_layer(&mut self, layer_id: u64) -> bool {
        if !self
            .layer
            .as_ref()
            .is_some_and(|layer| layer.id == layer_id)
        {
            return false;
        }

        if let Some(mut layer) = self.layer.take() {
            layer.queue.close();
            true
        } else {
            false
        }
    }

    pub fn managed_layer_id(&self) -> Option<u64> {
        self.layer.as_ref().map(|layer| layer.id)
    }

    pub fn binder_id(&self) -> Option<i32> {
        self.layer.as_ref().map(|layer| layer.binder_id)
    }

    pub fn display_is_open(&self) -> bool {
        self.display_open
    }

    pub fn layer_is_open(&self) -> bool {
        self.layer.as_ref().is_some_and(|layer| layer.opened)
    }

    pub fn queue(&self) -> Option<&BufferQueue> {
        self.layer.as_ref().map(|layer| &layer.queue)
    }

    /// Host presentation access. Use acquire(0), validate and retain the guest
    /// backing, honor frame.input.fence, present, set_present_time and release
    /// with the actual release fence.
    ///
    /// Producer-side mutations must go through dispatch to preserve opaque
    /// GraphicBuffer bytes. Use set_consumer_usage below for usage changes.
    /// Do not install RETURN_FRAME_NUMBER as a permanent transform hint.
    pub fn queue_mut(&mut self) -> Option<&mut BufferQueue> {
        self.layer.as_mut().map(|layer| &mut layer.queue)
    }

    /// Keep Query(ConsumerUsageBits) synchronized with the actual queue.
    pub fn set_consumer_usage(&mut self, usage: u32) -> surface::Result<()> {
        let layer = self.layer.as_mut().ok_or(surface::Error::NoInit)?;
        layer.queue.set_consumer_usage(usage);
        layer.consumer_usage = usage;
        Ok(())
    }

    /// Configure the consumer's normal transform hint. The frame-number
    /// return bit is supplied by QueueBuffer's sticky transform.
    pub fn set_transform_hint(&mut self, hint: u32) -> surface::Result<()> {
        if hint & transform::RETURN_FRAME_NUMBER != 0 {
            return Err(surface::Error::BadValue);
        }

        self.layer
            .as_mut()
            .ok_or(surface::Error::NoInit)?
            .queue
            .set_transform_hint(hint)
    }

    /// Dispatch stripped CMIF parameters. The parent resolves descriptor
    /// types, supplies the input bytes, and copies the returned initialized
    /// bytes. Output capacity is measured in bytes.
    ///
    /// A successful Binder transport may contain a negative producer status.
    /// A local Failure has no successful Binder response to copy.
    pub fn dispatch(
        &mut self,
        service: Service,
        method: u32,
        inline: &[u8],
        input: Option<&[u8]>,
        output_capacity: usize,
        now_ns: i64,
    ) -> Reply {
        self.dispatch_checked(service, method, inline, input, output_capacity, now_ns)
            .unwrap_or_else(Reply::failed)
    }

    fn dispatch_checked(
        &mut self,
        service: Service,
        method: u32,
        inline: &[u8],
        input: Option<&[u8]>,
        output_capacity: usize,
        now_ns: i64,
    ) -> Checked<Reply> {
        // Largest supported inline request is OpenLayer.
        require(inline.len() <= 0x50)?;

        if input.is_some_and(|data| data.len() > MAX_PARCEL_SIZE) {
            return Err(Failure::Malformed);
        }

        match service {
            Service::Root => {
                require(input.is_none())?;

                if method != 0 {
                    return Err(Failure::UnknownMethod);
                }

                exact(inline, 4)?;

                if read_u32(inline, 0)? != 0 {
                    return Ok(Reply::with_result(result::PERMISSION_DENIED));
                }

                Ok(Reply::object(Service::ApplicationDisplay))
            }

            Service::ApplicationDisplay => {
                require(input.is_none())?;
                self.application(method, inline, output_capacity)
            }

            Service::Relay => self.relay(method, inline, input, output_capacity, now_ns),
        }
    }

    fn open_display(&mut self) -> Reply {
        if self.display_open {
            return Reply::with_result(result::ALREADY_OPENED);
        }

        self.display_open = true;
        self.vsync_retrieved = false;
        Reply::number(DISPLAY_ID)
    }

    fn application(
        &mut self,
        method: u32,
        inline: &[u8],
        output_capacity: usize,
    ) -> Checked<Reply> {
        match method {
            100 | 103 => {
                exact(inline, 0)?;
                Ok(Reply::object(Service::Relay))
            }

            1000 => {
                exact(inline, 0)?;
                capacity(output_capacity, DISPLAY_INFO_SIZE)?;

                Ok(Reply {
                    output: display_info(),
                    ..Reply::number(1)
                })
            }

            1010 => {
                require(!inline.is_empty() && inline.len() <= 0x40)?;

                if !default_name(inline) {
                    return Ok(Reply::with_result(result::INVALID_VALUE));
                }

                Ok(self.open_display())
            }

            1011 => {
                exact(inline, 0)?;
                Ok(self.open_display())
            }

            1020 => {
                exact(inline, 8)?;

                if read_u64(inline, 0)? != DISPLAY_ID || !self.display_open {
                    return Ok(Reply::with_result(result::INVALID_VALUE));
                }

                self.display_open = false;
                self.vsync_retrieved = false;
                Ok(Reply::success())
            }

            1102 => {
                exact(inline, 8)?;

                // The supplied implementation ignores the display ID and
                // returns these hardcoded values, unlike ListDisplays.
                let mut reply = Reply::number(1280);
                put_u64(&mut reply.inline, 720);
                Ok(reply)
            }

            2020 => {
                exact(inline, 0x50)?;

                // DisplayName[64], signed layer ID, signed applet resource ID.
                // The supplied implementation ignores name and resource ID.
                // Ownership is supplied by the parent's managed-layer grant.
                let id = read_u64(inline, 0x40)?;
                let _resource_id = read_u64(inline, 0x48)?;

                let Some(layer) = self.layer.as_mut() else {
                    return Ok(Reply::with_result(result::PERMISSION_DENIED));
                };

                if id != layer.id {
                    return Ok(Reply::with_result(result::PERMISSION_DENIED));
                }

                if layer.opened {
                    return Ok(Reply::with_result(result::ALREADY_OPENED));
                }

                let parcel = layer_parcel(layer.binder_id, output_capacity)?;
                let mut reply = Reply::number(parcel.len() as u64);
                reply.output = parcel;
                layer.opened = true;

                Ok(reply)
            }

            2021 => {
                exact(inline, 8)?;
                let id = read_u64(inline, 0)?;

                let Some(layer) = self.layer.as_mut() else {
                    return Ok(Reply::with_result(result::INVALID_VALUE));
                };

                if id != layer.id || !layer.opened {
                    return Ok(Reply::with_result(result::INVALID_VALUE));
                }

                // Close the application's access. The host owns the managed
                // layer lifetime and explicitly revokes it when destroyed.
                layer.opened = false;
                Ok(Reply::success())
            }

            2460 => {
                exact(inline, 16)?;
                let width = read_u64(inline, 0)?;
                let height = read_u64(inline, 8)?;

                let Some(size) = indirect_layer_size(width, height) else {
                    return Ok(Reply::with_result(result::INVALID_LAYER_SIZE));
                };

                let mut reply = Reply::number(size);
                put_u64(&mut reply.inline, 0x1000);
                Ok(reply)
            }

            5202 => {
                exact(inline, 8)?;

                if read_u64(inline, 0)? != DISPLAY_ID || !self.display_open {
                    return Ok(Reply::with_result(result::INVALID_VALUE));
                }

                if self.vsync_retrieved {
                    return Ok(Reply::with_result(result::PERMISSION_DENIED));
                }

                self.vsync_retrieved = true;
                Ok(Reply::event(Event::DisplayVsync(DISPLAY_ID)))
            }

            _ => Err(Failure::UnknownMethod),
        }
    }

    fn relay(
        &mut self,
        method: u32,
        inline: &[u8],
        input: Option<&[u8]>,
        output_capacity: usize,
        now_ns: i64,
    ) -> Checked<Reply> {
        match method {
            0 | 3 => exact(inline, 12)?,
            1 => {
                exact(inline, 12)?;
                require(input.is_none())?;
            }
            2 => {
                exact(inline, 8)?;
                require(input.is_none())?;
            }
            _ => return Err(Failure::UnknownMethod),
        }

        let binder_id = read_u32(inline, 0)? as i32;

        let layer = self
            .layer
            .as_mut()
            .filter(|layer| layer.opened && layer.binder_id == binder_id)
            .ok_or(Failure::InvalidBinder)?;

        match method {
            0 | 3 => {
                let code = read_u32(inline, 4)?;
                let flags = read_u32(inline, 8)?;

                // The synchronous producer transactions are the supported
                // path. No one-way or other Binder flag behavior is supplied.
                if flags != 0 {
                    return Err(Failure::UnsupportedFlags);
                }

                let data = input.ok_or(Failure::Malformed)?;
                let output = layer.transact(code, data, output_capacity, now_ns)?;

                Ok(Reply {
                    output,
                    ..Reply::success()
                })
            }

            1 => {
                let _delta = read_u32(inline, 4)? as i32;
                let _reference_type = read_u32(inline, 8)? as i32;

                // IGraphicBufferProducer.AdjustRefcount explicitly returns
                // success without changing references in the port.
                // Registration lifetime remains under host control.
                Ok(Reply::success())
            }

            2 => {
                if read_u32(inline, 4)? != BUFFER_FREE_EVENT_TYPE {
                    return Err(Failure::UnsupportedEvent);
                }

                Ok(Reply::event(Event::BufferFree(binder_id)))
            }

            _ => Err(Failure::UnknownMethod),
        }
    }
}

fn align_up(value: u64, alignment: u64) -> Option<u64> {
    value
        .checked_add(alignment - 1)
        .map(|n| n & !(alignment - 1))
}

/// A8B8G8R8 pitch and allocation calculation from application command 2460.
/// Reject values that would overflow the original signed intermediates.
fn indirect_layer_size(width: u64, height: u64) -> Option<u64> {
    let max = i32::MAX as u64;

    if width > max || height > max || width.checked_mul(32)? > max {
        return None;
    }

    let pitch = align_up(width.checked_mul(4)?, 64)?;
    let rows = align_up(height, 64)?;
    let memory = pitch.checked_mul(rows)?;

    if pitch > max || rows > max || memory > max {
        return None;
    }

    let aligned = align_up(memory, 0x1000)?;

    if aligned > max {
        return None;
    }

    align_up(aligned, 0x20000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_surface::{INPUT_SIZE, PRODUCER_TOKEN};
    use surface::{PixelFormat, SyncPoint};

    fn word_at(data: &[u8], at: usize) -> u32 {
        read_u32(data, at).unwrap()
    }

    fn long_at(data: &[u8], at: usize) -> u64 {
        read_u64(data, at).unwrap()
    }

    fn set_word(data: &mut [u8], at: usize, value: u32) {
        data[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set_long(data: &mut [u8], at: usize, value: u64) {
        data[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn application(state: &mut State, cmd: u32, args: &[u8], cap: usize) -> Reply {
        state.dispatch(Service::ApplicationDisplay, cmd, args, None, cap, 0)
    }

    fn open_layer_args(id: u64) -> [u8; 0x50] {
        let mut args = [0; 0x50];
        args[..7].copy_from_slice(b"Default");
        set_long(&mut args, 0x40, id);
        set_long(&mut args, 0x48, 0x1234);
        args
    }

    fn ready() -> State {
        let mut state = State::new();

        let root = state.dispatch(Service::Root, 0, &0u32.to_le_bytes(), None, 0, 0);

        assert_eq!(root.service, Some(Service::ApplicationDisplay));
        assert_eq!(application(&mut state, 1011, &[], 0).result, 0);
        assert_eq!(state.grant_managed_layer(7), Ok(1));

        let opened = application(&mut state, 2020, &open_layer_args(7), 0x3c);
        assert_eq!(opened.result, 0);
        assert_eq!(opened.output.len(), 60);

        let relay = application(&mut state, 100, &[], 0);
        assert_eq!(relay.service, Some(Service::Relay));

        state
    }

    fn producer_parcel(args: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        put_u32(&mut payload, 0);
        put_u32(&mut payload, PRODUCER_TOKEN.len() as u32);

        for unit in PRODUCER_TOKEN.encode_utf16().chain([0]) {
            payload.extend_from_slice(&unit.to_le_bytes());
        }

        while payload.len() % 4 != 0 {
            payload.push(0);
        }

        payload.extend_from_slice(args);

        let mut data = Vec::new();
        put_u32(&mut data, payload.len() as u32);
        put_u32(&mut data, 16);
        put_u32(&mut data, 0);
        put_u32(&mut data, 16 + payload.len() as u32);
        data.extend_from_slice(&payload);
        data
    }

    fn transact(state: &mut State, code: u32, args: &[u8], cap: usize) -> Reply {
        let parcel = producer_parcel(args);
        let mut inline = Vec::new();

        put_i32(&mut inline, state.binder_id().unwrap());
        put_u32(&mut inline, code);
        put_u32(&mut inline, 0);

        state.dispatch(Service::Relay, 0, &inline, Some(&parcel), cap, 123456)
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    fn graphic() -> [u8; GRAPHIC_SIZE] {
        // Synthetic 4x2 RGBA surface, pitch 16, byte range 0x20..0x40.
        let mut data = [0; GRAPHIC_SIZE];

        set_word(&mut data, 4, 4);
        set_word(&mut data, 8, 2);
        set_word(&mut data, 12, 4);
        set_word(&mut data, 16, 1);
        set_word(&mut data, 20, 0xff);
        set_word(&mut data, 0x24, 0x51);

        let nv = 0x28;
        set_word(&mut data, nv + 4, 17);
        set_word(&mut data, nv + 0x18, 0xff);
        set_word(&mut data, nv + 0x24, 4);
        set_word(&mut data, nv + 0x28, 0x40);
        set_word(&mut data, nv + 0x2c, 1);

        let surface = nv + 0x34;
        set_word(&mut data, surface, 4);
        set_word(&mut data, surface + 4, 2);
        set_word(&mut data, surface + 0x14, 16);
        set_word(&mut data, surface + 0x18, 23);
        set_word(&mut data, surface + 0x1c, 0x20);
        set_long(&mut data, surface + 0x38, 32);

        // Opaque byte outside the represented fields must survive a request.
        data[GRAPHIC_SIZE - 1] = 0xa5;
        data
    }

    fn preallocate(state: &mut State, slot: u32) {
        let mut args = words(&[slot, 1]);
        put_u64(&mut args, 0x16c);
        args.extend_from_slice(&graphic());

        let reply = transact(state, 14, &args, 0x14);
        assert_eq!(reply.result, 0);
        assert_eq!(reply.output.len(), 0x14);
        assert_eq!(word_at(&reply.output, 16), 0);
    }

    fn queue_args(slot: u32, sticky: u32) -> Vec<u8> {
        let mut args = words(&[slot]);
        put_u64(&mut args, 0x54);

        let mut input = [0; INPUT_SIZE];
        set_long(&mut input, 0, 987);
        set_word(&mut input, 20, 4);
        set_word(&mut input, 24, 2);
        set_word(&mut input, 36, sticky);
        set_word(&mut input, 44, 1);

        // One real synthetic guest syncpoint, ID 9, value 42.
        set_word(&mut input, 48, 1);
        set_word(&mut input, 52, 9);
        set_word(&mut input, 56, 42);

        args.extend_from_slice(&input);
        args
    }

    #[test]
    fn root_display_and_event_lifetime() {
        let mut state = State::new();

        let denied = state.dispatch(Service::Root, 0, &1u32.to_le_bytes(), None, 0, 0);
        assert_eq!(denied.result, 0xa72);

        let list = application(&mut state, 1000, &[], 0x60);
        assert_eq!(long_at(&list.inline, 0), 1);
        assert_eq!(list.output.len(), 96);
        assert_eq!(&list.output[..8], b"Default\0");
        assert_eq!(list.output[64], 1);
        assert_eq!(long_at(&list.output, 72), 1);
        assert_eq!(long_at(&list.output, 80), 1920);
        assert_eq!(long_at(&list.output, 88), 1080);

        let opened = application(&mut state, 1010, b"Default\0", 0);
        assert_eq!(opened.inline, vec![0; 8]);
        assert_eq!(application(&mut state, 1011, &[], 0).result, 0x1272);

        let id = 0u64.to_le_bytes();
        let resolution = application(&mut state, 1102, &id, 0);
        assert_eq!(long_at(&resolution.inline, 0), 1280);
        assert_eq!(long_at(&resolution.inline, 8), 720);

        let event = application(&mut state, 5202, &id, 0);
        assert_eq!(event.event, Some(Event::DisplayVsync(0)));
        assert_eq!(application(&mut state, 5202, &id, 0).result, 0xa72);

        assert_eq!(application(&mut state, 1020, &id, 0).result, 0);
        assert_eq!(application(&mut state, 5202, &id, 0).result, 0xe72);
        assert_eq!(application(&mut state, 1011, &[], 0).result, 0);
        assert!(application(&mut state, 5202, &id, 0).event.is_some());
    }

    #[test]
    fn managed_layer_flat_object_and_revocation() {
        let mut state = State::new();
        let args = open_layer_args(7);

        assert_eq!(application(&mut state, 2020, &args, 60).result, 0xa72);
        assert_eq!(state.grant_managed_layer(7), Ok(1));

        let short = application(&mut state, 2020, &args, 59);
        assert_eq!(short.failure, Some(Failure::OutputTooSmall));
        assert!(!state.layer_is_open());

        let reply = application(&mut state, 2020, &args, 60);
        assert_eq!(long_at(&reply.inline, 0), 60);
        assert_eq!(word_at(&reply.output, 0), 40);
        assert_eq!(word_at(&reply.output, 4), 16);
        assert_eq!(word_at(&reply.output, 8), 4);
        assert_eq!(word_at(&reply.output, 12), 56);
        assert_eq!(word_at(&reply.output, 16), 2);
        assert_eq!(long_at(&reply.output, 24), 1);
        assert_eq!(&reply.output[40..48], b"dispdrv\0");
        assert_eq!(&reply.output[56..60], &[0; 4]);

        let native = state.dispatch(Service::Relay, 2, &words(&[1, 15]), None, 0, 0);
        assert_eq!(native.event, Some(Event::BufferFree(1)));

        assert!(state.revoke_managed_layer(7));
        assert_eq!(state.grant_managed_layer(8), Ok(2));

        let stale = state.dispatch(Service::Relay, 2, &words(&[1, 15]), None, 0, 0);
        assert_eq!(stale.failure, Some(Failure::InvalidBinder));
    }

    #[test]
    fn producer_to_presented_frame_and_release_fence() {
        let mut state = ready();
        state.set_consumer_usage(3).unwrap();

        let connect = transact(&mut state, 10, &words(&[0, 1, 0]), 36);
        assert_eq!(connect.result, 0);
        assert_eq!(connect.output.len(), 36);
        assert_eq!(word_at(&connect.output, 32), 0);

        preallocate(&mut state, 0);

        let dequeue = transact(&mut state, 3, &words(&[0, 4, 2, 1, 0]), 72);
        assert_eq!(dequeue.output.len(), 72);
        assert_eq!(word_at(&dequeue.output, 0), 56);
        assert_eq!(word_at(&dequeue.output, 16), 0);
        assert_eq!(word_at(&dequeue.output, 20), 1);
        assert_eq!(long_at(&dequeue.output, 24), 36);
        assert_eq!(word_at(&dequeue.output, 32), 0);
        assert_eq!(word_at(&dequeue.output, 68), 0);

        let request = transact(&mut state, 1, &words(&[0]), 396);
        assert_eq!(request.output.len(), 396);
        assert_eq!(word_at(&request.output, 16), 1);
        assert_eq!(long_at(&request.output, 20), 364);
        assert_eq!(word_at(&request.output, 28 + 0x40), 3);
        assert_eq!(request.output[28 + 363], 0xa5);
        assert_eq!(word_at(&request.output, 392), 0);

        let queued = transact(&mut state, 7, &queue_args(0, 8), 44);
        assert_eq!(queued.output.len(), 44);
        assert_eq!(word_at(&queued.output, 16), 4);
        assert_eq!(word_at(&queued.output, 20), 2);
        assert_eq!(word_at(&queued.output, 24), 0x20);
        assert_eq!(word_at(&queued.output, 28), 1);
        assert_eq!(long_at(&queued.output, 32), 1);
        assert_eq!(word_at(&queued.output, 40), 0);

        let queue = state.queue_mut().unwrap();
        let frame = queue.acquire(0).unwrap();
        assert_eq!(frame.id.slot, 0);
        assert_eq!(frame.id.number, 1);
        assert_eq!(frame.queue_time, 123456);
        assert_eq!(frame.input.timestamp, 987);
        assert_eq!(
            frame.input.fence.points(),
            &[SyncPoint { id: 9, value: 42 }]
        );
        assert_eq!(frame.primary().mapped_range(64).unwrap(), 32..64);
        assert!(frame.primary().mapped_range(63).is_err());
        assert_eq!(
            frame
                .primary()
                .linear_range(PixelFormat::Rgba8888, 64)
                .unwrap(),
            32..64
        );

        queue.set_present_time(frame.id, 200000).unwrap();
        let release = Fence::new(&[SyncPoint { id: 12, value: 77 }]).unwrap();
        queue.release(frame.id, release).unwrap();

        let again = transact(&mut state, 3, &words(&[0, 0, 0, 0, 0]), 72);
        assert_eq!(word_at(&again.output, 32), 1);
        assert_eq!(word_at(&again.output, 36), 12);
        assert_eq!(word_at(&again.output, 40), 77);

        let mut cancel = words(&[0]);
        put_u64(&mut cancel, 36);
        cancel.extend_from_slice(&[0; 36]);

        let cancelled = transact(&mut state, 8, &cancel, 20);
        assert_eq!(word_at(&cancelled.output, 16), 0);
        assert_eq!(state.queue().unwrap().state(0), Ok(SlotState::Free));

        let disconnect = transact(&mut state, 11, &words(&[1]), 20);
        assert_eq!(word_at(&disconnect.output, 16), 0);
        assert_eq!(state.queue().unwrap().pending(), 0);
    }

    #[test]
    fn malformed_requests_do_not_advance_queue() {
        let mut state = ready();
        preallocate(&mut state, 0);

        let short = transact(&mut state, 3, &words(&[0, 4, 2, 1, 0]), 71);
        assert_eq!(short.failure, Some(Failure::OutputTooSmall));
        assert_eq!(state.queue().unwrap().state(0), Ok(SlotState::Free));

        let invalid_slot = transact(&mut state, 1, &words(&[64]), 396);
        assert_eq!(invalid_slot.failure, Some(Failure::Malformed));

        let bad_bool = transact(&mut state, 3, &words(&[2, 4, 2, 1, 0]), 72);
        assert_eq!(bad_bool.failure, Some(Failure::Malformed));

        let extra = transact(&mut state, 2, &words(&[1, 0]), 20);
        assert_eq!(extra.failure, Some(Failure::Malformed));

        let mut malformed = producer_parcel(&words(&[0]));
        set_word(&mut malformed, 4, 0xffff_fffc);
        let reply = state.dispatch(
            Service::Relay,
            3,
            &words(&[1, 1, 0]),
            Some(&malformed),
            396,
            0,
        );
        assert_eq!(reply.failure, Some(Failure::Malformed));

        let mut bad_token = producer_parcel(&words(&[0]));
        bad_token[24] ^= 1;
        let reply = state.dispatch(
            Service::Relay,
            0,
            &words(&[1, 1, 0]),
            Some(&bad_token),
            396,
            0,
        );
        assert_eq!(reply.failure, Some(Failure::Malformed));

        let mut args = words(&[0, 1]);
        put_u64(&mut args, u64::MAX);
        args.extend_from_slice(&graphic());

        let invalid_size = transact(&mut state, 14, &args, 20);
        assert_eq!(invalid_size.failure, Some(Failure::Malformed));

        let dequeue = transact(&mut state, 3, &words(&[0, 4, 2, 1, 0]), 72);
        assert_eq!(word_at(&dequeue.output, 68), 0);

        let short_request = transact(&mut state, 1, &words(&[0]), 395);
        assert_eq!(short_request.failure, Some(Failure::OutputTooSmall));

        let unrequested = transact(&mut state, 7, &queue_args(0, 0), 36);
        assert_eq!(word_at(&unrequested.output, 32) as i32, -22);
        assert_eq!(state.queue().unwrap().pending(), 0);

        let request = transact(&mut state, 1, &words(&[0]), 396);
        assert_eq!(request.result, 0);

        let mut bad_fence = queue_args(0, 0);
        set_word(&mut bad_fence, 12 + 48, 5);
        let reply = transact(&mut state, 7, &bad_fence, 36);
        assert_eq!(reply.failure, Some(Failure::Malformed));

        let mut bad_transform = queue_args(0, 0);
        set_word(&mut bad_transform, 12 + 32, 0x40);
        let reply = transact(&mut state, 7, &bad_transform, 36);
        assert_eq!(reply.failure, Some(Failure::Malformed));

        let mut bad_crop = queue_args(0, 0);
        set_word(&mut bad_crop, 12 + 20, 5);
        let reply = transact(&mut state, 7, &bad_crop, 36);
        assert_eq!(word_at(&reply.output, 32) as i32, -22);

        let short_queue = transact(&mut state, 7, &queue_args(0, 8), 43);
        assert_eq!(short_queue.failure, Some(Failure::OutputTooSmall));
        assert_eq!(state.queue().unwrap().frame_counter(), 0);
        assert_eq!(state.queue().unwrap().state(0), Ok(SlotState::Dequeued));
    }

    #[test]
    fn query_status_and_unavailable_buffer() {
        let mut state = ready();

        let unknown = transact(&mut state, 9, &words(&[999]), 24);
        assert_eq!(unknown.result, 0);
        assert_eq!(word_at(&unknown.output, 16), 0);
        assert_eq!(word_at(&unknown.output, 20) as i32, -22);

        let empty = transact(&mut state, 3, &words(&[0, 0, 0, 0, 0]), 72);
        assert_eq!(word_at(&empty.output, 16) as i32, -1);
        assert_eq!(word_at(&empty.output, 68) as i32, -12);

        let invalid_count = transact(&mut state, 2, &words(&[65]), 20);
        assert_eq!(word_at(&invalid_count.output, 16) as i32, -22);

        let listener = transact(&mut state, 10, &words(&[1, 1, 0]), 36);
        assert_eq!(listener.failure, Some(Failure::UnsupportedListener));

        let short = transact(&mut state, 17, &words(&[8]), 247);
        assert_eq!(short.failure, Some(Failure::OutputTooSmall));
        let blank = transact(&mut state, 17, &words(&[i32::MAX as u32]), 248);
        assert_eq!(blank.result, 0);
        assert_eq!(blank.output.len(), 248);
        assert_eq!(word_at(&blank.output, 16), 0);
        assert_eq!(word_at(&blank.output, 20), 8);
        assert_eq!(&blank.output[24..], &[0; 224]);
    }

    #[test]
    fn detach_next_returns_the_exact_slot_and_never_consumes_a_short_reply() {
        let mut state = ready();
        transact(&mut state, 10, &words(&[0, 1, 0]), 36);
        // These buffers parse identically but their opaque bytes differ.
        for (slot, sentinel) in [(1, 0x7b), (0, 0x2a)] {
            let mut g = graphic();
            g[GRAPHIC_SIZE - 1] = sentinel;
            let mut args = words(&[slot, 1, GRAPHIC_SIZE as u32, 0]);
            args.extend(g);
            assert_eq!(word_at(&transact(&mut state, 14, &args, 20).output, 16), 0);
        }
        assert_eq!(
            transact(&mut state, 5, &[], 443).failure,
            Some(Failure::OutputTooSmall)
        );
        assert_eq!(
            transact(&mut state, 5, &[0; 4], 444).failure,
            Some(Failure::Malformed)
        );
        for sentinel in [0x2a, 0x7b] {
            let r = transact(&mut state, 5, &[], 444);
            assert_eq!(r.result, 0);
            assert_eq!(r.output.len(), 444);
            assert_eq!(word_at(&r.output, 16), 1);
            assert_eq!(long_at(&r.output, 20), GRAPHIC_SIZE as u64);
            assert_eq!(r.output[28 + GRAPHIC_SIZE - 1], sentinel);
            assert_eq!(word_at(&r.output, 392), 1);
            assert_eq!(long_at(&r.output, 396), FENCE_SIZE as u64);
            assert_eq!(word_at(&r.output, 404), 0);
            assert_eq!(word_at(&r.output, 440), 0);
        }
        let empty = transact(&mut state, 5, &[], 72);
        assert_eq!(empty.output.len(), 72);
        assert_eq!(word_at(&empty.output, 16), 0);
        assert_eq!(word_at(&empty.output, 20), 1);
        assert_eq!(
            word_at(&empty.output, 68),
            status(surface::Error::NoMemory).unwrap() as u32
        );
    }

    #[test]
    fn packed_frame_history_keeps_guest_times_and_late_presentation_separate() {
        let mut state = ready();
        transact(&mut state, 10, &words(&[0, 1, 0]), 36);
        preallocate(&mut state, 0);
        let mut last = None;
        for i in 1..=4u64 {
            let dq = transact(&mut state, 3, &words(&[0, 4, 2, 1, 0]), 72);
            assert_eq!(word_at(&dq.output, 68), 0);
            transact(&mut state, 1, &words(&[0]), 396);
            let args = queue_args(0, 8); // request the frame number in the reply
            let reply = transact(&mut state, 7, &args, 44);
            assert_eq!(word_at(&reply.output, 40), 0);
            assert_eq!(long_at(&reply.output, 32), i);
            let active = transact(&mut state, 17, &words(&[1]), 52);
            assert_eq!(active.output.len(), 52);
            assert_eq!(word_at(&active.output, 0), 36);
            assert_eq!(long_at(&active.output, 24), i);
            assert_eq!(long_at(&active.output, 32), 123456);
            assert_eq!(long_at(&active.output, 40), 0);
            assert_eq!(word_at(&active.output, 48), 2);
            let q = state.queue_mut().unwrap();
            let frame = q.acquire(0).unwrap();
            q.release(frame.id, Fence::default()).unwrap();
            if let Some(ticket) = last {
                q.record_presented(ticket, 600 + i as i64);
            }
            last = Some(frame.id);
        }
        let full = transact(&mut state, 17, &words(&[3]), 108);
        assert_eq!(word_at(&full.output, 20), 3);
        // Follow the original producer's position decrement and index
        // subtraction. For sequence 4, the second entry refers to frame 2.
        assert_eq!(long_at(&full.output, 24), 4);
        assert_eq!(long_at(&full.output, 40), 0);
        assert_eq!(word_at(&full.output, 48), 3);
        assert_eq!(long_at(&full.output, 52), 2);
        assert_eq!(long_at(&full.output, 68), 603);
        assert_eq!(word_at(&full.output, 76), 3);
        assert_eq!(&full.output[80..], &[0; 28]);
        for count in [0, u32::MAX] {
            let error = transact(&mut state, 17, &words(&[count]), 24);
            assert_eq!(word_at(&error.output, 16), bad_value().unwrap() as u32);
            assert_eq!(word_at(&error.output, 20), 0);
        }
    }

    #[test]
    fn indirect_allocation_checked_arithmetic() {
        assert_eq!(indirect_layer_size(1, 1), Some(0x20000));
        assert_eq!(indirect_layer_size(1280, 720), Some(0x3c0000));
        assert_eq!(indirect_layer_size(1920, 1080), Some(0x800000));
        assert_eq!(indirect_layer_size(u64::MAX, 1), None);
        assert_eq!(indirect_layer_size(1, u64::MAX), None);
    }
}
