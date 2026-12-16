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

fn outcome(code: Option<i32>) -> Result<(), String> {
    use couch_session::SampleFailure;
    if code == Some(0) {
        return Ok(());
    }
    let reason = match SampleFailure::from_status(code) {
        Some(SampleFailure::ControlsAndSound) => {
            "The sample stopped during the controller and sound check. It didn’t reach the picture check."
        }
        Some(SampleFailure::Pictures) => {
            "The controller and sound check passed. The sample stopped while checking two pictures."
        }
        None => "The player closed before it could finish the sample.",
    };
    Err(format!(
        "{reason}\n\nThe sample uses its own data. You don’t need to change your files or reconnect anything. You can still choose Try controllers."
    ))
}

pub(super) fn check() -> Result<(), String> {
    let player = couch_setup::verify_runtime(&resources()?).map_err(|e| e.to_string())?;
    let mut child = command(&player.executable).spawn().map_err(
        |_| "The built-in player couldn’t open. Keep your files and try a fresh copy of the app.",
    )?;
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return outcome(status.code()),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                // Only this short-lived child is owned by the check.
                let _ = child.kill();
                let _ = child.wait();
                return Err("The player check took too long. Wait a moment and try again. You can still try controllers.".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_successful_exit_reports_both_checks_passed() {
        use couch_session::SampleFailure;
        assert!(outcome(Some(0)).is_ok());
        for (status, hint) in [
            (Some(SampleFailure::ControlsAndSound as i32), "didn’t reach"),
            (Some(SampleFailure::Pictures as i32), "two pictures"),
            (None, "before it could finish"),
            (Some(1), "before it could finish"),
            (Some(255), "before it could finish"),
        ] {
            assert!(outcome(status).unwrap_err().contains(hint));
        }
    }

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
