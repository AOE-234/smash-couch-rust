//! Translate controller names to physical positions. This is separate from any
//! preferences the player changes inside the game.

use crate::ControllerFamily;

pub const FACE_BUTTONS: u32 = 0b1_1110;
pub const DIRECTION_BUTTONS: u32 = 0b1111 << 11;
pub const VIEW: u32 = 1 << 15;
pub const MENU: u32 = 1 << 16;
pub const JOIN_BUTTONS: u32 = FACE_BUTTONS | MENU;
pub const AXIS_REST: f32 = 0.08;

/// Button names from GameController, before layout and trigger processing.
/// Bits 1–4 are A/B/X/Y, 5–6 are stick clicks, 7–8 are shoulders and
/// 15–16 are Options and Menu. Home and the direction pad are separate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadReading {
    pub named: u32,
    pub home: bool,
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
    pub direction_x: f32,
    pub direction_y: f32,
    /// Left stick X/Y, right stick X/Y, left and right trigger.
    pub axes: [f32; 6],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PadLayout {
    #[default]
    Positional,
    LabelOrdered,
    SidewaysRight,
}

impl PadLayout {
    /// Use the *unmapped* A glyph. Remapping A in System Settings must not
    /// silently change whether the pad uses positions or printed letters.
    pub fn for_controller(category: &str, name: &str, a_symbol: &str) -> Self {
        if ControllerFamily::from_name(name) != ControllerFamily::Nintendo
            || !a_symbol.starts_with("a.")
        {
            Self::Positional
        } else if category == "Nintendo Switch Joy-Con (R)" {
            Self::SidewaysRight
        } else {
            Self::LabelOrdered
        }
    }
}

/// Physical button positions and axes, in the order expected by SCINPUT2.
/// South, east, west and north are bits 1 through 4 respectively.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadSample {
    pub buttons: u32,
    pub axes: [f32; 6],
}

impl PadSample {
    pub const NEUTRAL: Self = Self {
        buttons: 0,
        axes: [0.0; 6],
    };

    pub fn from_reading(reading: PadReading, layout: PadLayout) -> Self {
        // An unknown driver bit would make the receiver discard all eight seats.
        let buttons = reading.named & 0x0001_fffe & !DIRECTION_BUTTONS;
        let mut axes = reading.axes;
        let buttons = if layout == PadLayout::SidewaysRight {
            let [x, y] = sideways_stick(reading.direction_x, reading.direction_y);
            axes[0] = x;
            axes[1] = y;
            // A becomes south, X east, B west, Y north.
            let moved = (buttons & (1 << 2)) << 1 | (buttons & (1 << 3)) >> 1;
            (buttons & !(0b11 << 2)) | moved | if reading.home { VIEW } else { 0 }
        } else {
            let faces = if layout == PadLayout::LabelOrdered {
                // Swap A with B and X with Y, leaving all other bits intact.
                (buttons & !FACE_BUTTONS) | ((buttons & 0b01010) << 1) | ((buttons & 0b10100) >> 1)
            } else {
                buttons
            };
            faces
                | u32::from(reading.up) << 11
                | u32::from(reading.down) << 12
                | u32::from(reading.left) << 13
                | u32::from(reading.right) << 14
        };

        // Never pass non-finite values from a driver to the receiver.
        for value in &mut axes[..4] {
            *value = if value.is_finite() {
                value.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        Self { buttons, axes }
    }

    pub fn is_neutral(self) -> bool {
        self.buttons == 0 && self.axes_at_rest()
    }

    pub fn axes_at_rest(self) -> bool {
        self.axes.iter().all(|value| value.abs() < AXIS_REST)
    }

    pub fn pressed_faces(self) -> [bool; 4] {
        std::array::from_fn(|index| self.buttons & (1 << (index + 1)) != 0)
    }

    pub fn join_pressed(self, previous: Self) -> bool {
        self.buttons & !previous.buttons & JOIN_BUTTONS != 0
    }

    pub(crate) fn pressed_alone(self, mask: u32, previous: Self) -> bool {
        self.buttons == mask && previous.buttons & mask == 0 && self.axes_at_rest()
    }

    pub(crate) fn activity_since(self, previous: Self) -> bool {
        self.buttons != previous.buttons
            || self
                .axes
                .iter()
                .zip(previous.axes)
                .any(|(a, b)| (a - b).abs() >= 0.12)
    }
}

fn sideways_stick(x: f32, y: f32) -> [f32; 2] {
    fn direction(value: f32) -> f32 {
        if !value.is_finite() || value.abs() <= 0.5 {
            0.0
        } else {
            value.signum()
        }
    }
    let (x, y) = (direction(x), direction(y));
    let reach = if x != 0.0 && y != 0.0 {
        std::f32::consts::FRAC_1_SQRT_2
    } else {
        1.0
    };
    [x * reach, y * reach]
}

/// Hysteresis for analog shields. A slight pull is enough to press. After a
/// partial release, the player must pull again rather than merely hover.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TriggerLatch {
    pressed: bool,
    peak: f32,
    trough: f32,
}

impl TriggerLatch {
    pub fn step(&mut self, raw: f32) -> bool {
        let value = if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.pressed {
            self.peak = self.peak.max(value);
            let drop = if self.peak > 0.5 { 0.08 } else { 0.20 };
            if value <= 0.10 || (value <= 0.5 && value <= self.peak - drop) {
                self.pressed = false;
                self.trough = value;
            }
        } else {
            self.trough = self.trough.min(value);
            if value >= 0.20_f32.max(self.trough + 0.15) {
                self.pressed = true;
                self.peak = value;
            }
        }
        self.pressed
    }

    pub fn pressed(&self) -> bool {
        self.pressed
    }
}

#[derive(Default)]
pub(crate) struct Triggers([TriggerLatch; 2]);

impl Triggers {
    pub fn apply(&mut self, mut sample: PadSample) -> PadSample {
        for (latch, value) in self.0.iter_mut().zip(&mut sample.axes[4..]) {
            *value = if latch.step(*value) { 1.0 } else { 0.0 };
        }
        sample
    }
}
