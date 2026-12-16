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
        let mut clock = ryubing_metal::pacing::Composer::default();
        let mut screen: Option<screen::Screen> = None;
        let mut foreground = true;
        let mut last_close_status = None;
        let mut sound: Option<ryubing_audio_mac::Output> = None;
        let mut stream = None;
        while autoreleasepool(|_| -> Result<bool> {
            let elapsed = player.start.elapsed();
            player.process.advance_clock(super::counter(elapsed));
            let visible = window.can_draw();
            if let Some(output) = screen.as_mut() {
                output.observe(&window, &mut player.process, visible);
            }
            if clock.tick(elapsed, |left| {
                screen.as_ref().map_or(0, |output| output.correction(left))
            }) {
                player.process.sample_peripherals()?;
                player.process.display_refresh();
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
            let ready = if let Some(output) = screen.as_mut() {
                visible && output.ready()?
            } else {
                visible
            };
            if ready && let Some(picture) = player.process.picture()? {
                if screen.is_none() {
                    screen = Some(screen::Screen::open(&window, player.start)?);
                }
                if let Some(output) = screen.as_mut() {
                    output.present(&picture, &window)?;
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
            // A sleeping guest can still wait on a display event. Wake for
            // the next guest tick even on a hidden or high-refresh screen.
            let wait = delay.min(clock.until_next(player.start.elapsed()));
            if let Some(output) = &screen
                && player.process.touch_active()
            {
                output.input(&window, &mut player.process, wait)?;
            } else {
                window.events(wait);
            }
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
