//! Verify the bundled helper, then ask it to run only its built-in sample.
//! This route is independent of game setup, saves and the live input channel.
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) fn resources() -> Result<PathBuf, String> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent()?.parent().map(|d| d.join("Resources")))
        .ok_or_else(|| "Open Smash Couch from the app in Applications.".to_owned())
}
fn command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--check-player")
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub(super) fn check() -> Result<(), String> {
    let player = couch_setup::verify_runtime(&resources()?).map_err(|e| e.to_string())?;
    let mut child = command(&player.executable).spawn().map_err(
        |_| "The built-in player couldn’t open. Keep your files and try a fresh copy of the app.",
    )?;
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success()=>return Ok(()),
            Ok(Some(_))=>return Err("The sample didn’t finish correctly. Your game and controllers aren’t part of this check. Keep your current app for playing.".into()),
            Ok(None) if Instant::now()<end=>std::thread::sleep(Duration::from_millis(20)),
            _=>{
                // Only this short-lived child is owned by the check.
                let _=child.kill();
                let _=child.wait();
                return Err("The player check took too long. Wait a moment and try again. You can still try controllers.".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_sample_command_has_no_game_path_profile_or_session_arguments() {
        let exe =
            Path::new("/Example.app/Contents/Helpers/CouchPlayer.app/Contents/MacOS/CouchPlayer");
        let cmd = command(exe);
        assert_eq!(cmd.get_program(), exe);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--check-player"]);
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
        assert_eq!(cmd.get_envs().count(), 0);
    }
}
