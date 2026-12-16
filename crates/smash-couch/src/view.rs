use crate::app::*;
use couch_input::{Controller, SlotPhase};
use couch_window::{ACCENT, Desktop, INK, MUTED, NSView, PANEL};
use std::path::Path;

const READY: u32 = 0x193a3b;
const HINT: u32 = 0xf9d895;

fn device_label(p: &Controller) -> &'static str {
    let name = p.name.to_ascii_lowercase();
    for (needle, label) in [
        ("joy-con 2", "Joy-Con 2"),
        ("joy-con", "Joy-Con"),
        ("dualsense", "DualSense"),
        ("dualshock", "DualShock"),
        ("gamecube", "GameCube"),
        ("pro controller", "Switch Pro"),
        ("xbox", "Xbox"),
    ] {
        if name.contains(needle) {
            return label;
        }
    }
    p.family.display_name()
}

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
            "Use only files you already have from your own Switch.\n\n1. The full game ends in .xci or .nsp. Leave it where it is. Reconnect its drive each time you play.\n\n2. The file named prod.keys belongs to your Switch. Keep it private.\n\n3. Firmware is the Switch system software. Keep it in its original ZIP.\n\nThe app copies the last two items into a new folder on this Mac. Nothing is uploaded. You can skip this and try your controllers now.",
        ),
        Page::Lobby | Page::Playing => (
            "How to connect a controller",
            "1. Plug in the controller with a data cable, or open Bluetooth settings and put the controller in pairing mode.\n\n2. Select its name on your Mac and return to this window.\n\n3. Press A or any of the four front buttons. On PlayStation, try the cross button. Each person gets a card here.\n\nWith a single Joy-Con, hold it sideways. For Joy-Con 2, choose Find Joy-Con 2 and allow Bluetooth when asked.\n\nA controller appearing here does not guarantee it will work in a game.",
        ),
        Page::Home => (
            "About this preview",
            "This is a new version of Smash Couch for Mac. It is still being built and has not been play-tested.\n\nYou can explore the controller screen without choosing any files. This version keeps its own settings separate from previous versions.\n\nKeep your original app if you want to play. Your old saves are left alone.",
        ),
    };
    d.message(title, body);
}

pub fn draw(d: &Desktop, m: &App) {
    let root = d.root();
    let v = &*root;
    d.label(v, [34., 21., 154., 23.], "SMASH  COUCH", 15., 0.48, ACCENT);
    d.label(v, [187., 23., 175., 22.], "RUST PREVIEW", 12., 0.27, MUTED);
    if m.working.is_none() && m.page != Page::Playing {
        if m.page == Page::Lobby {
            d.button(
                v,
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
        d.button(
            v,
            [682., 13., 150., 35.],
            "How this works",
            HELP,
            false,
            true,
        );
    }
    if let Some(label) = m.working {
        d.label(v, [39., 160., 782., 58.], "Just a moment", 35., 0.45, INK);
        d.label(v, [39., 223., 785., 95.], label, 21., 0., MUTED);
        d.label(
            v,
            [39., 340., 764., 52.],
            "Leave your drives connected until this step finishes.",
            16.,
            0.,
            ACCENT,
        );
    } else {
        match m.page {
            Page::Home => home(d, v, m),
            Page::Files => files(d, v, m),
            Page::Lobby => lobby(d, v, m),
            Page::Playing => playing(d, v, m),
        }
    }
    d.attach(v);
}

fn home(d: &Desktop, v: &NSView, m: &App) {
    d.label(
        v,
        [34., 69., 785., 56.],
        "Let’s get everyone connected",
        35.,
        0.44,
        INK,
    );
    d.label(
        v,
        [35., 126., 783., 50.],
        "Try a controller first. You don’t need a game or any other files for this step.",
        18.,
        0.,
        MUTED,
    );
    d.panel(v, [33., 190., 792., 134.], READY);
    d.label(v, [55., 212., 480., 32.], "Who’s playing?", 22., 0.43, INK);
    d.label(
        v,
        [55., 252., 493., 56.],
        "Connect up to eight controllers. See which buttons you press and give each player a name.",
        16.,
        0.,
        INK,
    );
    d.button(
        v,
        [595., 234., 210., 44.],
        "Try controllers",
        CONTROLLERS,
        true,
        true,
    );
    d.panel(v, [33., 337., 792., 111.], PANEL);
    d.label(
        v,
        [55., 353., 510., 30.],
        if m.saved.ready() {
            "Your three files are saved"
        } else {
            "Set up your files later"
        },
        20.,
        0.36,
        INK,
    );
    d.label(
        v,
        [55., 388., 499., 49.],
        "This preview can’t play the game yet. Keep your original Smash Couch app for playing.",
        15.,
        0.,
        MUTED,
    );
    d.button(
        v,
        [595., 369., 210., 44.],
        if m.saved.ready() {
            "Review files"
        } else {
            "Optional setup"
        },
        SETUP,
        false,
        m.can_setup(),
    );
    let caption = if !m.note.is_empty() {
        m.note.as_str()
    } else if m.checking_setup() {
        "Checking your saved files… You can try controllers now."
    } else if m.can_setup() {
        "Your old app, files and saves stay where they are."
    } else {
        m.profile_error
            .as_deref()
            .unwrap_or("File setup is unavailable. You can still try a controller.")
    };
    d.label(
        v,
        [36., 482., 766., 68.],
        caption,
        15.,
        0.1,
        if m.can_setup() { MUTED } else { HINT },
    );
}

fn files(d: &Desktop, v: &NSView, m: &App) {
    d.label(v, [34., 61., 781., 47.], "Your three files", 31., 0.43, INK);
    d.label(v,[35.,110.,785.,52.],"Optional for now. Choose files from your own Switch. We’ll remember your game’s location and copy the other two files to this Mac.",16.,0.,MUTED);
    let rows = [
        (
            "1    Full game",
            GAME,
            file_name(
                m.selected.game.as_deref().or(m.saved.game.as_deref()),
                false,
                "Choose the full .xci or .nsp file",
            ),
            m.selected.game.is_some() || m.saved.game.is_some(),
        ),
        (
            "2    Switch keys",
            KEYS,
            file_name(
                m.selected.keys.as_deref(),
                m.saved.keys,
                "Choose the file named prod.keys",
            ),
            m.selected.keys.is_some() || m.saved.keys,
        ),
        (
            "3    System software",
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
        d.panel(v, [34., y, 792., 78.], if *chosen { READY } else { PANEL });
        d.label(v, [53., y + 12., 568., 26.], name, 17., 0.4, INK);
        d.label(
            v,
            [85., y + 42., 541., 25.],
            description,
            14.,
            0.,
            if *chosen { ACCENT } else { MUTED },
        );
        d.button(
            v,
            [656., y + 19., 148., 40.],
            if *chosen { "Change…" } else { "Choose…" },
            *tag,
            false,
            true,
        );
    }
    d.label(v,[36.,439.,775.,53.],if m.note.is_empty(){"Your files stay on this Mac. You can check controllers while the player is still being built."}else{&m.note},14.,0.,MUTED);
    d.button(v, [27., 504., 100., 40.], "Back", HOME, false, true);
    d.button(
        v,
        [131., 504., 182., 40.],
        "Skip for now",
        CONTROLLERS,
        false,
        true,
    );
    d.button(
        v,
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
fn lobby(d: &Desktop, v: &NSView, m: &App) {
    let s = &m.scene;
    let headline = if s.joined_count == 0 {
        "Press a front button to join".to_owned()
    } else if s.joined_count == 1 {
        "1 player joined".into()
    } else {
        format!("{} players joined", s.joined_count)
    };
    d.label(v, [34., 57., 582., 43.], &headline, 28., 0.42, INK);
    d.label(
        v,
        [660., 66., 170., 29.],
        &format!("{} connected", s.connected_count),
        15.,
        0.22,
        ACCENT,
    );
    let hint = if !m.note.is_empty() {
        m.note.clone()
    } else if let Some(desc) = m.scan.as_ref() {
        desc.clone()
    } else if let Some(waiting) = s.waiting.first() {
        format!(
            "{} is connected. Press {} or another front button to join.",
            device_label(waiting),
            waiting.family.join_label()
        )
    } else if s.joined_count == 0 {
        "Plug one in or open Bluetooth settings below. Try A on Xbox or Switch, or ✕ on PlayStation.".into()
    } else {
        "Press the buttons and watch your card. Each new player gets a place of their own.".into()
    };
    d.label(
        v,
        [35., 103., 790., 46.],
        &clipped(&hint, 161),
        15.,
        0.,
        MUTED,
    );
    for slot in s.slots.iter().take(s.visible_slots.min(8)) {
        let i = slot.index;
        let x = 34. + (i % 4) as f64 * 200.;
        let y = 154. + (i / 4) as f64 * 142.;
        let ready = slot.controller.is_some();
        d.panel(v, [x, y, 191., 133.], if ready { READY } else { PANEL });
        d.label(
            v,
            [x + 13., y + 11., 168., 25.],
            &clipped(&slot.label, 16),
            16.,
            0.4,
            if ready { INK } else { MUTED },
        );
        if let Some(p) = &slot.controller {
            let desc = format!("{}{}", device_label(p), battery(p));
            d.label(v, [x + 13., y + 38., 170., 21.], &desc, 12., 0., MUTED);
            let labels = p.face_labels();
            let key: Vec<_> = labels
                .iter()
                .zip(p.pressed_faces)
                .filter_map(|(label, down)| down.then_some(*label))
                .collect();
            let feedback = if !key.is_empty() {
                key.join("  +  ")
            } else if p.active {
                "Button pressed".into()
            } else if slot.phase == SlotPhase::Releasing {
                "Let go to join".into()
            } else if let Some(key) = p.start {
                format!("Ready   ·   Start = {key}")
            } else {
                "Ready".into()
            };
            d.label(
                v,
                [x + 13., y + 66., 167., 24.],
                &feedback,
                14.,
                0.27,
                ACCENT,
            );
            let joy = p.name.to_lowercase().contains("joy-con 2");
            if joy {
                d.button(
                    v,
                    [x + 5., y + 93., 57., 32.],
                    "Edit",
                    EDIT + i as isize,
                    false,
                    true,
                );
                d.button(
                    v,
                    [x + 51., y + 93., 61., 32.],
                    "Find",
                    FIND + i as isize,
                    false,
                    true,
                );
            } else {
                d.button(
                    v,
                    [x + 6., y + 93., 97., 32.],
                    "Rename",
                    EDIT + i as isize,
                    false,
                    true,
                );
            }
            d.button(
                v,
                [x + 111., y + 93., 74., 32.],
                "Leave",
                REMOVE + i as isize,
                false,
                true,
            );
        } else {
            d.label(
                v,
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
                d.button(
                    v,
                    [x + 9., y + 90., 153., 33.],
                    "Free this place",
                    REMOVE + i as isize,
                    false,
                    true,
                );
            }
        }
    }
    if s.visible_slots <= 4 {
        d.panel(v, [34., 302., 791., 109.], PANEL);
        d.label(
            v,
            [52., 318., 745., 25.],
            "Room for up to eight people",
            17.,
            0.36,
            INK,
        );
        d.label(v,[52.,353.,748.,50.],"More places appear as you connect more controllers. Hold a single Joy-Con sideways. For a new Joy-Con 2, choose Find Joy-Con 2 below.",15.,0.,MUTED);
    }
    d.label(v,[35.,445.,781.,46.],if m.saved.ready(){"Your files are saved. You can check what the new player can read. Games aren’t playable yet."}else{"No files needed here. Use the original Mac preview when you want to play."},14.,0.,HINT);
    d.button(v, [26., 504., 94., 40.], "Home", HOME, false, true);
    d.button(
        v,
        [121., 504., 177., 40.],
        "Bluetooth settings",
        PAIR,
        false,
        true,
    );
    d.button(
        v,
        [301., 504., 170., 40.],
        "Find Joy-Con 2",
        SWITCH_TWO,
        false,
        true,
    );
    if m.saved.ready() {
        d.button(
            v,
            [485., 504., 133., 40.],
            "Files…",
            SETUP,
            false,
            m.can_setup(),
        );
        d.button(
            v,
            [624., 504., 208., 40.],
            "Check player",
            START,
            true,
            s.can_launch,
        );
    } else {
        d.button(
            v,
            [640., 504., 192., 40.],
            "Optional setup",
            SETUP,
            false,
            m.can_setup(),
        );
    }
}

fn playing(d: &Desktop, v: &NSView, m: &App) {
    d.label(
        v,
        [35., 120., 790., 52.],
        "The player is open",
        32.,
        0.42,
        INK,
    );
    d.label(
        v,
        [35., 185., 785., 83.],
        "Leave Smash Couch open while you play. Come back here to return to the controller screen.",
        19.,
        0.,
        MUTED,
    );
    d.label(v, [35., 292., 775., 97.], &m.note, 16., 0.2, ACCENT);
    if m.needs_attention {
        d.button(
            v,
            [302., 425., 235., 48.],
            "Close stuck player…",
            CLOSE_PLAYER,
            false,
            true,
        );
    }
    d.button(
        v,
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
