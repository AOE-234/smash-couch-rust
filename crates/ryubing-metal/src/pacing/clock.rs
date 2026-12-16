use std::time::Duration;

/// The SurfaceFlinger timer runs at the emulated system's rate, independent
/// of how often (or whether) AppKit calls back. A long suspension leaves
/// no more than three ticks of work after the current signal.
pub struct Composer {
    next: Duration,
    fraction: u32,
}

impl Default for Composer {
    fn default() -> Self {
        let mut clock = Self {
            next: Duration::ZERO,
            fraction: 0,
        };
        clock.advance();
        clock
    }
}

impl Composer {
    fn advance(&mut self) {
        // Distribute the 40 ns remainder over a second without drift.
        self.fraction += 40;
        let extra = self.fraction / 60;
        self.fraction %= 60;
        self.next = self
            .next
            .saturating_add(Duration::from_nanos(16_666_666 + u64::from(extra)));
    }

    /// One tick per call. The host processes its inputs and audio before
    /// it can deliver another tick. No repeated work loop runs here.
    pub fn tick(&mut self, now: Duration, correct: impl FnOnce(Duration) -> i64) -> bool {
        if now < self.next {
            return false;
        }
        self.advance();
        self.next = self
            .next
            .max(now.saturating_sub(Duration::from_nanos(33_333_333)));
        if self.next > now {
            let adjustment = correct(self.next - now).clamp(-100_000, 100_000);
            let delta = Duration::from_nanos(adjustment.unsigned_abs());
            self.next = if adjustment < 0 {
                self.next.saturating_sub(delta).max(now)
            } else {
                self.next.saturating_add(delta)
            };
        }
        true
    }

    pub fn until_next(&self, now: Duration) -> Duration {
        self.next.saturating_sub(now)
    }
}
