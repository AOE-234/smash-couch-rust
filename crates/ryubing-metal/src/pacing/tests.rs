use super::*;

fn display(hz: f64) -> Display {
    let period = 1. / hz;
    Display {
        id: 1,
        full_screen: false,
        minimum_interval: period,
        maximum_interval: period,
        granularity: period,
    }
}

#[test]
fn one_guest_second_is_sixty_ticks_even_without_a_display_callback() {
    // Sample the clock at different host rates. Faster displays do not speed
    // up emulation. A 30 Hz display still gives the guest all its ticks.
    for hz in [30_u64, 60, 72, 90, 120, 144, 165, 240, 1000] {
        let mut t = Composer::default();
        let mut count = 0;
        for i in 0..=hz * 10 {
            let now = Duration::from_nanos(i * 1_000_000_000 / hz);
            while t.tick(now, |_| 0) {
                count += 1;
            }
        }
        assert_eq!(count, 600, "{hz} Hz");
        assert_eq!(
            t.until_next(Duration::from_secs(10)),
            Duration::from_nanos(16_666_666)
        );
    }
}

#[test]
fn suspension_has_a_bounded_backlog_and_cannot_slew_by_more_than_a_tenth_ms() {
    let mut t = Composer::default();
    let wake = Duration::from_secs(3600);
    let mut count = 0;
    while t.tick(wake, |_| 0) {
        count += 1;
        assert!(count <= 4);
    }
    assert!((3..=4).contains(&count));
    assert!(t.until_next(wake) <= Duration::from_millis(17));
    let mut clock = Composer::default();
    assert!(clock.tick(Duration::from_millis(17), |_| i64::MAX));
    assert_eq!(
        clock.until_next(Duration::ZERO),
        Duration::from_nanos(33_433_333)
    );
    assert!(clock.tick(Duration::from_millis(34), |_| i64::MIN));
    assert_eq!(clock.until_next(Duration::ZERO), Duration::from_millis(50));
}

#[test]
fn only_a_fresh_fixed_display_can_drive_the_guest_clock() {
    for hz in [59.94, 60., 119.88, 120., 48., 90., 144., 240.] {
        for variable in [false, true] {
            let mut state = Pacing::default();
            let mut d = display(hz);
            if variable {
                d.maximum_interval *= 2.;
            }
            let mut anchored = false;
            for i in 0..4 {
                let shown = 40. + i as f64 / hz;
                state.sample(Some(d), shown - 0.001);
                let plan = state.plan(shown - 0.001, 1).unwrap();
                state.feedback(plan.sequence, shown, shown + 0.0001);
                if i < 3 {
                    assert_eq!(plan.refresh, None);
                }
                anchored |= plan.refresh.is_some();
            }
            assert_eq!(
                anchored,
                !variable && matches!(hz, 59.94 | 60. | 119.88 | 120.)
            );
            assert_eq!(state.correction(41., Duration::from_millis(16)), 0);
            assert!(state.plan(42.1, 1).unwrap().refresh.is_none());
        }
    }
}

#[test]
fn screen_change_resize_and_unsynchronised_images_forget_old_timestamps() {
    let mut p = Pacing::default();
    let mut d = display(120.);
    p.sample(Some(d), 10.);
    let first = p.plan(10.01, 1).unwrap();
    d.id = 2;
    p.sample(Some(d), 10.02);
    p.feedback(first.sequence, 10.03, 10.04);
    assert_eq!(p.grid.anchor, 0.);
    assert!(p.plan(10.05, 0).is_none());
    assert!(p.plan(10.05, 2).is_none());
    p.sample(Some(d), 11.);
    let old = p.plan(11.01, 1).unwrap();
    p.transition(11.02);
    p.feedback(old.sequence, 11.03, 11.04);
    assert_eq!(p.grid.anchor, 0.);
    assert_eq!(p.correction(11.04, Duration::from_millis(15)), 0);
    let newer = p.plan(11.05, 1).unwrap();
    p.feedback(newer.sequence, 0., 11.06);
    let broken = p.plan(11.065, 1).unwrap();
    p.feedback(broken.sequence, f64::NAN, 11.07);
    assert_eq!((p.statistics().skipped, p.statistics().invalid), (1, 1));
    assert_eq!(p.take_margin_percentiles(), None);
    assert!(
        !Display {
            granularity: 1. / 240.,
            ..d
        }
        .fixed()
    );
}

#[test]
fn unverified_screens_keep_a_separate_cpu_schedule() {
    let t = free_target(1., 0.);
    assert_eq!(t, 1.010);
    assert_eq!(free_target(1. + FRAME, t), t + FRAME);
    assert_eq!(free_target(1.035, t), 1.045);
    let early = free_target(1.002, t);
    assert!((early - (t + FRAME - 1. / 240.)).abs() < 1e-12);
}

// Each value is from 59.0.0's original PresentRefreshGrid.cs and the
// unmodified default display-lock arithmetic in PresentationPhaseAlignment.
// A cumulative FNV-1a fold includes every decision, rounded nanosecond,
// counter and pair of histogram percentiles. No hardware timing is involved.
const RATES: [f64; 12] = [
    60., 120., 59.94, 119.88, 72., 144., 48., 90., 75., 240., 30., 61.,
];
struct Fold(u64);
impl Fold {
    fn new() -> Self {
        Self(0xcbf29ce484222325)
    }
    fn put(&mut self, x: u64) {
        self.0 = (self.0 ^ x).wrapping_mul(0x100000001b3);
    }
    fn seconds(&mut self, x: f64) {
        self.put((x * 1e9).round_ties_even() as i64 as u64);
    }
    fn record(&mut self, g: &Grid, choice: Option<(f64, f64)>) {
        self.put(u64::from(choice.is_some()));
        let (r, t) = choice.unwrap_or_default();
        for v in [r, t, g.period, g.anchor, g.lead] {
            self.seconds(v);
        }
        self.put(u64::from(g.refreshes));
        self.put(g.shed_after as u64);
        let s = &g.stats;
        for n in [
            s.frames,
            s.entries,
            s.holds,
            s.reanchors,
            s.sheds,
            s.burst_sheds,
            s.settled_sheds,
            s.lead_raises,
            s.settled_lead_raises,
            s.near_give_ups,
            s.on_target,
            s.late,
            s.early,
            s.off_grid,
            s.skipped,
            s.invalid,
            s.disables,
        ] {
            self.put(n);
        }
    }
}

#[test]
fn clock_matches_96000_original_corrections() {
    let mut out = Fold::new();
    for hz in RATES {
        for lead in [-1., 0., 0.001, 0.0045, 0.0075, 0.009, 0.010, 0.017] {
            for i in 0..1000_i64 {
                let anchor = 7_000_000_007;
                let now = anchor + i * 260_003;
                let a = Alignment {
                    anchor,
                    observed: anchor + (i % 4) * 100_000,
                    period: 1e9 / hz,
                    lead: lead * 1e9,
                };
                let d = now + ((i * 723_239) % 35_000_000) - 100_000;
                let c = a.correction(d, now);
                assert!(c.abs() <= 100_000);
                out.put(c as u64);
            }
        }
    }
    assert_eq!(out.0, 0x026cef9af6ce0f85);
}

#[test]
fn grid_matches_63000_original_choices_including_slow_and_invalid_receipts() {
    const EXPECTED: [u64; 30] = [
        0x53d50498cf38d037,
        0xb16d1aeaffcd4ae8,
        0x7661989a05e64ef3,
        0xad2e5cef05738891,
        0x9815081313c22b45,
        0xed003057062d6030,
        0x508238d76b10980d,
        0x454056d07d95d9ad,
        0x0062c8912337b77d,
        0x72dfdcdb1698eecd,
        0x7cef2fd55fa17d12,
        0x87d9486c3e875dc8,
        0x21f0c43fc1cae5f4,
        0x7580010141cd2538,
        0xddc2e79bec717f5b,
        0x5e0fa1bd8195cca2,
        0xe492e88bad127c86,
        0xdc14230c16dd6c0e,
        0x57b3c49d8295a3d7,
        0xa82cc69b831e55cd,
        0xc7c9941be5e9e344,
        0xa86f86f2006713e4,
        0x73172396014f7240,
        0x8053c10bbd252793,
        0x891fd9922e679e72,
        0xf4a24ba1f9a58c16,
        0x445b827656950112,
        0x6bb724b62c29fbfd,
        0x8606c5b8eee0941d,
        0x563a99ef116710e3,
    ];
    let mut out = Fold::new();
    let mut selected = 0;
    for (s, expected) in EXPECTED.into_iter().enumerate() {
        let mut g = Grid::default();
        let mut hz = if s == 8 { 144. } else { RATES[s % 4] };
        let mut step = 1. / hz;
        let mut d = display(hz);
        if s == 9 {
            d.maximum_interval *= 2.;
        }
        g.set_display(step, d.fixed());
        let mut old = 0.;
        let mut prior = [0.; 4];
        for i in 0..2100_usize {
            let seq = i as u64 + 1;
            if s == 5 && i == 301 {
                g.hold_off(10. + i as f64 / 60., 0.5);
            }
            if s == 5 && i == 1100 {
                hz = 60.;
                step = 1. / hz;
                g.set_display(step, true);
            }
            if s == 6 && i % 431 == 200 {
                g.reset_decisions();
            }
            let mut line = 10. + (i as f64 / 60. / step).round_ties_even() * step;
            let noise = ((i * 71 + s * 137) % 2001) as f64 - 1000.;
            let mut now = match s {
                2 => line + 0.0161,
                3 => line + 0.013 + if matches!(i % 40, 1 | 2) { 0.002 } else { 0. },
                10 => line + 0.010 + if (i / 7).is_multiple_of(2) { 0.007 } else { 0. },
                13 => line + 0.006 + ((i / 8) % 4) as f64 * 0.004,
                14 => line + 0.004 + if i % 6 == 0 { -0.003 } else { 0. },
                16 => line + 0.005,
                17 => line + 0.010,
                19 => line + 0.0141,
                20 => line + 0.010 + if i % 60 == 1 { 0.006 } else { 0. },
                22 => line + 0.006 + if i % 271 == 0 { 0.031 } else { 0. },
                23 | 28 => line + 0.015,
                24 => line + 0.005 + if i % 320 == 0 { 0.028 } else { 0. },
                25 => line + 0.002,
                26 => line + if i % 201 < 100 { 0.010 } else { 0.016 },
                29 => line + 0.006 + if i % 98 == 2 { 0.009 } else { 0. },
                _ => line + 0.012 + noise / 1e6,
            };
            if s == 4 && i % 167 == 48 {
                now += 0.062;
            }
            if s == 7 && i % 231 < 20 {
                now += 0.2;
            }
            if s == 17 && i >= 600 {
                now += 605.;
                line += 605.;
            }
            if s == 27 && i >= 1000 {
                now += 605.;
            }
            if s >= 18 {
                let due = prior[i % 4];
                let mut shown = if due > 0. { due } else { line - 3. * step };
                if s == 27 && i >= 1000 && due <= 0. {
                    shown += 605.;
                }
                if (matches!(s, 18 | 21) && i % 97 < 3)
                    || (s == 19 && i % 44 == 14)
                    || (s == 23 && i % 8 == 2)
                    || (s == 25 && i % 56 < 4)
                    || (s == 27 && i % 30 < 5)
                    || (s == 29 && i % 19 < 3)
                {
                    shown += step;
                }
                if s == 20 && i % 103 == 11 {
                    shown = 0.;
                }
                if s == 28 && i % 169 == 0 {
                    shown = line - 0.003;
                }
                g.presented(seq.wrapping_sub(4), shown, now);
            } else if s != 7 || i % 231 >= 20 {
                let shown = match s {
                    0 if i % 97 == 48 => 0.,
                    1 if i % 91 == 48 => now + 1.,
                    6 if i % 201 < 6 => line - (i % 3) as f64 * step * 0.31,
                    11 if i % 12 == 2 => line - step,
                    12 if i % 12 == 2 => old + step,
                    13 if i % 48 == 4 => f64::NAN,
                    15 => line + 0.00002 * (i % 110) as f64,
                    16 | 17 if i >= 3 => line - 2. * step,
                    _ => line,
                };
                g.presented(seq - 1, shown, now);
            }
            let choice = g.choose(now, old);
            let (refresh, target) = choice.unwrap_or((0., now + 0.010));
            g.record(seq, refresh);
            prior[i % 4] = refresh;
            old = target;
            selected += usize::from(choice.is_some());
            out.record(&g, choice);
        }
        if let Some((lo, mid)) = g.percentiles() {
            out.seconds(lo);
            out.seconds(mid);
        }
        assert_eq!(out.0, expected, "scenario {s} {:?}", g.stats);
    }
    assert_eq!(selected, 29167);
}

#[test]
fn reordered_callbacks_count_once_and_overwritten_slots_cannot_create_evidence() {
    let mut p = Pacing::default();
    p.sample(Some(display(120.)), 10.);
    let first = p.plan(10., 1).unwrap().sequence;
    let second = p.plan(10.01, 1).unwrap().sequence;
    p.feedback(second, 10. + FRAME, 10.02);
    p.feedback(first, 10., 10.02);
    p.feedback(second, 10. + FRAME, 10.02);
    assert_eq!(p.plan(10.03, 1).unwrap().refresh, None);
    let stale = p.plan(10.04, 1).unwrap().sequence;
    for _ in 0..64 {
        p.plan(10.05, 1).unwrap();
    }
    p.feedback(stale, 10. + 2. * FRAME, 10.06);
    let fresh = p.plan(10.06, 1).unwrap();
    assert!(fresh.refresh.is_none());
    p.feedback(fresh.sequence, 10. + 4. * FRAME, 10.07);
    assert!(p.plan(10.08, 1).unwrap().refresh.is_some());
}
