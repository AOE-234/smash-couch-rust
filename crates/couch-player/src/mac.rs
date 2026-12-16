//! Mac player shell. Display the waiting screen only after a program is accepted.
use super::{Launch, Player, Result};
use couch_window::{ACCENT, Desktop, ESCAPE, INK, MUTED, MainThreadMarker, QUIT, autoreleasepool};

pub fn run(launch: Launch) -> Result<()> {
    let main = MainThreadMarker::new().ok_or("Open the player on the Mac desktop.")?;
    let fullscreen = matches!(&launch, Launch::Managed { .. });
    let mut player = Player::open(launch)?;
    autoreleasepool(|_| {
        let window = Desktop::new(main, "Smash Couch Player", [960., 540.], true);
        let view = window.root();
        window.label(
            &view,
            [38., 45., 640., 32.],
            "SMASH COUCH     /     RUST PREVIEW",
            16.,
            0.35,
            ACCENT,
        );
        window.label(
            &view,
            [38., 176., 839., 56.],
            "Waiting for the first picture",
            34.,
            0.45,
            INK,
        );
        window.label(&view,[38.,244.,816.,81.],"The program has opened. Some graphics and system features are still missing. Press Escape to close the player.",18.,0.,MUTED);
        window.button(
            &view,
            [35., 376., 179., 44.],
            "Close player",
            QUIT,
            false,
            true,
        );
        window.attach(&view);
        window.show();
        if fullscreen {
            window.toggle_full_screen();
        }
        while autoreleasepool(|_| -> Result<bool> {
            let Some(delay) = player.advance()? else {
                return Ok(false);
            };
            window.events(delay);
            while let Some(tag) = window.click() {
                if matches!(tag, QUIT | ESCAPE) {
                    return Ok(false);
                }
            }
            Ok(window.is_open())
        })? {}
        Ok(())
    })
}
