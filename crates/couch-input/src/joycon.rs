//! Switch 2 Bluetooth Low Energy identifiers and report 0x05. Bluetooth
//! discovery and writes belong to the native adapter, not the lobby logic.

use crate::PadSample;
use std::time::Duration;

pub const SERVICE_UUID: &str = "ab7de9be-89fe-49ad-828f-118f09df7fd0";
pub const INPUT_UUID: &str = "ab7de9be-89fe-49ad-828f-118f09df7fd2";
pub const COMMAND_UUID: &str = "649d4ac9-8eb7-4e6c-af44-1ea54fe5f005";
pub const FIRST_REPORT_DEADLINE: Duration = Duration::from_millis(1500);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
pub const ENABLE_COMMANDS: [[u8; 12]; 2] = [
    [0x0c, 0x91, 1, 2, 0, 4, 0, 0, 0x37, 0, 0, 0],
    [0x0c, 0x91, 1, 4, 0, 4, 0, 0, 0x37, 0, 0, 0],
];
pub const BUZZ_COMMAND: [u8; 12] = [0x0a, 0x91, 1, 2, 0, 4, 0, 0, 3, 0, 0, 0];

pub const fn light_command(mask: u8) -> [u8; 16] {
    [9, 0x91, 1, 7, 0, 8, 0, 0, mask, 0, 0, 0, 0, 0, 0, 0]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum JoyCon2Kind {
    Right = 0x2066,
    Left = 0x2067,
    Pro = 0x2069,
    GameCube = 0x2073,
}

impl JoyCon2Kind {
    pub fn from_advertisement(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 9 || bytes[..2] != [0x53, 0x05] || bytes[5..7] != [0x7e, 0x05] {
            return None;
        }
        match u16::from_le_bytes([bytes[7], bytes[8]]) {
            0x2066 => Some(Self::Right),
            0x2067 => Some(Self::Left),
            0x2069 => Some(Self::Pro),
            0x2073 => Some(Self::GameCube),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Right => "Joy-Con 2 (R)",
            Self::Left => "Joy-Con 2 (L)",
            Self::Pro => "Pro Controller 2",
            Self::GameCube => "GameCube Controller",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoyCon2Report {
    pub counter: u32,
    pub buttons: u32,
    pub left: [u16; 2],
    pub right: [u16; 2],
}

impl JoyCon2Report {
    /// Decode the characteristic value, which does not include the report ID.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        fn stick(bytes: &[u8]) -> [u16; 2] {
            [
                u16::from(bytes[0]) | (u16::from(bytes[1] & 0xf) << 8),
                u16::from(bytes[1] >> 4) | (u16::from(bytes[2]) << 4),
            ]
        }
        let bytes = bytes.get(..16)?;
        Some(Self {
            counter: u32::from_le_bytes(bytes[..4].try_into().ok()?),
            buttons: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            left: stick(&bytes[10..13]),
            right: stick(&bytes[13..16]),
        })
    }
}

/// Learn a separate center and four travel limits per physical stick. Never
/// learn the center from the first observation if the stick is pushed far.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoyCon2Stick {
    center: Option<[f32; 2]>,
    reach: [f32; 4],
}

impl Default for JoyCon2Stick {
    fn default() -> Self {
        Self {
            center: None,
            reach: [1000.0; 4],
        }
    }
}

impl JoyCon2Stick {
    pub fn normalize(&mut self, raw: [u16; 2]) -> [f32; 2] {
        if self.center.is_none() && !raw.iter().all(|v| (1400..=2700).contains(v)) {
            return [0.0; 2];
        }
        let raw = raw.map(f32::from);
        let center = self.center.get_or_insert(raw);
        let scale = |i: usize, reach: &mut [f32; 4]| {
            let delta = raw[i] - center[i];
            let extent = &mut reach[i * 2 + usize::from(delta < 0.0)];
            *extent = extent.max(delta.abs());
            delta / *extent
        };
        let x = scale(0, &mut self.reach);
        let y = scale(1, &mut self.reach);
        if (x * x + y * y).sqrt() < 0.06 {
            [0.0; 2]
        } else {
            [x, y]
        }
    }
}

/// Bit offsets in report 0x05. The report's other bits are ignored.
mod bit {
    pub const Y: u8 = 0;
    pub const X: u8 = 1;
    pub const B: u8 = 2;
    pub const A: u8 = 3;
    pub const SR_R: u8 = 4;
    pub const SL_R: u8 = 5;
    pub const R: u8 = 6;
    pub const ZR: u8 = 7;
    pub const MINUS: u8 = 8;
    pub const PLUS: u8 = 9;
    pub const STICK_R: u8 = 10;
    pub const STICK_L: u8 = 11;
    pub const HOME: u8 = 12;
    pub const CAPTURE: u8 = 13;
    pub const DOWN: u8 = 16;
    pub const UP: u8 = 17;
    pub const RIGHT: u8 = 18;
    pub const LEFT: u8 = 19;
    pub const SR_L: u8 = 20;
    pub const SL_L: u8 = 21;
    pub const L: u8 = 22;
    pub const ZL: u8 = 23;
}
use bit::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Grip {
    Upright,
    SidewaysLeft,
    SidewaysRight,
}

impl Grip {
    pub const fn single(kind: JoyCon2Kind) -> Self {
        match kind {
            JoyCon2Kind::Right => Self::SidewaysRight,
            JoyCon2Kind::Left => Self::SidewaysLeft,
            JoyCon2Kind::Pro | JoyCon2Kind::GameCube => Self::Upright,
        }
    }

    pub fn sample(self, buttons: u32, left: [f32; 2], right: [f32; 2]) -> PadSample {
        let pressed = |index| (buttons >> index) & 1u32;
        let map = |table: &[(u8, u8)]| {
            table
                .iter()
                .fold(0, |bits, &(src, dest)| bits | pressed(src) << dest)
        };
        let [lx, ly] = left;
        let [rx, ry] = right;

        match self {
            Self::Upright => PadSample {
                buttons: map(&[
                    (B, 1),
                    (A, 2),
                    (Y, 3),
                    (X, 4),
                    (STICK_L, 5),
                    (STICK_R, 6),
                    (L, 7),
                    (R, 8),
                    (UP, 11),
                    (DOWN, 12),
                    (LEFT, 13),
                    (RIGHT, 14),
                    (MINUS, 15),
                    (PLUS, 16),
                ]),
                axes: [lx, ly, rx, ry, pressed(ZL) as f32, pressed(ZR) as f32],
            },
            Self::SidewaysLeft => PadSample {
                buttons: map(&[
                    (LEFT, 1),
                    (DOWN, 2),
                    (UP, 3),
                    (RIGHT, 4),
                    (STICK_L, 5),
                    (SL_L, 7),
                    (SR_L, 8),
                    (CAPTURE, 15),
                    (MINUS, 16),
                ]),
                axes: [-ly, lx, 0.0, 0.0, pressed(L) as f32, pressed(ZL) as f32],
            },
            Self::SidewaysRight => PadSample {
                buttons: map(&[
                    (A, 1),
                    (X, 2),
                    (B, 3),
                    (Y, 4),
                    (STICK_R, 5),
                    (SL_R, 7),
                    (SR_R, 8),
                    (HOME, 15),
                    (PLUS, 16),
                ]),
                axes: [ry, -rx, 0.0, 0.0, pressed(R) as f32, pressed(ZR) as f32],
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Part {
    pub kind: JoyCon2Kind,
    latest: JoyCon2Report,
    calibration: [JoyCon2Stick; 2],
    sticks: [[f32; 2]; 2],
}

impl Part {
    pub fn new(kind: JoyCon2Kind, report: JoyCon2Report) -> Self {
        let mut part = Self {
            kind,
            latest: report,
            calibration: [JoyCon2Stick::default(); 2],
            sticks: [[0.0; 2]; 2],
        };
        part.update(report);
        part
    }

    pub fn update(&mut self, report: JoyCon2Report) {
        self.latest = report;
        if self.kind != JoyCon2Kind::Right {
            self.sticks[0] = self.calibration[0].normalize(report.left);
        }
        if self.kind != JoyCon2Kind::Left {
            self.sticks[1] = self.calibration[1].normalize(report.right);
        }
    }

    pub(crate) fn silence(&mut self) {
        self.latest.buttons = 0;
        self.latest.left = [2048; 2];
        self.latest.right = [2048; 2];
        self.sticks = [[0.; 2]; 2];
    }
    pub fn reattach(self) -> Self {
        Self::new(self.kind, self.latest)
    }

    pub fn wants_pair(&self, kind: JoyCon2Kind) -> bool {
        self.kind == kind
            && match kind {
                JoyCon2Kind::Left => self.latest.buttons & (1 << L) != 0,
                JoyCon2Kind::Right => self.latest.buttons & (1 << R) != 0,
                _ => false,
            }
    }

    pub fn sample(&self, right: Option<&Part>) -> PadSample {
        if let Some(right) = right {
            return Grip::Upright.sample(
                self.latest.buttons | right.latest.buttons,
                self.sticks[0],
                right.sticks[1],
            );
        }
        let mut sample =
            Grip::single(self.kind).sample(self.latest.buttons, self.sticks[0], self.sticks[1]);
        if self.kind == JoyCon2Kind::GameCube && self.latest.buttons & (1 << HOME) != 0 {
            sample.buttons |= crate::VIEW;
        }
        sample
    }
}
