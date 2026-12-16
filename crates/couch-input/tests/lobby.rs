use couch_input::{
    Action, FAST_POLL, IDLE_POLL, Lobby, LobbyStep, MENU, PadReading, SlotPhase, VIEW,
};
use std::time::Duration;

const A: u32 = 1 << 1;
const B: u32 = 1 << 2;

fn ms(t: u64) -> Duration {
    Duration::from_millis(t)
}
fn reading(named: u32) -> PadReading {
    PadReading {
        named,
        ..Default::default()
    }
}
fn connect(lobby: &mut Lobby, id: u64) {
    assert!(lobby.connect(
        id,
        "Xbox Wireless Controller",
        "Xbox",
        "a.circle",
        reading(0)
    ));
}
fn tick(lobby: &mut Lobby, t: u64) -> Vec<Action> {
    lobby.tick(ms(t), true, false)
}
fn joined(slot: usize, id: u64, reclaimed: bool) -> Action {
    Action::Joined {
        slot,
        id,
        reclaimed,
    }
}

fn ready(ids: &[u64]) -> Lobby {
    let mut lobby = Lobby::default();
    for &id in ids {
        connect(&mut lobby, id);
        lobby.read(id, reading(A));
    }
    let wanted: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, &id)| joined(i, id, false))
        .collect();
    assert_eq!(tick(&mut lobby, 0), wanted);
    for &id in ids {
        lobby.read(id, reading(0));
    }
    assert!(tick(&mut lobby, 4).is_empty());
    assert!(lobby.slots()[..ids.len()].iter().all(|seat| seat.ready));
    lobby
}

#[test]
fn held_connections_need_a_fresh_press_and_new_players_must_let_go() {
    let mut lobby = Lobby::default();
    assert!(lobby.connect(1, "Xbox", "", "", reading(MENU)));
    assert!(!lobby.connect(1, "Xbox", "", "", reading(0)));
    assert!(tick(&mut lobby, 0).is_empty());
    lobby.read(1, reading(MENU | B));
    assert_eq!(tick(&mut lobby, 4), [joined(0, 1, false)]);
    assert_eq!(lobby.scene(ms(4)).slots[0].phase, SlotPhase::Releasing);
    lobby.begin_session(ms(5), 8);
    let mut active = reading(0);
    active.axes[0] = 0.08;
    lobby.read(1, active);
    tick(&mut lobby, 8);
    assert!(!lobby.slots()[0].ready);
    active.axes = [0., 0., 0., 0., 0.20, 0.];
    lobby.read(1, active);
    tick(&mut lobby, 12);
    assert!(!lobby.slots()[0].ready);
    assert!(
        lobby.packet([3; 16], 1, 1)[40..]
            .iter()
            .all(|&byte| byte == 0)
    );
    lobby.read(1, reading(0));
    tick(&mut lobby, 16);
    assert!(lobby.slots()[0].ready);
    assert!(lobby.slots()[0].sample.is_neutral());
}

#[test]
fn join_edges_only_come_from_face_buttons_and_menu() {
    for bit in 0..32 {
        let mut lobby = Lobby::default();
        connect(&mut lobby, 1);
        lobby.read(1, reading(1 << bit));
        let actions = tick(&mut lobby, 0);
        assert_eq!(actions.len(), usize::from(matches!(bit, 1..=4 | 16)));
        assert!(tick(&mut lobby, 2000).is_empty());
    }
}

#[test]
fn simultaneous_joins_use_connection_order_and_cannot_start() {
    let mut lobby = ready(&[33]);
    let ids = [46, 9, 13, 71, 4, 11, 20, 18];
    for id in ids {
        connect(&mut lobby, id);
    }
    for id in ids.into_iter().rev() {
        lobby.read(id, reading(MENU));
    }
    lobby.read(33, reading(MENU));
    let mut expected: Vec<_> = ids[..7]
        .iter()
        .enumerate()
        .map(|(i, &id)| joined(i + 1, id, false))
        .collect();
    expected.push(Action::Full);
    assert_eq!(tick(&mut lobby, 1000), expected);
    assert_eq!(lobby.joined_count(), 8);
    assert_eq!(lobby.scene(ms(1000)).waiting[0].id, 18);
    assert!(tick(&mut lobby, 2500).is_empty());
}

#[test]
fn reservations_come_first_and_remaining_players_keep_their_seats() {
    let mut lobby = ready(&[1, 2, 3, 4, 5]);
    assert_eq!(lobby.scene(ms(4)).visible_slots, 8);
    assert_eq!(lobby.remove_player(0), Some(1));
    assert_eq!(lobby.disconnect(4), Some(3));
    assert_eq!(lobby.disconnect(2), Some(1));
    assert_eq!(lobby.disconnect(5), Some(4));
    assert_eq!(lobby.scene(ms(4)).slots[4].phase, SlotPhase::Reserved);
    assert_eq!(lobby.minimum_profile_count(), 5);
    assert_eq!(lobby.remove_player(4), None);
    assert_eq!(lobby.scene(ms(4)).slots[4].phase, SlotPhase::Open);
    assert_eq!(lobby.scene(ms(4)).visible_slots, 4);
    assert_eq!(lobby.minimum_profile_count(), 4);
    assert!(!lobby.read(4, reading(A)));
    for id in [10, 11, 12] {
        connect(&mut lobby, id);
        lobby.read(id, reading(A));
    }
    assert_eq!(
        tick(&mut lobby, 8),
        [
            joined(1, 10, true),
            joined(3, 11, true),
            joined(0, 12, false)
        ]
    );
    assert_eq!(lobby.slot(3), Some(2));
    assert_eq!(lobby.scene(ms(8)).visible_slots, 8);
}

#[test]
fn shortcuts_require_focus_a_released_pad_and_one_second_after_the_newest_join() {
    let mut lobby = ready(&[1]);
    assert_eq!(lobby.poll_interval(false), IDLE_POLL);
    assert_eq!(lobby.poll_interval(true), FAST_POLL);
    lobby.read(1, reading(MENU));
    assert_eq!(tick(&mut lobby, 999), [Action::TooSoon]);
    assert!(tick(&mut lobby, 1000).is_empty());
    lobby.read(1, reading(0));
    tick(&mut lobby, 1100);
    for input in [MENU | B, VIEW | A, VIEW | MENU] {
        lobby.read(1, reading(input));
        assert!(tick(&mut lobby, 1200).is_empty());
        lobby.read(1, reading(0));
        tick(&mut lobby, 1204);
    }
    let mut moved = reading(MENU);
    moved.axes[1] = -0.5;
    lobby.read(1, moved);
    assert!(tick(&mut lobby, 1300).is_empty());
    lobby.read(1, reading(MENU));
    assert!(tick(&mut lobby, 1304).is_empty());
    lobby.read(1, reading(0));
    lobby.tick(ms(1400), false, false);
    lobby.read(1, reading(MENU));
    assert!(tick(&mut lobby, 1404).is_empty());
    lobby.read(1, reading(0));
    tick(&mut lobby, 1500);
    lobby.read(1, reading(MENU));
    assert_eq!(tick(&mut lobby, 1504), [Action::Start]);
    assert_eq!(lobby.scene(ms(1504)).step, LobbyStep::Start);
    lobby.read(1, reading(VIEW));
    assert_eq!(tick(&mut lobby, 1510), [Action::Left { slot: 0, id: 1 }]);
    assert_eq!(lobby.scene(ms(1510)).step, LobbyStep::Join);
}

#[test]
fn game_start_masks_only_the_buttons_held_at_handover() {
    let mut lobby = ready(&[1, 2]);
    lobby.read(1, reading(MENU));
    let mut attack = reading(B);
    attack.axes = [-0.9, 0., 0., 0., 0., 0.7];
    lobby.read(2, attack);
    assert_eq!(tick(&mut lobby, 1000), [Action::Start]);
    lobby.begin_session(ms(1001), 8);
    tick(&mut lobby, 1004);
    assert_eq!(lobby.slots()[0].sample.buttons, 0);
    assert_eq!(lobby.slots()[1].sample.buttons, 0);
    assert_eq!(lobby.slots()[1].sample.axes, [-0.9, 0., 0., 0., 0., 1.]);
    lobby.read(1, reading(MENU | A));
    lobby.read(2, reading(A | B));
    tick(&mut lobby, 1008);
    assert_eq!(lobby.slots()[0].sample.buttons, A);
    assert_eq!(lobby.slots()[1].sample.buttons, A);
    lobby.read(2, reading(A));
    tick(&mut lobby, 1012);
    lobby.read(2, reading(A | B));
    tick(&mut lobby, 1016);
    assert_eq!(lobby.slots()[1].sample.buttons, A | B);
    assert_eq!(lobby.slots()[0].sample.buttons, A);
    assert_eq!(
        lobby.scene(ms(1016)).guide().unwrap().pressed_faces,
        [false; 4]
    );
}

#[test]
fn the_game_stays_live_in_the_background_but_new_joins_wait() {
    let mut lobby = ready(&[1]);
    connect(&mut lobby, 2);
    lobby.begin_session(ms(100), 2);
    assert_eq!(lobby.poll_interval(false), FAST_POLL);
    lobby.read(1, reading(VIEW));
    lobby.read(2, reading(B));
    assert!(lobby.tick(ms(200), false, false).is_empty());
    assert_eq!(lobby.slots()[0].sample.buttons, VIEW);
    assert!(lobby.tick(ms(204), false, true).is_empty());
    lobby.read(2, reading(0));
    lobby.tick(ms(208), false, true);
    lobby.read(2, reading(B));
    assert_eq!(lobby.tick(ms(212), false, true), [joined(1, 2, false)]);
    assert!(!lobby.scene(ms(212)).joins_open);
    assert!(lobby.scene(ms(212)).slots[2].next_game_only);
    assert_eq!(lobby.remove_player(0), None);
    connect(&mut lobby, 3);
    lobby.read(3, reading(A));
    assert_eq!(tick(&mut lobby, 216), [Action::Full]);
    lobby.disconnect(1);
    lobby.read(3, reading(0));
    tick(&mut lobby, 220);
    lobby.read(3, reading(A));
    assert_eq!(tick(&mut lobby, 224), [joined(0, 3, true)]);
    lobby.end_session(ms(228));
    assert_eq!(lobby.profile_count(), 8);
    assert_eq!(lobby.slot(3), Some(0));
    lobby.begin_session(ms(230), 0);
    assert_eq!(lobby.profile_count(), 1);
    lobby.begin_session(ms(231), 50);
    assert_eq!(lobby.profile_count(), 8);
}

#[test]
fn the_return_hold_has_a_grace_period_and_is_independent_for_each_controller() {
    let mut lobby = ready(&[1, 2]);
    lobby.begin_session(ms(100), 8);
    lobby.read(1, reading(MENU | VIEW | A));
    assert!(tick(&mut lobby, 500).is_empty());
    assert!(tick(&mut lobby, 7099).is_empty());
    assert_eq!(tick(&mut lobby, 7100), [Action::Return]);
    lobby.read(2, reading(MENU | VIEW));
    tick(&mut lobby, 7200);
    lobby.read(1, reading(0));
    assert!(tick(&mut lobby, 9300).is_empty());
    lobby.read(2, reading(0));
    tick(&mut lobby, 9304);
    lobby.read(1, reading(MENU | VIEW));
    tick(&mut lobby, 9400);
    lobby.read(1, reading(0));
    lobby.read(2, reading(MENU | VIEW));
    tick(&mut lobby, 11000);
    assert!(tick(&mut lobby, 11400).is_empty());
    assert_eq!(tick(&mut lobby, 13000), [Action::Return]);
    lobby.read(2, reading(0));
    tick(&mut lobby, 13004);
    lobby.read(2, reading(VIEW | MENU));
    tick(&mut lobby, 13008);
    lobby.disconnect(2);
    assert!(tick(&mut lobby, 16000).is_empty());
}

#[test]
fn stopping_keeps_every_slot_neutral_and_post_exit_shortcuts_wait() {
    let mut lobby = ready(&[1]);
    lobby.begin_session(ms(100), 8);
    lobby.read(1, reading(B));
    tick(&mut lobby, 104);
    lobby.suspend();
    lobby.read(1, reading(0));
    tick(&mut lobby, 108);
    lobby.read(1, reading(MENU | VIEW));
    tick(&mut lobby, 112);
    assert!(tick(&mut lobby, 10112).is_empty());
    assert!(!lobby.slots()[0].ready);
    assert!(lobby.packet([0; 16], 7, 8)[40..].iter().all(|&v| v == 0));
    lobby.end_session(ms(10120));
    lobby.read(1, reading(0));
    tick(&mut lobby, 10124);
    assert!(lobby.slots()[0].ready);
    lobby.read(1, reading(VIEW));
    assert!(tick(&mut lobby, 11619).is_empty());
    lobby.read(1, reading(0));
    tick(&mut lobby, 11620);
    lobby.read(1, reading(VIEW));
    assert_eq!(tick(&mut lobby, 11624), [Action::Left { slot: 0, id: 1 }]);
}

#[test]
fn packet_matches_all_296_bytes_including_a_gap_between_players() {
    let token = std::array::from_fn(|i| i as u8);
    let mut lobby = ready(&[1, 2, 3]);
    assert!(lobby.packet(token, 1, 2)[40..].iter().all(|&v| v == 0));
    lobby.begin_session(ms(100), 8);
    lobby.disconnect(2);
    lobby.read(
        1,
        PadReading {
            up: true,
            axes: [0.25, -0.5, 0.75, -1., 0.20, 0.19],
            ..reading(A | 1 << 4 | 1 << 8 | MENU)
        },
    );
    lobby.read(
        3,
        PadReading {
            right: true,
            axes: [0., 0., 1., -0.25, 0., 0.73],
            ..reading(1 << 3 | VIEW)
        },
    );
    tick(&mut lobby, 104);
    let bytes = lobby.packet(token, 0x0102030405060708, 0x1122334455667788);
    let expected: Vec<_> = include_str!("fixtures/packet-v2.hex")
        .split_whitespace()
        .map(|v| u8::from_str_radix(v, 16).unwrap())
        .collect();
    assert_eq!(bytes.as_slice(), expected);
    lobby.begin_session(ms(105), 1);
    assert!(lobby.packet(token, 2, 3)[72..].iter().all(|&v| v == 0));
}

#[test]
#[should_panic(expected = "capture timestamp")]
fn packets_require_a_nonzero_continuous_clock_value() {
    let _ = Lobby::default().packet([0; 16], 1, 0);
}
