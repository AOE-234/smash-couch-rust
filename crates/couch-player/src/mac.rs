//! Mac player shell. Display the waiting screen only after a program is accepted.
mod screen;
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
        let refresh = couch_window::Refresh::new(&window);
        let mut screen: Option<screen::Screen> = None;
        let mut foreground = true;
        let mut last_close_status = None;
        let mut sound: Option<ryubing_audio_mac::Output> = None;
        let mut stream = None;
        while autoreleasepool(|_| -> Result<bool> {
            player
                .process
                .advance_clock(super::counter(player.start.elapsed()));
            if refresh.take() {
                player.process.display_refresh()
            }
            if foreground != window.is_front() {
                foreground = window.is_front();
                player.process.set_foreground(foreground)?;
            }
            let Some(delay) = player.advance()? else {
                return Ok(false);
            };
            let active = player.process.sound_stream();
            if stream != active {
                // Drop queued PCM before opening the next physical output.
                sound = None;
                stream = active;
            }
            if active.is_some() {
                if sound.is_none() {
                    sound = Some(ryubing_audio_mac::Output::open()?);
                }
                if let Some(output) = sound.as_mut() {
                    output.fill(|samples| -> Result<()> {
                        player.process.audio_samples(samples)?;
                        Ok(())
                    })?;
                }
            }
            let visible = window.can_draw();
            let ready = if let Some(output) = screen.as_mut() {
                output.ready(&mut player.process, visible)?
            } else {
                visible
            };
            if ready && let Some(picture) = player.process.picture()? {
                if screen.is_none() {
                    screen = Some(screen::Screen::open(&window, player.start)?);
                }
                if let Some(output) = screen.as_mut() {
                    output.present(&picture)?;
                }
            }
            if let Some(started) = player.exit_requested {
                let slow = started.elapsed() >= std::time::Duration::from_secs(3);
                if last_close_status != Some(slow) {
                    window.title(if slow {
                        "Still closing · Press Escape for more options"
                    } else {
                        "Waiting for the program to close…"
                    });
                    last_close_status = Some(slow);
                }
            }
            window.events(delay);
            while let Some(tag) = window.click() {
                if matches!(tag, QUIT | ESCAPE) {
                    if player
                        .exit_requested
                        .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(3))
                    {
                        if window.confirm_stop() {
                            return Err("The player was closed before the program finished.".into());
                        }
                    } else {
                        player.request_exit()?;
                    }
                }
            }
            Ok(true)
        })? {}
        if let Some(output) = screen.as_mut() {
            output.finish()?;
        }
        Ok(())
    })
}
