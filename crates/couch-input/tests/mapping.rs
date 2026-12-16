//! Independent mapping tables adapted from the 58.9.2 lobby checks.
use couch_input::{
    ControllerFamily, DIRECTION_BUTTONS, Lobby, LobbyStep, LobbyTone, PadLayout, PadReading,
    PadSample, TriggerLatch, VIEW, player_color, player_index, player_light, switch2_lights,
};
use std::time::Duration;

fn mapped(mask: u32, table: [u8; 10]) -> u32 {
    table
        .into_iter()
        .enumerate()
        .fold(0, |word, (index, dest)| {
            word | (((mask >> index) & 1) << dest)
        })
}

#[test]
fn every_named_button_direction_and_home_combination() {
    let analog = [0.25, -0.5, 0.75, -1.0, 0.6, 0.3];
    for mask in 0..1024 {
        let named = mapped(mask, [1, 2, 3, 4, 5, 6, 7, 8, 15, 16]);
        let nintendo = mapped(mask, [2, 1, 4, 3, 5, 6, 7, 8, 15, 16]);
        let single = mapped(mask, [1, 3, 2, 4, 5, 6, 7, 8, 15, 16]);
        for direction in 0..16_u32 {
            let (up, down, left, right) = (
                direction & 1 != 0,
                direction & 2 != 0,
                direction & 4 != 0,
                direction & 8 != 0,
            );
            let x = (i8::from(right) - i8::from(left)) as f32;
            let y = (i8::from(up) - i8::from(down)) as f32;
            let radius = if x != 0. && y != 0. { 0.70710677 } else { 1.0 };
            for home in [true, false] {
                let input = PadReading {
                    named: named | DIRECTION_BUTTONS,
                    home,
                    up,
                    down,
                    left,
                    right,
                    direction_x: x,
                    direction_y: y,
                    axes: analog,
                };
                let normal = PadSample::from_reading(input, PadLayout::Positional);
                let labels = PadSample::from_reading(input, PadLayout::LabelOrdered);
                let sideways = PadSample::from_reading(input, PadLayout::SidewaysRight);
                assert_eq!(normal.buttons, named | (direction << 11));
                assert_eq!(labels.buttons, nintendo | (direction << 11));
                assert_eq!(sideways.buttons, single | if home { VIEW } else { 0 });
                assert_eq!(normal.axes, analog);
                assert_eq!(labels.axes, analog);
                assert_eq!(sideways.axes, [x * radius, y * radius, 0.75, -1., 0.6, 0.3]);
            }
        }
    }
}

#[test]
fn original_right_joy_con_is_the_only_rotated_game_controller_layout() {
    use PadLayout::*;
    for (category, name, glyph, wanted) in [
        (
            "Xbox One",
            "Xbox Wireless Controller",
            "a.circle",
            Positional,
        ),
        (
            "DualSense",
            "DualSense Wireless Controller",
            "xmark.circle",
            Positional,
        ),
        (
            "DualShock 4",
            "DUALSHOCK 4 Wireless Controller",
            "xmark.circle",
            Positional,
        ),
        (
            "Switch Pro Controller",
            "Pro Controller",
            "a.circle",
            LabelOrdered,
        ),
        (
            "Nintendo Switch Joy-Con (L/R)",
            "Joy-Con (L/R)",
            "a.circle",
            LabelOrdered,
        ),
        (
            "Nintendo Switch Joy-Con (L)",
            "Joy-Con (L)",
            "a.circle",
            LabelOrdered,
        ),
        (
            "Nintendo Switch Joy-Con (R)",
            "Joy-Con (R)",
            "a.circle",
            SidewaysRight,
        ),
        (
            "Nintendo Switch Joy-Con (R)",
            "Joy-Con (R)",
            "b.circle",
            Positional,
        ),
        (
            "Nintendo Switch Joy-Con (R)",
            "Other",
            "a.circle",
            Positional,
        ),
    ] {
        assert_eq!(PadLayout::for_controller(category, name, glyph), wanted);
    }
    let reading = PadReading {
        direction_x: 0.5,
        direction_y: -0.5,
        ..Default::default()
    };
    assert!(PadSample::from_reading(reading, SidewaysRight).is_neutral());
}

#[test]
fn shield_hysteresis_distinguishes_a_fresh_pull_from_a_finger_at_rest() {
    let mut trigger = TriggerLatch::default();
    for i in 0..=100 {
        assert_eq!(trigger.step(i as f32 / 100.0), i >= 20);
    }
    for i in (0..=100).rev() {
        assert_eq!(trigger.step(i as f32 / 100.0), i > 50);
    }
    for (input, expected) in [
        (0.19, false),
        (0.2, true),
        (0.15, true),
        (0.10, false),
        (0.2, false),
        (0.25, true),
        (1.0, true),
        (0.45, false),
        (0.55, false),
        (0.45, false),
        (0.61, true),
        (0.5, false),
        (f32::NAN, false),
        (7.0, true),
        (f32::INFINITY, false),
        (-3.0, false),
    ] {
        assert_eq!(trigger.step(input), expected);
    }
}

#[test]
fn noisy_pulls_change_state_only_twice() {
    for peak in [0.35, 0.45, 0.5, 0.52, 0.58, 0.90, 1.0] {
        let mut latch = TriggerLatch::default();
        let mut changes = 0;
        for i in (0..=500).chain((0..500).rev()) {
            let before = latch.pressed();
            let value = peak * (i as f32 / 500.0) + (i as f32 * 7.1).sin() * 0.012;
            changes += usize::from(latch.step(value) != before);
        }
        assert_eq!(changes, 2);
        assert!(!latch.pressed());
    }
}

#[test]
fn player_names_and_controller_prompts_are_consistent() {
    use ControllerFamily::*;
    for (name, family, buttons) in [
        ("Xbox Wireless Controller", Xbox, Some(("Menu", "View"))),
        ("DualShock 4", PlayStation, Some(("Options", "Share"))),
        ("DualSense Edge", PlayStation, Some(("Options", "Create"))),
        ("Nintendo Switch Pro Controller", Nintendo, Some(("+", "−"))),
        ("Joy-Con (L)", Nintendo, None),
        ("Joy-Con (L/R)", Nintendo, Some(("+", "−"))),
        ("Joy-Con 2 (R)", Nintendo, Some(("+", "Home"))),
        ("Joy-Con 2 (L)", Nintendo, Some(("−", "Capture"))),
        ("GameCube Controller", Generic, Some(("Start", "Home"))),
        ("Game controller", Generic, Some(("Menu", "View"))),
    ] {
        assert_eq!(ControllerFamily::from_name(name), family);
        assert_eq!(family.shortcuts(name), buttons);
    }
    let mut lobby = Lobby::default();
    assert_eq!(lobby.scene(Duration::ZERO).step, LobbyStep::Connect);
    assert!(!lobby.set_label(8, "Player"));
    assert!(!lobby.set_label(0, "  "));
    assert!(!lobby.set_label(0, "broken\nline"));
    assert!(!lobby.set_label(0, &"q".repeat(49)));
    assert!(lobby.set_label(0, "  Pat  "));
    assert_eq!(lobby.labels()[0], "Pat");
    lobby.connect(
        7,
        "My Joy-Con",
        "Nintendo Switch Joy-Con (R)",
        "a.circle",
        PadReading::default(),
    );
    lobby.set_battery(7, Some(0.63), false);
    let scene = lobby.scene(Duration::ZERO);
    assert_eq!(scene.step, LobbyStep::Join);
    let pad = scene.guide().unwrap();
    assert_eq!(pad.leave, Some("Home"));
    assert_eq!(pad.battery_symbol(), Some("battery.75"));
    lobby.set_battery(7, Some(f32::NAN), true);
    assert_eq!(
        lobby
            .scene(Duration::ZERO)
            .guide()
            .unwrap()
            .battery_symbol(),
        None
    );
    lobby.begin_session(Duration::ZERO, 8);
    assert!(!lobby.set_label(0, "Change during a game"));
}

#[test]
fn indicator_patterns_and_ui_sounds() {
    assert_eq!(switch2_lights(None), 0);
    assert_eq!(player_index(None), -1);
    for (index, mask) in [1, 3, 7, 15, 9, 5, 13, 6].into_iter().enumerate() {
        assert_eq!(switch2_lights(Some(index)), mask);
        assert_eq!(
            player_index(Some(index)),
            if index < 4 { index as i32 } else { -1 }
        );
        let rgb = player_light(index);
        assert_eq!(rgb.into_iter().fold(0.0, f32::max), 1.0);
        assert_eq!(player_color(index), player_color(index + 8));
    }
    for tone in [LobbyTone::Join, LobbyTone::Leave, LobbyTone::Start] {
        let samples = tone.samples();
        assert_eq!(samples.first(), Some(&0.0));
        assert_eq!(samples.last(), Some(&0.0));
        assert!(samples.iter().all(|v| v.is_finite()));
        let peak = samples.iter().map(|v| v.abs()).fold(0., f32::max);
        assert!((peak - 0.2).abs() < 1e-5);
    }
}
