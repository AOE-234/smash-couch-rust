//! Colors and sounds for the adapter. Nothing in this module plays audio or
//! sends commands to hardware.

const COLORS: [[f32; 3]; 8] = [
    [0.96, 0.24, 0.26],
    [0.20, 0.49, 0.98],
    [0.98, 0.77, 0.12],
    [0.20, 0.77, 0.40],
    [1.00, 0.56, 0.15],
    [0.12, 0.78, 0.87],
    [0.97, 0.41, 0.69],
    [0.61, 0.42, 0.97],
];

pub const fn player_color(slot: usize) -> [f32; 3] {
    COLORS[slot % COLORS.len()]
}

pub fn player_light(slot: usize) -> [f32; 3] {
    let rgb = player_color(slot);
    let peak = rgb.into_iter().fold(0.0_f32, f32::max);
    rgb.map(|v| v / peak)
}

/// GameController can show player numbers 1–4. Clear other numbers.
pub const fn player_index(slot: Option<usize>) -> i32 {
    match slot {
        Some(index) if index < 4 => index as i32,
        _ => -1,
    }
}

pub fn switch2_lights(slot: Option<usize>) -> u8 {
    slot.map_or(0, |index| [1, 3, 7, 15, 9, 5, 13, 6][index.min(7)])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LobbyTone {
    Join,
    Leave,
    Start,
}

impl LobbyTone {
    pub const SAMPLE_RATE: u32 = 44_100;

    /// A mono sound at 44.1 kHz with a six-millisecond attack and a short
    /// fade. Normalize the peak to 20% of full scale.
    pub fn samples(self) -> Vec<f32> {
        let rate = f64::from(Self::SAMPLE_RATE);
        let notes: &[(f64, f64, f64)] = match self {
            Self::Join => &[(783.99, 0., 0.11), (1174.66, 0.065, 0.17)],
            Self::Leave => &[(880., 0., 0.11), (587.33, 0.065, 0.17)],
            Self::Start => &[
                (523.25, 0., 0.12),
                (659.25, 0.07, 0.12),
                (783.99, 0.14, 0.12),
                (1046.50, 0.21, 0.26),
            ],
        };
        let seconds = notes
            .iter()
            .map(|(_, start, len)| start + len)
            .fold(0.0, f64::max);
        let mut samples = vec![0.0_f32; (seconds * rate).ceil() as usize];
        for &(hz, offset, seconds) in notes {
            let start = (offset * rate) as usize;
            let length = (seconds * rate) as usize;
            for (i, out) in samples[start..].iter_mut().take(length).enumerate() {
                let t = i as f64 / rate;
                let envelope = (t / 0.006).min(1.0)
                    * (-14.0 * t).exp()
                    * ((length - 1 - i) as f64 / (0.012 * rate)).min(1.0);
                let phase = std::f64::consts::TAU * hz * t;
                *out += ((phase.sin() + 0.16 * (phase * 2.0).sin()) * envelope) as f32;
            }
        }
        let peak = samples.iter().map(|v| v.abs()).fold(0.0_f32, f32::max);
        if peak > 0.0 {
            for value in &mut samples {
                *value = *value * 0.2 / peak;
            }
        }
        samples
    }
}
