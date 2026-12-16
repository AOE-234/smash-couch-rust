//! A short on-screen guide for each connection route. Reading this page
//! cannot start a scan or ask for Bluetooth access.

use crate::app::{CONTROLLERS, PAIR, SWITCH_TWO};
use couch_window::{ACCENT, Form, INK, MUTED, PANEL};

pub const FIRST: isize = 70;
pub const LAST: isize = FIRST + GUIDES.len() as isize - 1;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guide(usize);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Route {
    Mac,
    Search,
    Cable,
}

struct Steps {
    label: &'static str,
    title: &'static str,
    route: Route,
    instructions: [&'static str; 3],
}
const GUIDES: [Steps; 7] = [
    Steps {
        label: "Xbox",
        title: "Xbox with Bluetooth",
        route: Route::Mac,
        instructions: [
            "Turn it on with the Xbox button. Hold the small button on top until the Xbox light flashes quickly.",
            "Choose Open Bluetooth below. On your Mac, find the controller and click Connect.",
            "Return to Smash Couch. Press A once and let go. Look for your player card.",
        ],
    },
    Steps {
        label: "PlayStation",
        title: "PS4, PS5 or Access",
        route: Route::Mac,
        instructions: [
            "Unplug the cable. Hold PS and Share on PS4, PS and Create on PS5, or PS and Profile on Access. Wait for a flashing light.",
            "Choose Open Bluetooth below. Click Connect next to the controller on your Mac.",
            "Come back and press the cross button (✕). On Access, try a button you assigned in your profile.",
        ],
    },
    Steps {
        label: "Switch Pro",
        title: "Original Switch Pro",
        route: Route::Mac,
        instructions: [
            "Look beside the charging port. Hold the small sync button until the row of lights starts moving.",
            "Choose Open Bluetooth below. On your Mac, click Connect next to the Pro Controller.",
            "Return here and press A. For a Switch 2 Pro, use the Switch 2 guide instead.",
        ],
    },
    Steps {
        label: "Joy-Con",
        title: "Original Joy-Con",
        route: Route::Mac,
        instructions: [
            "On the inside edge, hold the small round sync button until the lights move. Do this on each half you want to use.",
            "Choose Open Bluetooth. Click Connect beside each half. For one player using a pair, turn both on before joining.",
            "Come back and press A on the right half. If you use just one, try the right half sideways. The left alone is unfinished.",
        ],
    },
    Steps {
        label: "Switch 2",
        title: "Joy-Con 2 or Switch 2 Pro",
        route: Route::Search,
        instructions: [
            "Choose Find Switch 2 below. Allow Bluetooth if asked. Hold the small sync button until the lights move.",
            "For one player with two halves, hold L on the left and R on the right together before joining. Look for one card.",
            "For separate players, hold each half sideways. Tap an arrow on the left or A on the right. On a Pro, press A.",
        ],
    },
    Steps {
        label: "GameCube",
        title: "Wireless GameCube for Switch 2",
        route: Route::Search,
        instructions: [
            "This option is for the wireless Nintendo Switch 2 model. An original wired GameCube pad needs different equipment.",
            "Choose Find Switch 2. Allow Bluetooth if asked. Hold the controller’s sync button until the lights move.",
            "Press A to join. Choose Test on your card to check the controls. If the search ends, you can start it again.",
        ],
    },
    Steps {
        label: "USB or other",
        title: "Cable or another model",
        route: Route::Cable,
        instructions: [
            "Plug the controller into your Mac. Some cables only charge. Try a cable that also carries data.",
            "For wireless, use the maker’s pairing steps and your Mac’s Bluetooth settings. The Mac must recognize it as a controller.",
            "Choose Back to controllers and press a front button. Try Test buttons if you see it. The printed names can differ.",
        ],
    },
];

impl Guide {
    pub const FIRST: Self = Self(0);
    pub fn from_action(tag: isize) -> Option<Self> {
        (FIRST..=LAST)
            .contains(&tag)
            .then(|| Self((tag - FIRST) as usize))
    }
    pub fn action(self) -> isize {
        match GUIDES[self.0].route {
            Route::Mac => PAIR,
            Route::Search => SWITCH_TWO,
            Route::Cable => CONTROLLERS,
        }
    }
    pub fn show(self, v: &mut Form) {
        let selected = &GUIDES[self.0];
        v.label(
            [34., 60., 786., 47.],
            "Which controller do you have?",
            30.,
            0.43,
            INK,
        );
        v.label(
            [35., 111., 785., 36.],
            "Choose its name on the left, then follow the three steps.",
            17.,
            0.,
            MUTED,
        );
        for (i, g) in GUIDES.iter().enumerate() {
            let active = i == self.0;
            let title = if active {
                format!("✓  {}", g.label)
            } else {
                g.label.to_owned()
            };
            v.button(
                [28., 155. + i as f64 * 45., 199., 41.],
                &title,
                FIRST + i as isize,
                false,
                true,
            )
            .named(if active {
                format!("{} selected", g.label)
            } else {
                format!("Show {} instructions", g.label)
            });
        }
        v.panel([242., 153., 584., 316.], PANEL);
        v.label([265., 171., 545., 38.], selected.title, 22., 0.42, INK);
        for (i, line) in selected.instructions.iter().enumerate() {
            let top = 224. + i as f64 * 77.;
            v.label(
                [265., top, 30., 33.],
                &(i + 1).to_string(),
                19.,
                0.48,
                ACCENT,
            );
            v.label([297., top, 509., 69.], line, 16., 0., INK);
        }
        let cable = selected.route == Route::Cable;
        v.button(
            [26., 504., 215., 41.],
            "Back to controllers",
            CONTROLLERS,
            cable,
            true,
        );
        if !cable {
            let caption = if selected.route == Route::Search {
                "Find Switch 2"
            } else {
                "Open Bluetooth"
            };
            v.button([615., 504., 217., 41.], caption, self.action(), true, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_guides_route_to_the_right_connection_without_opening_it() {
        let actions = [PAIR, PAIR, PAIR, PAIR, SWITCH_TWO, SWITCH_TWO, CONTROLLERS];
        assert_eq!(GUIDES.len(), actions.len());
        for (i, action) in actions.into_iter().enumerate() {
            let g = Guide::from_action(FIRST + i as isize).unwrap();
            assert_eq!(g.action(), action);
            let mut v = Form::default();
            g.show(&mut v);
            assert!(
                GUIDES[i]
                    .instructions
                    .iter()
                    .all(|s| !s.is_empty() && s.chars().count() <= 142)
            );
        }
        assert!(Guide::from_action(FIRST - 1).is_none());
        assert!(Guide::from_action(LAST + 1).is_none());
        assert!(Guide::from_action(isize::MIN).is_none());
    }
}
