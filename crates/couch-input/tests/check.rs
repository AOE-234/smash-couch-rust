use couch_input::{
    ButtonCheck, ControllerFamily, Lobby, MENU, PadReading,
    Response::{Pressed, Seen, Waiting},
    VIEW,
};
use std::time::Duration;

fn connect(lobby: &mut Lobby, name: &str, category: &str, id: u64) {
    assert!(lobby.connect(id, name, category, "a.circle", PadReading::default()));
}

#[test]
fn each_button_and_stick_updates_only_its_own_tile() {
    let mut lobby = Lobby::default();
    connect(&mut lobby, "Xbox", "", 1);
    let labels = lobby.scene(Duration::ZERO).guide().unwrap().check_labels();
    assert_eq!(&labels[..8], &["A", "B", "X", "Y", "LB", "RB", "LT", "RT"]);
    for target in 0..24 {
        let mut check = ButtonCheck::new(1);
        assert_eq!(check.observe(&lobby, true), Some(true));
        let mut reading = PadReading::default();
        match target {
            0..=5 => reading.named = 1 << [1, 2, 3, 4, 7, 8][target],
            6..=7 => reading.axes[target - 2] = 0.7,
            8 => reading.up = true,
            9 => reading.down = true,
            10 => reading.left = true,
            11 => reading.right = true,
            12 => reading.named = 1 << 5,
            13 => reading.named = 1 << 6,
            14 => reading.named = VIEW,
            15 => reading.named = MENU,
            _ => {
                let axis = [1, 1, 0, 0, 3, 3, 2, 2][target - 16];
                reading.axes[axis] = [0.8, -0.9, -1., 0.94][target % 4];
            }
        }
        lobby.read(1, reading);
        assert_eq!(check.observe(&lobby, true), Some(true));
        assert_eq!(check.observe(&lobby, true), Some(false));
        for other in 0..24 {
            assert_eq!(
                check.response(other),
                if target == other { Pressed } else { Waiting },
                "{} vs {}",
                labels[target],
                labels[other]
            );
        }
        lobby.read(1, PadReading::default());
        assert_eq!(check.observe(&lobby, true), Some(true));
        assert_eq!(check.response(target), Seen);
        assert_eq!(check.response(usize::MAX), Waiting);
    }
}

#[test]
fn shortcut_practice_never_joins_starts_or_removes_a_player() {
    let mut lobby = Lobby::default();
    connect(&mut lobby, "Xbox", "", 1);
    let mut check = ButtonCheck::new(1);
    for joined in [false, true] {
        assert!(check.observe(&lobby, true).is_some());
        for named in [VIEW, 0, MENU, 0, 2, 0] {
            lobby.read(
                1,
                PadReading {
                    named,
                    ..Default::default()
                },
            );
            assert!(lobby.tick(Duration::from_secs(20), false, false).is_empty());
            assert!(check.observe(&lobby, true).is_some());
        }
        assert_eq!(lobby.slot(1), joined.then_some(0));
        lobby.tick(Duration::from_secs(21), true, false);
        if !joined {
            lobby.read(
                1,
                PadReading {
                    named: 2,
                    ..Default::default()
                },
            );
            lobby.tick(Duration::from_secs(22), true, false);
            lobby.read(1, PadReading::default());
            lobby.tick(Duration::from_secs(23), true, false);
            assert!(lobby.slots()[0].ready);
        }
    }
}

#[test]
fn held_buttons_noise_and_replacement_pads_do_not_count() {
    let mut lobby = Lobby::default();
    connect(&mut lobby, "DualShock 4", "", 1);
    let pad = lobby.scene(Duration::ZERO).waiting.remove(0);
    assert_eq!(
        &pad.check_labels()[..8],
        &["✕", "○", "□", "△", "L1", "R1", "L2", "R2"]
    );
    assert_eq!(&pad.check_labels()[14..16], &["Share", "Options"]);
    let mut check = ButtonCheck::new(1);
    let press = PadReading {
        named: 2,
        ..Default::default()
    };
    lobby.read(1, press);
    assert_eq!(check.observe(&lobby, true), Some(false));
    assert!(!check.ready());
    let idle = PadReading {
        axes: [0.03, -0.06, 0.15, 0.00, 0.00, 0.00],
        ..Default::default()
    };
    lobby.read(1, idle);
    check.observe(&lobby, true);
    assert!(check.ready());
    lobby.read(1, press);
    check.observe(&lobby, false);
    check.observe(&lobby, true);
    assert!(!check.ready());
    assert!((0..24).all(|i| check.response(i) == Waiting));
    lobby.disconnect(1);
    connect(&mut lobby, "DualShock 4", "", 2);
    assert!(check.observe(&lobby, true).is_none());
}

#[test]
fn a_macos_category_can_distinguish_the_single_left_half_from_a_pair() {
    let mut lobby = Lobby::default();
    connect(
        &mut lobby,
        "Nintendo Controller",
        "Nintendo Switch Joy-Con (L)",
        4,
    );
    connect(
        &mut lobby,
        "Nintendo Controller",
        "Nintendo Switch Joy-Con (L/R)",
        5,
    );
    let scene = lobby.scene(Duration::ZERO);
    assert_eq!(scene.waiting[0].model(), "Left Joy-Con");
    assert_eq!(scene.waiting[0].start, None);
    assert!(scene.waiting[0].join_hint().contains("right half"));
    assert_eq!(scene.waiting[1].model(), "Joy-Con pair");
    assert_eq!(scene.waiting[1].family, ControllerFamily::Nintendo);
    assert_eq!(&scene.waiting[1].check_labels()[14..16], &["−", "+"]);
}
