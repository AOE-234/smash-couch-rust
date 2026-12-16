use crate::{Error, Result, finite};

#[derive(Clone, Copy, Debug)]
pub struct Ramp(pub f32, pub f32);

impl Ramp {
    pub const UNITY: Self = Self(1.0, 1.0);

    fn step(self, n: usize) -> Result<f32> {
        finite((self.1 - self.0) / n.max(1) as f32)
    }
}

pub fn volume(buffer: &mut [f32], gain: Ramp) -> Result<()> {
    let step = gain.step(buffer.len())?;
    let mut v = gain.0;
    for x in buffer {
        *x = finite(*x * v)?.round_ties_even();
        v += step;
    }
    Ok(())
}

/// Add a ramped contribution and return its last sample for DepopPrepare.
pub fn mix(input: &[f32], output: &mut [f32], gain: Ramp) -> Result<f32> {
    if input.len() != output.len() {
        return Err(Error::Length);
    }
    let step = gain.step(input.len())?;
    let mut v = gain.0;
    let mut last = 0.0;
    for (&x, dst) in input.iter().zip(output) {
        last = finite(x * v)?.round_ties_even();
        *dst = finite(*dst + last)?;
        v += step;
    }
    Ok(last)
}

/// Order is FL, FR, center, LFE, BL, BR. Gains are front, center, LFE, back.
pub fn downmix(
    input: [&[f32]; 6],
    gains: [f32; 4],
    left: &mut [f32],
    right: &mut [f32],
) -> Result<()> {
    if left.len() != right.len() || input.iter().any(|x| x.len() != left.len()) {
        return Err(Error::Length);
    }
    let [front, center, lfe, back] = gains;
    for (i, (l, r)) in left.iter_mut().zip(right).enumerate() {
        let side = |ch: usize| {
            finite(
                back * input[4 + ch][i]
                    + lfe * input[3][i]
                    + center * input[2][i]
                    + front * input[ch][i],
            )
        };
        *l = side(0)?.round_ties_even();
        *r = side(1)?.round_ties_even();
    }
    Ok(())
}

/// Signed Q14 [a0, a1, a2, b1, b2]. Feedback is added.
#[derive(Clone, Copy, Debug)]
pub struct Biquad(pub [i16; 5]);

impl Biquad {
    /// Single-filter helper, transposed form.
    pub fn filter(self, state: &mut [f32; 2], data: &mut [f32]) -> Result<()> {
        let [a0, a1, a2, b1, b2] = self.0.map(|v| f32::from(v) / 16384.0);
        let [mut s0, mut s1] = *state;
        for sample in data {
            let x = *sample;
            let y = finite(x * a0 + s0)?;
            s0 = finite(x * a1 + y * b1 + s1)?;
            s1 = finite(x * a2 + y * b2)?;
            *sample = y;
        }
        *state = [s0, s1];
        Ok(())
    }

    /// Cascade / filter-and-mix form. History is x1, x2, y1, y2.
    pub fn stage(self, state: &mut [f32; 4], data: &mut [f32]) -> Result<()> {
        let [a0, a1, a2, b1, b2] = self.0.map(|v| f32::from(v) / 16384.0);
        let mut s = *state;
        for sample in data {
            let x = *sample;
            let y = finite(x * a0 + s[0] * a1 + s[1] * a2 + s[2] * b1 + s[3] * b2)?;
            s = [x, s[0], y, s[2]];
            *sample = y;
        }
        *state = s;
        Ok(())
    }
}

pub fn depop(buffer: &mut [f32], tail: &mut f32, rate: u32) -> Result<()> {
    let decay = match rate {
        48000 => 0.962189,
        32000 => 0.943695,
        _ => return Err(Error::Rate),
    };
    let mut value = finite(*tail)?;
    if value != 0.0 {
        for dst in buffer {
            value = (value.abs() * decay).round_ties_even().copysign(value);
            *dst = finite(*dst + value)?;
        }
        *tail = value;
    }
    Ok(())
}
