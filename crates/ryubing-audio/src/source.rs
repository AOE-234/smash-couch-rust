use crate::{Error, Result, finite};
use std::ops::Range;

pub const MAX_CHANNELS: usize = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Context {
    pub pred_scale: u8,
    pub history0: i16,
    pub history1: i16,
}

#[derive(Clone, Copy, Debug)]
pub enum Source<'a> {
    Pcm16(&'a [i16], usize),
    Float(&'a [f32], usize),
    Adpcm {
        bytes: &'a [u8],
        coefficients: &'a [i16],
    },
}

pub fn pcm_float(sample: i16) -> f32 {
    f32::from(sample) / 32767.0
}

pub fn pcm16(sample: f32) -> Result<i16> {
    // Rust casts truncate toward zero and saturate at either limit.
    Ok((finite(sample)? * 32767.0) as i16)
}

pub fn adpcm_size(samples: usize) -> Result<usize> {
    let tail = samples % 14;
    (samples / 14)
        .checked_mul(8)
        .and_then(|n| n.checked_add(if tail == 0 { 0 } else { 1 + tail.div_ceil(2) }))
        .ok_or(Error::Overflow)
}

impl Source<'_> {
    fn check(self, channel: usize, end: usize) -> Result<usize> {
        let (len, channels) = match self {
            Self::Pcm16(data, n) => (data.len(), n),
            Self::Float(data, n) => (data.len(), n),
            Self::Adpcm {
                bytes,
                coefficients,
            } => {
                if channel != 0 {
                    return Err(Error::Channel);
                }
                if coefficients.is_empty() || coefficients.len() % 2 != 0 {
                    return Err(Error::Predictor);
                }
                if adpcm_size(end)? > bytes.len() {
                    return Err(Error::Short);
                }
                return Ok(1);
            }
        };
        if channels > MAX_CHANNELS || channel >= channels {
            return Err(Error::Channel);
        }
        if len % channels != 0 || end.checked_mul(channels).ok_or(Error::Overflow)? > len {
            return Err(Error::Short);
        }
        Ok(channels)
    }

    /// Decode exactly out.len() frames of one channel. For a partial frame,
    /// supply the predictor and histories immediately before start.
    pub fn decode(
        self,
        channel: usize,
        start: usize,
        ctx: &mut Context,
        out: &mut [i16],
    ) -> Result<()> {
        let end = start.checked_add(out.len()).ok_or(Error::Overflow)?;
        let stride = self.check(channel, end)?;
        let mut c = *ctx;
        for (pos, dst) in (start..end).zip(out) {
            // check() proved end * stride <= len and channel < stride.
            *dst = match self {
                Self::Pcm16(data, _) => data[pos * stride + channel],
                Self::Float(data, _) => pcm16(data[pos * stride + channel])?,
                Self::Adpcm {
                    bytes,
                    coefficients,
                } => {
                    let frame = (pos / 14) * 8;
                    let i = pos % 14;
                    if i == 0 {
                        c.pred_scale = bytes[frame];
                    }
                    let k = usize::from(c.pred_scale >> 4) * 2;
                    let pair = coefficients.get(k..k + 2).ok_or(Error::Predictor)?;
                    let packed = bytes[frame + 1 + i / 2];
                    let nibble = if i % 2 == 0 { packed >> 4 } else { packed & 15 };
                    let signed = i32::from(nibble ^ 8) - 8;
                    let residual = signed * (2048_i32 << (c.pred_scale & 15));
                    let p0 = i32::from(pair[0]) * i32::from(c.history0);
                    let p1 = i32::from(pair[1]) * i32::from(c.history1);
                    // The C# expression is int before the helper widens to long.
                    let sum = p0.wrapping_add(p1).wrapping_add(residual);
                    let sample = (i64::from(sum) + 1024) >> 11;
                    c.history1 = c.history0;
                    c.history0 = sample.clamp(-32768, 32767) as i16;
                    c.history0
                }
            };
        }
        *ctx = c;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Wave<'a> {
    pub source: Source<'a>,
    pub frames: Range<usize>,
    /// None repeats forever. Some(0) plays once.
    pub repeats: Option<u32>,
    /// Either endpoint zero selects the original range, as in DataSourceHelper.
    pub loop_frames: Option<Range<usize>>,
    pub context: Option<Context>,
    pub loop_context: Option<Context>,
    pub reset_on_loop: bool,
    pub end_of_stream: bool,
}

impl<'a> Wave<'a> {
    pub fn new(source: Source<'a>, frames: Range<usize>) -> Self {
        Self {
            source,
            frames,
            repeats: Some(0),
            loop_frames: None,
            context: None,
            loop_context: None,
            reset_on_loop: false,
            end_of_stream: false,
        }
    }

    fn repeat_range(&self) -> &Range<usize> {
        self.loop_frames
            .as_ref()
            .filter(|r| r.start != 0 && r.end != 0)
            .unwrap_or(&self.frames)
    }

    pub fn validate(&self, channel: usize) -> Result<()> {
        if self.frames.is_empty() {
            return Err(Error::Range);
        }
        self.source.check(channel, self.frames.end)?;
        if self.repeats != Some(0) {
            let r = self.repeat_range();
            if r.is_empty() {
                return Err(Error::Range);
            }
            self.source.check(channel, r.end)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    pub index: usize,
    pub offset: usize,
    pub loops: u64,
    pub consumed: u64,
    pub played: u64,
    pub context: Context,
}

impl Stream {
    /// Retain the playlist between calls. Exhaustion leaves the output suffix untouched.
    pub fn read(&mut self, waves: &[Wave<'_>], channel: usize, out: &mut [i16]) -> Result<usize> {
        if self.index > waves.len() || channel >= MAX_CHANNELS {
            return Err(Error::Range);
        }
        let mut s = *self;
        let mut done = 0;
        while done < out.len() {
            let Some(w) = waves.get(s.index) else { break };
            w.validate(channel)?;
            let mut range = &w.frames;
            let mut context = w.context;
            if s.loops != 0 {
                range = w.repeat_range();
                context = w.loop_context.or(context);
            }
            if s.offset == 0 {
                if let Some(c) = context {
                    s.context = c;
                }
            }
            let pos = range.start.checked_add(s.offset).ok_or(Error::Overflow)?;
            if pos >= range.end {
                return Err(Error::Range);
            }
            let count = (range.end - pos).min(out.len() - done);
            w.source
                .decode(channel, pos, &mut s.context, &mut out[done..done + count])?;
            done += count;
            s.played = s.played.checked_add(count as u64).ok_or(Error::Overflow)?;
            s.offset += count;
            if pos + count == range.end {
                s.offset = 0;
                if w.repeats != Some(0) && w.reset_on_loop {
                    s.played = 0;
                }
                if w.repeats.is_none_or(|limit| s.loops < u64::from(limit)) {
                    s.loops = s.loops.checked_add(1).ok_or(Error::Overflow)?;
                } else {
                    s.loops = 0;
                    s.index += 1;
                    s.consumed = s.consumed.checked_add(1).ok_or(Error::Overflow)?;
                    if w.end_of_stream {
                        s.played = 0;
                    }
                }
            }
        }
        *self = s;
        Ok(done)
    }
}
