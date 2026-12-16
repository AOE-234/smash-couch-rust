use couch_input::sampling::{BufferedInputWatch, EventCounts, EventInput, InputSampling, PollGrid};
use couch_input::{FAST_POLL, Lobby, PadReading};
use std::time::Duration;

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}
fn input(named: u32) -> PadReading {
    PadReading {
        named,
        ..Default::default()
    }
}

#[test]
fn events_are_optional_and_quiet_buffers_fall_back_independently() {
    assert_eq!(InputSampling::from_setting(None), InputSampling::Poll);
    assert_eq!(
        InputSampling::from_setting(Some("event")),
        InputSampling::Poll
    );
    assert_eq!(
        InputSampling::from_setting(Some("  Events\n")),
        InputSampling::Events
    );
    let mut watch = BufferedInputWatch::default();
    for received in [false, false, true, false, false] {
        assert!(!watch.beat(received, true));
    }
    assert!(!watch.polling());
    assert!(watch.beat(false, true));
    assert!(watch.polling());
    assert!(!watch.beat(true, false));
    assert!(watch.polling());
    assert!(!BufferedInputWatch::default().polling());
}

#[test]
fn buffered_changes_send_immediately_and_heartbeats_fill_the_gaps() {
    let mut lobby = Lobby::default();
    for id in [1, 2] {
        lobby.connect(id, "Xbox", "", "", input(0));
        lobby.read(id, input(2));
    }
    lobby.tick(ms(0), true, false);
    for id in [1, 2] {
        lobby.read(id, input(0));
    }
    lobby.tick(ms(4), true, false);
    lobby.begin_session(ms(100), 8);
    let mut events = EventInput::default();
    let mut times = Vec::new();
    for t in 0..=20 {
        let now = ms(100 + t);
        let next = match t {
            0 => Some((1, input(4))),
            1 => Some((
                2,
                PadReading {
                    axes: [0.9, 0., 0., 0., 0., 0.],
                    ..input(0)
                },
            )),
            9 => Some((1, input(0))),
            18 => Some((2, input(0))),
            _ => None,
        };
        if let Some((id, reading)) = next {
            assert!(events.receive(&mut lobby, id, reading, now));
            times.push(t);
        }
        if t % 4 == 0 && events.heartbeat(&mut lobby, now) {
            times.push(t);
        }
        assert_eq!(lobby.slots()[0].sample.buttons, if t < 9 { 4 } else { 0 });
        assert_eq!(
            lobby.slots()[1].sample.axes[0],
            if (1..18).contains(&t) { 0.9 } else { 0. }
        );
    }
    assert_eq!(times, [0, 1, 4, 8, 9, 12, 16, 18, 20]);
    assert_eq!(
        events.take_counts(),
        EventCounts {
            states: 4,
            event_sends: 4,
            heartbeat_sends: 5,
            skipped: 1
        }
    );
    assert!(!events.receive(&mut lobby, 1, input(0), ms(130)));
    lobby.disconnect(1);
    assert!(!events.receive(&mut lobby, 1, input(2), ms(132)));
    assert_eq!(events.take_counts().states, 1);
    lobby.end_session(ms(134));
    assert!(!events.heartbeat(&mut lobby, ms(136)));
}

#[test]
fn a_late_poll_keeps_the_original_deadlines() {
    let first = ms(1000);
    assert!(PollGrid::new(first, Duration::ZERO).is_none());
    let mut grid = PollGrid::new(first, FAST_POLL).unwrap();
    let times = [100, 4200, 8000, 12_300, 31_000, 32_100, 35_900, 40_050];
    let actual = times.map(|us| {
        let (late, missed) = grid.tick(first + Duration::from_micros(us));
        (late.as_micros(), missed)
    });
    assert_eq!(
        actual,
        [
            (100, 0),
            (200, 0),
            (0, 0),
            (300, 0),
            (15_000, 3),
            (100, 0),
            (0, 0),
            (50, 0)
        ]
    );
}
