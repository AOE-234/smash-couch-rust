//! The first 16 bytes below are from the public 58.9.2 right Joy-Con 2
//! self-test. The remaining messages are synthetic, including pair reports.
use couch_input::joycon::{Grip, light_command};
use couch_input::{
    Action, JoyCon2Kind as Kind, JoyCon2Report, JoyCon2Stick, Lobby, MENU, PadReading, VIEW,
};
use std::time::Duration;

const FIRST: [u8; 16] = [
    0xbf, 0x0b, 0, 0, 0, 0, 0, 0xe0, 0xff, 0x0f, 0xff, 0xf7, 0x7f, 0x52, 0xc8, 0x7f,
];
const LEFT: u32 = 1 << 22;
const RIGHT: u32 = 1 << 6;
const A: u32 = 1 << 3;
const HOME: u32 = 1 << 12;
const PLUS: u32 = 1 << 9;

fn report(buttons: u32) -> [u8; 16] {
    let mut out = [0; 16];
    out[4..8].copy_from_slice(&buttons.to_le_bytes());
    // Both sticks resting at 2048,2048.
    out[10..16].copy_from_slice(&[0, 8, 128, 0, 8, 128]);
    out
}

fn tick(lobby: &mut Lobby, time: u64) -> Vec<Action> {
    lobby.tick(Duration::from_millis(time), true, false)
}

#[test]
fn reject_unknown_short_or_old_advertisements_and_incomplete_reports() {
    let mut bytes = [0x53, 0x05, 1, 0, 3, 0x7e, 5, 0x66, 0x20];
    for (pid, kind) in [
        (0x66, Kind::Right),
        (0x67, Kind::Left),
        (0x69, Kind::Pro),
        (0x73, Kind::GameCube),
    ] {
        bytes[7] = pid;
        assert_eq!(Kind::from_advertisement(&bytes), Some(kind));
    }
    bytes[7] = 7;
    assert_eq!(Kind::from_advertisement(&bytes), None);
    bytes[7] = 0x66;
    assert_eq!(Kind::from_advertisement(&bytes[..8]), None);
    bytes[0] = 0x4c;
    assert_eq!(Kind::from_advertisement(&bytes), None);
    let mut lobby = Lobby::default();
    for n in 0..16 {
        assert!(JoyCon2Report::decode(&FIRST[..n]).is_none());
        assert!(!lobby.switch2_report(7, Kind::Right, &FIRST[..n]));
    }
    assert_eq!(lobby.connected_count(), 0);
    let decoded = JoyCon2Report::decode(&FIRST).unwrap();
    assert_eq!(decoded.counter, 0xbbf);
    assert_eq!(decoded.buttons, 0xe000_0000);
    assert_eq!(decoded.left, [2047, 2047]);
    assert_eq!(decoded.right, [2130, 2044]);
    assert_eq!(
        light_command(13),
        [9, 0x91, 1, 7, 0, 8, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0]
    );
}

#[test]
fn each_button_matches_the_physical_orientation_and_unused_bits_stay_silent() {
    use Grip::*;
    let right = [
        (3, 1),
        (1, 2),
        (2, 3),
        (0, 4),
        (10, 5),
        (5, 7),
        (4, 8),
        (12, 15),
        (9, 16),
    ];
    let left = [
        (19, 1),
        (16, 2),
        (17, 3),
        (18, 4),
        (11, 5),
        (21, 7),
        (20, 8),
        (13, 15),
        (8, 16),
    ];
    let upright = [
        (2, 1),
        (3, 2),
        (0, 3),
        (1, 4),
        (11, 5),
        (10, 6),
        (22, 7),
        (6, 8),
        (17, 11),
        (16, 12),
        (19, 13),
        (18, 14),
        (8, 15),
        (9, 16),
    ];
    for (grip, table, triggers) in [
        (SidewaysRight, right.as_slice(), [6, 7]),
        (SidewaysLeft, left.as_slice(), [22, 23]),
        (Upright, upright.as_slice(), [23, 7]),
    ] {
        for bit in 0..32 {
            let sample = grip.sample((1 << bit) | 0xe000_0000, [0.; 2], [0.; 2]);
            let wanted = table
                .iter()
                .find(|(src, _)| *src == bit)
                .map_or(0, |(_, dest)| 1 << dest);
            assert_eq!(sample.buttons, wanted);
            assert_eq!(
                sample.axes[4..],
                triggers.map(|index| if index == bit { 1.0 } else { 0.0 })
            );
        }
    }
    assert_eq!(Grip::single(Kind::Pro), Upright);
    assert_eq!(Grip::single(Kind::GameCube), Upright);
    assert_eq!(Grip::single(Kind::Right), SidewaysRight);
    assert_eq!(Grip::single(Kind::Left), SidewaysLeft);
    assert_eq!(
        SidewaysLeft.sample(0, [0.75, -0.5], [0.; 2]).axes[..2],
        [0.5, 0.75]
    );
}

#[test]
fn learn_center_and_independent_travel_in_all_four_directions() {
    let mut stick = JoyCon2Stick::default();
    assert_eq!(stick.normalize([3000, 2048]), [0., 0.]);
    assert_eq!(stick.normalize([2048, 2048]), [0., 0.]);
    assert_eq!(stick.normalize([2098, 2048]), [0., 0.]);
    assert_eq!(stick.normalize([2548, 2048]), [0.5, 0.]);
    assert_eq!(stick.normalize([3448, 2048]), [1., 0.]);
    assert_eq!(stick.normalize([2748, 2048]), [0.5, 0.]);
    assert_eq!(stick.normalize([1548, 1048]), [-0.5, -1.]);
    let mut right = JoyCon2Stick::default();
    right.normalize([2130, 2044]);
    let push = right.normalize([1076, 2316]);
    let sideways = Grip::SidewaysRight.sample(0, [0.; 2], push);
    assert_eq!(sideways.axes[..2], [0.272, 1.0]);
}

#[test]
fn a_pair_uses_both_sticks_and_releases_the_surviving_half_on_disconnect() {
    let mut lobby = Lobby::default();
    assert!(lobby.switch2_report(10, Kind::Right, &report(RIGHT)));
    assert!(lobby.switch2_report(13, Kind::Left, &report(LEFT)));
    assert_eq!(
        tick(&mut lobby, 0),
        [Action::Paired {
            left: 13,
            right: 10
        }]
    );
    assert_eq!(lobby.connected_count(), 1);
    assert_eq!(lobby.parts(13), &[13, 10]);
    assert_eq!(lobby.parts(10), &[13, 10]);
    assert_eq!(
        lobby.scene(Duration::ZERO).waiting[0].name,
        "Joy-Con 2 pair"
    );
    lobby.switch2_report(10, Kind::Right, &report(0));
    lobby.switch2_report(13, Kind::Left, &report(0));
    tick(&mut lobby, 4);
    lobby.switch2_report(10, Kind::Right, &report(A));
    assert_eq!(
        tick(&mut lobby, 8),
        [Action::Joined {
            slot: 0,
            id: 13,
            reclaimed: false
        }]
    );
    lobby.switch2_report(10, Kind::Right, &report(0));
    tick(&mut lobby, 12);
    let mut left = report((1 << 17) | (1 << 23));
    left[10..13].copy_from_slice(&[0xe8, 0x0b, 0x80]); // 3048,2048
    let mut right = report(A | HOME);
    right[13..16].copy_from_slice(&[0, 0x88, 0x41]); // 2048,1048
    lobby.switch2_report(13, Kind::Left, &left);
    lobby.switch2_report(10, Kind::Right, &right);
    tick(&mut lobby, 16);
    let sample = lobby.slots()[0].sample;
    assert_eq!(sample.buttons, (1 << 2) | (1 << 11));
    assert_eq!(sample.axes, [1., 0., 0., -1., 1., 0.]);
    assert_eq!(lobby.disconnect(13), Some(0));
    assert!(lobby.slots()[0].reserved);
    assert!(lobby.slots()[0].sample.is_neutral());
    assert_eq!(lobby.parts(10), &[10]);
    assert!(lobby.parts(13).is_empty());
    assert!(tick(&mut lobby, 20).is_empty());
    lobby.switch2_report(10, Kind::Right, &report(0));
    tick(&mut lobby, 24);
    lobby.switch2_report(10, Kind::Right, &report(A));
    assert_eq!(
        tick(&mut lobby, 28),
        [Action::Joined {
            slot: 0,
            id: 10,
            reclaimed: true
        }]
    );
}

#[test]
fn pair_gesture_never_takes_a_joined_half_or_a_native_device() {
    let mut lobby = Lobby::default();
    lobby.switch2_report(1, Kind::Right, &report(0));
    lobby.switch2_report(1, Kind::Right, &report(A));
    tick(&mut lobby, 0);
    assert_eq!(lobby.slot(1), Some(0));
    lobby.switch2_report(2, Kind::Left, &report(LEFT));
    lobby.switch2_report(1, Kind::Right, &report(RIGHT));
    assert!(tick(&mut lobby, 4).is_empty());
    assert_eq!(lobby.connected_count(), 2);
    assert!(!lobby.connect(1, "Xbox", "", "", PadReading::default()));
    assert!(!lobby.read(1, PadReading::default()));
    assert!(!lobby.switch2_report(1, Kind::Pro, &report(0)));
    assert!(lobby.connect(3, "Xbox", "", "", PadReading::default()));
    assert!(!lobby.switch2_report(3, Kind::Right, &report(RIGHT)));
    lobby.switch2_report(4, Kind::Right, &report(RIGHT));
    assert_eq!(tick(&mut lobby, 8), [Action::Paired { left: 2, right: 4 }]);
    assert_eq!(lobby.slot(1), Some(0));
    assert_eq!(lobby.disconnect(4), None);
    assert_eq!(lobby.parts(2), &[2]);
}

#[test]
fn gamecube_uses_home_for_view_while_pro_ignores_it() {
    for (kind, expected) in [(Kind::GameCube, VIEW), (Kind::Pro, 0)] {
        let mut lobby = Lobby::default();
        lobby.switch2_report(1, kind, &report(0));
        lobby.switch2_report(1, kind, &report(A));
        tick(&mut lobby, 0);
        lobby.switch2_report(1, kind, &report(0));
        tick(&mut lobby, 4);
        lobby.begin_session(Duration::from_millis(6), 8);
        lobby.switch2_report(1, kind, &report(HOME | PLUS));
        tick(&mut lobby, 8);
        assert_eq!(lobby.slots()[0].sample.buttons, MENU | expected);
    }
}

#[test]
fn practice_has_device_specific_hints_and_cannot_merge_two_halves() {
    let mut lobby = Lobby::default();
    for (index, kind) in [Kind::Left, Kind::Right, Kind::GameCube, Kind::Pro]
        .into_iter()
        .enumerate()
    {
        assert!(lobby.switch2_report(index as u64 + 1, kind, &report(0)));
    }
    let scene = lobby.scene(Duration::ZERO);
    let left = &scene.waiting[0];
    let right = &scene.waiting[1];
    let cube = &scene.waiting[2];
    assert!(left.join_hint().contains("arrow"));
    assert_eq!(
        &left.check_labels()[..8],
        &["←", "↓", "↑", "→", "SL", "SR", "L", "ZL"]
    );
    assert_eq!(
        &right.check_labels()[..8],
        &["A", "X", "B", "Y", "SL", "SR", "R", "ZR"]
    );
    assert_eq!(cube.check_labels()[1], "A");
    assert_eq!(&cube.check_labels()[14..16], &["Home", "Start"]);
    assert_eq!(scene.waiting[3].model(), "Switch 2 Pro");
    let mut test = couch_input::ButtonCheck::new(1);
    test.observe(&lobby, true);
    lobby.switch2_report(1, Kind::Left, &report(LEFT | 1 << 19));
    lobby.switch2_report(2, Kind::Right, &report(RIGHT));
    assert!(lobby.tick(Duration::ZERO, false, false).is_empty());
    assert_eq!(lobby.connected_count(), 4);
    test.observe(&lobby, true);
    assert_eq!(test.response(0), couch_input::Response::Pressed);
    assert_eq!(test.response(6), couch_input::Response::Pressed);
    lobby.switch2_report(3, Kind::GameCube, &report(A));
    let updated = lobby.scene(Duration::ZERO);
    assert_eq!(
        updated.waiting[2].pressed_faces,
        [false, true, false, false]
    );
}

#[test]
fn leaving_a_check_with_shoulders_held_does_not_pair_the_players() {
    let mut lobby = Lobby::default();
    lobby.switch2_report(2, Kind::Left, &report(LEFT));
    lobby.switch2_report(3, Kind::Right, &report(RIGHT));
    assert!(lobby.tick(Duration::ZERO, false, false).is_empty());
    assert!(tick(&mut lobby, 4).is_empty());
    assert!(tick(&mut lobby, 500).is_empty());
    assert_eq!(lobby.connected_count(), 2);
    lobby.switch2_report(2, Kind::Left, &report(0));
    lobby.switch2_report(3, Kind::Right, &report(0));
    tick(&mut lobby, 504);
    lobby.switch2_report(2, Kind::Left, &report(LEFT));
    lobby.switch2_report(3, Kind::Right, &report(RIGHT));
    assert_eq!(
        tick(&mut lobby, 508),
        [Action::Paired { left: 2, right: 3 }]
    );
}
