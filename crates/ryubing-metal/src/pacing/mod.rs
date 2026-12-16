//! Direct port of the 59.0.0 PresentRefreshGrid and the standard
//! PresentationPhaseAlignment and PresentPacing schedules. All times
//! supplied by the display come from the same monotonic media clock.
//! No screen, drawable, window or GPU is needed to exercise the rules.
mod clock;
mod grid;
pub use clock::Composer;
pub use grid::Statistics;
use grid::{FRAME, Grid, lockable};
use std::time::Duration;

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Display {
    pub id: u64,
    pub full_screen: bool,
    pub minimum_interval: f64,
    pub maximum_interval: f64,
    pub granularity: f64,
}

impl Display {
    /// An adaptive display or a finer update granularity keeps the free timer.
    fn fixed(self) -> bool {
        let (min, max) = (self.minimum_interval, self.maximum_interval);
        min.is_finite()
            && max.is_finite()
            && min > 0.
            && max > 0.
            && (max - min).abs() <= min * 0.005
            && (self.granularity <= 0. || (self.granularity - min).abs() <= min * 0.01)
    }
}

#[derive(Clone, Copy, Debug)]
struct Alignment {
    anchor: i64,
    observed: i64,
    period: f64,
    lead: f64,
}

fn nanos(t: f64) -> i64 {
    (t * 1e9) as i64
}
impl Alignment {
    /// Port of CalculateDisplayLockCorrection, in nanoseconds. Corrections
    /// move the next guest tick only. They never advance the guest counter.
    fn correction(self, deadline: i64, now: i64) -> i64 {
        const LIMIT: i64 = 100_000;
        if self.anchor <= 0
            || self.observed < self.anchor
            || now < self.observed
            || deadline <= now
            || deadline - now > 1_000_000_000 / 30
            || now - self.anchor > 250_000_000
            || !lockable(self.period)
            || !(self.lead > 0. && self.lead <= 1e9 / 60.)
        {
            return 0;
        }
        let mut phase = ((deadline - self.anchor) as f64 + self.lead) % self.period;
        if phase < 0. {
            phase += self.period;
        }
        if phase > self.period / 2. {
            phase -= self.period;
        }
        if phase.abs() <= LIMIT as f64 {
            0
        } else if phase > 0. {
            -LIMIT
        } else {
            LIMIT
        }
    }
}

/// A prediction is never a report that the frame reached the display.
/// CAMetalDisplayLink owns the actual presentation deadline.
#[derive(Clone, Copy, Debug)]
pub struct Aim {
    pub sequence: u64,
    pub refresh: Option<f64>,
    pub target: f64,
}

#[derive(Default)]
pub struct Pacing {
    grid: Grid,
    display: Option<(Display, f64)>,
    alignment: Option<Alignment>,
    previous_target: f64,
    sequence: u64,
    first_valid: u64,
    received: u64,
    enabled: bool,
}

impl Pacing {
    /// First and median commit margins in seconds since the previous call.
    pub fn take_margin_percentiles(&mut self) -> Option<(f64, f64)> {
        self.grid.percentiles()
    }

    pub fn statistics(&self) -> &Statistics {
        &self.grid.stats
    }

    /// A new screen, mode or window size must prove its own refresh phase.
    /// Ignore delayed callbacks from before the switch, even at the same Hz.
    pub fn transition(&mut self, now: f64) {
        self.first_valid = self.sequence.saturating_add(1);
        self.grid.hold_off(now, 0.5);
        self.alignment = None;
        self.previous_target = 0.;
    }

    pub fn sample(&mut self, display: Option<Display>, now: f64) {
        if !now.is_finite() || now < 0. {
            self.forget();
            return;
        }
        if let Some(d) = display {
            if let Some((old, _)) = self.display
                && (d.id != old.id || d.full_screen != old.full_screen)
            {
                self.transition(now);
            }
            self.display = Some((d, now));
            if self.grid.set_display(d.minimum_interval, d.fixed()) {
                self.first_valid = self.sequence.saturating_add(1);
                self.alignment = None;
            }
        } else {
            self.forget();
        }
    }

    fn forget(&mut self) {
        self.display = None;
        self.grid.set_display(0., false);
        self.alignment = None;
        self.first_valid = self.sequence.saturating_add(1);
        self.previous_target = 0.;
    }

    pub fn suspend(&mut self) {
        self.forget();
        self.enabled = false;
        self.grid.reset_decisions();
    }

    pub fn feedback(&mut self, sequence: u64, shown: f64, now: f64) {
        if self.enabled
            && sequence != 0
            && sequence >= self.first_valid
            && sequence <= self.sequence
            && now.is_finite()
            && now > 0.
        {
            // Match the grid's 64-entry history, including out-of-order receipts.
            // A duplicate handler cannot supply extra evidence or reapply a miss.
            let offset = self.sequence - sequence;
            if offset >= u64::BITS.into() || self.received & (1 << offset) != 0 {
                return;
            }
            self.received |= 1 << offset;
            self.grid.presented(sequence, shown, now);
            if !self.grid.usable(now) {
                self.alignment = None;
            }
        }
    }

    /// Project the upcoming refresh using only registered callbacks. Keep the
    /// original free-running target across gaps with no verified display lock.
    pub fn plan(&mut self, now: f64, interval: i32) -> Option<Aim> {
        if !now.is_finite() || now <= 0. || interval != 1 {
            if self.enabled {
                self.suspend();
            }
            return None;
        }
        self.enabled = true;
        if self
            .display
            .is_some_and(|(_, at)| now < at || now - at > 2.)
        {
            self.forget();
        }
        let choice = self.grid.choose(now, self.previous_target);
        self.sequence = self.sequence.saturating_add(1);
        self.received <<= 1;
        let refresh = choice.map(|x| x.0);
        self.grid.record(self.sequence, refresh.unwrap_or(0.));
        self.alignment = refresh.map(|_| Alignment {
            anchor: nanos(self.grid.anchor),
            observed: nanos(now),
            period: self.grid.period * 1e9,
            lead: self.grid.lead * 1e9,
        });
        self.previous_target = choice
            .map(|x| x.1)
            .unwrap_or_else(|| free_target(now, self.previous_target));
        Some(Aim {
            sequence: self.sequence,
            refresh,
            target: self.previous_target,
        })
    }

    /// The caller supplies the time left before the next nominal guest tick.
    pub fn correction(&self, now: f64, left: Duration) -> i64 {
        let Some(a) = self.alignment else {
            return 0;
        };
        if !now.is_finite()
            || !self.grid.usable(now)
            || self.display.is_none_or(|(_, at)| now < at || now - at > 2.)
        {
            return 0;
        }
        let now = nanos(now);
        let Ok(dt) = i64::try_from(left.as_nanos()) else {
            return 0;
        };
        a.correction(now.saturating_add(dt), now)
    }
}

fn free_target(now: f64, last: f64) -> f64 {
    const LEAD: f64 = 0.010;
    const MINIMUM: f64 = 0.006;
    const STEP: f64 = 1. / 240.;
    let target = last + FRAME;
    if last == 0. || target < now + MINIMUM {
        now + LEAD
    } else if target > now + LEAD + STEP * 1.5 {
        (now + LEAD).max(target - STEP)
    } else {
        target
    }
}

#[cfg(test)]
mod tests;
