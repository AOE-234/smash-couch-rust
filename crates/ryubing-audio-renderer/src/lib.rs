#![forbid(unsafe_code)]
//! One automatic frame of the Ryubing voice, final mix and device path.
//!
//! Guest wave data is copied once on submission. An acknowledged clip stays
//! immutable until consumed or flushed. No guest pointer reaches the host
//! audio thread. A rejected update leaves existing voices and pools intact.

use ryubing_audio as dsp;
use ryubing_audio_config::{Config, TARGET_SAMPLE_COUNT, TARGET_SAMPLE_RATE};
pub use ryubing_audio_packet::GuestRange;
use ryubing_audio_packet::{
    self as packet, PlayState, PoolState, PoolTransition, SampleFormat, Sink, VoiceStatus,
};
use std::{collections::VecDeque, rc::Rc};

pub const FRAMES: usize = TARGET_SAMPLE_COUNT as usize;
pub const SAMPLES: usize = 2 * FRAMES;
pub type Block = [i16; SAMPLES];
const MAX_CHANNELS: u32 = 256;
const QUEUE_LIMIT: u64 = 16 * 1024 * 1024;
const PAGE: u64 = 4096;

pub trait Memory {
    fn readable(&self, range: GuestRange) -> bool;
    fn read(&mut self, address: u64, dst: &mut [u8]) -> bool;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Unsupported,
    Update,
    Memory,
    Output,
    Capacity,
    Audio,
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<packet::Error> for Error {
    fn from(err: packet::Error) -> Self {
        match err {
            packet::Error::Unsupported(_) => Self::Unsupported,
            packet::Error::InvalidAddress(_) => Self::Memory,
            _ => Self::Update,
        }
    }
}
impl From<dsp::Error> for Error {
    fn from(_: dsp::Error) -> Self {
        Self::Audio
    }
}

#[derive(Clone)]
enum Samples {
    Pcm(Rc<[i16]>),
    Float(Rc<[f32]>),
    Adpcm {
        bytes: Rc<[u8]>,
        coefficients: Rc<[i16]>,
        table: GuestRange,
        context: Option<dsp::Context>,
    },
}

#[derive(Clone)]
struct Clip {
    slot: usize,
    wire: packet::WaveBuffer,
    samples: Samples,
}

impl Clip {
    fn pinned_by(&self, pool: GuestRange) -> bool {
        pool.contains(self.wire.data)
            || self.wire.context.is_some_and(|r| pool.contains(r))
            || matches!(self.samples, Samples::Adpcm {table,..} if pool.contains(table))
    }
    fn adpcm(
        memory: &mut impl Memory,
        raw: Vec<u8>,
        w: packet::WaveBuffer,
        table: GuestRange,
    ) -> Result<Samples> {
        let mut packed = [0u8; 64];
        let used = table.size.min(packed.len() as u64) as usize;
        if !memory.read(table.address, &mut packed[..used]) {
            return Err(Error::Memory);
        }
        let coefficients: Rc<[i16]> = packed[..used]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let context = if let Some(r) = w.context {
            let mut history = [0u8; 6];
            if !memory.read(r.address, &mut history) {
                return Err(Error::Memory);
            }
            Some(dsp::Context {
                pred_scale: history[0],
                history0: i16::from_le_bytes([history[2], history[3]]),
                history1: i16::from_le_bytes([history[4], history[5]]),
            })
        } else {
            None
        };
        // Reject a missing coefficient pair when accepting the wave, so a
        // malformed last frame cannot interrupt sound midway through playback.
        let valid = |scale: u8| usize::from(scale >> 4) < coefficients.len() / 2;
        if context.is_some_and(|c| !valid(c.pred_scale)) {
            return Err(Error::Update);
        }
        for (start, end) in [
            (w.start_sample, w.end_sample),
            if w.looping {
                w.effective_loop_range()
            } else {
                (0, 0)
            },
        ] {
            let first = start.div_ceil(14) as usize * 8;
            let limit = dsp::adpcm_size(end as usize)?;
            if first < limit && raw[first..limit].iter().step_by(8).any(|&s| !valid(s)) {
                return Err(Error::Update);
            }
        }
        Ok(Samples::Adpcm {
            bytes: raw.into(),
            coefficients,
            table,
            context,
        })
    }
    fn read(
        memory: &mut impl Memory,
        slot: usize,
        w: packet::WaveBuffer,
        v: &packet::Voice,
    ) -> Result<Self> {
        if w.start_sample >= w.end_sample || w.data.size == 0 || w.data.size > QUEUE_LIMIT {
            return Err(Error::Update);
        }
        // Skip alignment padding and include the entire alternate loop.
        let end = if w.looping {
            w.end_sample.max(w.effective_loop_range().1)
        } else {
            w.end_sample
        };
        let bytes = v
            .format
            .channel_bytes(end)
            .checked_mul(u64::from(v.channel_count))
            .filter(|&n| n <= w.data.size)
            .ok_or(Error::Update)?;
        let mut raw = vec![0; bytes as usize];
        if !memory.read(w.data.address, &mut raw) {
            return Err(Error::Memory);
        }
        let samples = match v.format {
            SampleFormat::Adpcm => {
                Self::adpcm(memory, raw, w, v.coefficients.ok_or(Error::Update)?)?
            }
            SampleFormat::PcmInt16 => Samples::Pcm(
                raw.as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes)
                    .collect(),
            ),
            SampleFormat::PcmFloat => {
                let data: Rc<[f32]> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(f32::from_le_bytes)
                    .collect();
                if !data.iter().all(|v| v.is_finite()) {
                    return Err(Error::Update);
                }
                Samples::Float(data)
            }
        };
        Ok(Self {
            slot,
            wire: w,
            samples,
        })
    }
    fn wave(&self, v: &packet::Voice) -> dsp::Wave<'_> {
        let channels = v.channel_count as usize;
        let source = match &self.samples {
            Samples::Pcm(a) => dsp::Source::Pcm16(a, channels),
            Samples::Float(a) => dsp::Source::Float(a, channels),
            Samples::Adpcm {
                bytes,
                coefficients,
                ..
            } => dsp::Source::Adpcm {
                bytes,
                coefficients,
            },
        };
        let w = self.wire;
        let mut wave = dsp::Wave::new(source, w.start_sample as usize..w.end_sample as usize);
        if let Samples::Adpcm { context, .. } = &self.samples {
            // DataSourceHelper loads this history at offset zero on both
            // initial playback and wraparound. Otherwise history carries on.
            wave.context = *context;
        }
        wave.end_of_stream = w.end_of_stream;
        if w.looping {
            let (start, end) = w.effective_loop_range();
            wave.loop_frames = Some(start as usize..end as usize);
            wave.repeats = u32::try_from(w.loop_count).ok();
            wave.reset_on_loop = v.decoding.reset_played_when_looping;
        }
        wave
    }
}

#[derive(Clone, Default)]
struct Channel {
    state: dsp::State,
    previous_gain: f32,
    previous_send: [f32; 2],
    send: [f32; 2],
}

#[derive(Clone)]
struct Track {
    voice: packet::Voice,
    channels: Vec<Channel>,
    queue: VecDeque<Clip>,
}

impl Track {
    fn status(&self) -> VoiceStatus {
        let stream = self.channels[0].state.stream;
        VoiceStatus {
            played_samples: stream.played,
            consumed_wave_buffers: stream.consumed as u32,
            dropped: false,
        }
    }
    fn retire(&mut self, mixer: &mut dsp::Mixer) -> Result<()> {
        for ch in &mut self.channels {
            mixer.retire(&mut ch.state)?;
        }
        Ok(())
    }
    fn remove_first(&mut self, count: usize, stop: bool) -> Result<()> {
        if count > self.queue.len() {
            return Err(Error::Update);
        }
        self.queue.drain(..count);
        for ch in &mut self.channels {
            let consumed = ch.state.stream.consumed.wrapping_add(count as u64);
            let played = if stop { 0 } else { ch.state.stream.played };
            ch.state = dsp::State::default();
            ch.state.stream.played = played;
            ch.state.stream.consumed = consumed;
            ch.previous_gain = 0.;
            ch.previous_send = [0.; 2];
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Engine {
    config: Config,
    limits: packet::Limits,
    pools: Vec<Option<GuestRange>>,
    tracks: Vec<Option<Track>>,
    mixer: dsp::Mixer,
    mix: Option<packet::FinalMix>,
    output: Option<[usize; 2]>,
    elapsed: u64,
}

impl Engine {
    pub fn new(config: Config) -> Result<Self> {
        config
            .validate_automatic()
            .map_err(|_| Error::Unsupported)?;
        if config.sample_rate != TARGET_SAMPLE_RATE
            || config.sample_count != TARGET_SAMPLE_COUNT
            || config.voice_count > MAX_CHANNELS
            || config.sink_count != 1
            || !(1..=packet::MAX_MIX_BUFFERS as u32).contains(&config.mix_buffer_count)
            || config.sub_mix_buffer_count != 0
            || config.effect_count != 0
            || config.performance_metric_frames_count != 0
            || config.splitter_count != 0
            || config.splitter_destination_count != 0
            || config.external_context_size != 0
        {
            return Err(Error::Unsupported);
        }
        let limits = packet::Limits {
            revision: config.revision,
            voices: config.voice_count,
            sinks: config.sink_count,
            submixes: 0,
            effects: 0,
            mix_buffers: config.mix_buffer_count,
        };
        let count = config.voice_count as usize;
        Ok(Self {
            config,
            limits,
            pools: vec![None; 4 * count],
            tracks: vec![None; count],
            mixer: dsp::Mixer::default(),
            mix: None,
            output: None,
            elapsed: 0,
        })
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn elapsed_frames(&self) -> u64 {
        self.elapsed
    }

    /// Validate the complete frame and the size of the caller's reply first.
    /// Copying the current state only shares immutable sample allocations.
    pub fn update(
        &mut self,
        input: &[u8],
        capacity: usize,
        memory: &mut impl Memory,
    ) -> Result<Vec<u8>> {
        let update = packet::parse(input, self.limits)?;
        if update.response_size()? > capacity {
            return Err(Error::Output);
        }
        update.validate_mix_state(self.mix.as_ref())?;
        let mut next = self.clone();
        let bytes = next.apply(&update, memory)?;
        *self = next;
        Ok(bytes)
    }

    fn apply(&mut self, u: &packet::Update, memory: &mut impl Memory) -> Result<Vec<u8>> {
        let mut pools = Vec::with_capacity(self.pools.len());
        for (i, pool) in u.pools.iter().enumerate() {
            let mut transition = PoolTransition::NoChange;
            let r = pool.range;
            if matches!(
                pool.state,
                PoolState::RequestAttach | PoolState::RequestDetach
            ) {
                if r.address == 0
                    || r.size == 0
                    || !r.address.is_multiple_of(PAGE)
                    || !r.size.is_multiple_of(PAGE)
                {
                    return Err(Error::Memory);
                }
                if pool.state == PoolState::RequestAttach {
                    if !memory.readable(r) {
                        return Err(Error::Memory);
                    }
                    for (id, other) in self.pools.iter().enumerate() {
                        if let Some(other) = other
                            && ((id == i && r != *other)
                                || (id != i
                                    && other.address < r.address + r.size
                                    && r.address < other.address + other.size))
                        {
                            return Err(Error::Memory);
                        }
                    }
                    self.pools[i] = Some(r);
                    transition = PoolTransition::Attached;
                } else {
                    if self.pools[i] != Some(r) {
                        return Err(Error::Memory);
                    }
                    if self
                        .tracks
                        .iter()
                        .flatten()
                        .any(|t| t.queue.iter().any(|clip| clip.pinned_by(r)))
                    {
                        return Err(Error::Memory);
                    }
                    self.pools[i] = None;
                    transition = PoolTransition::Detached;
                }
            }
            pools.push(packet::PoolStatus { transition });
        }
        self.mix = match u.final_mix {
            packet::MixUpdate::Unchanged => self.mix,
            packet::MixUpdate::Disabled => None,
            packet::MixUpdate::Set(mix) => Some(mix),
        };
        self.output = match &u.sinks[0] {
            Sink::Invalid | Sink::UnusedDevice => None,
            Sink::Device(dev) if dev.input_count == 1 => Some([dev.inputs[0] as usize; 2]),
            Sink::Device(dev) if dev.input_count == 2 => {
                Some([dev.inputs[0] as usize, dev.inputs[1] as usize])
            }
            Sink::Device(_) => return Err(Error::Unsupported),
        };
        let mut allocated = vec![false; self.tracks.len()];
        let mut total = 0_u64;
        let mut statuses = Vec::with_capacity(self.tracks.len());
        for (i, incoming) in u.voices.iter().enumerate() {
            let mut old = self.tracks[i].take();
            let Some(v) = incoming else {
                if let Some(t) = &mut old {
                    t.retire(&mut self.mixer)?;
                }
                statuses.push(None);
                continue;
            };
            let count = v.channel_count as usize;
            if v.is_new {
                if let Some(t) = &mut old {
                    t.retire(&mut self.mixer)?;
                }
                old = None;
            }
            let mut track = match old {
                Some(t) => {
                    if t.channels.len() != count || t.voice.format != v.format || t.voice.id != v.id
                    {
                        return Err(Error::Update);
                    }
                    t
                }
                None => Track {
                    voice: v.clone(),
                    channels: vec![Channel::default(); count],
                    queue: VecDeque::new(),
                },
            };
            statuses.push((!v.is_new).then(|| track.status()));
            if v.pitch <= 0.
                || v.pitch > 8.
                || v.sample_rate > 192_000
                || (v.decoding.skip_pitch_and_src
                    && (v.sample_rate != TARGET_SAMPLE_RATE || v.pitch != 1.))
            {
                return Err(Error::Unsupported);
            }
            if v.play_state != PlayState::Start && track.voice.play_state == PlayState::Start {
                track.retire(&mut self.mixer)?;
            }
            for (j, ch) in track.channels.iter_mut().enumerate() {
                let id = v.channel_resource_ids[j] as usize;
                if std::mem::replace(&mut allocated[id], true) {
                    return Err(Error::Update);
                }
                let sends = &u.resources[id].mix;
                ch.send = match (v.mix_id, self.output) {
                    (Some(0), Some(indices)) => indices.map(|index| sends[index]),
                    _ => [0.; 2],
                };
                for k in 0..2 {
                    if v.filters[k].is_none() || track.voice.filters[k].is_none() {
                        ch.state.filters[k] = [0.; 4];
                    }
                }
            }
            // A source queued while already stopped must survive until its
            // first Start. Ryubing enters Stopping only on a transition.
            let stopping =
                v.play_state == PlayState::Stop && track.voice.play_state != PlayState::Stop;
            track.voice = v.clone();
            if v.flush_count > 0 {
                track.remove_first(v.flush_count.into(), false)?;
            }
            for clip in &track.queue {
                total += clip.wire.data.size;
            }
            if total > QUEUE_LIMIT {
                return Err(Error::Capacity);
            }
            for j in 0..v.wave_count as usize {
                let slot = (v.wave_index as usize + j) % packet::MAX_WAVES;
                let w = v.waves[slot];
                if w.sent_to_server {
                    continue;
                }
                if track.queue.len() >= 4
                    || track.queue.iter().any(|clip| clip.slot == slot)
                    || track.queue.back().is_some_and(|c| (c.slot + 1) % 4 != slot)
                {
                    return Err(Error::Update);
                }
                total = total.checked_add(w.data.size).ok_or(Error::Capacity)?;
                if total > QUEUE_LIMIT {
                    return Err(Error::Capacity);
                }
                for range in [Some(w.data), w.context, v.coefficients]
                    .into_iter()
                    .flatten()
                {
                    if range.size > QUEUE_LIMIT
                        || (!u.force_mapping
                            && !self.pools.iter().flatten().any(|pool| pool.contains(range)))
                        || !memory.readable(range)
                    {
                        return Err(Error::Memory);
                    }
                }
                track.queue.push_back(Clip::read(memory, slot, w, v)?);
            }
            if stopping {
                track.remove_first(track.queue.len(), true)?;
            }
            self.tracks[i] = Some(track);
        }
        let elapsed_frames = (u.revision_number >= 5).then_some(self.elapsed);
        Ok(u.build_response(packet::Response {
            pools: &pools,
            voices: &statuses,
            errors: &[],
            elapsed_frames,
        })?)
    }

    /// Render one 5 ms quantum. Both channels of a stereo voice advance
    /// together. Do not advance the guest stream when a conversion fails.
    pub fn render(&mut self) -> Result<Block> {
        let active: Vec<_> = self
            .tracks
            .iter()
            .flatten()
            .filter(|t| t.voice.play_state == PlayState::Start && !t.queue.is_empty())
            .collect();
        if active.is_empty() && self.mixer.tails == [0.0; 2] {
            self.elapsed = self.elapsed.wrapping_add(1);
            return Ok([0; SAMPLES]);
        }
        let waves: Vec<Vec<_>> = active
            .iter()
            .map(|t| t.queue.iter().map(|c| c.wave(&t.voice)).collect())
            .collect();
        let mut voices = Vec::with_capacity(self.tracks.len());
        for (t, w) in active.iter().zip(&waves) {
            let v = &t.voice;
            for (index, ch) in t.channels.iter().enumerate() {
                let mut voice = dsp::Voice::new(w, index, v.sample_rate);
                voice.state = ch.state;
                voice.pitch = v.pitch;
                voice.quality = (!v.decoding.skip_pitch_and_src).then_some(match v.src_quality {
                    packet::SrcQuality::Default => dsp::Quality::Default,
                    packet::SrcQuality::High => dsp::Quality::High,
                    packet::SrcQuality::Low => dsp::Quality::Low,
                });
                voice.gain = dsp::Ramp(ch.previous_gain, v.volume);
                voice.sends = std::array::from_fn(|k| dsp::Ramp(ch.previous_send[k], ch.send[k]));
                voice.filters = v.filters.map(|filter| filter.map(dsp::Biquad));
                voices.push(voice);
            }
        }
        let (mut left, mut right) = ([0_f32; FRAMES], [0_f32; FRAMES]);
        let mut mixer = self.mixer;
        mixer.render(TARGET_SAMPLE_RATE, &mut voices, &mut left, &mut right)?;
        let gain = self.mix.map_or(0., |m| m.volume);
        dsp::volume(&mut left, dsp::Ramp(gain, gain))?;
        dsp::volume(&mut right, dsp::Ramp(gain, gain))?;
        let mut block = [0_i16; SAMPLES];
        if self.output.is_some() {
            for (frame, (l, r)) in block
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(left.into_iter().zip(right))
            {
                *frame = [l as i16, r as i16];
            }
        }
        let states: Vec<_> = voices.into_iter().map(|v| v.state).collect();
        let mut at = 0;
        for t in &active {
            let channels = &states[at..at + t.channels.len()];
            let first = channels[0].stream;
            if first.index > t.queue.len() || channels.iter().any(|s| s.stream != first) {
                return Err(Error::Audio);
            }
            at += t.channels.len();
        }
        let mut states = states.into_iter();
        for t in self.tracks.iter_mut().flatten() {
            if t.voice.play_state != PlayState::Start || t.queue.is_empty() {
                continue;
            }
            let mut consumed = 0;
            for ch in &mut t.channels {
                ch.state = states.next().ok_or(Error::Audio)?;
                consumed = ch.state.stream.index;
                ch.state.stream.index = 0;
                ch.previous_gain = t.voice.volume;
                ch.previous_send = ch.send;
            }
            t.queue.drain(..consumed);
        }
        self.mixer = mixer;
        self.elapsed = self.elapsed.wrapping_add(1);
        Ok(block)
    }
}

#[cfg(test)]
mod tests;
