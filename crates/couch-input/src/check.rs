//! A button check reads one connection without triggering lobby shortcuts.
//! It remembers even short presses between draws. The history stays in memory.
use crate::{Controller, ControllerFamily, Lobby, MENU, PadSample, VIEW};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Response {
    #[default]
    Waiting,
    Pressed,
    Seen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ButtonCheck {
    id: u64,
    down: u32,
    seen: u32,
    armed: bool,
}

impl ButtonCheck {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            down: 0,
            seen: 0,
            armed: false,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Observe each poll, even if a redraw is not due. An old connection
    /// must never be replaced by a new controller occupying the same seat.
    pub fn observe(&mut self, lobby: &Lobby, front: bool) -> Option<bool> {
        let pad = lobby.pad(self.id)?;
        if lobby.running() || pad.id() != self.id {
            return None;
        }
        let old = (self.down, self.seen, self.armed);
        let down = controls(pad.current);
        if !front {
            self.armed = false;
            self.down = 0;
        } else if self.armed {
            self.down = down;
            self.seen |= down;
        } else if down == 0 {
            self.armed = true;
        }
        Some(old != (self.down, self.seen, self.armed))
    }

    pub fn ready(&self) -> bool {
        self.armed
    }

    pub fn response(&self, index: usize) -> Response {
        if index >= 24 {
            return Response::Waiting;
        }
        let bit = 1 << index;
        if self.down & bit != 0 {
            Response::Pressed
        } else if self.seen & bit != 0 {
            Response::Seen
        } else {
            Response::Waiting
        }
    }
}

// Groups of four match the rows on the button page. Do not let the resting
// noise of an analog stick count as an intentional movement.
fn controls(sample: PadSample) -> u32 {
    let b = sample.buttons;
    let [lx, ly, rx, ry, lt, rt] = sample.axes;
    let mut signals = (b >> 1) & 15
        | (b >> 3) & 0x30
        | ((b >> 11) & 15) << 8
        | ((b >> 5) & 3) << 12
        | ((b & (VIEW | MENU)) >> 1);
    if lt >= 0.5 {
        signals |= 1 << 6;
    }
    if rt >= 0.5 {
        signals |= 1 << 7;
    }
    for (i, value) in [ly, -ly, -lx, lx, ry, -ry, -rx, rx].into_iter().enumerate() {
        if value >= 0.35 {
            signals |= 1 << (16 + i);
        }
    }
    signals
}

impl Controller {
    pub fn model(&self) -> &'static str {
        let name = self.name.to_ascii_lowercase();
        for (part, title) in [
            ("joy-con 2 pair", "Joy-Con 2 pair"),
            ("joy-con 2 (l)", "Left Joy-Con 2"),
            ("joy-con 2 (r)", "Right Joy-Con 2"),
            ("joy-con (l/r)", "Joy-Con pair"),
            ("joy-con (l)", "Left Joy-Con"),
            ("joy-con (r)", "Right Joy-Con"),
            ("joy-con", "Joy-Con"),
            ("dualsense edge", "DualSense Edge"),
            ("dualsense", "DualSense"),
            ("dualshock", "DualShock 4"),
            ("gamecube", "GameCube"),
            ("pro controller 2", "Switch 2 Pro"),
            ("pro controller", "Switch Pro"),
            ("xbox", "Xbox"),
        ] {
            if name.contains(part) {
                return title;
            }
        }
        self.family.display_name()
    }

    pub fn join_hint(&self) -> &'static str {
        match (self.start, self.leave) {
            (None, _) => {
                "For an original left Joy-Con, connect the right half too. Try a button when the pair appears."
            }
            (Some("−"), Some("Capture")) => {
                "Hold it sideways and tap an arrow to join. To use two halves together, hold L and R before joining."
            }
            (Some("+"), Some("Home")) => "Hold it sideways and press A to join.",
            _ if self.family == ControllerFamily::PlayStation => {
                "Press the cross button (✕) or another front button to join."
            }
            _ if self.family == ControllerFamily::Generic && self.leave != Some("Home") => {
                "Press a front button to join. Your controller may use different names."
            }
            _ => "Press A or another front button to join.",
        }
    }

    /// A blank entry means a control is absent or its printed name is
    /// unknown. Single original left Joy-Con reports vary across drivers.
    pub fn check_labels(&self) -> [&'static str; 24] {
        let faces = self.face_labels();
        let [lb, rb] = self.family.shoulders();
        let [lt, rt] = self.family.triggers();
        let mut labels = [
            faces[0],
            faces[1],
            faces[2],
            faces[3],
            lb,
            rb,
            lt,
            rt,
            "Pad ↑",
            "Pad ↓",
            "Pad ←",
            "Pad →",
            "Press left stick",
            "Press right stick",
            self.leave.unwrap_or(""),
            self.start.unwrap_or(""),
            "Left stick ↑",
            "Left stick ↓",
            "Left stick ←",
            "Left stick →",
            "Right stick ↑",
            "Right stick ↓",
            "Right stick ←",
            "Right stick →",
        ];
        if self.start.is_none() {
            labels[..4].copy_from_slice(&["Bottom", "Right", "Left", "Top"]);
        }
        if matches!(
            (self.start, self.leave),
            (Some("−"), Some("Capture")) | (Some("+"), Some("Home"))
        ) {
            labels[8..12].fill("");
            labels[12] = "Press stick";
            labels[13] = "";
            labels[16..20].copy_from_slice(&["Stick ↑", "Stick ↓", "Stick ←", "Stick →"]);
            labels[20..].fill("");
            if self.name.to_ascii_lowercase().contains("joy-con 2") {
                let [a, b] = if self.leave == Some("Home") {
                    ["R", "ZR"]
                } else {
                    ["L", "ZL"]
                };
                labels[4..8].copy_from_slice(&["SL", "SR", a, b]);
            } else {
                // The original right half exposes a directional pad as a stick.
                labels[4..8].copy_from_slice(&["Left top", "Right top", "", ""]);
                labels[12] = "";
            }
        }
        if self.start == Some("Start") && self.leave == Some("Home") {
            // Avoid claiming an Xbox trigger layout for GameCube.
            labels[4..8].copy_from_slice(&[
                "Left top",
                "Right top",
                "Left trigger",
                "Right trigger",
            ]);
            labels[12..14].fill("");
        }
        labels
    }
}
