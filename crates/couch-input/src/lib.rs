//! Pure controller and lobby rules for Smash Couch. No threads, hardware,
//! timers, sockets or files. Provide a stable ID per connection, feed each
//! reading, then call [Lobby::tick] with a monotonic clock. Use the same time
//! base throughout, including [Lobby::begin_session] and [Lobby::end_session].
//! The packet capture clock has separate units as specified in [Lobby::packet].

#![forbid(unsafe_code)]

mod check;
mod feedback;
pub mod joycon;
mod pad;
pub mod sampling;
mod scene;
mod slot;

pub use check::{ButtonCheck, Response};
pub use feedback::{LobbyTone, player_color, player_index, player_light, switch2_lights};
pub use joycon::{JoyCon2Kind, JoyCon2Report, JoyCon2Stick};
pub use pad::{
    AXIS_REST, DIRECTION_BUTTONS, FACE_BUTTONS, JOIN_BUTTONS, MENU, PadLayout, PadReading,
    PadSample, TriggerLatch, VIEW,
};
pub use scene::{
    Controller, ControllerFamily, LobbyStep, PlayerSlot, Scene, SlotPhase, short_name,
};
pub use slot::{PACKET_BYTES, PACKET_HEADER_BYTES, SLOT_BYTES, SLOT_COUNT, Slot};

use joycon::Part;
use pad::Triggers;
use std::time::Duration;

pub const JOIN_SETTLE: Duration = Duration::from_secs(1);
pub const EXIT_SETTLE: Duration = Duration::from_millis(1500);
pub const RETURN_GRACE: Duration = Duration::from_secs(5);
pub const RETURN_HOLD: Duration = Duration::from_secs(2);
pub const FAST_POLL: Duration = Duration::from_millis(4);
pub const IDLE_POLL: Duration = Duration::from_millis(100);

/// A decision, never a side effect. Let the adapter handle player lights,
/// messages and requests to start or leave a game.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Joined {
        slot: usize,
        id: u64,
        reclaimed: bool,
    },
    Left {
        slot: usize,
        id: u64,
    },
    Paired {
        left: u64,
        right: u64,
    },
    Start,
    Return,
    TooSoon,
    Full,
}

// A logical pad may be a pair. Its ID is always the first physical ID.
// Order in Lobby.pads is connection order, including after merging and
// splitting. The same order breaks ties when several pads join at once.
struct Pad {
    ids: Vec<u64>,
    name: String,
    layout: PadLayout,
    parts: Option<(Part, Option<Part>)>,
    raw: PadSample,
    current: PadSample,
    previous: Option<PadSample>,
    triggers: Triggers,
    battery: Option<f32>,
    charging: bool,
    last_activity: Option<Duration>,
    hold_since: Option<Duration>,
    release_before_pair: bool,
}

impl Pad {
    fn new(id: u64, name: &str, layout: PadLayout, raw: PadSample) -> Self {
        let mut triggers = Triggers::default();
        let current = triggers.apply(raw);
        Self {
            ids: vec![id],
            name: if name.trim().is_empty() {
                "Game controller"
            } else {
                name
            }
            .to_owned(),
            layout,
            parts: None,
            raw,
            current,
            previous: Some(current),
            triggers,
            battery: None,
            charging: false,
            last_activity: None,
            hold_since: None,
            release_before_pair: false,
        }
    }

    fn switch2(id: u64, first: Part, other: Option<(u64, Part)>) -> Self {
        let right = other.map(|(_, part)| part);
        let name = if right.is_some() {
            "Joy-Con 2 pair"
        } else {
            first.kind.name()
        };
        let mut pad = Self::new(
            id,
            name,
            PadLayout::Positional,
            first.sample(right.as_ref()),
        );
        if let Some((id, _)) = other {
            pad.ids.push(id);
        }
        pad.parts = Some((first, right));
        pad
    }

    fn id(&self) -> u64 {
        self.ids[0]
    }

    fn feed(&mut self, raw: PadSample) {
        self.raw = raw;
        self.current = self.triggers.apply(raw);
    }

    fn release(&mut self) {
        self.triggers = Triggers::default();
        self.current = self.triggers.apply(self.raw);
        self.previous = None;
        self.hold_since = None;
    }
}

pub struct Lobby {
    pads: Vec<Pad>,
    slots: [Slot; SLOT_COUNT],
    labels: [String; SLOT_COUNT],
    capacity: usize,
    last_join: Option<Duration>,
    running_since: Option<Duration>,
    resume_shortcuts_at: Duration,
    actions_were_allowed: bool,
    return_fired: bool,
    stopping: bool,
}

impl Default for Lobby {
    fn default() -> Self {
        Self {
            pads: Vec::new(),
            slots: [Slot::default(); SLOT_COUNT],
            labels: std::array::from_fn(|i| format!("Controller {}", i + 1)),
            capacity: SLOT_COUNT,
            last_join: None,
            running_since: None,
            resume_shortcuts_at: Duration::ZERO,
            actions_were_allowed: true,
            return_fired: false,
            stopping: false,
        }
    }
}

impl Lobby {
    fn pad(&self, id: u64) -> Option<&Pad> {
        self.pads.iter().find(|pad| pad.id() == id)
    }

    fn pad_mut(&mut self, id: u64) -> Option<&mut Pad> {
        self.pads.iter_mut().find(|pad| pad.id() == id)
    }

    pub fn slots(&self) -> &[Slot; SLOT_COUNT] {
        &self.slots
    }

    /// Seat assigned to a logical controller ID, including an unready seat.
    pub fn slot(&self, id: u64) -> Option<usize> {
        self.slots
            .iter()
            .position(|seat| seat.connection == Some(id))
    }

    /// Physical connection IDs. When a pair is joined, light both halves.
    pub fn parts(&self, id: u64) -> &[u64] {
        self.pads
            .iter()
            .find(|pad| pad.ids.contains(&id))
            .map_or(&[], |pad| &pad.ids)
    }

    pub fn labels(&self) -> &[String; SLOT_COUNT] {
        &self.labels
    }

    /// Use one short line per card. Store a clean, trimmed string so the same
    /// text can safely be reused in the player's profile and the UI.
    pub fn set_label(&mut self, slot: usize, text: &str) -> bool {
        let text = text.trim();
        if self.running()
            || slot >= SLOT_COUNT
            || text.is_empty()
            || text.chars().count() > 48
            || text.chars().any(char::is_control)
        {
            return false;
        }
        self.labels[slot] = text.to_owned();
        true
    }

    pub fn set_battery(&mut self, id: u64, level: Option<f32>, charging: bool) {
        if let Some(pad) = self.pad_mut(id) {
            pad.battery = level.filter(|v| v.is_finite()).map(|v| v.clamp(0., 1.));
            pad.charging = charging && pad.battery.is_some();
        }
    }

    /// Register one GameController device. Held buttons on arrival do not
    /// count as a join. Returns false on a duplicate ID.
    pub fn connect(
        &mut self,
        id: u64,
        name: &str,
        category: &str,
        a_symbol: &str,
        initial: PadReading,
    ) -> bool {
        if !self.parts(id).is_empty() {
            return false;
        }
        let layout = PadLayout::for_controller(category, name, a_symbol);
        // The product category distinguishes a pair from a single left half
        // even if macOS gives them the same friendly vendor name.
        let name = match category {
            "Nintendo Switch Joy-Con (L)" => "Joy-Con (L)",
            "Nintendo Switch Joy-Con (L/R)" => "Joy-Con (L/R)",
            "Nintendo Switch Joy-Con (R)" if layout == PadLayout::SidewaysRight => "Joy-Con (R)",
            _ => name,
        };
        self.pads.push(Pad::new(
            id,
            name,
            layout,
            PadSample::from_reading(initial, layout),
        ));
        true
    }

    /// Apply a GameController reading. A late callback after a disconnect
    /// cannot change a seat. Use switch2_report for Bluetooth LE devices.
    pub fn read(&mut self, id: u64, reading: PadReading) -> bool {
        let Some(pad) = self.pad_mut(id).filter(|pad| pad.parts.is_none()) else {
            return false;
        };
        pad.feed(PadSample::from_reading(reading, pad.layout));
        true
    }

    /// Timeout one physical controller. The other half of a pair stays live.
    pub fn silence_switch2_part(&mut self, id: u64) {
        let Some(pad) = self.pads.iter_mut().find(|p| p.ids.contains(&id)) else {
            return;
        };
        let left = pad.id() == id;
        let Some((first, second)) = &mut pad.parts else {
            return;
        };
        if left {
            first.silence()
        } else if let Some(part) = second.as_mut() {
            part.silence()
        }
        let state = first.sample(second.as_ref());
        pad.feed(state);
        pad.hold_since = None;
    }

    /// Use when a different app is active. No held button or shortcut
    /// crosses a focus change. Return to live input only after release.
    pub fn pause_for_focus(&mut self) {
        self.reset_chord();
        self.actions_were_allowed = false;
        for seat in &mut self.slots {
            if seat.connection.is_some() {
                seat.update(PadSample::NEUTRAL, true);
            }
        }
    }

    /// The first well-formed report adds this connection to the lobby. An
    /// adapter must discard late notifications from a disconnected device.
    pub fn switch2_report(&mut self, id: u64, kind: JoyCon2Kind, bytes: &[u8]) -> bool {
        let Some(report) = JoyCon2Report::decode(bytes) else {
            return false;
        };
        let Some(pad) = self.pads.iter_mut().find(|pad| pad.ids.contains(&id)) else {
            self.pads
                .push(Pad::switch2(id, Part::new(kind, report), None));
            return true;
        };
        let is_first = pad.id() == id;
        let Some((first, second)) = &mut pad.parts else {
            return false;
        };
        let part = if is_first {
            &mut *first
        } else if let Some(second) = second {
            second
        } else {
            return false;
        };
        if part.kind != kind {
            return false;
        }
        part.update(report);
        let raw = first.sample(second.as_ref());
        pad.feed(raw);
        true
    }

    /// Remove one physical controller, making its old seat neutral immediately.
    /// A disconnected pair leaves one single waiting and the old seat held.
    /// Returns the index of a reserved seat, if any.
    pub fn disconnect(&mut self, id: u64) -> Option<usize> {
        let index = self.pads.iter().position(|pad| pad.ids.contains(&id))?;
        let pad = self.pads.remove(index);
        let slot = self.slot(pad.id());
        if let Some(index) = slot {
            self.slots[index].disconnect();
        }
        if let Some((left, Some(right))) = pad.parts {
            let (remaining, part) = if id == pad.id() {
                (pad.ids[1], right)
            } else {
                (pad.id(), left)
            };
            self.pads
                .push(Pad::switch2(remaining, part.reattach(), None));
        }
        slot
    }

    /// Free a joined or reserved seat in the lobby. Returns the controller
    /// whose player indicator should be cleared, if one is still connected.
    pub fn remove_player(&mut self, slot: usize) -> Option<u64> {
        if self.running() {
            return None;
        }
        let id = std::mem::take(self.slots.get_mut(slot)?).connection?;
        if let Some(pad) = self.pad_mut(id) {
            pad.release();
        }
        Some(id)
    }

    pub fn connected_count(&self) -> usize {
        self.pads.len()
    }

    pub fn joined_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.connection.is_some())
            .count()
    }

    pub fn can_launch(&self) -> bool {
        !self.running()
            && self.slots[..self.capacity]
                .iter()
                .any(|slot| slot.connection.is_some())
    }

    /// All eight profiles are prepared at launch to allow late joins.
    pub fn profile_count(&self) -> usize {
        self.capacity
    }

    /// Smallest profile count that still includes every occupied and held
    /// spot. Use only for a receiver that cannot open all eight profiles.
    pub fn minimum_profile_count(&self) -> usize {
        self.slots
            .iter()
            .rposition(|slot| slot.reserved)
            .map_or(1, |i| i + 1)
    }

    pub fn running(&self) -> bool {
        self.running_since.is_some()
    }

    pub fn poll_interval(&self, lobby_front: bool) -> Duration {
        if !self.pads.is_empty() && (lobby_front || self.running()) {
            FAST_POLL
        } else {
            IDLE_POLL
        }
    }

    /// Prefer a held spot over any free one. Remaining players never move.
    pub fn next_open_slot(&self) -> Option<usize> {
        let seats = &self.slots[..self.capacity];
        seats
            .iter()
            .position(|slot| slot.reserved && slot.connection.is_none())
            .or_else(|| seats.iter().position(|slot| slot.connection.is_none()))
    }

    fn reset_chord(&mut self) {
        self.return_fired = false;
        for pad in &mut self.pads {
            pad.hold_since = None;
        }
    }

    pub fn begin_session(&mut self, now: Duration, profiles: usize) {
        self.capacity = profiles.clamp(1, SLOT_COUNT);
        self.running_since = Some(now);
        self.stopping = false;
        self.reset_chord();
        for seat in &mut self.slots {
            seat.withhold_held_buttons();
        }
    }

    /// Neutralize input immediately and keep it neutral until the child exits.
    pub fn suspend(&mut self) {
        self.stopping = true;
        for seat in &mut self.slots {
            seat.update(PadSample::NEUTRAL, true);
        }
    }

    pub fn end_session(&mut self, now: Duration) {
        self.running_since = None;
        self.capacity = SLOT_COUNT;
        self.stopping = false;
        self.resume_shortcuts_at = now.saturating_add(EXIT_SETTLE);
        self.reset_chord();
        for seat in &mut self.slots {
            seat.withhold_held_buttons();
        }
    }

    fn pair_waiting(&mut self) -> Option<Action> {
        let holding = |kind| {
            self.pads.iter().find_map(|pad| {
                let (part, None) = pad.parts? else {
                    return None;
                };
                (!pad.release_before_pair && part.wants_pair(kind) && self.slot(pad.id()).is_none())
                    .then_some((pad.id(), part))
            })
        };
        let (left, first) = holding(JoyCon2Kind::Left)?;
        let (right, second) = holding(JoyCon2Kind::Right)?;
        self.pads
            .retain(|pad| pad.id() != left && pad.id() != right);
        self.pads.push(Pad::switch2(
            left,
            first.reattach(),
            Some((right, second.reattach())),
        ));
        Some(Action::Paired { left, right })
    }

    fn join(&mut self, id: u64, now: Duration) -> Action {
        let Some(slot) = self.next_open_slot() else {
            return Action::Full;
        };
        let reclaimed = self.slots[slot].reserved;
        self.slots[slot] = Slot::joined(id);
        self.last_join = Some(now);
        Action::Joined {
            slot,
            id,
            reclaimed,
        }
    }

    /// Advance the lobby once after collecting every controller's reading.
    /// The foreground gates shortcuts only. Running games always receive input.
    pub fn tick(&mut self, now: Duration, lobby_front: bool, game_front: bool) -> Vec<Action> {
        let mut actions = Vec::new();
        let running = self.running();
        let allows_actions = lobby_front || (running && game_front);
        let edges = allows_actions && self.actions_were_allowed && !self.stopping;
        self.actions_were_allowed = allows_actions;
        // L and R form a pair by level, not by an edge. If either was
        // held during practice, its owner must release it before pairing.
        for pad in &mut self.pads {
            if let Some((part, None)) = pad.parts {
                if !part.wants_pair(part.kind) {
                    pad.release_before_pair = false;
                } else if !edges {
                    pad.release_before_pair = true;
                }
            }
        }
        if allows_actions
            && !self.stopping
            && let Some(event) = self.pair_waiting()
        {
            actions.push(event);
        }

        let mut join_requests = Vec::new();
        let mut start_requested = false;
        let mut someone_holding = false;
        let mut return_requested = false;
        for pad in &mut self.pads {
            let id = pad.id();
            let sample = pad.current;
            let previous = pad.previous.replace(sample).unwrap_or(sample);
            if sample.activity_since(previous) {
                pad.last_activity = Some(now);
            }

            let Some(slot) = self
                .slots
                .iter()
                .position(|seat| seat.connection == Some(id))
            else {
                if edges && sample.join_pressed(previous) {
                    join_requests.push(id);
                }
                continue;
            };
            let seat = &mut self.slots[slot];
            if let Some(started) = self.running_since {
                if sample.buttons & (MENU | VIEW) == (MENU | VIEW) {
                    someone_holding = true;
                    let since = *pad.hold_since.get_or_insert(now);
                    let count_from = since.max(started.saturating_add(RETURN_GRACE));
                    return_requested |= now.saturating_sub(count_from) >= RETURN_HOLD;
                } else {
                    pad.hold_since = None;
                }
            } else if edges && seat.ready && now >= self.resume_shortcuts_at {
                if sample.pressed_alone(VIEW, previous) {
                    *seat = Slot::default();
                    pad.release();
                    actions.push(Action::Left { slot, id });
                    continue;
                }
                start_requested |= sample.pressed_alone(MENU, previous);
            }
            seat.update(sample, self.stopping);
        }

        // Decide joins after all leave actions, and always before Start.
        if !join_requests.is_empty() {
            for id in join_requests {
                actions.push(self.join(id, now));
            }
        } else if start_requested {
            if self
                .last_join
                .is_some_and(|joined| now.saturating_sub(joined) < JOIN_SETTLE)
            {
                actions.push(Action::TooSoon);
            } else {
                for seat in &mut self.slots {
                    seat.withhold_held_buttons();
                }
                actions.push(Action::Start);
            }
        }

        if !someone_holding {
            self.return_fired = false;
        }
        if return_requested && !self.return_fired && !self.stopping {
            self.return_fired = true;
            actions.push(Action::Return);
        }
        actions
    }
}
