//! PresentRefreshGrid.cs. Time is in seconds. The screen period is an
//! initial estimate. Only completed presentations can establish a grid.
pub(super) const FRAME: f64 = 1. / 60.;
const HOLD: f64 = 0.003;
const MISS: f64 = 0.001;
const SHED: f64 = 0.00325;
const LATCH: f64 = 0.0015;
const STALE: f64 = 0.25;
const INITIAL_LEAD: f64 = 0.0045;
const STEP: f64 = 0.0005;
const MAX_NEAR: f64 = 0.0075;
const MAX_FAR: f64 = 0.010;
const DRIFT: f64 = 0.0005;
const FRESH: u8 = 12;
const INITIAL_SHED: usize = 32;
const SETTLED_SHED: usize = 8;
const MAX_SHED: usize = 1920;
const NEVER: f64 = f64::NEG_INFINITY;
const HISTORY: usize = 64;

pub(super) fn lockable(period_ns: f64) -> bool {
    if period_ns <= 0. || !period_ns.is_finite() {
        return false;
    }
    let frame = 1e9 / 60.;
    let count = (frame / period_ns).round_ties_even();
    (count == 1. || count == 2.) && (count * period_ns - frame).abs() <= frame * 0.005
}

#[derive(Debug, Default)]
pub struct Statistics {
    pub frames: u64,
    pub entries: u64,
    pub holds: u64,
    pub reanchors: u64,
    pub sheds: u64,
    pub burst_sheds: u64,
    pub settled_sheds: u64,
    pub lead_raises: u64,
    pub settled_lead_raises: u64,
    pub near_give_ups: u64,
    pub on_target: u64,
    pub late: u64,
    pub early: u64,
    pub off_grid: u64,
    pub skipped: u64,
    pub invalid: u64,
    pub disables: u64,
}

#[derive(Default, Copy, Clone)]
struct Choice {
    sequence: u64,
    epoch: u64,
    window: u64,
    refresh: f64,
    margin: f64,
    far: bool,
}

#[derive(Default)]
struct Window {
    generation: u64,
    clean: usize,
    short: u8,
    late: u8,
    pending_late: bool,
    tight: usize,
    settled_run: usize,
}
impl Window {
    fn reset(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }
}

struct Recovery {
    last_raise: f64,
    last_shed: f64,
    settled_shed: f64,
    disturbance: f64,
    near_retry: f64,
    near_failures: u8,
    retrying: bool,
    just_settled: bool,
    was_settled: bool,
    settled_after: usize,
    far_lead: f64,
    near_lates: [f64; 2],
    far_lates: [f64; 2],
}
impl Default for Recovery {
    fn default() -> Self {
        Self {
            last_raise: NEVER,
            last_shed: NEVER,
            settled_shed: NEVER,
            disturbance: NEVER,
            near_retry: NEVER,
            near_failures: 0,
            retrying: false,
            just_settled: false,
            was_settled: false,
            settled_after: SETTLED_SHED,
            far_lead: MAX_NEAR,
            near_lates: [NEVER; 2],
            far_lates: [NEVER; 2],
        }
    }
}

pub(super) struct Grid {
    pub(super) stats: Statistics,
    history: [Choice; HISTORY],
    nominal: f64,
    pub(super) period: f64,
    pub(super) refreshes: u32,
    pub(super) anchor: f64,
    base: f64,
    consistent: u32,
    epoch: u64,
    last_refresh: f64,
    last_choose: f64,
    last_margin: f64,
    last_far: bool,
    pub(super) shed_after: usize,
    pub(super) lead: f64,
    window: Window,
    recovery: Recovery,
    since_anchor: i16,
    recent: [f64; 3],
    count: usize,
    next: usize,
    anomalies: [f64; 3],
    anomaly_count: usize,
    disabled_until: f64,
    histogram: [u64; 160],
    margins: u64,
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            stats: Statistics::default(),
            history: [Choice::default(); HISTORY],
            nominal: 0.,
            period: 0.,
            refreshes: 0,
            anchor: 0.,
            base: 0.,
            consistent: 0,
            epoch: 0,
            last_refresh: 0.,
            last_choose: 0.,
            last_margin: 0.,
            last_far: false,
            shed_after: INITIAL_SHED,
            lead: INITIAL_LEAD,
            window: Window::default(),
            recovery: Recovery::default(),
            since_anchor: 0,
            recent: [0.; 3],
            count: 0,
            next: 0,
            anomalies: [0.; 3],
            anomaly_count: 0,
            disabled_until: 0.,
            histogram: [0; 160],
            margins: 0,
        }
    }
}

impl Grid {
    pub(super) fn set_display(&mut self, period: f64, fixed: bool) -> bool {
        let compatible = fixed && lockable(period * 1e9);
        if compatible == (self.refreshes != 0)
            && (!compatible || (period - self.nominal).abs() <= self.nominal * 0.001)
        {
            return false;
        }
        self.nominal = if compatible { period } else { 0. };
        self.refreshes = if compatible {
            (FRAME / period).round_ties_even() as u32
        } else {
            0
        };
        self.invalidate();
        true
    }

    fn invalidate(&mut self) {
        self.anchor = 0.;
        self.base = 0.;
        self.consistent = 0;
        self.period = self.nominal;
        self.epoch = self.epoch.wrapping_add(1);
        self.lead = INITIAL_LEAD;
        self.shed_after = INITIAL_SHED;
        self.recovery = Recovery::default();
        self.reset_decisions();
    }

    pub(super) fn hold_off(&mut self, now: f64, seconds: f64) {
        self.disabled_until = self.disabled_until.max(now + seconds);
        self.invalidate();
    }

    pub(super) fn reset_decisions(&mut self) {
        self.last_refresh = 0.;
        self.recovery.retrying = false;
        self.next = 0;
        self.count = 0;
        self.window.reset();
    }

    pub(super) fn usable(&self, now: f64) -> bool {
        self.refreshes != 0
            && self.anchor > 0.
            && self.consistent >= 3
            && now - self.anchor <= STALE
            && now >= self.disabled_until
    }

    fn anomaly(&mut self, now: f64) {
        self.anomalies[self.anomaly_count % 3] = now;
        self.anomaly_count += 1;
        if self.anomaly_count >= 3 && now - self.anomalies[self.anomaly_count % 3] <= 5. {
            self.stats.disables += 1;
            self.anomaly_count = 0;
            self.hold_off(
                now,
                if self.stats.disables >= 3 {
                    f64::INFINITY
                } else {
                    30.
                },
            );
        }
    }

    pub(super) fn presented(&mut self, sequence: u64, shown: f64, now: f64) {
        if !shown.is_finite()
            || shown < 0.
            || shown > now + 0.001
            || (shown > 0. && shown < now - 2.)
        {
            self.stats.invalid += 1;
            return;
        }
        if shown == 0. {
            self.stats.skipped += 1;
            return;
        }
        if self.refreshes == 0 || self.disabled_until == f64::INFINITY {
            return;
        }
        if self.anchor > 0. {
            let offset = shown - self.anchor;
            let residual = offset - (offset / self.period).round_ties_even() * self.period;
            if residual.abs() > self.period / 8. {
                self.stats.off_grid += 1;
                self.epoch = self.epoch.wrapping_add(1);
                self.anchor = shown;
                self.base = shown;
                self.consistent = 1;
                self.period = self.nominal;
                self.reset_decisions();
                self.anomaly(now);
                return;
            }
        } else {
            self.base = shown;
        }
        let c = self.history[sequence as usize % HISTORY];
        if c.sequence == sequence && c.epoch == self.epoch && c.refresh > 0. {
            let delta = shown - c.refresh;
            if delta.abs() <= self.period / 4. {
                self.stats.on_target += 1;
            } else if delta > 0. {
                self.stats.late += 1;
                self.late(c, now);
            } else {
                self.stats.early += 1;
                self.anomaly(now);
            }
        }
        self.anchor = self.anchor.max(shown);
        self.consistent = self.consistent.saturating_add(1);
        // Refine only against a 1 to 1.5 second span and stay within the
        // original screen's tolerance, even after a long run.
        let span = shown - self.base;
        if span > 1.5 {
            self.base = shown;
        } else if span >= 1. {
            let measured = span / (span / self.period).round_ties_even();
            if (measured - self.nominal).abs() <= self.nominal * 0.002 {
                self.period = measured;
            }
            self.base = shown;
        }
    }

    fn third_late(evidence: &mut [f64; 2], now: f64) -> bool {
        let oldest = usize::from(evidence[0] > evidence[1]);
        if now - evidence[oldest] > 10. {
            evidence[oldest] = now;
            false
        } else {
            true
        }
    }

    fn late(&mut self, c: Choice, now: f64) {
        if c.margin < HOLD {
            return;
        }
        let settled = now < self.recovery.near_retry;
        if c.far {
            if now - self.recovery.last_raise < 0.5
                || !Self::third_late(&mut self.recovery.far_lates, now)
            {
                return;
            }
            if !settled {
                self.settle(now);
            } else if self.recovery.far_lead < MAX_FAR - 1e-9 {
                self.recovery.far_lead =
                    (self.recovery.far_lead.max(self.lead) + STEP).min(MAX_FAR);
                self.lead = self.recovery.far_lead;
                self.recovery.last_raise = now;
                self.recovery.far_lates = [NEVER; 2];
                self.stats.settled_lead_raises += 1;
            }
            return;
        }
        if c.window == self.window.generation {
            self.window.pending_late = true;
        }
        if settled
            || now - self.recovery.last_raise < 0.5
            || !Self::third_late(&mut self.recovery.near_lates, now)
        {
            return;
        }
        if self.lead >= MAX_NEAR - 1e-9 {
            self.settle(now);
        } else {
            self.raise(now);
        }
    }

    fn settle(&mut self, now: f64) {
        self.recovery.near_retry = now + 600.;
        self.recovery.near_failures = 0;
        self.recovery.retrying = false;
        self.lead = MAX_NEAR.max(self.recovery.far_lead);
        self.recovery.just_settled = true;
        self.recovery.last_raise = now;
        self.recovery.near_lates = [NEVER; 2];
        self.recovery.far_lates = [NEVER; 2];
        self.stats.near_give_ups += 1;
    }

    fn raise(&mut self, now: f64) {
        if now - self.recovery.last_raise < 0.5 || self.lead >= MAX_NEAR - 1e-9 {
            return;
        }
        self.lead = (self.lead + STEP).min(MAX_NEAR);
        self.recovery.last_raise = now;
        self.recovery.near_lates = [NEVER; 2];
        self.stats.lead_raises += 1;
    }

    fn first_refresh(&self, time: f64) -> f64 {
        self.anchor + ((time - self.anchor) / self.period - 1e-9).ceil() * self.period
    }

    fn restart_window(&mut self) {
        self.window.reset();
        self.since_anchor = -1;
        self.count = 0;
        self.next = 0;
    }

    pub(super) fn choose(&mut self, now: f64, previous_target: f64) -> Option<(f64, f64)> {
        if !self.usable(now) {
            self.reset_decisions();
            return None;
        }
        let period = self.period;
        let frame = period * f64::from(self.refreshes);
        let settled = now < self.recovery.near_retry;
        if !settled && self.recovery.was_settled {
            if self.lead > MAX_NEAR + 1e-9 {
                self.lead = MAX_NEAR;
                self.recovery.last_raise = now;
            }
            self.window.reset();
        }
        self.recovery.was_settled = settled;
        let floor = if settled {
            HOLD.max(self.lead + period / 2.)
        } else {
            HOLD
        };
        let earliest = self.first_refresh(now + floor);
        if self.recovery.retrying && now - self.recovery.last_shed >= 1. {
            self.recovery.retrying = false;
            self.recovery.near_failures = 0;
        }
        if self.last_refresh > 0. {
            let snapped = self.anchor
                + ((self.last_refresh - self.anchor) / period).round_ties_even() * period;
            self.last_refresh = if (snapped - self.last_refresh).abs() <= period / 4. {
                snapped
            } else {
                0.
            };
        }
        let chosen = if self.last_refresh <= 0. || now - self.last_choose > STALE {
            self.stats.entries += 1;
            self.restart_window();
            if previous_target > 0. && now - previous_target < 0.1 {
                earliest.max(self.first_refresh(previous_target + LATCH) + period)
            } else {
                earliest
            }
        } else {
            let choice = self.last_refresh + frame;
            let late = std::mem::take(&mut self.window.pending_late);
            if choice - now < -period / 2.
                || (settled && now - self.last_choose > frame * 2. - period / 4.)
            {
                self.stats.reanchors += 1;
                self.restart_window();
                earliest
            } else {
                self.adjust(now, choice, earliest, floor, settled, late)
            }
        };
        self.recovery.just_settled = false;
        self.since_anchor = (self.since_anchor + 1).min(i16::from(FRESH));
        if self.last_refresh > 0. && self.count > 0 {
            let moved = chosen - (self.last_refresh + frame);
            if moved.abs() > period / 4. {
                for m in &mut self.recent[..self.count] {
                    *m += moved;
                }
            }
        }
        self.recent[self.next] = chosen - now;
        self.next = (self.next + 1) % 3;
        self.count = (self.count + 1).min(3);
        self.last_refresh = chosen;
        self.last_choose = now;
        self.last_margin = chosen - now;
        self.last_far = self.last_margin >= self.lead + period / 2. - DRIFT;
        let bin = ((self.last_margin + 0.010) / 0.00025).floor() as usize;
        self.histogram[bin.min(159)] += 1;
        self.margins += 1;
        self.stats.frames += 1;
        Some((chosen, chosen - period / 2. - LATCH))
    }

    fn adjust(
        &mut self,
        now: f64,
        choice: f64,
        earliest: f64,
        floor: f64,
        settled: bool,
        late: bool,
    ) -> f64 {
        let p = self.period;
        let frame = p * f64::from(self.refreshes);
        let margin = choice - now;
        let phase = self.recent[..self.count]
            .iter()
            .copied()
            .fold(margin, f64::max);
        let phase_earliest = if settled {
            self.first_refresh(choice - phase + floor)
        } else {
            earliest
        };
        let tested = if settled { phase } else { margin };
        let short = if settled { floor - DRIFT } else { HOLD };
        let drift = if !settled || self.refreshes > 1 {
            tested < short
        } else {
            margin < HOLD
        };
        self.window.short = ((self.window.short << 1) | u8::from(drift || late)) & 15;
        self.window.late = ((self.window.late << 1) | u8::from(late)) & 15;
        let settled_ok = settled && choice - p >= phase_earliest - p / 4.;
        self.window.settled_run = if settled_ok {
            self.window.settled_run + 1
        } else {
            0
        };
        if margin < MISS
            || self.window.short.count_ones() >= 2
            || (settled && (late || self.recovery.just_settled) && tested < short)
        {
            self.hold(now);
            return phase_earliest.max(choice + p);
        }
        let fresh = self.since_anchor < i16::from(FRESH);
        if settled_ok && (fresh || self.window.settled_run >= self.recovery.settled_after) {
            self.stats.settled_sheds += 1;
            if !fresh {
                self.recovery.settled_shed = now;
            }
            self.window.reset();
            return choice - p;
        }
        let earliest_shed = self.last_refresh + p * f64::from(self.refreshes - 1) - p / 4.;
        let can_shed = choice - p >= earliest_shed && choice - p >= earliest - p / 4.;
        let burst = now - self.last_choose < frame / 2.;
        if margin > frame + SHED && ((self.refreshes > 1 && !settled) || burst) && can_shed {
            self.stats.burst_sheds += 1;
            self.window.reset();
            self.since_anchor = -1;
            return choice - p;
        }
        if now - self.recovery.disturbance > 60. {
            self.shed_after = INITIAL_SHED;
            self.recovery.settled_after = SETTLED_SHED;
        }
        let spare = margin - p;
        if spare >= SHED {
            self.window.clean += 1;
        } else {
            if self.window.clean > 0 {
                self.recovery.disturbance = now;
            }
            self.window.clean = 0;
        }
        if (0.0..SHED).contains(&spare) {
            self.window.tight += 1;
            if self.window.tight >= 90 {
                self.window.tight = 0;
                self.raise(now);
            }
        } else {
            self.window.tight = 0;
        }
        if self.window.clean >= self.shed_after && can_shed {
            self.stats.sheds += 1;
            self.recovery.last_shed = now;
            self.recovery.retrying = !settled;
            self.window.reset();
            return choice - p;
        }
        choice
    }

    fn hold(&mut self, now: f64) {
        let longest = self.lead >= MAX_NEAR - 1e-9;
        self.stats.holds += 1;
        if self.window.late.count_ones() >= 2 {
            self.raise(now);
        }
        if now - self.recovery.last_shed < 30. {
            self.shed_after = (4 * self.shed_after).min(MAX_SHED);
        }
        if now - self.recovery.settled_shed < 30. {
            self.recovery.settled_after = (4 * self.recovery.settled_after).min(MAX_SHED);
        }
        if self.recovery.retrying && now - self.recovery.last_shed < 1. {
            self.recovery.retrying = false;
            if self.window.late != 0 {
                self.recovery.near_failures += 1;
                if self.recovery.near_failures >= 3 || longest {
                    self.settle(now);
                }
            }
        }
        self.recovery.disturbance = now;
        self.window.reset();
    }

    pub(super) fn record(&mut self, sequence: u64, refresh: f64) {
        self.history[sequence as usize % HISTORY] = Choice {
            sequence,
            epoch: self.epoch,
            window: self.window.generation,
            refresh,
            margin: if refresh > 0. { self.last_margin } else { 0. },
            far: refresh > 0. && self.last_far,
        };
    }

    pub(super) fn percentiles(&mut self) -> Option<(f64, f64)> {
        if self.margins == 0 {
            return None;
        }
        let percentile = |p: f64| {
            let needed = (p * self.margins as f64).ceil() as u64;
            let mut seen = 0;
            let bin = self
                .histogram
                .iter()
                .position(|v| {
                    seen += v;
                    seen >= needed
                })
                .unwrap_or(159);
            -0.010 + (bin as f64 + 0.5) * 0.00025
        };
        let out = (percentile(0.01), percentile(0.5));
        self.histogram.fill(0);
        self.margins = 0;
        Some(out)
    }
}
