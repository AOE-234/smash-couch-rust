//! Optional buffered-input policy for an adapter that receives controller
//! events between lobby polls. The default adapter can simply read and tick.
//! The adapter owns all timers, the event queue, the sequence and the socket.

use crate::{Lobby, PadReading};
use std::time::Duration;

pub const HEARTBEAT_SKIP: Duration = Duration::from_millis(2);
pub const DRAIN_LIMIT: usize = 64;
pub const BUFFER_DEPTH: usize = 20;

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub enum InputSampling {
    #[default]
    Poll,
    Events,
}

impl InputSampling {
    pub fn from_setting(setting: Option<&str>) -> Self {
        if setting.is_some_and(|s| s.trim().eq_ignore_ascii_case("events")) {
            Self::Events
        } else {
            Self::Poll
        }
    }
}

/// One instance per physical GameController connection. After three successive
/// heartbeats with a changed live state and no buffered state, switch this pad
/// to capture on every heartbeat for the rest of the connection.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BufferedInputWatch {
    quiet_divergent: u8,
}

impl BufferedInputWatch {
    pub fn polling(&self) -> bool {
        self.quiet_divergent >= 3
    }

    /// True only on the beat that changes the mode.
    pub fn beat(&mut self, buffered_arrived: bool, capture_differs: bool) -> bool {
        if self.polling() {
            return false;
        }
        if buffered_arrived || !capture_differs {
            self.quiet_divergent = 0;
            return false;
        }
        self.quiet_divergent += 1;
        self.polling()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EventCounts {
    pub states: u64,
    pub event_sends: u64,
    pub heartbeat_sends: u64,
    pub skipped: u64,
}

/// Pure packet scheduling for a single game. Keep one instance per session.
/// A true result requests one immediate [Lobby::packet] with the next sequence.
/// Continue calling [Lobby::tick] for joins, pairing and lobby shortcuts.
#[derive(Default)]
pub struct EventInput {
    last_send: Option<Duration>,
    counts: EventCounts,
}

impl EventInput {
    fn apply_latest(lobby: &mut Lobby) {
        for seat in &mut lobby.slots {
            let Some(id) = seat.connection else {
                continue;
            };
            if let Some(pad) = lobby.pads.iter().find(|pad| pad.id() == id) {
                seat.update(pad.current, lobby.stopping);
            }
        }
    }

    /// Deliver buffered states in the order the controller produced them.
    /// A change on one controller carries the latest state of every player.
    pub fn receive(
        &mut self,
        lobby: &mut Lobby,
        id: u64,
        reading: PadReading,
        now: Duration,
    ) -> bool {
        let Some(pad) = lobby.pad_mut(id).filter(|pad| pad.parts.is_none()) else {
            return false;
        };
        let previous = pad.current;
        pad.feed(crate::PadSample::from_reading(reading, pad.layout));
        self.counts.states += 1;
        if previous == pad.current {
            return false;
        }
        Self::apply_latest(lobby);
        if !lobby.running() {
            return false;
        }
        self.last_send = Some(now);
        self.counts.event_sends += 1;
        true
    }

    /// Call after draining and checking the buffered states. Suppress a
    /// redundant heartbeat if a packet went out less than two milliseconds ago.
    pub fn heartbeat(&mut self, lobby: &mut Lobby, now: Duration) -> bool {
        Self::apply_latest(lobby);
        if !lobby.running() {
            return false;
        }
        if self
            .last_send
            .and_then(|last| now.checked_sub(last))
            .is_some_and(|age| age < HEARTBEAT_SKIP)
        {
            self.counts.skipped += 1;
            return false;
        }
        self.last_send = Some(now);
        self.counts.heartbeat_sends += 1;
        true
    }

    pub fn take_counts(&mut self) -> EventCounts {
        std::mem::take(&mut self.counts)
    }
}

/// The lateness of the oldest grid point a poll served, and how many
/// additional points the same poll consumed. A delayed poll does not shift
/// subsequent deadlines. Start a fresh grid whenever the poll period changes.
#[derive(Clone, Copy, Debug)]
pub struct PollGrid {
    due: Duration,
    period: Duration,
}

impl PollGrid {
    pub fn new(first: Duration, period: Duration) -> Option<Self> {
        (!period.is_zero()).then_some(Self { due: first, period })
    }

    pub fn tick(&mut self, now: Duration) -> (Duration, u128) {
        let late = now.saturating_sub(self.due);
        let missed = late.as_nanos() / self.period.as_nanos();
        let remaining = late.as_nanos() % self.period.as_nanos();
        let remainder = Duration::new(
            (remaining / 1_000_000_000) as u64,
            (remaining % 1_000_000_000) as u32,
        );
        self.due = self
            .due
            .saturating_add(late - remainder)
            .saturating_add(self.period);
        (late, missed)
    }
}
