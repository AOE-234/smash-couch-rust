use crate::{Error, Result, tables::*};

pub const CAPACITY: usize = 0x3f00;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Low,
    Default,
    High,
}

impl Quality {
    pub(crate) fn history(self) -> usize {
        if self == Self::High { 8 } else { 4 }
    }

    fn curve(self, ratio: f32) -> &'static [i16] {
        match (self, ratio) {
            (Self::High, r) if r <= 1.0 => &HIGH1,
            (Self::High, r) if r > 1.333313 => &HIGH0,
            (Self::High, _) => &HIGH2,
            (_, r) if r <= 1.0 => &NORMAL1,
            (_, r) if r > 1.333313 => &NORMAL0,
            _ => &NORMAL2,
        }
    }
}

pub(crate) fn needed(q: Quality, ratio: f32, phase: f32, frames: usize) -> Result<usize> {
    if !(0.0..1.0).contains(&phase) || !ratio.is_finite() || ratio <= 0.0 {
        return Err(Error::Rate);
    }
    let n = (phase + ratio * frames as f32).trunc();
    if frames > CAPACITY || n > (CAPACITY - q.history()) as f32 {
        return Err(Error::Capacity);
    }
    Ok(n as usize)
}

/// Input starts with history. Returns the block advance for retaining history.
/// Follows ResamplerHelper's scalar evaluation order, including f32 phase.
pub fn resample(
    q: Quality,
    input: &[i16],
    ratio: f32,
    phase: &mut f32,
    output: &mut [f32],
) -> Result<usize> {
    let mut f = *phase;
    let advance = needed(q, ratio, f, output.len())?;
    let table = q.curve(ratio);
    let taps = q.history();
    let mut cursor = 0usize;
    for dst in output {
        let data = input.get(cursor..).ok_or(Error::Short)?;
        *dst = if q == Quality::Low {
            f32::from(*data.first().ok_or(Error::Short)?)
        } else {
            let samples = data.get(..taps).ok_or(Error::Short)?;
            let base = (f * 128.0) as usize * taps;
            let coeff = &table[base..base + taps];
            let product = |i: usize| f32::from(samples[i]) * (f32::from(coeff[i]) / 32768.0);
            let mut sum = product(0);
            for i in 1..taps {
                sum += product(i);
            }
            sum.round_ties_even()
        };
        f += ratio;
        cursor = cursor.checked_add(f as usize).ok_or(Error::Overflow)?;
        f -= f.trunc();
    }
    *phase = f;
    Ok(advance)
}
