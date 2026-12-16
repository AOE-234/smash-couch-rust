use crate::app::*;
use couch_input::{Controller, Response, SlotPhase};
use couch_window::{ACCENT, Desktop, Form, INK, MUTED, PANEL};
use std::path::Path;

const READY: u32 = 0x193a3b;
const HINT: u32 = 0xf9d895;

fn clipped(s: &str, n: usize) -> String {
    let mut clean = s.chars().filter(|c| !c.is_control());
    let head: String = clean.by_ref().take(n).collect();
    if clean.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
fn file_name(p: Option<&Path>, saved: bool, empty: &str) -> String {
    if let Some(name) = p.and_then(Path::file_name) {
        clipped(&name.to_string_lossy(), 43)
    } else if saved {
        "Already saved on this Mac".into()
    } else {
        empty.into()
    }
}

pub fn help(d: &Desktop, page: Page) {
    let (title, body) = match page {
        Page::Files => (
            "What are these three files?",
            "Use only files you already have from your own Switch.\n\n1. The full game ends in .xci or .nsp. Leave it where it is. Reconnect its drive each time you check it.\n\n2. The file named prod.keys belongs to your Switch. Keep it private.\n\n3. Firmware is the Switch system software. Keep it in its original ZIP.\n\nThe app copies the last two items into a new folder on this Mac. Nothing is uploaded. You can skip this and try your controllers now.",
        ),
        Page::Lobby | Page::Playing | Page::Connect(_) => return,
        Page::Home => (
            "About this preview",
            "Try controllers shows the buttons you press. Check player runs a short, silent sample. Neither one needs game files.\n\nOptional setup remembers three files on this Mac so you can check what the player can read.\n\nKeep your original app if you want to play. Your old saves are left alone.",
        ),
    };
    d.message(title, body);
}

pub fn draw(d: &Desktop, m: &App) {
    let mut root = Form::default();
    let v = &mut root;
    v.label([34., 21., 154., 23.], "SMASH  COUCH", 15., 0.48, ACCENT);
    v.label([187., 23., 175., 22.], "RUST PREVIEW", 12., 0.27, MUTED);
    if m.working.is_none() && !matches!(m.page, Page::Playing | Page::Connect(_)) {
        if m.page == Page::Lobby && m.test.is_none() {
            v.button(
                [558., 13., 123., 35.],
                if m.prefs.sound {
                    "Sound on"
                } else {
                    "Sound off"
                },
                SOUND,
                false,
                true,
            );
        }
        v.button(
            [682., 13., 150., 35.],
            if m.page == Page::Lobby && m.test.is_none() {
                "Pairing help"
            } else {
                "How this works"
            },
            HELP,
            false,
            true,
        );
    }
    if let Some(task) = m.working {
        let (label, detail) = task.instructions();
        v.label([39., 160., 782., 58.], "Just a moment", 35., 0.45, INK);
        v.label([39., 223., 785., 95.], label, 21., 0., MUTED);
        v.label([39., 340., 764., 52.], detail, 16., 0., ACCENT);
    } else {
        match m.page {
            Page::Home => home(v, m),
            Page::Connect(guide) => guide.show(v),
            Page::Files => files(v, m),
            Page::Lobby => lobby(v, m),
            Page::Playing => playing(v, m),
        }
    }
    d.display(root);
}

fn home(v: &mut Form, m: &App) {
    v.label(
        [34., 69., 785., 56.],
        "Let’s get everyone connected",
        35.,
        0.44,
        INK,
    );
    v.label(
        [35., 126., 783., 50.],
        "Try a controller first. You don’t need a game or any other files for this step.",
        18.,
        0.,
        MUTED,
    );
    v.panel([33., 190., 792., 134.], READY);
    v.label([55., 212., 480., 32.], "Who’s playing?", 22., 0.43, INK);
    v.label(
        [55., 252., 493., 56.],
        "Connect up to eight controllers. See which buttons you press and give each player a name.",
        16.,
        0.,
        INK,
    );
    v.button(
        [595., 234., 210., 44.],
        "Try controllers",
        CONTROLLERS,
        true,
        true,
    );
    v.panel([33., 337., 792., 111.], PANEL);
    if m.saved.ready() {
        v.label([55., 353., 384., 30.], "Your saved files", 20., 0.36, INK);
        v.label(
            [55., 388., 382., 52.],
            "Check your game without a controller. This preview can’t play it yet.",
            15.,
            0.,
            MUTED,
        );
        v.button(
            [451., 369., 160., 44.],
            "Review files",
            SETUP,
            false,
            m.can_setup(),
        );
        v.button(
            [619., 369., 186., 44.],
            "Check game",
            CHECK_GAME,
            false,
            m.can_setup(),
        );
    } else {
        v.label(
            [55., 353., 510., 30.],
            "Set up your files later",
            20.,
            0.36,
            INK,
        );
        v.label(
            [55., 388., 499., 49.],
            "This preview can’t play the game yet. Keep your original Smash Couch app for playing.",
            15.,
            0.,
            MUTED,
        );
        v.button(
            [595., 369., 210., 44.],
            "Optional setup",
            SETUP,
            false,
            m.can_setup(),
        );
    }
    let caption = if !m.note.is_empty() {
        m.note.as_str()
    } else if m.checking_setup() {
        "Checking your saved files… You can try controllers now."
    } else if m.can_setup() {
        "Try a short, silent sample to check the player. No game files needed."
    } else {
        m.profile_error
            .as_deref()
            .unwrap_or("File setup is unavailable. You can still try a controller.")
    };
    v.label(
        [36., 482., 526., 75.],
        caption,
        15.,
        0.1,
        if m.can_setup() { MUTED } else { HINT },
    );
    v.button(
        [595., 482., 210., 44.],
        "Check player",
        CHECK_PLAYER,
        false,
        true,
    );
}

fn files(v: &mut Form, m: &App) {
    v.label([34., 61., 781., 47.], "Your three files", 31., 0.43, INK);
    v.label([35.,110.,785.,52.],"Optional for now. Choose files from your own Switch. We’ll remember your game’s location and copy the other two files to this Mac.",16.,0.,MUTED);
    let rows = [
        (
            "Full game",
            GAME,
            file_name(
                m.selected.game.as_deref().or(m.saved.game.as_deref()),
                false,
                "Choose the full .xci or .nsp file",
            ),
            m.selected.game.is_some() || m.saved.game.is_some(),
        ),
        (
            "Switch keys",
            KEYS,
            file_name(
                m.selected.keys.as_deref(),
                m.saved.keys,
                "Choose the file named prod.keys",
            ),
            m.selected.keys.is_some() || m.saved.keys,
        ),
        (
            "System software",
            FIRMWARE,
            file_name(
                m.selected.firmware.as_deref(),
                m.saved.firmware,
                "Choose your firmware ZIP. Leave it zipped.",
            ),
            m.selected.firmware.is_some() || m.saved.firmware,
        ),
    ];
    for (idx, (name, tag, description, chosen)) in rows.iter().enumerate() {
        let y = 170. + idx as f64 * 88.;
        v.panel([34., y, 792., 78.], if *chosen { READY } else { PANEL });
        v.label(
            [53., y + 12., 568., 26.],
            &format!("{}    {name}", idx + 1),
            17.,
            0.4,
            INK,
        );
        v.label(
            [85., y + 42., 541., 25.],
            description,
            14.,
            0.,
            if *chosen { ACCENT } else { MUTED },
        );
        v.button(
            [656., y + 19., 148., 40.],
            if *chosen { "Change…" } else { "Choose…" },
            *tag,
            false,
            true,
        )
        .named(format!(
            "{} {}",
            if *chosen { "Change" } else { "Choose" },
            name
        ));
    }
    v.label([36.,439.,775.,53.],if m.note.is_empty(){"Your files stay on this Mac. You can check controllers while the player is still being built."}else{&m.note},14.,0.,MUTED);
    v.button([27., 504., 100., 40.], "Back", HOME, false, true);
    v.button(
        [131., 504., 182., 40.],
        "Skip for now",
        CONTROLLERS,
        false,
        true,
    );
    v.button(
        [583., 504., 250., 40.],
        "Continue to controllers",
        IMPORT,
        true,
        m.selected_all(),
    );
}

fn battery(p: &Controller) -> String {
    p.battery
        .map(|n| {
            format!(
                " · {}%{}",
                (n.clamp(0., 1.) * 100.).round() as u32,
                if p.charging { " ↑" } else { "" }
            )
        })
        .unwrap_or_default()
}
fn lobby(v: &mut Form, m: &App) {
    if let Some((test, controller)) = m.checking() {
        show_test(v, test, controller);
        return;
    }
    let s = &m.scene;
    let headline = if s.joined_count == 0 {
        "Press a front button to join".to_owned()
    } else if s.joined_count == 1 {
        "1 player joined".into()
    } else {
        format!("{} players joined", s.joined_count)
    };
    v.label([34., 57., 582., 43.], &headline, 28., 0.42, INK);
    v.label(
        [660., 66., 170., 29.],
        &format!("{} connected", s.connected_count),
        15.,
        0.22,
        ACCENT,
    );
    let waiting = s.waiting.first();
    let hint = if !m.note.is_empty() {
        m.note.clone()
    } else if let Some(p) = waiting {
        format!("{} connected. {}", p.model(), p.join_hint())
    } else if let Some(desc) = m.scan.as_ref() {
        desc.clone()
    } else if s.joined_count == 0 {
        "Plug one in or choose Pairing help. Try A on Xbox or Switch, or ✕ on PlayStation.".into()
    } else {
        "Choose Test on your card to try every button. Choose Edit to change your name.".into()
    };
    let width = if waiting.is_some() { 642. } else { 790. };
    v.label(
        [35., 103., width, 46.],
        &clipped(&hint, 155),
        15.,
        0.,
        MUTED,
    );
    if waiting.is_some() {
        v.button(
            [682., 103., 146., 38.],
            "Test buttons",
            CHECK_WAITING,
            false,
            true,
        );
    }
    for slot in s.slots.iter().take(s.visible_slots.min(8)) {
        let i = slot.index;
        let x = 34. + (i % 4) as f64 * 200.;
        let y = 154. + (i / 4) as f64 * 142.;
        let ready = slot.controller.is_some();
        v.panel([x, y, 191., 133.], if ready { READY } else { PANEL });
        v.label(
            [x + 13., y + 11., 168., 25.],
            &clipped(&slot.label, 16),
            16.,
            0.4,
            if ready { INK } else { MUTED },
        );
        if let Some(p) = &slot.controller {
            let desc = format!("{}{}", p.model(), battery(p));
            v.label([x + 13., y + 38., 170., 21.], &desc, 12., 0., MUTED);
            let labels = p.face_labels();
            let key: Vec<_> = labels
                .iter()
                .zip(p.pressed_faces)
                .filter_map(|(label, down)| down.then_some(*label))
                .collect();
            let feedback = if slot.phase == SlotPhase::Releasing {
                "Let go to join".into()
            } else if !key.is_empty() {
                key.join("  +  ")
            } else if p.active {
                "Button pressed".into()
            } else if let Some(key) = p.leave {
                format!("Ready   ·   Leave = {key}")
            } else {
                "Ready".into()
            };
            v.label([x + 13., y + 66., 167., 24.], &feedback, 14., 0.27, ACCENT);
            for (offset, width, text, action) in [
                (4., 56., "Test", CHECK),
                (61., 53., "Edit", EDIT),
                (115., 72., "Leave", REMOVE),
            ] {
                v.button(
                    [x + offset, y + 93., width, 32.],
                    text,
                    action + i as isize,
                    false,
                    true,
                )
                .named(format!("{text}, player {}, {}", i + 1, slot.label));
            }
        } else {
            v.label(
                [x + 13., y + 52., 164., 52.],
                if slot.phase == SlotPhase::Reserved {
                    "Waiting to reconnect"
                } else {
                    "Open place"
                },
                14.,
                0.,
                MUTED,
            );
            if slot.phase == SlotPhase::Reserved {
                v.button(
                    [x + 9., y + 90., 153., 33.],
                    "Free this place",
                    REMOVE + i as isize,
                    false,
                    true,
                )
                .named(format!("Free player {}’s place", i + 1));
            }
        }
    }
    if s.visible_slots <= 4 {
        v.panel([34., 302., 791., 109.], PANEL);
        v.label(
            [52., 318., 745., 25.],
            "Room for up to eight people",
            17.,
            0.36,
            INK,
        );
        v.label([52.,353.,748.,50.],"For Switch 2, choose Find Switch 2. To use both Joy-Con 2 as one controller, hold L on the left half and R on the right half before joining.",15.,0.,MUTED);
    }
    v.label(
        [35., 445., 781., 46.],
        if m.saved.ready() {
            "Check game reads your saved game without starting it. You don’t need to join first."
        } else {
            "No files needed here. Use the original Mac preview when you want to play."
        },
        14.,
        0.,
        HINT,
    );
    v.button([26., 504., 94., 40.], "Home", HOME, false, true);
    v.button(
        [121., 504., 177., 40.],
        "Bluetooth settings",
        PAIR,
        false,
        true,
    );
    v.button(
        [301., 504., 170., 40.],
        if m.scan.is_some() {
            "Stop search"
        } else {
            "Find Switch 2"
        },
        SWITCH_TWO,
        false,
        true,
    );
    if m.saved.ready() {
        v.button(
            [485., 504., 133., 40.],
            "Files…",
            SETUP,
            false,
            m.can_setup(),
        );
        v.button(
            [624., 504., 208., 40.],
            "Check game",
            CHECK_GAME,
            true,
            m.can_setup(),
        );
    } else {
        v.button(
            [640., 504., 192., 40.],
            "Optional setup",
            SETUP,
            false,
            m.can_setup(),
        );
    }
}

pub fn check_help(d: &Desktop) {
    d.message(
        "Try your controller",
        "Press a button or move a stick. A dot means the button is down now. A check mark stays after you let go.\n\nSome controllers have fewer buttons. Nothing has to be checked off before you can go back. Generic controllers may use different names.\n\nThe Start and Leave buttons are safe to try here. Choose Done to return to your player card.",
    );
}

fn show_test(v: &mut Form, test: &couch_input::ButtonCheck, p: &Controller) {
    let title = format!("Try your {}", p.model());
    v.label([34., 57., 790., 45.], &title, 29., 0.43, INK);
    let message = if !test.ready() {
        "Let go of the buttons and sticks to begin."
    } else if p.start.is_none() {
        "Connect both halves to use a pair. This preview can’t name every button on the left half alone."
    } else {
        "Press a button or move a stick.   ●  Held now     ✓  Already tried"
    };
    v.label(
        [35., 104., 792., 43.],
        message,
        16.,
        0.04,
        if test.ready() { MUTED } else { HINT },
    );
    let names = p.check_labels();
    let mut row = 0;
    for (i, group) in names.as_chunks::<4>().0.iter().enumerate() {
        if group.iter().all(|s| s.is_empty()) {
            continue;
        }
        for (col, text) in group.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let (prefix, background, color) = match test.response(i * 4 + col) {
                Response::Pressed => ("●  ", ACCENT, 0x102824),
                Response::Seen => ("✓  ", READY, ACCENT),
                Response::Waiting => ("", PANEL, INK),
            };
            let x = 34. + col as f64 * 200.;
            let y = 153. + row as f64 * 48.;
            v.panel([x, y, 191., 42.], background);
            v.label(
                [x + 12., y + 10., 173., 25.],
                &format!("{prefix}{text}"),
                15.,
                0.30,
                color,
            )
            .named(format!(
                "{text}, {}",
                match test.response(i * 4 + col) {
                    Response::Pressed => "held down",
                    Response::Seen => "already tried",
                    Response::Waiting => "not tried yet",
                }
            ));
        }
        row += 1;
    }
    v.label(
        [36., 448., 786., 43.],
        "You can try Start and Leave safely here. It’s fine if your controller has fewer buttons.",
        15.,
        0.,
        MUTED,
    );
    v.button(
        [28., 504., 145., 40.],
        "Clear marks",
        RESET_CHECK,
        false,
        true,
    );
    if p.name.to_ascii_lowercase().contains("joy-con 2") {
        v.button(
            [180., 504., 179., 40.],
            "Find by vibration",
            IDENTIFY,
            false,
            true,
        );
    }
    v.button([650., 504., 181., 40.], "Done", FINISH_CHECK, true, true);
}

fn playing(v: &mut Form, m: &App) {
    v.label([35., 120., 790., 52.], "The player is open", 32., 0.42, INK);
    v.label(
        [35., 185., 785., 83.],
        "Leave Smash Couch open while you play. Come back here to return to the controller screen.",
        19.,
        0.,
        MUTED,
    );
    v.label([35., 292., 775., 97.], &m.note, 16., 0.2, ACCENT);
    if m.needs_attention {
        v.button(
            [302., 425., 235., 48.],
            "Close stuck player…",
            CLOSE_PLAYER,
            false,
            true,
        );
    }
    v.button(
        [33., 425., 248., 48.],
        "Return to controllers",
        BACK,
        true,
        true,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_only_the_file_name_and_limit_long_names() {
        assert_eq!(
            file_name(Some(Path::new("private/a.zip")), false, ""),
            "a.zip"
        );
        assert_eq!(clipped("a\nbcd", 2), "ab…");
        assert_eq!(file_name(None, false, "Choose a file"), "Choose a file");
        assert_eq!(file_name(None, true, ""), "Already saved on this Mac");
    }
}
