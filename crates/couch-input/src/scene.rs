//! A snapshot for the lobby window. All indices start at zero. Display player
//! numbers as index + 1. A pair counts as one controller throughout this API.

use crate::{Lobby, PadLayout, SLOT_COUNT};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllerFamily {
    Xbox,
    PlayStation,
    Nintendo,
    Generic,
}

impl ControllerFamily {
    pub fn from_name(name: &str) -> Self {
        let name = name.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
        if name.contains("xbox") {
            Self::Xbox
        } else if has(&["dualsense", "dualshock", "playstation", "ps4", "ps5"]) {
            Self::PlayStation
        } else if has(&["pro controller", "joy-con", "nintendo", "switch"]) {
            Self::Nintendo
        } else {
            Self::Generic
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Xbox => "Xbox",
            Self::PlayStation => "PlayStation",
            Self::Nintendo => "Nintendo",
            Self::Generic => "Controller",
        }
    }

    pub const fn join_label(self) -> &'static str {
        if matches!(self, Self::PlayStation) {
            "✕"
        } else {
            "A"
        }
    }

    /// Printed labels in south, east, west, north order on a full controller.
    pub const fn face_labels(self) -> [&'static str; 4] {
        match self {
            Self::PlayStation => ["✕", "○", "□", "△"],
            Self::Nintendo => ["B", "A", "Y", "X"],
            _ => ["A", "B", "X", "Y"],
        }
    }

    pub const fn triggers(self) -> [&'static str; 2] {
        match self {
            Self::PlayStation => ["L2", "R2"],
            Self::Nintendo => ["ZL", "ZR"],
            _ => ["LT", "RT"],
        }
    }

    pub const fn shoulders(self) -> [&'static str; 2] {
        match self {
            Self::PlayStation => ["L1", "R1"],
            Self::Nintendo => ["L", "R"],
            _ => ["LB", "RB"],
        }
    }

    /// Start and Leave as printed on the pad. The original left Joy-Con's
    /// mapping has never been established, so suppress its two shortcut hints.
    pub fn shortcuts(self, name: &str) -> Option<(&'static str, &'static str)> {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "joy-con (l)" | "nintendo switch joy-con (l)" => None,
            "joy-con (r)" | "joy-con 2 (r)" => Some(("+", "Home")),
            "joy-con 2 (l)" => Some(("−", "Capture")),
            "gamecube controller" => Some(("Start", "Home")),
            _ => Some(match self {
                Self::Nintendo => ("+", "−"),
                Self::PlayStation if name.contains("dualshock") => ("Options", "Share"),
                Self::PlayStation => ("Options", "Create"),
                _ => ("Menu", "View"),
            }),
        }
    }
}

pub fn short_name(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    [
        ("xbox", "Xbox Controller"),
        ("dualsense edge", "DualSense Edge"),
        ("dualsense", "DualSense"),
        ("dualshock", "DualShock 4"),
        ("pro controller", "Switch Pro Controller"),
        ("joy-con", "Joy-Con"),
    ]
    .into_iter()
    .find_map(|(part, label)| lower.contains(part).then_some(label))
    .unwrap_or(name)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Controller {
    pub id: u64,
    pub name: String,
    pub family: ControllerFamily,
    pub active: bool,
    pub pressed_faces: [bool; 4],
    pub start: Option<&'static str>,
    pub leave: Option<&'static str>,
    pub battery: Option<f32>,
    pub charging: bool,
}

impl Controller {
    pub fn battery_symbol(&self) -> Option<&'static str> {
        Some(match self.battery? {
            _ if self.charging => "battery.100.bolt",
            value if value >= 0.88 => "battery.100",
            value if value >= 0.63 => "battery.75",
            value if value >= 0.38 => "battery.50",
            value if value >= 0.13 => "battery.25",
            _ => "battery.0",
        })
    }

    pub fn face_labels(&self) -> [&'static str; 4] {
        match (self.start, self.leave) {
            (Some("Start"), Some("Home")) => ["B", "A", "Y", "X"],
            (Some("+"), Some("Home")) => ["A", "X", "B", "Y"],
            (Some("−"), Some("Capture")) => ["←", "↓", "↑", "→"],
            _ => self.family.face_labels(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotPhase {
    Open,
    Releasing,
    Ready,
    Reserved,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlayerSlot {
    pub index: usize,
    pub label: String,
    pub phase: SlotPhase,
    pub controller: Option<Controller>,
    pub next_game_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LobbyStep {
    Connect,
    Join,
    Start,
    Playing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub slots: [PlayerSlot; SLOT_COUNT],
    pub visible_slots: usize,
    pub waiting: Vec<Controller>,
    pub connected_count: usize,
    pub joined_count: usize,
    pub running: bool,
    pub can_launch: bool,
    pub joins_open: bool,
    pub step: LobbyStep,
}

impl Scene {
    /// Use a joined controller's button names for the main prompt, or a
    /// waiting controller if nobody has joined yet.
    pub fn guide(&self) -> Option<&Controller> {
        self.slots
            .iter()
            .find_map(|slot| slot.controller.as_ref())
            .or(self.waiting.first())
    }
}

impl Lobby {
    pub fn scene(&self, now: Duration) -> Scene {
        let running = self.running();
        let describe = |pad: &crate::Pad| {
            let family = ControllerFamily::from_name(&pad.name);
            let buttons_name = if pad.layout == PadLayout::SidewaysRight {
                "Joy-Con (R)"
            } else {
                &pad.name
            };
            let shortcuts = family.shortcuts(buttons_name);
            Controller {
                id: pad.id(),
                name: pad.name.clone(),
                family,
                active: !running
                    && pad
                        .last_activity
                        .is_some_and(|at| now.saturating_sub(at) < Duration::from_millis(350)),
                pressed_faces: if running {
                    [false; 4]
                } else {
                    pad.current.pressed_faces()
                },
                start: shortcuts.map(|names| names.0),
                leave: shortcuts.map(|names| names.1),
                battery: pad.battery,
                charging: pad.charging,
            }
        };
        let waiting: Vec<_> = self
            .pads
            .iter()
            .filter(|pad| self.slot(pad.id()).is_none())
            .map(describe)
            .collect();
        let slots = std::array::from_fn(|index| {
            let seat = &self.slots[index];
            let controller = seat.connection.and_then(|id| self.pad(id)).map(describe);
            let phase = match (seat.connection, seat.ready, seat.reserved) {
                (Some(_), true, _) => SlotPhase::Ready,
                (Some(_), false, _) => SlotPhase::Releasing,
                (None, _, true) => SlotPhase::Reserved,
                (None, _, false) => SlotPhase::Open,
            };
            PlayerSlot {
                index,
                label: self.labels[index].clone(),
                phase,
                controller,
                next_game_only: running && index >= self.capacity && seat.connection.is_none(),
            }
        });
        let taken = self.slots.iter().filter(|slot| slot.reserved).count();
        let show_eight =
            self.slots[4..].iter().any(|slot| slot.reserved) || (taken >= 4 && !waiting.is_empty());
        let can_launch = self.can_launch();
        let step = if running {
            LobbyStep::Playing
        } else if can_launch {
            LobbyStep::Start
        } else if self.pads.is_empty() {
            LobbyStep::Connect
        } else {
            LobbyStep::Join
        };

        Scene {
            slots,
            visible_slots: if show_eight { 8 } else { 4 },
            waiting,
            connected_count: self.pads.len(),
            joined_count: self.joined_count(),
            running,
            can_launch,
            joins_open: !running || self.next_open_slot().is_some(),
            step,
        }
    }
}
