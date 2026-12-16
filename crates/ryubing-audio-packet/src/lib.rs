#![forbid(unsafe_code)]

//! Checked little-endian RequestUpdate packet codec.
//!
//! Supports automatic 48 kHz sessions, one final mix, PCM and mono GC-ADPCM voices,
//! device sinks, no effects, splitters or performance histories.
//! The caller owns guest memory, persistent state and rendering.
//!
//! Wire sizes checked against the 59.0 Ryujinx.Audio records on arm64.
//!
//! Record                              Input    Output
//! UpdateDataHeader                    0x040    0x040
//! BehaviourParameter / error info      0x010    0x0b0
//! MemoryPool                         0x020    0x010
//! VoiceChannelResource               0x070        0
//! Voice                              0x170    0x010
//! WaveBufferInternal (inside voice)   0x038        0
//! MixInParameterDirtyOnlyUpdate       0x020        0
//! MixParameter                       0x930        0
//! Sink                               0x140    0x020
//! Performance                        0x010    0x010
//! RendererInfo (REV5+)                   0    0x010
//!
//! Input order differs from header field order. In particular,
//! channel resources precede voices. Output behaviour information
//! follows performance information.
//!
//! Two 12-byte BiquadFilterParameter records start at 0x24 in each voice.
//! One padding byte separates the enable flag and five signed Q14 coefficients.
//!
//! No Rust struct is cast to or from guest memory.

use std::fmt;

pub const HEADER_SIZE: usize = 0x40;
pub const BEHAVIOUR_IN_SIZE: usize = 0x10;
pub const POOL_IN_SIZE: usize = 0x20;
pub const RESOURCE_IN_SIZE: usize = 0x70;
pub const VOICE_IN_SIZE: usize = 0x170;
pub const WAVE_IN_SIZE: usize = 0x38;
pub const MIX_IN_SIZE: usize = 0x930;
pub const DIRTY_MIX_HEADER_SIZE: usize = 0x20;
pub const SINK_IN_SIZE: usize = 0x140;
pub const PERFORMANCE_IN_SIZE: usize = 0x10;

pub const POOL_OUT_SIZE: usize = 0x10;
pub const VOICE_OUT_SIZE: usize = 0x10;
pub const SINK_OUT_SIZE: usize = 0x20;
pub const PERFORMANCE_OUT_SIZE: usize = 0x10;
pub const BEHAVIOUR_OUT_SIZE: usize = 0xb0;
pub const RENDERER_OUT_SIZE: usize = 0x10;

pub const MAX_CHANNELS: usize = 6;
pub const MAX_WAVES: usize = 4;
pub const MAX_MIX_BUFFERS: usize = 24;
pub const MAX_ERRORS: usize = 10;
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const UNUSED_MIX_ID: i32 = i32::MAX;
pub const UNUSED_SPLITTER_ID: u32 = u32::MAX;
pub const BASE_REVISION: u32 = u32::from_le_bytes(*b"REV0");

/// Revision is the wire magic, e.g. u32::from_le_bytes(*b"REV8").
/// REV10 through REV13 use arithmetic addition to REV0, as in C#.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub revision: u32,
    pub voices: u32,
    pub sinks: u32,
    pub submixes: u32,
    pub effects: u32,
    pub mix_buffers: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Overflow,
    Allocation,
    InvalidRevision,
    InvalidLimits,
    InvalidTotalSize,
    InvalidSection(&'static str),
    InvalidField(&'static str),
    Unsupported(&'static str),
    NonFinite(&'static str),
    InvalidAddress(&'static str),
    InvalidResponse(&'static str),
    OutputTooSmall { needed: usize, available: usize },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated update packet"),
            Self::Overflow => f.write_str("packet arithmetic overflow"),
            Self::Allocation => f.write_str("packet allocation failed"),
            Self::InvalidRevision => f.write_str("invalid renderer revision"),
            Self::InvalidLimits => f.write_str("invalid renderer limits"),
            Self::InvalidTotalSize => f.write_str("incorrect packet total size"),
            Self::InvalidSection(s) => write!(f, "incorrect section size for {s}"),
            Self::InvalidField(s) => write!(f, "invalid field {s}"),
            Self::Unsupported(s) => write!(f, "unsupported renderer feature {s}"),
            Self::NonFinite(s) => write!(f, "non-finite value in {s}"),
            Self::InvalidAddress(s) => write!(f, "invalid guest range in {s}"),
            Self::InvalidResponse(s) => write!(f, "invalid response field {s}"),
            Self::OutputTooSmall { needed, available } => {
                write!(f, "output needs {needed} bytes, available {available}")
            }
        }
    }
}

impl std::error::Error for Error {}

type Res<T> = Result<T, Error>;

/// UpdateDataHeader offsets are identical in both directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub revision: u32,        // 0x00
    pub behaviour: u32,       // 0x04
    pub memory_pools: u32,    // 0x08
    pub voices: u32,          // 0x0c
    pub voice_resources: u32, // 0x10
    pub effects: u32,         // 0x14
    pub mixes: u32,           // 0x18
    pub sinks: u32,           // 0x1c
    pub performance: u32,     // 0x20
    pub unknown24: u32,       // 0x24
    pub render_info: u32,     // 0x28
    // 0x2c..0x3c reserved
    pub total: u32, // 0x3c
}

impl Header {
    fn read(r: Reader<'_>) -> Res<Self> {
        Ok(Self {
            revision: r.u32(0x00)?,
            behaviour: r.u32(0x04)?,
            memory_pools: r.u32(0x08)?,
            voices: r.u32(0x0c)?,
            voice_resources: r.u32(0x10)?,
            effects: r.u32(0x14)?,
            mixes: r.u32(0x18)?,
            sinks: r.u32(0x1c)?,
            performance: r.u32(0x20)?,
            unknown24: r.u32(0x24)?,
            render_info: r.u32(0x28)?,
            total: r.u32(0x3c)?,
        })
    }

    fn write(self, dst: &mut [u8]) -> Res<()> {
        for (offset, value) in [
            (0x00, self.revision),
            (0x04, self.behaviour),
            (0x08, self.memory_pools),
            (0x0c, self.voices),
            (0x10, self.voice_resources),
            (0x14, self.effects),
            (0x18, self.mixes),
            (0x1c, self.sinks),
            (0x20, self.performance),
            (0x24, self.unknown24),
            (0x28, self.render_info),
            (0x3c, self.total),
        ] {
            put(dst, offset, &value.to_le_bytes())?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestRange {
    pub address: u64,
    pub size: u64,
}

impl GuestRange {
    pub fn end(self) -> Option<u64> {
        self.address.checked_add(self.size)
    }

    pub fn contains(self, other: Self) -> bool {
        match (self.end(), other.end()) {
            (Some(a), Some(b)) => other.size != 0 && other.address >= self.address && b <= a,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PoolState {
    Invalid = 0,
    New = 1,
    RequestDetach = 2,
    Detached = 3,
    RequestAttach = 4,
    Attached = 5,
    Released = 6,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryPool {
    pub range: GuestRange,
    pub state: PoolState,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelResource {
    pub id: u32,
    pub mix: [f32; MAX_MIX_BUFFERS],
    pub used: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayState {
    Start,
    Stop,
    Pause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    PcmInt16,
    PcmFloat,
    Adpcm,
}

impl SampleFormat {
    /// Bytes through the end of a single channel, allowing a partial
    /// 14-sample GC-ADPCM frame. Wave positions are in samples.
    pub fn channel_bytes(self, samples: u32) -> u64 {
        let samples = u64::from(samples);
        match self {
            Self::PcmInt16 => samples * 2,
            Self::PcmFloat => samples * 4,
            Self::Adpcm => {
                let tail = samples % 14;
                samples / 14 * 8 + u64::from(tail != 0) + tail.div_ceil(2)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrcQuality {
    Default,
    High,
    Low,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodingBehaviour {
    pub reset_played_when_looping: bool,
    pub skip_pitch_and_src: bool,
}

/// Sample offsets are retained in the wire's sample units.
/// Zero loop endpoints retain their documented default semantics.
/// For pre-REV8 packets, LoopCount is -1 as in WaveBuffer.ToCommon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveBuffer {
    pub data: GuestRange,
    pub context: Option<GuestRange>,
    pub start_sample: u32,
    pub end_sample: u32,
    pub looping: bool,
    pub end_of_stream: bool,
    pub sent_to_server: bool,
    pub loop_count: i32,
    pub loop_first_sample: u32,
    pub loop_last_sample: u32,
}

impl WaveBuffer {
    pub fn effective_loop_range(self) -> (u32, u32) {
        // DataSourceHelper only replaces the original span when both
        // alternate endpoints are supplied.
        if self.loop_first_sample == 0 || self.loop_last_sample == 0 {
            (self.start_sample, self.end_sample)
        } else {
            (self.loop_first_sample, self.loop_last_sample)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Voice {
    pub id: i32,
    pub node_id: i32,
    pub is_new: bool,
    pub play_state: PlayState,
    pub format: SampleFormat,
    pub coefficients: Option<GuestRange>,
    pub sample_rate: u32,
    pub priority: u32,
    pub sorting_order: u32,
    pub pitch: f32,
    pub volume: f32,
    pub filters: [Option<[i16; 5]>; 2],
    pub channel_count: u32,
    /// Only the first channel_count entries are active.
    pub channel_resource_ids: [i32; MAX_CHANNELS],
    pub wave_count: u32,
    pub wave_index: u32,
    /// All four physical slots are significant to UpdateWaveBuffers.
    pub waves: [WaveBuffer; MAX_WAVES],
    /// None denotes Constants.UnusedMixId.
    pub mix_id: Option<u32>,
    pub reset_drop: bool,
    pub flush_count: u8,
    pub decoding: DecodingBehaviour,
    pub src_quality: SrcQuality,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FinalMix {
    pub volume: f32,
    pub sample_rate: u32,
    pub buffer_count: u32,
    pub dirty: bool,
    pub node_id: i32,
    pub destination_mix_id: i32,
    pub destination_splitter_id: u32,
}

/// An omitted dirty update preserves the caller's previous mix.
/// A present but unused record explicitly disables the mix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MixUpdate {
    Unchanged,
    Disabled,
    Set(FinalMix),
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceSink {
    pub node_id: i32,
    /// Raw fixed-size device name. No UTF-8 assumption.
    pub name: [u8; 0xff],
    pub input_count: u32,
    /// Only the first input_count entries are active.
    pub inputs: [u8; MAX_CHANNELS],
    pub downmix_enabled: bool,
    pub downmix: [f32; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub enum Sink {
    Invalid,
    UnusedDevice,
    Device(Box<DeviceSink>),
}

/// Immutable through Update's public interface. The response builder
/// uses the same validated session and slot order as the parser.
#[derive(Debug)]
pub struct UpdateData {
    pub header: Header,
    pub limits: Limits,
    pub revision_number: u8,
    pub force_mapping: bool,
    pub pools: Vec<MemoryPool>,
    pub resources: Vec<ChannelResource>,
    /// None means the input voice slot is not in use.
    pub voices: Vec<Option<Voice>>,
    pub final_mix: MixUpdate,
    pub sinks: Vec<Sink>,
    pub performance_target_node_id: i32,
}

#[derive(Debug)]
pub struct Update {
    data: UpdateData,
}

impl std::ops::Deref for Update {
    type Target = UpdateData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[derive(Clone, Copy)]
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(self, offset: usize, count: usize) -> Res<&'a [u8]> {
        let end = add(offset, count)?;
        self.0.get(offset..end).ok_or(Error::Truncated)
    }

    fn sub(self, offset: usize, count: usize) -> Res<Self> {
        Ok(Self(self.bytes(offset, count)?))
    }

    fn array<const N: usize>(self, offset: usize) -> Res<[u8; N]> {
        self.bytes(offset, N)?
            .try_into()
            .map_err(|_| Error::Truncated)
    }

    fn byte(self, offset: usize) -> Res<u8> {
        self.0.get(offset).copied().ok_or(Error::Truncated)
    }

    fn flag(self, offset: usize, name: &'static str) -> Res<bool> {
        match self.byte(offset)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::InvalidField(name)),
        }
    }

    fn u16(self, offset: usize) -> Res<u16> {
        Ok(u16::from_le_bytes(self.array(offset)?))
    }

    fn u32(self, offset: usize) -> Res<u32> {
        Ok(u32::from_le_bytes(self.array(offset)?))
    }

    fn i32(self, offset: usize) -> Res<i32> {
        Ok(i32::from_le_bytes(self.array(offset)?))
    }

    fn u64(self, offset: usize) -> Res<u64> {
        Ok(u64::from_le_bytes(self.array(offset)?))
    }

    fn float(self, offset: usize, name: &'static str) -> Res<f32> {
        let value = f32::from_bits(self.u32(offset)?);
        if value.is_finite() {
            Ok(value)
        } else {
            Err(Error::NonFinite(name))
        }
    }

    fn floats<const N: usize>(self, offset: usize, name: &'static str) -> Res<[f32; N]> {
        let mut result = [0.0; N];
        for (i, value) in result.iter_mut().enumerate() {
            *value = self.float(add(offset, mul(i, 4)?)?, name)?;
        }
        Ok(result)
    }
}

struct Cursor<'a> {
    input: Reader<'a>,
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Res<Reader<'a>> {
        let record = self.input.sub(self.pos, count)?;
        self.pos = add(self.pos, count)?;
        Ok(record)
    }
}

fn add(a: usize, b: usize) -> Res<usize> {
    a.checked_add(b).ok_or(Error::Overflow)
}

fn mul(a: usize, b: usize) -> Res<usize> {
    a.checked_mul(b).ok_or(Error::Overflow)
}

fn usize_of(n: u32) -> Res<usize> {
    usize::try_from(n).map_err(|_| Error::Overflow)
}

fn wire_size(n: usize) -> Res<u32> {
    u32::try_from(n).map_err(|_| Error::Overflow)
}

fn reserve<T>(count: usize) -> Res<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| Error::Allocation)?;
    Ok(values)
}

fn put(dst: &mut [u8], offset: usize, bytes: &[u8]) -> Res<()> {
    let end = add(offset, bytes.len())?;
    let target = dst.get_mut(offset..end).ok_or(Error::Truncated)?;
    target.copy_from_slice(bytes);
    Ok(())
}

fn section(actual: u32, expected: usize, name: &'static str) -> Res<()> {
    if actual != wire_size(expected)? {
        return Err(Error::InvalidSection(name));
    }
    Ok(())
}

fn revision_number(magic: u32) -> Res<u8> {
    let delta = magic
        .checked_sub(BASE_REVISION)
        .ok_or(Error::InvalidRevision)?;
    if delta & 0x00ff_ffff != 0 {
        return Err(Error::InvalidRevision);
    }
    let number = (delta >> 24) as u8;
    if !(1..=13).contains(&number) {
        return Err(Error::InvalidRevision);
    }
    Ok(number)
}

fn check_limits(limits: Limits) -> Res<u8> {
    let rev = revision_number(limits.revision)?;
    if limits.effects != 0 {
        return Err(Error::Unsupported("effects"));
    }
    if limits.submixes != 0 {
        return Err(Error::Unsupported("submixes"));
    }
    if !(1..=24).contains(&limits.mix_buffers) {
        return Err(Error::InvalidLimits);
    }
    Ok(rev)
}

fn checked_range(address: u64, size: u64, name: &'static str) -> Res<GuestRange> {
    if (address == 0) != (size == 0) || address.checked_add(size).is_none() {
        return Err(Error::InvalidAddress(name));
    }
    Ok(GuestRange { address, size })
}

fn parse_pool(r: Reader<'_>) -> Res<MemoryPool> {
    let state = match r.u32(0x10)? {
        0 => PoolState::Invalid,
        1 => PoolState::New,
        2 => PoolState::RequestDetach,
        3 => PoolState::Detached,
        4 => PoolState::RequestAttach,
        5 => PoolState::Attached,
        6 => PoolState::Released,
        _ => return Err(Error::InvalidField("pool state")),
    };
    let range = checked_range(r.u64(0)?, r.u64(8)?, "memory pool")?;
    if state == PoolState::RequestAttach && range.size == 0 {
        return Err(Error::InvalidAddress("empty pool attach"));
    }
    Ok(MemoryPool { range, state })
}

fn parse_resource(r: Reader<'_>, limits: Limits) -> Res<ChannelResource> {
    let id = r.u32(0)?;
    let used = r.flag(0x64, "resource used")?;
    if used && id >= limits.voices {
        return Err(Error::InvalidField("resource id"));
    }
    Ok(ChannelResource {
        id,
        mix: r.floats(0x04, "resource mix")?,
        used,
    })
}

fn parse_wave(r: Reader<'_>, rev: u8, format: SampleFormat) -> Res<WaveBuffer> {
    // VoiceInParameter.WaveBufferInternal, not Common.WaveBuffer.
    let data = checked_range(r.u64(0x00)?, r.u64(0x08)?, "wave data")?;
    if data.size > u64::from(u32::MAX) {
        return Err(Error::InvalidField("wave size exceeds DSP size"));
    }

    let start_sample = r.u32(0x10)?;
    let end_sample = r.u32(0x14)?;
    let looping = r.flag(0x18, "wave looping")?;
    let end_of_stream = r.flag(0x19, "wave end of stream")?;
    let sent_to_server = r.flag(0x1a, "wave sent to server")?;

    // ContextAddress and ContextSize at 0x20 and 0x28 are ADPCM-only.
    // VoiceState.UpdateWaveBuffer ignores them for PCM.
    let context = if format == SampleFormat::Adpcm && rev >= 2 {
        let range = checked_range(r.u64(0x20)?, r.u64(0x28)?, "ADPCM history")?;
        if range.size != 0 && !(6..=u64::from(u32::MAX)).contains(&range.size) {
            return Err(Error::InvalidField("ADPCM history length"));
        }
        (range.size != 0).then_some(range)
    } else {
        None
    };
    let (loop_count, loop_first_sample, loop_last_sample) = if rev >= 8 {
        (r.i32(0x1c)?, r.u32(0x30)?, r.u32(0x34)?)
    } else {
        (-1, 0, 0)
    };

    if start_sample > end_sample || format.channel_bytes(end_sample) > data.size {
        return Err(Error::InvalidField("wave sample range"));
    }

    let wave = WaveBuffer {
        data,
        context,
        start_sample,
        end_sample,
        looping,
        end_of_stream,
        sent_to_server,
        loop_count,
        loop_first_sample,
        loop_last_sample,
    };

    if looping {
        let (first, last) = wave.effective_loop_range();
        if loop_count < -1 || first >= last || format.channel_bytes(last) > data.size {
            return Err(Error::InvalidField("wave loop range or count"));
        }
    }
    Ok(wave)
}

fn parse_voice(r: Reader<'_>, rev: u8, resources: &[ChannelResource]) -> Res<Option<Voice>> {
    // StateUpdater.UpdateVoices skips the rest of unused records.
    if !r.flag(0x09, "voice in use")? {
        return Ok(None);
    }

    let is_new = r.flag(0x08, "voice new")?;
    let play_state = match r.byte(0x0a)? {
        0 => PlayState::Start,
        1 => PlayState::Stop,
        2 => PlayState::Pause,
        _ => return Err(Error::InvalidField("play state")),
    };
    let format = match r.byte(0x0b)? {
        2 => SampleFormat::PcmInt16,
        5 if rev >= 8 => SampleFormat::PcmFloat,
        5 => return Err(Error::Unsupported("PCM float before REV8")),
        6 => SampleFormat::Adpcm,
        _ => return Err(Error::Unsupported("sample format")),
    };

    let sample_rate = r.u32(0x0c)?;
    let priority = r.u32(0x10)?;
    let channel_count = r.u32(0x18)?;
    if sample_rate == 0 {
        return Err(Error::InvalidField("voice sample rate"));
    }
    if priority > 0xff {
        return Err(Error::InvalidField("voice priority"));
    }
    if !(1..=6).contains(&channel_count) {
        return Err(Error::InvalidField("voice channel count"));
    }

    let pitch = r.float(0x1c, "voice pitch")?;
    let volume = r.float(0x20, "voice volume")?;

    let mut filters = [None; 2];
    for (index, slot) in filters.iter_mut().enumerate() {
        let f = r.sub(0x24 + index * 0x0c, 0x0c)?;
        if f.flag(0, "voice filter enabled")? {
            let mut coefficients = [0_i16; 5];
            for (i, value) in coefficients.iter_mut().enumerate() {
                *value = f.u16(2 + i * 2)? as i16;
            }
            *slot = Some(coefficients);
        }
    }
    let wave_count = r.u32(0x3c)?;
    let wave_index = r.u32(0x40)?;
    if wave_count > 4 || wave_index >= 4 {
        return Err(Error::InvalidField("wave count or index"));
    }

    let coefficients = if format == SampleFormat::Adpcm {
        if channel_count != 1 {
            return Err(Error::Unsupported("ADPCM needs one channel per voice"));
        }
        let range = checked_range(r.u64(0x48)?, r.u64(0x50)?, "ADPCM coefficients")?;
        // Eight predictor pairs are standard. Accept padded tables, but
        // never read more than sixteen pairs indexed by a four-bit field.
        if range.size == 0 && wave_count == 0 {
            None
        } else if (32..=u64::from(u32::MAX)).contains(&range.size) && range.size.is_multiple_of(4) {
            Some(range)
        } else {
            return Err(Error::InvalidField("ADPCM coefficient length"));
        }
    } else {
        if r.u64(0x48)? != 0 || r.u64(0x50)? != 0 {
            return Err(Error::Unsupported("voice data source state"));
        }
        None
    };

    let mix_id = match r.i32(0x58)? {
        0 => Some(0),
        UNUSED_MIX_ID => None,
        _ => return Err(Error::Unsupported("voice mix destination")),
    };
    if rev >= 2 && r.u32(0x5c)? != UNUSED_SPLITTER_ID {
        return Err(Error::Unsupported("voice splitter"));
    }

    // The old Opus context fields were removed in REV3. Later callers may reuse the padding.
    if rev < 3 && (r.u32(0x15f)? != 0 || r.u32(0x163)? != 0) {
        return Err(Error::Unsupported("external voice context"));
    }
    let wave = |index: usize| -> Res<WaveBuffer> {
        let offset = add(0x60, mul(index, WAVE_IN_SIZE)?)?;
        parse_wave(r.sub(offset, WAVE_IN_SIZE)?, rev, format)
    };
    let waves = [wave(0)?, wave(1)?, wave(2)?, wave(3)?];

    let mut channel_resource_ids = [0_i32; MAX_CHANNELS];
    for (i, id) in channel_resource_ids.iter_mut().enumerate() {
        *id = r.i32(add(0x140, mul(i, 4)?)?)?;
        if i < usize_of(channel_count)? {
            let index = usize::try_from(*id)
                .map_err(|_| Error::InvalidField("negative channel resource"))?;
            let resource = resources
                .get(index)
                .ok_or(Error::InvalidField("channel resource index"))?;
            if !resource.used {
                return Err(Error::InvalidField("unused channel resource"));
            }
        }
    }

    let reset_drop = r.flag(0x158, "reset voice drop")?;
    let (flush_count, flags) = if rev >= 5 {
        (r.byte(0x159)?, r.u16(0x15c)?)
    } else {
        (0, 0)
    };
    if flush_count > 4 {
        return Err(Error::InvalidField("flush wave count"));
    }
    if flags & !3 != 0 {
        return Err(Error::InvalidField("decoding behaviour"));
    }

    let src_quality = if rev >= 8 {
        match r.byte(0x15e)? {
            0 => SrcQuality::Default,
            1 => SrcQuality::High,
            2 => SrcQuality::Low,
            _ => return Err(Error::InvalidField("SRC quality")),
        }
    } else {
        SrcQuality::Default
    };

    Ok(Some(Voice {
        id: r.i32(0x00)?,
        node_id: r.i32(0x04)?,
        is_new,
        play_state,
        format,
        coefficients,
        sample_rate,
        priority,
        sorting_order: r.u32(0x14)?,
        pitch,
        volume,
        filters,
        channel_count,
        channel_resource_ids,
        wave_count,
        wave_index,
        waves,
        mix_id,
        reset_drop,
        flush_count,
        decoding: DecodingBehaviour {
            reset_played_when_looping: flags & 1 != 0,
            skip_pitch_and_src: flags & 2 != 0,
        },
        src_quality,
    }))
}

fn parse_mix(r: Reader<'_>, rev: u8, limits: Limits) -> Res<MixUpdate> {
    let record = if rev >= 7 {
        // Magic is intentionally unchecked in the reference.
        let count = r.u32(0x04)?;
        match count {
            0 if r.0.len() == DIRTY_MIX_HEADER_SIZE => {
                return Ok(MixUpdate::Unchanged);
            }
            1 if r.0.len() == DIRTY_MIX_HEADER_SIZE + MIX_IN_SIZE => {
                r.sub(DIRTY_MIX_HEADER_SIZE, MIX_IN_SIZE)?
            }
            _ => return Err(Error::InvalidSection("dirty mixes")),
        }
    } else {
        r
    };

    let used = record.flag(0x0c, "mix used")?;
    // Dirty updates index the mix table with the actual wire ID.
    if (rev >= 7 || used) && record.i32(0x10)? != 0 {
        return Err(Error::InvalidField("final mix id"));
    }
    if !used {
        return Ok(MixUpdate::Disabled);
    }

    let dirty = record.flag(0x0d, "mix dirty")?;
    let sample_rate = record.u32(0x04)?;
    let buffer_count = record.u32(0x08)?;
    if sample_rate != TARGET_SAMPLE_RATE {
        return Err(Error::Unsupported("final mix sample rate"));
    }
    if buffer_count == 0 || buffer_count > limits.mix_buffers {
        return Err(Error::InvalidField("final mix buffer count"));
    }
    if record.u32(0x14)? != 0 {
        return Err(Error::Unsupported("mix effects"));
    }

    // 0x24..0x924 is the 24 x 24 float routing matrix.
    // There is no downstream mix in the supported profile.
    for i in 0..MAX_MIX_BUFFERS * MAX_MIX_BUFFERS {
        record.float(add(0x24, mul(i, 4)?)?, "mix routing matrix")?;
    }

    let destination_mix_id = record.i32(0x924)?;
    let destination_splitter_id = record.u32(0x928)?;
    if !matches!(destination_mix_id, 0 | UNUSED_MIX_ID) {
        return Err(Error::Unsupported("final mix destination"));
    }
    if rev >= 2 && destination_splitter_id != UNUSED_SPLITTER_ID {
        return Err(Error::Unsupported("mix splitter"));
    }

    Ok(MixUpdate::Set(FinalMix {
        volume: record.float(0, "final mix volume")?,
        sample_rate,
        buffer_count,
        dirty,
        node_id: record.i32(0x18)?,
        destination_mix_id,
        destination_splitter_id,
    }))
}

fn parse_sink(r: Reader<'_>, buffer_limit: u32) -> Res<Sink> {
    let kind = r.byte(0)?;
    let used = r.flag(1, "sink used")?;
    match (kind, used) {
        (0, false) => return Ok(Sink::Invalid),
        (0, true) => return Err(Error::InvalidField("active invalid sink")),
        (1, false) => return Ok(Sink::UnusedDevice),
        (1, true) => {}
        (2, _) => return Err(Error::Unsupported("circular buffer sink")),
        _ => return Err(Error::Unsupported("sink type")),
    }

    // SinkInParameter.SpecificData starts at 0x20.
    // DeviceParameter offsets below are relative to that storage.
    let d = r.sub(0x20, 0x120)?;
    let input_count = d.u32(0x100)?;
    if !(1..=6).contains(&input_count) {
        return Err(Error::InvalidField("device input count"));
    }
    let inputs: [u8; MAX_CHANNELS] = d.array(0x104)?;
    for &index in inputs.iter().take(usize_of(input_count)?) {
        if u32::from(index) >= buffer_limit {
            return Err(Error::InvalidField("device input index"));
        }
    }

    Ok(Sink::Device(Box::new(DeviceSink {
        node_id: r.i32(0x04)?,
        name: d.array(0)?,
        input_count,
        inputs,
        downmix_enabled: d.flag(0x10b, "device downmix enabled")?,
        downmix: d.floats(0x10c, "device downmix")?,
    })))
}

/// Parse exactly one update packet, without accessing guest memory.
///
/// Supply the packet's exact logical extent. Strip any excess IPC
/// buffer capacity before calling. All section lengths and the total
/// are checked before allocating count-dependent storage.
///
/// The accepted splitter-free representation contains zero splitter
/// bytes. Sessions with splitters are outside this implementation.
pub fn parse(input: &[u8], limits: Limits) -> Result<Update, Error> {
    let rev = check_limits(limits)?;
    let mut cursor = Cursor {
        input: Reader(input),
        pos: 0,
    };
    let header = Header::read(cursor.take(HEADER_SIZE)?)?;
    if header.revision != limits.revision {
        return Err(Error::InvalidRevision);
    }
    if usize_of(header.total)? != input.len() {
        return Err(Error::InvalidTotalSize);
    }

    let voice_count = usize_of(limits.voices)?;
    let sink_count = usize_of(limits.sinks)?;
    let pool_count = mul(voice_count, MAX_WAVES)?;

    section(header.behaviour, BEHAVIOUR_IN_SIZE, "behaviour")?;
    section(header.memory_pools, mul(pool_count, POOL_IN_SIZE)?, "pools")?;
    section(
        header.voice_resources,
        mul(voice_count, RESOURCE_IN_SIZE)?,
        "voice resources",
    )?;
    section(header.voices, mul(voice_count, VOICE_IN_SIZE)?, "voices")?;
    section(header.effects, 0, "effects")?;
    section(header.sinks, mul(sink_count, SINK_IN_SIZE)?, "sinks")?;
    section(header.performance, PERFORMANCE_IN_SIZE, "performance")?;
    section(header.unknown24, 0, "unknown24")?;
    section(header.render_info, 0, "input renderer info")?;

    let mix_size = usize_of(header.mixes)?;
    if rev >= 7 {
        if mix_size != DIRTY_MIX_HEADER_SIZE && mix_size != DIRTY_MIX_HEADER_SIZE + MIX_IN_SIZE {
            return Err(Error::InvalidSection("dirty mixes"));
        }
    } else {
        section(header.mixes, MIX_IN_SIZE, "mixes")?;
    }

    let mut expected = HEADER_SIZE;
    for size in [
        header.behaviour,
        header.memory_pools,
        header.voice_resources,
        header.voices,
        header.mixes,
        header.sinks,
        header.performance,
    ] {
        expected = add(expected, usize_of(size)?)?;
    }
    if expected != input.len() {
        return Err(Error::InvalidTotalSize);
    }

    let behaviour = cursor.take(BEHAVIOUR_IN_SIZE)?;
    if behaviour.u32(0)? != limits.revision {
        return Err(Error::InvalidRevision);
    }
    let flags = behaviour.u64(8)?;
    if flags & !1 != 0 {
        return Err(Error::Unsupported("behaviour flags"));
    }

    let mut pools = reserve(pool_count)?;
    for _ in 0..pool_count {
        pools.push(parse_pool(cursor.take(POOL_IN_SIZE)?)?);
    }

    let mut resources = reserve(voice_count)?;
    for _ in 0..voice_count {
        resources.push(parse_resource(cursor.take(RESOURCE_IN_SIZE)?, limits)?);
    }

    let mut voices = reserve(voice_count)?;
    for _ in 0..voice_count {
        voices.push(parse_voice(cursor.take(VOICE_IN_SIZE)?, rev, &resources)?);
    }

    let final_mix = parse_mix(cursor.take(mix_size)?, rev, limits)?;
    let buffer_limit = match final_mix {
        MixUpdate::Set(mix) => mix.buffer_count,
        MixUpdate::Disabled | MixUpdate::Unchanged => limits.mix_buffers,
    };

    let mut sinks = reserve(sink_count)?;
    for _ in 0..sink_count {
        sinks.push(parse_sink(cursor.take(SINK_IN_SIZE)?, buffer_limit)?);
    }

    let performance_target_node_id = cursor.take(PERFORMANCE_IN_SIZE)?.i32(0)?;
    if cursor.pos != input.len() {
        return Err(Error::InvalidTotalSize);
    }

    Ok(Update {
        data: UpdateData {
            header,
            limits,
            revision_number: rev,
            force_mapping: flags & 1 != 0,
            pools,
            resources,
            voices,
            final_mix,
            sinks,
            performance_target_node_id,
        },
    })
}

/// The memory manager supplies the observed pool transition.
/// NoChange encodes the untouched zeroed output record. It can also
/// represent a request for which the mapper wrote no transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolTransition {
    NoChange,
    Detached,
    Attached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolStatus {
    pub transition: PoolTransition,
}

/// Status for the primary channel of an existing voice.
/// The caller must account for persistent VoiceState.IsNew.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceStatus {
    pub played_samples: u64,
    pub consumed_wave_buffers: u32,
    pub dropped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorInfo {
    pub code: u32,
    pub extra: u64,
}

/// Input and output arrays use physical slot order.
///
/// Unused and newly initialized voices require None. For continuing
/// voices supply Some with actual counters. A continuing voice whose
/// persistent IsNew flag is still set must supply zero counters and
/// a false drop flag, as VoiceState.WriteOutStatus would produce.
///
/// Provide elapsed_frames exactly for REV5 and later. The parent
/// supplies actual frame counts and mapping errors.
#[derive(Clone, Copy, Debug)]
pub struct Response<'a> {
    pub pools: &'a [PoolStatus],
    pub voices: &'a [Option<VoiceStatus>],
    pub errors: &'a [ErrorInfo],
    pub elapsed_frames: Option<u64>,
}

impl Update {
    /// Validate device input indices against the effective persistent
    /// final mix. Call before committing state for dirty updates.
    pub fn validate_mix_state(&self, previous: Option<&FinalMix>) -> Res<()> {
        let effective = match &self.final_mix {
            MixUpdate::Unchanged => previous,
            MixUpdate::Disabled => None,
            MixUpdate::Set(mix) => Some(mix),
        };

        if let Some(mix) = effective
            && (mix.sample_rate != TARGET_SAMPLE_RATE
                || mix.buffer_count == 0
                || mix.buffer_count > self.limits.mix_buffers
                || !mix.volume.is_finite())
        {
            return Err(Error::InvalidField("persistent final mix"));
        }

        for sink in &self.sinks {
            if let Sink::Device(device) = sink {
                let mix = effective.ok_or(Error::InvalidField("missing final mix"))?;
                for &id in device.inputs.iter().take(usize_of(device.input_count)?) {
                    if u32::from(id) >= mix.buffer_count {
                        return Err(Error::InvalidField("persistent mix input"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn response_header(&self) -> Res<Header> {
        let memory_pools = mul(self.pools.len(), POOL_OUT_SIZE)?;
        let voices = mul(self.voices.len(), VOICE_OUT_SIZE)?;
        let sinks = mul(self.sinks.len(), SINK_OUT_SIZE)?;
        let render_info = if self.revision_number >= 5 {
            RENDERER_OUT_SIZE
        } else {
            0
        };

        let mut total = HEADER_SIZE;
        for size in [
            memory_pools,
            voices,
            sinks,
            PERFORMANCE_OUT_SIZE,
            BEHAVIOUR_OUT_SIZE,
            render_info,
        ] {
            total = add(total, size)?;
        }

        Ok(Header {
            revision: self.limits.revision,
            behaviour: wire_size(BEHAVIOUR_OUT_SIZE)?,
            memory_pools: wire_size(memory_pools)?,
            voices: wire_size(voices)?,
            voice_resources: 0,
            effects: 0,
            mixes: 0,
            sinks: wire_size(sinks)?,
            performance: wire_size(PERFORMANCE_OUT_SIZE)?,
            unknown24: 0,
            render_info: wire_size(render_info)?,
            total: wire_size(total)?,
        })
    }

    pub fn response_size(&self) -> Res<usize> {
        usize_of(self.response_header()?.total)
    }

    fn validate_response(&self, response: Response<'_>) -> Res<()> {
        if response.pools.len() != self.pools.len() {
            return Err(Error::InvalidResponse("pool status count"));
        }
        if response.voices.len() != self.voices.len() {
            return Err(Error::InvalidResponse("voice status count"));
        }
        if response.elapsed_frames.is_some() != (self.revision_number >= 5) {
            return Err(Error::InvalidResponse("elapsed frame revision"));
        }
        if response.errors.len() > MAX_ERRORS {
            return Err(Error::InvalidResponse("error count"));
        }
        if response.errors.iter().any(|e| e.code == 0) {
            return Err(Error::InvalidResponse("success in error list"));
        }

        for (pool, status) in self.pools.iter().zip(response.pools) {
            match (pool.state, status.transition) {
                (_, PoolTransition::NoChange)
                | (PoolState::RequestAttach, PoolTransition::Attached)
                | (PoolState::RequestDetach, PoolTransition::Detached) => {}
                _ => return Err(Error::InvalidResponse("pool transition")),
            }
        }

        for (voice, status) in self.voices.iter().zip(response.voices) {
            match (voice, status) {
                (None, None) => {}
                (Some(v), None) if v.is_new => {}
                (Some(v), Some(s)) if !v.is_new => {
                    if v.reset_drop && s.dropped {
                        return Err(Error::InvalidResponse("reset voice drop"));
                    }
                }
                _ => return Err(Error::InvalidResponse("voice status presence")),
            }
        }
        Ok(())
    }

    /// Build the complete logical output in private storage.
    /// No caller-owned state is modified on failure.
    pub fn build_response(&self, response: Response<'_>) -> Res<Vec<u8>> {
        self.validate_response(response)?;
        let header = self.response_header()?;
        let size = usize_of(header.total)?;
        let mut out = reserve::<u8>(size)?;
        out.resize(size, 0);
        header.write(&mut out)?;

        let mut pos = HEADER_SIZE;
        for status in response.pools {
            let state = match status.transition {
                PoolTransition::NoChange => 0_u32,
                PoolTransition::Detached => PoolState::Detached as u32,
                PoolTransition::Attached => PoolState::Attached as u32,
            };
            put(&mut out, pos, &state.to_le_bytes())?;
            pos = add(pos, POOL_OUT_SIZE)?;
        }

        for status in response.voices {
            // New and unused records remain cleared.
            if let Some(status) = status {
                put(&mut out, pos, &status.played_samples.to_le_bytes())?;
                put(
                    &mut out,
                    add(pos, 8)?,
                    &status.consumed_wave_buffers.to_le_bytes(),
                )?;
                put(&mut out, add(pos, 12)?, &[u8::from(status.dropped)])?;
            }
            pos = add(pos, VOICE_OUT_SIZE)?;
        }

        // DeviceSink.Update clears SinkOutStatus.
        pos = add(pos, mul(self.sinks.len(), SINK_OUT_SIZE)?)?;

        // StateUpdater.UpdatePerformanceBuffer with manager == null.
        // HistorySize is zero. Performance output is a separate IPC buffer.
        pos = add(pos, PERFORMANCE_OUT_SIZE)?;

        // BehaviourErrorInfoOutStatus: ten 0x10-byte records,
        // count at 0xa0, followed by twelve reserved bytes.
        for (index, info) in response.errors.iter().enumerate() {
            let base = add(pos, mul(index, 0x10)?)?;
            put(&mut out, base, &info.code.to_le_bytes())?;
            put(&mut out, add(base, 8)?, &info.extra.to_le_bytes())?;
        }
        put(
            &mut out,
            add(pos, 0xa0)?,
            &wire_size(response.errors.len())?.to_le_bytes(),
        )?;
        pos = add(pos, BEHAVIOUR_OUT_SIZE)?;

        if let Some(frames) = response.elapsed_frames {
            put(&mut out, pos, &frames.to_le_bytes())?;
            pos = add(pos, RENDERER_OUT_SIZE)?;
        }

        if pos != size {
            return Err(Error::InvalidTotalSize);
        }
        Ok(out)
    }

    /// Transactional equivalent of writing the RequestUpdate output
    /// buffer. On success, clears excess capacity like AudioRenderSystem.
    /// On failure, leaves the entire destination unchanged.
    pub fn write_response(&self, output: &mut [u8], response: Response<'_>) -> Res<usize> {
        let needed = self.response_size()?;
        if output.len() < needed {
            return Err(Error::OutputTooSmall {
                needed,
                available: output.len(),
            });
        }
        let encoded = self.build_response(response)?;
        let (packet, remainder) = output
            .split_at_mut_checked(needed)
            .ok_or(Error::Truncated)?;
        packet.copy_from_slice(&encoded);
        remainder.fill(0);
        Ok(needed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic fixtures. Offsets and packet totals below are
    // hand-computed independently of the production section calculator.
    fn w32(b: &mut [u8], p: usize, n: u32) {
        b[p..p + 4].copy_from_slice(&n.to_le_bytes());
    }

    fn w64(b: &mut [u8], p: usize, n: u64) {
        b[p..p + 8].copy_from_slice(&n.to_le_bytes());
    }

    fn f32_at(b: &mut [u8], p: usize, n: f32) {
        w32(b, p, n.to_bits());
    }

    #[test]
    fn packed_filters_have_signed_coefficients_and_preserve_the_next_fields() {
        let mut b = packet(6);
        b[0x164] = 1;
        b[0x166..0x168].copy_from_slice(&0x4000i16.to_le_bytes());
        b[0x16e..0x170].copy_from_slice(&(-128i16).to_le_bytes());
        b[0x170] = 1;
        b[0x172..0x174].copy_from_slice(&0x2000i16.to_le_bytes());
        b[0x17a..0x17c].copy_from_slice(&(-900i16).to_le_bytes());
        let update = parse(&b, limits(6)).unwrap();
        let voice = update.voices[0].as_ref().unwrap();
        assert_eq!(
            voice.filters,
            [Some([0x4000, 0, 0, 0, -128]), Some([0x2000, 0, 0, 0, -900])]
        );
        assert_eq!(voice.wave_count, 1);
        b[0x170] = 2;
        assert!(parse(&b, limits(6)).is_err());
    }

    fn limits(rev: u8) -> Limits {
        Limits {
            revision: 0x3056_4552 + (u32::from(rev) << 24),
            voices: 1,
            sinks: 1,
            submixes: 0,
            effects: 0,
            mix_buffers: 2,
        }
    }

    fn packet(rev: u8) -> Vec<u8> {
        let magic = limits(rev).revision;
        let dirty = rev >= 7;
        let total = if dirty { 0xd50 } else { 0xd30 };
        let mut b = vec![0; total];

        // Header 0x000, behaviour 0x040, pools 0x050,
        // resource 0x0d0, voice 0x140, mix section 0x2b0.
        w32(&mut b, 0x00, magic);
        w32(&mut b, 0x04, 0x10);
        w32(&mut b, 0x08, 0x80);
        w32(&mut b, 0x0c, 0x170);
        w32(&mut b, 0x10, 0x70);
        w32(&mut b, 0x18, if dirty { 0x950 } else { 0x930 });
        w32(&mut b, 0x1c, 0x140);
        w32(&mut b, 0x20, 0x10);
        w32(&mut b, 0x3c, total as u32);
        w32(&mut b, 0x40, magic);

        w64(&mut b, 0x50, 0x1000);
        w64(&mut b, 0x58, 0x1000);
        w32(&mut b, 0x60, 4);

        f32_at(&mut b, 0xd4, 0.5);
        f32_at(&mut b, 0xd8, 0.25);
        b[0x134] = 1;

        // Voice at 0x140.
        w32(&mut b, 0x144, 0x1000_0000);
        b[0x149] = 1;
        b[0x14b] = 2;
        w32(&mut b, 0x14c, 48_000);
        w32(&mut b, 0x150, 7);
        w32(&mut b, 0x158, 1);
        f32_at(&mut b, 0x15c, 1.0);
        f32_at(&mut b, 0x160, 0.75);
        w32(&mut b, 0x17c, 1);
        w32(&mut b, 0x19c, u32::MAX);

        // First WaveBufferInternal at 0x1a0.
        // 32 PCM16 samples occupy exactly 64 bytes.
        w64(&mut b, 0x1a0, 0x1080);
        w64(&mut b, 0x1a8, 64);
        w32(&mut b, 0x1b0, 2);
        w32(&mut b, 0x1b4, 32);
        b[0x1b9] = 1;

        // Empty ring slots already sent to server.
        b[0x1f2] = 1;
        b[0x22a] = 1;
        b[0x262] = 1;

        // First active channel ID at 0x280 is zero.
        // Unused IDs need not be valid indices.
        w32(&mut b, 0x284, u32::MAX);

        let mix = if dirty {
            w32(&mut b, 0x2b0, 0x1234_5678);
            w32(&mut b, 0x2b4, 1);
            0x2d0
        } else {
            0x2b0
        };
        f32_at(&mut b, mix, 1.0);
        w32(&mut b, mix + 4, 48_000);
        w32(&mut b, mix + 8, 2);
        b[mix + 12] = 1;
        b[mix + 13] = 1;
        w32(&mut b, mix + 0x18, 0x2000_0000);
        w32(&mut b, mix + 0x924, 0x7fff_ffff);
        w32(&mut b, mix + 0x928, u32::MAX);

        let sink = if dirty { 0xc00 } else { 0xbe0 };
        b[sink] = 1;
        b[sink + 1] = 1;
        w32(&mut b, sink + 4, 0x3000_0000);
        b[sink + 0x20..sink + 0x29].copy_from_slice(b"DeviceOut");
        w32(&mut b, sink + 0x120, 2);
        b[sink + 0x125] = 1;
        b[sink + 0x12b] = 1;
        f32_at(&mut b, sink + 0x12c, 1.0);
        f32_at(&mut b, sink + 0x130, 0.5);
        w32(&mut b, total - 0x10, 0xf000_0000);
        b
    }

    fn pool_statuses() -> [PoolStatus; 4] {
        let mut p = [PoolStatus {
            transition: PoolTransition::NoChange,
        }; 4];
        p[0].transition = PoolTransition::Attached;
        p
    }

    #[test]
    fn adpcm_frame_sizes_and_revision_gated_contexts() {
        let bytes = SampleFormat::Adpcm;
        for (n, len) in [
            (0, 0),
            (1, 2),
            (2, 2),
            (3, 3),
            (13, 8),
            (14, 8),
            (15, 10),
            (28, 16),
            (480, 275),
        ] {
            assert_eq!(bytes.channel_bytes(n), len);
        }
        for rev in [1, 2, 8] {
            let mut b = packet(rev);
            b[0x14b] = 6;
            w64(&mut b, 0x188, 0x2000);
            w64(&mut b, 0x190, 32);
            w64(&mut b, 0x1c0, 0x3100);
            w64(&mut b, 0x1c8, 6);
            let decoded = parse(&b, limits(rev)).unwrap();
            let v = decoded.voices[0].as_ref().unwrap();
            assert_eq!(
                v.coefficients,
                Some(GuestRange {
                    address: 0x2000,
                    size: 32
                })
            );
            assert_eq!(v.waves[0].context.is_some(), rev >= 2);
        }
    }

    #[test]
    fn one_loop_endpoint_never_creates_a_mixed_range() {
        let mut b = packet(8);
        b[0x1b8] = 1;
        for (start, end) in [(12, 0), (0, 15)] {
            w32(&mut b, 0x1d0, start);
            w32(&mut b, 0x1d4, end);
            let u = parse(&b, limits(8)).unwrap();
            assert_eq!(
                u.voices[0].as_ref().unwrap().waves[0].effective_loop_range(),
                (2, 32)
            );
        }
    }

    #[test]
    fn full_mix_pcm16_and_device() {
        let b = packet(4);
        let update = parse(&b, limits(4)).unwrap();
        assert_eq!(update.header.total, 0xd30);
        assert_eq!(update.pools.len(), 4);
        assert_eq!(update.pools[0].state, PoolState::RequestAttach);
        assert_eq!(update.resources[0].mix[1], 0.25);
        let v = update.voices[0].as_ref().unwrap();
        assert_eq!(v.priority, 7);
        assert_eq!(v.volume, 0.75);
        assert_eq!(v.wave_count, 1);
        assert_eq!(v.waves[0].start_sample, 2);
        assert_eq!(v.waves[0].end_sample, 32);
        assert_eq!(v.waves[0].loop_count, -1);
        assert!(v.waves[0].end_of_stream);
        assert!(v.waves[3].sent_to_server);
        assert_eq!(v.channel_resource_ids[1], -1);
        assert!(update.pools[0].range.contains(v.waves[0].data));
        let Sink::Device(device) = &update.sinks[0] else {
            panic!("expected device");
        };
        assert_eq!(&device.name[..9], b"DeviceOut");
        assert_eq!(device.inputs[..2], [0, 1]);
        assert_eq!(device.downmix[1], 0.5);
        assert_eq!(update.performance_target_node_id, -268435456);
        assert_eq!(update.response_size().unwrap(), 0x170);
        update.validate_mix_state(None).unwrap();
    }

    #[test]
    fn dirty_mix_float_and_revision_gates() {
        let mut b = packet(8);
        b[0x14b] = 5;
        w32(&mut b, 0x1b4, 16);
        b[0x1b8] = 1;
        w32(&mut b, 0x1bc, 3);
        w32(&mut b, 0x1d0, 4);
        w32(&mut b, 0x1d4, 12);
        b[0x299] = 1;
        b[0x29c] = 3;
        b[0x29e] = 2;

        let u = parse(&b, limits(8)).unwrap();
        let v = u.voices[0].as_ref().unwrap();
        assert_eq!(v.format, SampleFormat::PcmFloat);
        assert_eq!(v.flush_count, 1);
        assert!(v.decoding.skip_pitch_and_src);
        assert!(v.decoding.reset_played_when_looping);
        assert_eq!(v.src_quality, SrcQuality::Low);
        assert_eq!(v.waves[0].effective_loop_range(), (4, 12));
        assert_eq!(v.waves[0].loop_count, 3);
        assert_eq!(u.header.mixes, 0x950);

        w32(&mut b, 0x1b4, 17);
        assert!(parse(&b, limits(8)).is_err());

        let mut old = packet(7);
        old[0x14b] = 5;
        assert!(parse(&old, limits(7)).is_err());

        let mut legacy = packet(4);
        legacy[0x299] = 0xff;
        legacy[0x29c] = 0xff;
        legacy[0x29e] = 0xff;
        let legacy = parse(&legacy, limits(4)).unwrap();
        let v = legacy.voices[0].as_ref().unwrap();
        assert_eq!(v.flush_count, 0);
        assert!(!v.decoding.skip_pitch_and_src);
        assert_eq!(v.src_quality, SrcQuality::Default);
    }

    #[test]
    fn dirty_zero_preserves_previous_mix() {
        let mut b = packet(8);
        // Remove only the 0x930-byte MixParameter.
        b.drain(0x2d0..0xc00);
        w32(&mut b, 0x18, 0x20);
        w32(&mut b, 0x2b4, 0);
        w32(&mut b, 0x3c, 0x420);
        let u = parse(&b, limits(8)).unwrap();
        assert_eq!(u.final_mix, MixUpdate::Unchanged);
        assert!(u.validate_mix_state(None).is_err());

        let original = parse(&packet(8), limits(8)).unwrap();
        let MixUpdate::Set(previous) = original.final_mix else {
            panic!("expected final mix");
        };
        u.validate_mix_state(Some(&previous)).unwrap();

        w32(&mut b, 0x2b4, 1);
        assert!(parse(&b, limits(8)).is_err());
    }

    #[test]
    fn response_offsets_and_counters() {
        let u = parse(&packet(8), limits(8)).unwrap();
        let pools = pool_statuses();
        let voices = [Some(VoiceStatus {
            played_samples: 0x1122_3344_5566_7788,
            consumed_wave_buffers: 0x1234_5678,
            dropped: true,
        })];
        let errors = [ErrorInfo {
            code: 0x123,
            extra: 0xfeed_beef,
        }];
        let response = Response {
            pools: &pools,
            voices: &voices,
            errors: &errors,
            elapsed_frames: Some(99),
        };
        let b = u.build_response(response).unwrap();
        assert_eq!(b.len(), 0x180);
        assert_eq!(&b[0..4], b"REV8");
        assert_eq!(&b[4..8], &[0xb0, 0, 0, 0]);
        assert_eq!(&b[8..12], &[0x40, 0, 0, 0]);
        assert_eq!(&b[0x0c..0x10], &[0x10, 0, 0, 0]);
        assert_eq!(&b[0x1c..0x20], &[0x20, 0, 0, 0]);
        assert_eq!(&b[0x28..0x2c], &[0x10, 0, 0, 0]);
        assert_eq!(&b[0x3c..0x40], &[0x80, 1, 0, 0]);
        assert_eq!(&b[0x40..0x44], &[5, 0, 0, 0]);
        assert_eq!(
            &b[0x80..0x88],
            &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(&b[0x88..0x8c], &[0x78, 0x56, 0x34, 0x12]);
        assert_eq!(b[0x8c], 1);
        assert!(b[0x90..0xc0].iter().all(|&n| n == 0));
        assert_eq!(&b[0xc0..0xc4], &[0x23, 1, 0, 0]);
        assert_eq!(&b[0xc8..0xcc], &[0xef, 0xbe, 0xed, 0xfe]);
        assert_eq!(&b[0x160..0x164], &[1, 0, 0, 0]);
        assert_eq!(&b[0x170..0x178], &99_u64.to_le_bytes());
    }

    #[test]
    fn response_is_transactional_and_revision_bound() {
        let u = parse(&packet(4), limits(4)).unwrap();
        let pools = pool_statuses();
        let voices = [Some(VoiceStatus {
            played_samples: 17,
            consumed_wave_buffers: 2,
            dropped: false,
        })];
        let mut response = Response {
            pools: &pools,
            voices: &voices,
            errors: &[],
            elapsed_frames: None,
        };
        let mut dst = [0xa5; 0x190];
        assert!(u.write_response(&mut dst[..0x16f], response).is_err());
        assert_eq!(dst, [0xa5; 0x190]);

        response.elapsed_frames = Some(1);
        assert!(u.write_response(&mut dst, response).is_err());
        assert_eq!(dst, [0xa5; 0x190]);

        response.elapsed_frames = None;
        let mut wrong = pools;
        wrong[0].transition = PoolTransition::Detached;
        response.pools = &wrong;
        assert!(u.write_response(&mut dst, response).is_err());
        assert_eq!(dst, [0xa5; 0x190]);

        response.pools = &pools;
        assert_eq!(u.write_response(&mut dst, response).unwrap(), 0x170);
        assert!(dst[0x170..].iter().all(|&n| n == 0));
        assert_eq!(&dst[0x28..0x2c], &[0; 4]);
    }

    #[test]
    fn new_and_unused_voice_records_are_cleared() {
        let mut b = packet(5);
        let pools = pool_statuses();
        let statuses = [None];
        let response = Response {
            pools: &pools,
            voices: &statuses,
            errors: &[],
            elapsed_frames: Some(0),
        };

        b[0x148] = 1;
        let u = parse(&b, limits(5)).unwrap();
        let out = u.build_response(response).unwrap();
        assert_eq!(&out[0x80..0x90], &[0; 16]);

        b[0x140..0x2b0].fill(0xff);
        b[0x149] = 0;
        let u = parse(&b, limits(5)).unwrap();
        assert!(u.voices[0].is_none());
        assert!(u.build_response(response).is_ok());
    }

    #[test]
    fn malformed_records_and_lengths() {
        let original = packet(8);
        for end in 0..original.len() {
            assert!(parse(&original[..end], limits(8)).is_err());
        }

        for (offset, value) in [
            (0x00, 0x3856_4553),
            (0x04, 0x11),
            (0x08, 0x60),
            (0x0c, 0x70),
            (0x10, 0x170),
            (0x14, 1),
            (0x18, 0x930),
            (0x1c, 0),
            (0x20, 0),
            (0x24, 1),
            (0x28, 16),
            (0x3c, u32::MAX),
            (0x40, 0x3756_4552),
            (0x48, 2),
            (0x60, 7),
            (0xd4, f32::NAN.to_bits()),
            (0x158, 7),
            (0x15c, f32::INFINITY.to_bits()),
            (0x17c, 5),
            (0x180, 4),
            (0x19c, 0),
            (0x1b4, 33),
            (0x280, 1),
            (0x2b4, 2),
            (0x2d8, 3),
            (0x2e4, 1),
            (0xd20, 7),
            (0xd2c, f32::NEG_INFINITY.to_bits()),
        ] {
            let mut b = original.clone();
            w32(&mut b, offset, value);
            assert!(parse(&b, limits(8)).is_err(), "offset {offset:#x}");
        }

        for (offset, value) in [
            (0x134, 2),
            (0x149, 2),
            (0x14a, 3),
            (0x14b, 6),
            (0x164, 2), // Enable is a Boolean. Both disabled and enabled filters are valid.
            (0x1ba, 2),
            (0x299, 5),
            (0x29c, 4),
            (0x29e, 3),
            (0xc00, 2),
            (0xd25, 2),
            (0xd2b, 2),
        ] {
            let mut b = original.clone();
            b[offset] = value;
            assert!(parse(&b, limits(8)).is_err(), "offset {offset:#x}");
        }

        let mut b = original.clone();
        w64(&mut b, 0x1a0, u64::MAX - 4);
        assert!(parse(&b, limits(8)).is_err());

        let mut b = original.clone();
        b.push(0);
        assert!(parse(&b, limits(8)).is_err());

        let mut huge = limits(8);
        huge.voices = u32::MAX;
        assert!(parse(&original, huge).is_err());
    }

    #[test]
    fn revision_magic_and_feature_boundaries() {
        for rev in 1..=13 {
            let u = parse(&packet(rev), limits(rev)).unwrap();
            assert_eq!(u.revision_number, rev);
            assert_eq!(
                u.response_size().unwrap(),
                if rev >= 5 { 0x180 } else { 0x170 }
            );
        }
        assert_eq!(limits(10).revision, 0x3a56_4552);
        assert_eq!(limits(13).revision, 0x3d56_4552);

        for rev in [0, 14] {
            assert!(parse(&packet(rev), limits(rev)).is_err());
        }

        let b = packet(8);
        let mut l = limits(8);
        l.effects = 1;
        assert!(parse(&b, l).is_err());
        l.effects = 0;
        l.submixes = 1;
        assert!(parse(&b, l).is_err());
    }
}
