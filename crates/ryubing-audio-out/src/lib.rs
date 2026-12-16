#![forbid(unsafe_code)]

//! Pure audout:u output sessions and a synchronous PCM16 pull driver.
//!
//! The caller owns guest address translation, IPC, event handles and native
//! output. Serialize access to Manager. No background work is performed.
//!
//! An application can open several sessions and select one for each pull.
//! Pulling consumes frames, updates releases and refills the driver queue.
//! Released tags occupy ring slots until reclaimed by the guest.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const SERVICE_NAME: &str = "audout:u";
pub const DEFAULT_DEVICE_OUTPUT_NAME: &str = "DeviceOut";
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_SAMPLE_SIZE: usize = 2;
pub const TARGET_SAMPLE_COUNT: usize = 240;
pub const CHANNEL_COUNT_MAX: usize = 6;
pub const AUDIO_OUT_SESSION_COUNT_MAX: usize = 12;
pub const AUDIO_DEVICE_BUFFER_COUNT_MAX: usize = 32;
pub const BUFFER_REGISTERED_LIMIT: usize = 4;
pub const BUFFER_ALIGNMENT: usize = 0x40;
pub const USER_BUFFER_SIZE: usize = 40;
pub const OUTPUT_CONFIG_SIZE: usize = 16;
pub const DEFAULT_SURROUND_TO_STEREO_COEFFICIENTS: [f32; 4] = [1.0, 0.707, 0.251, 0.707];

pub const MODULE_ID: u32 = 153;
pub const ERROR_CODE_SHIFT: u32 = 9;

const fn audio_error(description: u32) -> u32 {
    (description << ERROR_CODE_SHIFT) | MODULE_ID
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ResultCode {
    Success = 0,
    DeviceNotFound = audio_error(1),
    OperationFailed = audio_error(2),
    UnsupportedSampleRate = audio_error(3),
    WorkBufferTooSmall = audio_error(4),
    BufferRingFull = audio_error(8),
    UnsupportedChannelConfiguration = audio_error(10),
    InvalidUpdateInfo = audio_error(41),
    InvalidAddressInfo = audio_error(42),
    InvalidMixSorting = audio_error(43),
    UnsupportedOperation = audio_error(513),
    InvalidExecutionContextOperation = audio_error(514),
}

impl ResultCode {
    pub const fn raw(self) -> u32 {
        self as u32
    }
}

pub type AudioResult<T> = Result<T, ResultCode>;

pub mod manager_command {
    pub const LIST_AUDIO_OUTS: u32 = 0;
    pub const OPEN_AUDIO_OUT: u32 = 1;
    pub const LIST_AUDIO_OUTS_AUTO: u32 = 2;
    pub const OPEN_AUDIO_OUT_AUTO: u32 = 3;
}

pub mod command {
    pub const GET_AUDIO_OUT_STATE: u32 = 0;
    pub const START: u32 = 1;
    pub const STOP: u32 = 2;
    pub const APPEND_AUDIO_OUT_BUFFER: u32 = 3;
    pub const REGISTER_BUFFER_EVENT: u32 = 4;
    pub const GET_RELEASED_AUDIO_OUT_BUFFERS: u32 = 5;
    pub const CONTAINS_AUDIO_OUT_BUFFER: u32 = 6;
    pub const APPEND_AUDIO_OUT_BUFFER_AUTO: u32 = 7;
    pub const GET_RELEASED_AUDIO_OUT_BUFFERS_AUTO: u32 = 8;
    pub const GET_AUDIO_OUT_BUFFER_COUNT: u32 = 9;
    pub const GET_AUDIO_OUT_PLAYED_SAMPLE_COUNT: u32 = 10;
    pub const FLUSH_AUDIO_OUT_BUFFERS: u32 = 11;
    pub const SET_AUDIO_OUT_VOLUME: u32 = 12;
    pub const GET_AUDIO_OUT_VOLUME: u32 = 13;
}

/// Semantic HIPC buffer flags. The extract omits their numeric encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferMode {
    MapAlias,
    AutoSelect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferLayout {
    None,
    In(BufferMode),
    Out(BufferMode),
    InAndOut(BufferMode),
}

/// Validate already-decoded buffer directions and transport modes.
/// The IPC adapter must reject unknown raw flag bits before decoding.
pub fn check_manager_layout(id: u32, actual: BufferLayout) -> AudioResult<()> {
    use BufferLayout::*;
    use BufferMode::*;
    use manager_command::*;

    let expected = match id {
        LIST_AUDIO_OUTS => Out(MapAlias),
        OPEN_AUDIO_OUT => InAndOut(MapAlias),
        LIST_AUDIO_OUTS_AUTO => Out(AutoSelect),
        OPEN_AUDIO_OUT_AUTO => InAndOut(AutoSelect),
        _ => return Err(ResultCode::UnsupportedOperation),
    };
    if actual != expected {
        return Err(ResultCode::InvalidUpdateInfo);
    }
    Ok(())
}

pub fn check_session_layout(id: u32, actual: BufferLayout) -> AudioResult<()> {
    use BufferLayout::*;
    use BufferMode::*;
    use command::*;

    let expected = match id {
        APPEND_AUDIO_OUT_BUFFER => In(MapAlias),
        GET_RELEASED_AUDIO_OUT_BUFFERS => Out(MapAlias),
        APPEND_AUDIO_OUT_BUFFER_AUTO => In(AutoSelect),
        GET_RELEASED_AUDIO_OUT_BUFFERS_AUTO => Out(AutoSelect),
        GET_AUDIO_OUT_STATE
        | START
        | STOP
        | REGISTER_BUFFER_EVENT
        | CONTAINS_AUDIO_OUT_BUFFER
        | GET_AUDIO_OUT_BUFFER_COUNT
        | GET_AUDIO_OUT_PLAYED_SAMPLE_COUNT
        | FLUSH_AUDIO_OUT_BUFFERS
        | SET_AUDIO_OUT_VOLUME
        | GET_AUDIO_OUT_VOLUME => None,
        _ => return Err(ResultCode::UnsupportedOperation),
    };
    if actual != expected {
        return Err(ResultCode::InvalidUpdateInfo);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AudioDeviceState {
    Started = 0,
    Stopped = 1,
}

/// Logical input fields. The packed input structure is absent from the extract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioInputConfiguration {
    pub sample_rate: u32,
    pub channel_count: u32,
}

/// audout:u always opens PCM16. Its numeric SampleFormat value is unspecified
/// in the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    PcmInt16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioOutputConfiguration {
    pub sample_rate: u32,
    pub channel_count: u32,
    pub sample_format: SampleFormat,
    pub audio_out_state: AudioDeviceState,
}

impl AudioOutputConfiguration {
    /// Encode the packed output using the caller's verified PCM16 ABI value.
    pub fn to_le_bytes(self, pcm16_format: u8) -> [u8; OUTPUT_CONFIG_SIZE] {
        let mut bytes = [0; OUTPUT_CONFIG_SIZE];
        bytes[0..4].copy_from_slice(&self.sample_rate.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.channel_count.to_le_bytes());
        bytes[8] = pcm16_format;
        bytes[12..16].copy_from_slice(&(self.audio_out_state as u32).to_le_bytes());
        bytes
    }
}

pub fn validate_configuration(
    device_name: &str,
    input: AudioInputConfiguration,
) -> AudioResult<AudioOutputConfiguration> {
    if !device_name.is_empty() && device_name != DEFAULT_DEVICE_OUTPUT_NAME {
        return Err(ResultCode::DeviceNotFound);
    }
    if !matches!(input.sample_rate, 0 | TARGET_SAMPLE_RATE) {
        return Err(ResultCode::UnsupportedSampleRate);
    }
    if !matches!(input.channel_count, 0 | 1 | 2 | 6) {
        return Err(ResultCode::UnsupportedChannelConfiguration);
    }
    Ok(AudioOutputConfiguration {
        sample_rate: TARGET_SAMPLE_RATE,
        channel_count: if input.channel_count == 6 { 6 } else { 2 },
        sample_format: SampleFormat::PcmInt16,
        audio_out_state: AudioDeviceState::Stopped,
    })
}

/// The manager exposes one output. An empty output span returns zero.
pub fn list_audio_outs(names: &mut [&'static str]) -> u32 {
    if let Some(first) = names.first_mut() {
        *first = DEFAULT_DEVICE_OUTPUT_NAME;
        1
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioUserBuffer {
    pub next_buffer: u64,
    pub data: u64,
    pub capacity: u64,
    pub data_size: u64,
    pub data_offset: u64,
}

impl AudioUserBuffer {
    /// Parse one packed, little-endian AudioUserBuffer without alignment casts.
    pub fn from_le_bytes(bytes: &[u8]) -> AudioResult<Self> {
        if bytes.len() != USER_BUFFER_SIZE {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        let mut values = [0u64; 5];
        for (value, chunk) in values.iter_mut().zip(bytes.as_chunks::<8>().0) {
            let mut word = [0; 8];
            word.copy_from_slice(chunk);
            *value = u64::from_le_bytes(word);
        }
        Ok(Self {
            next_buffer: values[0],
            data: values[1],
            capacity: values[2],
            data_size: values[3],
            data_offset: values[4],
        })
    }

    /// Like AudioOut.AppendAudioOutBuffer, use only the first descriptor.
    /// Empty descriptor spans produce the default descriptor.
    pub fn first_in_span(bytes: &[u8]) -> AudioResult<Self> {
        if !bytes.len().is_multiple_of(USER_BUFFER_SIZE) {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        Self::from_le_bytes(&bytes[..USER_BUFFER_SIZE])
    }

    /// Validate the actual read and any supplied capacity metadata.
    ///
    /// Ryubing forwards Data and DataSize directly. DataOffset is never
    /// added to Data. NextBuffer is opaque and is never dereferenced.
    /// A zero capacity means no capacity information was supplied.
    pub fn checked_region(self, channels: u32, max_bytes: usize) -> AudioResult<GuestRegion> {
        let frame_bytes = match channels {
            2 => 4,
            6 => 12,
            _ => return Err(ResultCode::UnsupportedChannelConfiguration),
        };
        if self.data == 0 || self.data_size == 0 {
            return Err(ResultCode::InvalidAddressInfo);
        }
        self.data
            .checked_add(self.data_size)
            .ok_or(ResultCode::InvalidAddressInfo)?;
        let end = self
            .data_offset
            .checked_add(self.data_size)
            .ok_or(ResultCode::InvalidAddressInfo)?;
        if self.capacity != 0 {
            self.data
                .checked_add(self.capacity)
                .ok_or(ResultCode::InvalidAddressInfo)?;
            if end > self.capacity {
                return Err(ResultCode::InvalidAddressInfo);
            }
        } else if self.data_offset != 0 {
            return Err(ResultCode::InvalidAddressInfo);
        }
        let len = usize::try_from(self.data_size).map_err(|_| ResultCode::InvalidAddressInfo)?;
        if len > max_bytes || len > isize::MAX as usize {
            return Err(ResultCode::InvalidAddressInfo);
        }
        if len % frame_bytes != 0 {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        Ok(GuestRegion {
            address: self.data,
            len,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestRegion {
    pub address: u64,
    pub len: usize,
}

impl GuestRegion {
    /// Translate a guest range within a caller-provided contiguous mapping.
    pub fn in_mapping(self, base: u64, bytes: &[u8]) -> AudioResult<&[u8]> {
        let size = u64::try_from(self.len).map_err(|_| ResultCode::InvalidAddressInfo)?;
        self.address
            .checked_add(size)
            .ok_or(ResultCode::InvalidAddressInfo)?;
        let offset = self
            .address
            .checked_sub(base)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(ResultCode::InvalidAddressInfo)?;
        let end = offset
            .checked_add(self.len)
            .ok_or(ResultCode::InvalidAddressInfo)?;
        bytes.get(offset..end).ok_or(ResultCode::InvalidAddressInfo)
    }
}

/// Cloneable readable view of a sticky release event.
/// Registering repeatedly observes the same latch. Reclaiming does not clear it.
#[derive(Clone, Debug)]
pub struct BufferEvent(Arc<AtomicBool>);

impl BufferEvent {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    fn signal(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_signaled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Acknowledge the signal and return its previous state.
    pub fn clear(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }
}

#[derive(Debug)]
struct Buffer {
    tag: u64,
    pcm: Vec<i16>,
    cursor: usize,
}

impl Buffer {
    fn finished(&self) -> bool {
        self.cursor == self.pcm.len()
    }
}

/// Caller-supplied conversion of one six-channel PCM16 frame to stereo.
/// Input order is exactly the guest order. The extract has no channel map.
pub type Downmix = fn([i16; 6]) -> [i16; 2];

/// Host policy for behavior delegated to the missing hardware driver.
#[derive(Clone, Copy, Debug)]
pub struct DriverConfig {
    /// Finite initial hardware gain.
    pub initial_volume: f32,
    /// Caller-defined allocation limit for each submitted PCM buffer.
    pub max_buffer_bytes: usize,
    /// Required only when pulling six-channel audio.
    pub downmix: Option<Downmix>,
}

impl DriverConfig {
    pub fn new(max_buffer_bytes: usize) -> Self {
        Self {
            initial_volume: 1.0,
            max_buffer_bytes,
            downmix: None,
        }
    }

    fn validate(self) -> AudioResult<()> {
        if !self.initial_volume.is_finite()
            || self.max_buffer_bytes == 0
            || self.max_buffer_bytes > isize::MAX as usize
        {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferCounts {
    pub appended: usize,
    pub registered: usize,
    pub released: usize,
}

impl BufferCounts {
    pub fn in_use(self) -> usize {
        self.appended + self.registered
    }

    pub fn total(self) -> usize {
        self.in_use() + self.released
    }
}

/// FIFO partition, from front to back:
/// released | registered with driver | appended on server.
///
/// The queue never exceeds 32 entries. Released entries retain their PCM
/// allocation until reclaim, flush or close, keeping pull allocation-free.
#[derive(Debug)]
pub struct Session {
    id: usize,
    playback: u64,
    config: AudioOutputConfiguration,
    driver: DriverConfig,
    state: AudioDeviceState,
    event: BufferEvent,
    buffers: VecDeque<Buffer>,
    released: usize,
    registered: usize,
    requested_volume: f32,
    hardware_volume: f32,
    played_frames: u64,
}

impl Session {
    fn new(
        id: usize,
        config: AudioOutputConfiguration,
        driver: DriverConfig,
        event: BufferEvent,
    ) -> Self {
        Self {
            id,
            config,
            driver,
            state: AudioDeviceState::Stopped,
            playback: 0,
            event,
            buffers: VecDeque::with_capacity(AUDIO_DEVICE_BUFFER_COUNT_MAX),
            released: 0,
            registered: 0,
            requested_volume: driver.initial_volume,
            hardware_volume: driver.initial_volume,
            played_frames: 0,
        }
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn device_name(&self) -> &'static str {
        DEFAULT_DEVICE_OUTPUT_NAME
    }

    /// The initial configuration returned by OpenAudioOut.
    pub fn configuration(&self) -> AudioOutputConfiguration {
        self.config
    }

    pub fn state(&self) -> AudioDeviceState {
        self.state
    }

    pub fn register_buffer_event(&self) -> BufferEvent {
        self.event.clone()
    }

    pub fn counts(&self) -> BufferCounts {
        BufferCounts {
            released: self.released,
            registered: self.registered,
            appended: self.buffers.len() - self.released - self.registered,
        }
    }

    pub fn buffer_count(&self) -> u32 {
        (self.buffers.len() - self.released) as u32
    }

    /// Includes released buffers awaiting reclaim. Tags need not be distinct.
    pub fn contains_buffer(&self, tag: u64) -> bool {
        self.buffers.iter().any(|b| b.tag == tag)
    }

    fn check_space(&self) -> AudioResult<()> {
        if self.buffers.len() >= AUDIO_DEVICE_BUFFER_COUNT_MAX {
            Err(ResultCode::BufferRingFull)
        } else {
            Ok(())
        }
    }

    fn flush_to_hardware(&mut self) {
        let available = BUFFER_REGISTERED_LIMIT - self.registered;
        let count = self.counts().appended.min(4).min(available);
        self.registered += count;
    }

    fn enqueue(&mut self, tag: u64, pcm: Vec<i16>) {
        self.buffers.push_back(Buffer {
            tag,
            pcm,
            cursor: 0,
        });
        // The source queues to the driver even while stopped.
        self.flush_to_hardware();
    }

    fn validate_pcm_size(&self, bytes: usize) -> AudioResult<()> {
        if bytes == 0 || bytes > self.driver.max_buffer_bytes {
            return Err(ResultCode::InvalidAddressInfo);
        }
        let frame_bytes = self.config.channel_count as usize * TARGET_SAMPLE_SIZE;
        if !bytes.is_multiple_of(frame_bytes) {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        Ok(())
    }

    /// Append native signed PCM16 samples, interleaved in negotiated channels.
    pub fn append_pcm16(&mut self, tag: u64, samples: &[i16]) -> AudioResult<()> {
        self.check_space()?;
        let bytes = samples
            .len()
            .checked_mul(TARGET_SAMPLE_SIZE)
            .ok_or(ResultCode::InvalidAddressInfo)?;
        self.validate_pcm_size(bytes)?;
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(samples.len())
            .map_err(|_| ResultCode::OperationFailed)?;
        pcm.extend_from_slice(samples);
        self.enqueue(tag, pcm);
        Ok(())
    }

    /// Append an already-mapped little-endian PCM16 region.
    pub fn append_pcm16_le(&mut self, tag: u64, bytes: &[u8]) -> AudioResult<()> {
        self.check_space()?;
        self.validate_pcm_size(bytes.len())?;
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(bytes.len() / 2)
            .map_err(|_| ResultCode::OperationFailed)?;
        for pair in bytes.as_chunks::<2>().0 {
            pcm.push(i16::from_le_bytes([pair[0], pair[1]]));
        }
        self.enqueue(tag, pcm);
        Ok(())
    }

    /// Read exactly the validated guest range and snapshot its PCM.
    /// The mapper must enforce the guest process's read permissions.
    /// Failure leaves the session unchanged.
    pub fn append_user_buffer<'a>(
        &mut self,
        tag: u64,
        descriptor: AudioUserBuffer,
        map: impl FnOnce(GuestRegion) -> AudioResult<&'a [u8]>,
    ) -> AudioResult<()> {
        self.check_space()?;
        let region =
            descriptor.checked_region(self.config.channel_count, self.driver.max_buffer_bytes)?;
        let bytes = map(region)?;
        if bytes.len() != region.len {
            return Err(ResultCode::InvalidAddressInfo);
        }
        self.append_pcm16_le(tag, bytes)
    }

    /// Common implementation of append commands 3 and 7.
    pub fn append_guest<'a>(
        &mut self,
        tag: u64,
        descriptors: &[u8],
        map: impl FnOnce(GuestRegion) -> AudioResult<&'a [u8]>,
    ) -> AudioResult<()> {
        let descriptor = AudioUserBuffer::first_in_span(descriptors)?;
        self.append_user_buffer(tag, descriptor, map)
    }

    /// The source's handle-based UAC registration always fails.
    pub fn append_uac_buffer(_tag: u64, _handle: u32) -> bool {
        false
    }

    pub fn start(&mut self) -> AudioResult<()> {
        if self.state == AudioDeviceState::Started {
            return Err(ResultCode::OperationFailed);
        }
        self.playback = self
            .playback
            .checked_add(1)
            .ok_or(ResultCode::OperationFailed)?;
        self.state = AudioDeviceState::Started;
        self.flush_to_hardware();
        self.hardware_volume = self.requested_volume;
        Ok(())
    }

    /// Stop releases all registered buffers, including partially played ones.
    /// Appended buffers remain pending. Stopping twice succeeds.
    pub fn stop(&mut self) -> AudioResult<()> {
        if self.state == AudioDeviceState::Started {
            self.update_release_buffers(true);
            self.state = AudioDeviceState::Stopped;
        }
        Ok(())
    }

    fn update_release_buffers(&mut self, stopping: bool) {
        let before = self.released;
        while self.registered != 0 {
            if !stopping && !self.buffers[self.released].finished() {
                break;
            }
            self.registered -= 1;
            self.released += 1;
        }
        if self.released != before {
            self.event.signal();
        }
    }

    pub fn update(&mut self) {
        if self.state == AudioDeviceState::Started {
            self.update_release_buffers(false);
            self.flush_to_hardware();
        }
    }

    pub fn pop_released_buffer(&mut self) -> Option<u64> {
        if self.released == 0 {
            return None;
        }
        let buffer = self.buffers.pop_front()?;
        self.released -= 1;
        Some(buffer.tag)
    }

    /// The first output is cleared even when there are no released tags.
    /// Other unused entries are preserved.
    pub fn get_released_buffers(&mut self, tags: &mut [u64]) -> u32 {
        if let Some(first) = tags.first_mut() {
            *first = 0;
        }
        let mut count = 0;
        for slot in tags {
            let Some(tag) = self.pop_released_buffer() else {
                break;
            };
            *slot = tag;
            count += 1;
        }
        count
    }

    /// Common implementation of release commands 5 and 8 for a mapped output.
    /// Reject partial u64 slots before reclaiming anything.
    pub fn get_released_buffers_le(&mut self, output: &mut [u8]) -> AudioResult<u32> {
        if !output.len().is_multiple_of(8) {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        if let Some(first) = output.get_mut(..8) {
            first.fill(0);
        }
        let mut count = 0;
        for slot in output.as_chunks_mut::<8>().0 {
            let Some(tag) = self.pop_released_buffer() else {
                break;
            };
            slot.copy_from_slice(&tag.to_le_bytes());
            count += 1;
        }
        Ok(count)
    }

    /// Preserve the FlushBuffers implementation's early return.
    /// It removes released and registered entries, then tests whether the
    /// registered count is zero. That condition is always true after draining.
    /// No new signal is produced. Remaining server entries retain FIFO order.
    pub fn flush_buffers(&mut self) -> bool {
        if self.state == AudioDeviceState::Stopped {
            return false;
        }
        let discard = self.released + self.registered;
        self.buffers.drain(..discard);
        self.released = 0;
        self.registered = 0;
        false
    }

    /// GetVolume queries the driver, which retains its previous gain while
    /// stopped until the next Start applies the requested volume.
    pub fn volume(&self) -> f32 {
        self.hardware_volume
    }

    pub fn set_volume(&mut self, volume: f32) -> AudioResult<()> {
        if !volume.is_finite() {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        self.requested_volume = volume;
        if self.state == AudioDeviceState::Started {
            self.hardware_volume = volume;
        }
        Ok(())
    }

    /// One sample count unit is one consumed interleaved frame.
    /// The driver counter is retained across stop/start and hidden on stop.
    pub fn played_sample_count(&self) -> u64 {
        if self.state == AudioDeviceState::Stopped {
            0
        } else {
            self.played_frames
        }
    }

    /// Pull 48 kHz interleaved stereo frames. Returns the number of actual
    /// source frames consumed. Any underrun is filled with silence.
    /// No allocations, guest reads, locks or native output calls occur here.
    pub fn pull_stereo(&mut self, output: &mut [i16]) -> AudioResult<usize> {
        output.fill(0);
        if !output.len().is_multiple_of(2) {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        if self.state == AudioDeviceState::Stopped || output.is_empty() {
            return Ok(0);
        }
        let channels = self.config.channel_count as usize;
        let downmix = self.driver.downmix;
        if channels == 6 && downmix.is_none() {
            return Err(ResultCode::UnsupportedOperation);
        }

        self.update();
        let mut written = 0;
        let wanted = output.len() / 2;
        let gain = self.hardware_volume;

        while written < wanted && self.registered != 0 {
            let buffer = &mut self.buffers[self.released];
            let available = (buffer.pcm.len() - buffer.cursor) / channels;
            let take = available.min(wanted - written);
            let end = buffer.cursor + take * channels;
            let source = &buffer.pcm[buffer.cursor..end];
            let target = &mut output[written * 2..(written + take) * 2];

            for (src, dst) in source
                .chunks_exact(channels)
                .zip(target.as_chunks_mut::<2>().0)
            {
                let stereo = if channels == 2 {
                    [src[0], src[1]]
                } else {
                    let mix = downmix.ok_or(ResultCode::UnsupportedOperation)?;
                    mix([src[0], src[1], src[2], src[3], src[4], src[5]])
                };
                // Rust float-to-integer conversion saturates and truncates.
                dst[0] = (f32::from(stereo[0]) * gain) as i16;
                dst[1] = (f32::from(stereo[1]) * gain) as i16;
            }

            buffer.cursor = end;
            written += take;
            self.played_frames = self.played_frames.saturating_add(take as u64);
            if buffer.finished() {
                self.update();
            }
        }
        Ok(written)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.event.signal();
    }
}

/// An opaque session reference prevents access through a stale slot number
/// after close and reuse within the same manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId {
    slot: usize,
    generation: u64,
}

impl SessionId {
    /// Original numeric session ID in 0..12.
    pub fn index(self) -> usize {
        self.slot
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenedAudioOut {
    pub id: SessionId,
    pub device_name: &'static str,
    pub configuration: AudioOutputConfiguration,
}

#[derive(Debug)]
pub struct Manager {
    driver: DriverConfig,
    sessions: [Option<Session>; AUDIO_OUT_SESSION_COUNT_MAX],
    generations: [u64; AUDIO_OUT_SESSION_COUNT_MAX],
    free: Vec<usize>,
    selected: Option<SessionId>,
}

impl Manager {
    pub fn new(driver: DriverConfig) -> AudioResult<Self> {
        driver.validate()?;
        Ok(Self {
            driver,
            sessions: std::array::from_fn(|_| None),
            generations: [0; AUDIO_OUT_SESSION_COUNT_MAX],
            free: (0..AUDIO_OUT_SESSION_COUNT_MAX).rev().collect(),
            selected: None,
        })
    }

    pub fn active_session_count(&self) -> usize {
        AUDIO_OUT_SESSION_COUNT_MAX - self.free.len()
    }

    /// Commands 1 and 3. The caller decodes the first name, or passes "".
    /// A successful open does not implicitly start or select the session.
    pub fn open_audio_out(
        &mut self,
        name: &str,
        input: AudioInputConfiguration,
    ) -> AudioResult<OpenedAudioOut> {
        let &slot = self.free.last().ok_or(ResultCode::OperationFailed)?;
        let config = validate_configuration(name, input)?;
        let generation = self.generations[slot]
            .checked_add(1)
            .ok_or(ResultCode::OperationFailed)?;
        let id = SessionId { slot, generation };
        // Readable handles can outlive a closed session. A recycled slot must
        // have its own event even when the previous handle is still waiting.
        let session = Session::new(slot, config, self.driver, BufferEvent::new());
        self.free.pop();
        self.generations[slot] = generation;
        self.sessions[slot] = Some(session);
        Ok(OpenedAudioOut {
            id,
            device_name: DEFAULT_DEVICE_OUTPUT_NAME,
            configuration: config,
        })
    }

    fn validate_id(&self, id: SessionId) -> AudioResult<usize> {
        if self.generations.get(id.slot) != Some(&id.generation)
            || self
                .sessions
                .get(id.slot)
                .and_then(Option::as_ref)
                .is_none()
        {
            return Err(ResultCode::OperationFailed);
        }
        Ok(id.slot)
    }

    pub fn session(&self, id: SessionId) -> AudioResult<&Session> {
        let slot = self.validate_id(id)?;
        self.sessions[slot]
            .as_ref()
            .ok_or(ResultCode::OperationFailed)
    }

    pub fn session_mut(&mut self, id: SessionId) -> AudioResult<&mut Session> {
        let slot = self.validate_id(id)?;
        self.sessions[slot]
            .as_mut()
            .ok_or(ResultCode::OperationFailed)
    }

    pub fn close(&mut self, id: SessionId) -> AudioResult<()> {
        let slot = self.validate_id(id)?;
        if self.selected == Some(id) {
            self.selected = None;
        }
        self.sessions[slot] = None;
        self.free.push(slot);
        Ok(())
    }

    pub fn update(&mut self) {
        for session in self.sessions.iter_mut().flatten() {
            session.update();
        }
    }

    /// Select exactly one native pull source, or None for silence.
    /// Selection does not stop, flush or consume other sessions.
    pub fn select_output(&mut self, id: Option<SessionId>) -> AudioResult<()> {
        if let Some(id) = id {
            let session = self.session(id)?;
            if session.configuration().channel_count == 6 && self.driver.downmix.is_none() {
                return Err(ResultCode::UnsupportedOperation);
            }
        }
        self.selected = id;
        Ok(())
    }

    /// Session IDs distinguish close/reopen. The start counter also
    /// distinguishes stop/start in a single timeslice, before a host pull.
    pub fn stream(&self) -> Option<(SessionId, u64)> {
        let id = self.selected?;
        let session = self.session(id).ok()?;
        (session.state() == AudioDeviceState::Started).then_some((id, session.playback))
    }
    pub fn selected_output(&self) -> Option<SessionId> {
        self.selected
    }

    /// Native callback entry point. Supply 2 * requested_frames samples.
    pub fn pull_stereo(&mut self, output: &mut [i16]) -> AudioResult<usize> {
        if let Some(id) = self.selected {
            return self.session_mut(id)?.pull_stereo(output);
        }
        output.fill(0);
        if !output.len().is_multiple_of(2) {
            return Err(ResultCode::InvalidUpdateInfo);
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> Manager {
        Manager::new(DriverConfig::new(4096)).unwrap()
    }

    fn open(m: &mut Manager) -> SessionId {
        m.open_audio_out("", AudioInputConfiguration::default())
            .unwrap()
            .id
    }

    fn descriptor(words: [u64; 5]) -> [u8; 40] {
        let mut bytes = [0; 40];
        for (slot, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            slot.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn constants_and_configuration() {
        assert_eq!(ResultCode::DeviceNotFound.raw(), 665);
        assert_eq!(ResultCode::BufferRingFull.raw(), 4249);
        assert_eq!(ResultCode::UnsupportedChannelConfiguration.raw(), 5273);
        assert_eq!(ResultCode::InvalidAddressInfo.raw(), 21657);
        assert_eq!(command::GET_AUDIO_OUT_VOLUME, 13);

        for (requested, expected) in [(0, 2), (1, 2), (2, 2), (6, 6)] {
            let cfg = validate_configuration(
                "DeviceOut",
                AudioInputConfiguration {
                    sample_rate: 0,
                    channel_count: requested,
                },
            )
            .unwrap();
            assert_eq!(cfg.channel_count, expected);
            assert_eq!(cfg.sample_rate, 48000);
            assert_eq!(cfg.audio_out_state, AudioDeviceState::Stopped);
            let bytes = cfg.to_le_bytes(0xab);
            assert_eq!(&bytes[..4], &[0x80, 0xbb, 0, 0]);
            assert_eq!(&bytes[8..], &[0xab, 0, 0, 0, 1, 0, 0, 0]);
        }
        let mut input = AudioInputConfiguration {
            sample_rate: 44100,
            channel_count: 3,
        };
        assert_eq!(
            validate_configuration("deviceout", input),
            Err(ResultCode::DeviceNotFound)
        );
        assert_eq!(
            validate_configuration("", input),
            Err(ResultCode::UnsupportedSampleRate)
        );
        input.sample_rate = 48000;
        assert_eq!(
            validate_configuration("", input),
            Err(ResultCode::UnsupportedChannelConfiguration)
        );
        let mut names = ["", "untouched"];
        assert_eq!(list_audio_outs(&mut names), 1);
        assert_eq!(names, ["DeviceOut", "untouched"]);
        assert_eq!(list_audio_outs(&mut []), 0);
    }

    #[test]
    fn checked_guest_snapshot_and_partial_pull() {
        let mut m = manager();
        let id = open(&mut m);
        m.select_output(Some(id)).unwrap();
        let mut memory = [0xff, 0xff, 1, 0, 0xfe, 0xff, 0, 0x80, 0xff, 0x7f];
        let raw = descriptor([u64::MAX, 0x1002, 8, 8, 0]);
        let s = m.session_mut(id).unwrap();
        let event = s.register_buffer_event();
        s.append_guest(0x1234, &raw, |r| r.in_mapping(0x1000, &memory))
            .unwrap();
        memory.fill(0);
        assert_eq!(s.counts().registered, 1);
        assert_eq!(s.played_sample_count(), 0);
        let mut out = [99; 2];
        assert_eq!(s.pull_stereo(&mut out), Ok(0));
        assert_eq!(out, [0, 0]);
        s.start().unwrap();
        assert_eq!(s.start(), Err(ResultCode::OperationFailed));
        assert_eq!(m.pull_stereo(&mut out), Ok(1));
        assert_eq!(out, [1, -2]);
        assert!(!event.is_signaled());
        let mut rest = [99; 6];
        assert_eq!(m.pull_stereo(&mut rest), Ok(1));
        assert_eq!(rest, [-32768, 32767, 0, 0, 0, 0]);
        let s = m.session_mut(id).unwrap();
        assert_eq!(s.played_sample_count(), 2);
        assert_eq!(s.buffer_count(), 0);
        assert!(s.contains_buffer(0x1234));
        assert!(event.is_signaled());
        assert_eq!(
            s.get_released_buffers_le(&mut [0; 7]),
            Err(ResultCode::InvalidUpdateInfo)
        );
        let mut tags = [0xaa; 16];
        assert_eq!(s.get_released_buffers_le(&mut tags), Ok(1));
        assert_eq!(&tags[..8], &[0x34, 0x12, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&tags[8..], &[0xaa; 8]);
        assert!(!s.contains_buffer(0x1234));
        assert!(event.clear());
        assert!(!event.is_signaled());
        let mut empty = [55, 66];
        assert_eq!(s.get_released_buffers(&mut empty), 0);
        assert_eq!(empty, [0, 66]);
    }

    #[test]
    fn ring_capacity_stop_restart_and_reclaim() {
        let mut m = manager();
        let id = open(&mut m);
        let s = m.session_mut(id).unwrap();
        for tag in 0..32 {
            s.append_pcm16(tag, &[tag as i16, -1]).unwrap();
        }
        assert_eq!(
            s.counts(),
            BufferCounts {
                appended: 28,
                registered: 4,
                released: 0,
            }
        );
        assert_eq!(s.append_pcm16(32, &[0, 0]), Err(ResultCode::BufferRingFull));
        assert!(!s.flush_buffers());
        assert_eq!(s.buffer_count(), 32);
        s.start().unwrap();
        s.stop().unwrap();
        s.stop().unwrap();
        assert_eq!(s.buffer_count(), 28);
        assert_eq!(s.counts().released, 4);
        assert_eq!(s.append_pcm16(32, &[0, 0]), Err(ResultCode::BufferRingFull));
        let mut tags = [99; 4];
        assert_eq!(s.get_released_buffers(&mut tags), 4);
        assert_eq!(tags, [0, 1, 2, 3]);
        s.start().unwrap();
        let mut frames = [0; 56];
        assert_eq!(s.pull_stereo(&mut frames), Ok(28));
        assert_eq!(&frames[..4], &[4, -1, 5, -1]);
        assert_eq!(&frames[54..], &[31, -1]);
        assert_eq!(s.played_sample_count(), 28);
        assert_eq!(s.counts().released, 28);
        for tag in 4..32 {
            assert_eq!(s.pop_released_buffer(), Some(tag));
        }
        s.stop().unwrap();
        assert_eq!(s.played_sample_count(), 0);
    }

    #[test]
    fn source_flush_discards_driver_and_released_only() {
        let mut m = manager();
        let id = open(&mut m);
        let s = m.session_mut(id).unwrap();
        for tag in 1..=7 {
            s.append_pcm16(tag, &[tag as i16, 0]).unwrap();
        }
        s.start().unwrap();
        assert_eq!(s.pull_stereo(&mut [0; 2]), Ok(1));
        let event = s.register_buffer_event();
        assert!(event.clear());
        assert_eq!(
            s.counts(),
            BufferCounts {
                released: 1,
                registered: 4,
                appended: 2,
            }
        );
        assert!(!s.flush_buffers());
        assert!(!event.is_signaled());
        assert_eq!(
            s.counts(),
            BufferCounts {
                released: 0,
                registered: 0,
                appended: 2,
            }
        );
        assert!(!s.contains_buffer(1));
        assert!(!s.contains_buffer(5));
        let mut output = [0; 4];
        assert_eq!(s.pull_stereo(&mut output), Ok(2));
        assert_eq!(output, [6, 0, 7, 0]);
        assert_eq!(s.pop_released_buffer(), Some(6));
        assert_eq!(s.pop_released_buffer(), Some(7));
    }

    #[test]
    fn volume_pending_gain_saturation_and_duplicate_tags() {
        let mut m = manager();
        let id = open(&mut m);
        let s = m.session_mut(id).unwrap();
        assert_eq!(s.set_volume(f32::NAN), Err(ResultCode::InvalidUpdateInfo));
        s.set_volume(0.5).unwrap();
        assert_eq!(s.volume(), 1.0);
        s.append_pcm16(0, &[101, -101]).unwrap();
        s.append_pcm16(0, &[20000, -20000]).unwrap();
        s.start().unwrap();
        assert_eq!(s.volume(), 0.5);
        let mut out = [0; 2];
        assert_eq!(s.pull_stereo(&mut out), Ok(1));
        assert_eq!(out, [50, -50]);
        s.set_volume(2.0).unwrap();
        assert_eq!(s.pull_stereo(&mut out), Ok(1));
        assert_eq!(out, [32767, -32768]);
        assert_eq!(s.pop_released_buffer(), Some(0));
        assert!(s.contains_buffer(0));
        assert_eq!(s.pop_released_buffer(), Some(0));
        assert!(!s.contains_buffer(0));
    }

    #[test]
    fn malformed_inputs_are_transactional() {
        let mut m = manager();
        let id = open(&mut m);
        let s = m.session_mut(id).unwrap();
        for words in [
            [0, 0, 4, 4, 0],
            [0, u64::MAX - 1, 4, 4, 0],
            [0, 1, 4, 8, 0],
            [0, 1, 8, 4, 5],
            [0, 1, 0, 4, u64::MAX],
            [0, 1, 8192, 8192, 0],
            [0, 1, 8, 3, 0],
            [0, 1, 8, 0, 0],
        ] {
            assert!(
                s.append_guest(1, &descriptor(words), |_| {
                    panic!("invalid range reached mapper")
                })
                .is_err()
            );
        }
        assert!(s.append_guest(1, &[0; 39], |_| Ok(&[])).is_err());
        assert!(s.append_guest(1, &[], |_| Ok(&[])).is_err());
        let good = descriptor([0, 100, 4, 4, 0]);
        assert!(s.append_guest(1, &good, |_| Ok(&[0; 3])).is_err());
        assert!(
            s.append_guest(1, &good, |r| r.in_mapping(101, &[0; 8]))
                .is_err()
        );
        assert!(s.append_pcm16(1, &[1]).is_err());
        assert!(s.append_pcm16_le(1, &[1, 2, 3]).is_err());
        assert_eq!(s.counts().total(), 0);
        s.append_pcm16(1, &[8, 9]).unwrap();
        s.start().unwrap();
        assert!(s.pull_stereo(&mut [1; 3]).is_err());
        assert_eq!(s.played_sample_count(), 0);
        assert_eq!(s.buffer_count(), 1);
        assert!(check_session_layout(3, BufferLayout::Out(BufferMode::MapAlias)).is_err());
        assert!(check_manager_layout(3, BufferLayout::InAndOut(BufferMode::AutoSelect)).is_ok());
        assert!(check_session_layout(14, BufferLayout::None).is_err());
    }

    #[test]
    fn allocation_selection_and_independent_signal_generations() {
        let mut m = manager();
        let ids: Vec<_> = (0..12).map(|_| open(&mut m)).collect();
        assert_eq!(ids[11].index(), 11);
        assert_eq!(
            m.open_audio_out("", AudioInputConfiguration::default()),
            Err(ResultCode::OperationFailed)
        );
        let old = ids[3];
        let event = m.session(old).unwrap().register_buffer_event();
        m.select_output(Some(old)).unwrap();
        m.close(old).unwrap();
        assert!(event.is_signaled());
        assert_eq!(m.selected_output(), None);
        let mut silence = [9; 2];
        assert_eq!(m.pull_stereo(&mut silence), Ok(0));
        assert_eq!(silence, [0, 0]);
        assert!(
            m.open_audio_out("missing", AudioInputConfiguration::default())
                .is_err()
        );
        assert!(event.is_signaled());
        let new = open(&mut m);
        assert_eq!(new.index(), 3);
        assert_ne!(old, new);
        let current = m.session(new).unwrap().register_buffer_event();
        assert!(!current.is_signaled());
        assert!(event.clear());
        current.signal();
        assert!(!event.clear());
        assert!(current.is_signaled());
        assert!(m.session(old).is_err());
        assert!(m.close(old).is_err());
        assert_eq!(m.active_session_count(), 12);
    }

    #[test]
    fn explicit_surround_conversion() {
        let input = AudioInputConfiguration {
            sample_rate: 48000,
            channel_count: 6,
        };
        let mut m = manager();
        let id = m.open_audio_out("", input).unwrap().id;
        assert_eq!(
            m.select_output(Some(id)),
            Err(ResultCode::UnsupportedOperation)
        );

        let mut driver = DriverConfig::new(4096);
        driver.downmix = Some(|frame| [frame[0], frame[1]]);
        let mut m = Manager::new(driver).unwrap();
        let id = m.open_audio_out("", input).unwrap().id;
        m.select_output(Some(id)).unwrap();
        let s = m.session_mut(id).unwrap();
        assert!(s.append_pcm16(1, &[1, 2]).is_err());
        s.append_pcm16(1, &[11, -12, 3, 4, 5, 6]).unwrap();
        s.start().unwrap();
        let mut out = [0; 4];
        assert_eq!(m.pull_stereo(&mut out), Ok(1));
        assert_eq!(out, [11, -12, 0, 0]);
        assert_eq!(m.session(id).unwrap().played_sample_count(), 1);
    }
}
