#![forbid(unsafe_code)]
//! Slice-based scalar port of Ryubing's audio renderer DSP helpers.

mod dsp;
mod resample;
mod source;
mod tables;

pub use dsp::*;
pub use resample::{CAPACITY, Quality, resample};
pub use source::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Channel,
    Range,
    Short,
    Predictor,
    Overflow,
    NonFinite,
    Rate,
    Length,
    Capacity,
}

pub type Result<T> = std::result::Result<T, Error>;

fn finite(x: f32) -> Result<f32> {
    x.is_finite().then_some(x).ok_or(Error::NonFinite)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct State {
    pub stream: Stream,
    pub phase: f32,
    pub history: [i16; 8],
    pub filters: [[f32; 4]; 2],
    pub last: [f32; 2],
    pub starved: bool,
}

#[derive(Debug)]
pub struct Voice<'a> {
    pub waves: &'a [Wave<'a>],
    pub channel: usize,
    pub source_rate: u32,
    pub pitch: f32,
    /// None bypasses conversion and requires unity pitch and matching rates.
    pub quality: Option<Quality>,
    pub gain: Ramp,
    pub sends: [Ramp; 2],
    pub filters: [Option<Biquad>; 2],
    pub state: State,
}

impl<'a> Voice<'a> {
    pub fn new(waves: &'a [Wave<'a>], channel: usize, source_rate: u32) -> Self {
        Self {
            waves,
            channel,
            source_rate,
            pitch: 1.0,
            quality: None,
            gain: Ramp::UNITY,
            sends: [Ramp::UNITY; 2],
            filters: [None; 2],
            state: State::default(),
        }
    }

    fn process(
        &self,
        rate: u32,
        temp: &mut [i16],
        mono: &mut [f32],
        l: &mut [f32],
        r: &mut [f32],
    ) -> Result<State> {
        let mut s = self.state;
        if self.channel >= MAX_CHANNELS {
            return Err(Error::Channel);
        }
        let n = mono.len();
        if let Some(q) = self.quality {
            let ratio = self.source_rate as f32 / rate as f32 * self.pitch;
            let count = resample::needed(q, ratio, s.phase, n)?;
            let h = q.history();
            let data = &mut temp[..h + count];
            data[..h].copy_from_slice(&s.history[..h]);
            data[h..].fill(0);
            s.starved = s.stream.read(self.waves, self.channel, &mut data[h..])? < count;
            resample(q, data, ratio, &mut s.phase, mono)?;
            s.history[..h].copy_from_slice(&data[count..]);
        } else {
            if self.source_rate != rate || self.pitch != 1.0 {
                return Err(Error::Rate);
            }
            let decoded = s.stream.read(self.waves, self.channel, &mut temp[..n])?;
            s.starved = decoded < n;
            for (dst, &x) in mono.iter_mut().zip(&temp[..decoded]) {
                *dst = f32::from(x);
            }
            mono[decoded..].fill(0.0);
        }
        volume(mono, self.gain)?;
        for (filter, history) in self.filters.iter().zip(&mut s.filters) {
            if let Some(b) = filter {
                b.stage(history, mono)?;
            }
        }
        s.last = [mix(mono, l, self.sends[0])?, mix(mono, r, self.sends[1])?];
        Ok(s)
    }
}

fn scratch<T: Default + Clone>(n: usize) -> Result<Vec<T>> {
    let mut data = Vec::new();
    data.try_reserve_exact(n).map_err(|_| Error::Capacity)?;
    data.resize(n, T::default());
    Ok(data)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Mixer {
    pub tails: [f32; 2],
}

impl Mixer {
    /// Call once before removing a voice from the active list.
    pub fn retire(&mut self, state: &mut State) -> Result<()> {
        self.tails = [
            finite(self.tails[0] + state.last[0])?,
            finite(self.tails[1] + state.last[1])?,
        ];
        state.last = [0.0; 2];
        Ok(())
    }

    /// Replace two planar buffers. On error, no outputs or state are committed.
    pub fn render(
        &mut self,
        rate: u32,
        voices: &mut [Voice<'_>],
        left: &mut [f32],
        right: &mut [f32],
    ) -> Result<()> {
        if !matches!(rate, 32000 | 48000) {
            return Err(Error::Rate);
        }
        let n = left.len();
        if n != right.len() {
            return Err(Error::Length);
        }
        if n > CAPACITY {
            return Err(Error::Capacity);
        }
        if n == 0 {
            return Ok(());
        }
        let mut pending = scratch::<State>(voices.len())?;
        let mut l = scratch::<f32>(n)?;
        let mut r = scratch::<f32>(n)?;
        let mut mono = scratch::<f32>(n)?;
        let mut temp = scratch::<i16>(CAPACITY)?;
        for (voice, next) in voices.iter().zip(&mut pending) {
            *next = voice.process(rate, &mut temp, &mut mono, &mut l, &mut r)?;
        }
        let mut tails = self.tails;
        depop(&mut l, &mut tails[0], rate)?;
        depop(&mut r, &mut tails[1], rate)?;
        for (voice, next) in voices.iter_mut().zip(pending) {
            voice.state = next;
        }
        self.tails = tails;
        left.copy_from_slice(&l);
        right.copy_from_slice(&r);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
