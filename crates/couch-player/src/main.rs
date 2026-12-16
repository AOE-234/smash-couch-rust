#![forbid(unsafe_code)]
mod check;
mod controls;
mod launch;
#[cfg(target_os = "macos")]
mod mac;

use couch_session::{PlayerBridge, PlayerInput};
use launch::Launch;
use ryubing_hid::Hid;
use ryubing_horizon::{COUNTER_HZ, Process, Run};
use std::{
    error::Error,
    process::ExitCode,
    time::{Duration, Instant},
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

const SLICE: u64 = 8192;
const POLL: Duration = Duration::from_millis(4);

struct Player {
    process: Process,
    hid: Hid,
    bridge: Option<PlayerBridge>,
    start: Instant,
    next_input: Duration,
    due: Duration,
    exit_requested: Option<Instant>,
    sampling: bool,
}

fn counter(elapsed: Duration) -> u64 {
    let value = elapsed.as_nanos() * u128::from(COUNTER_HZ) / 1_000_000_000;
    u64::try_from(value).unwrap_or(u64::MAX)
}
fn duration(ticks: u64) -> Duration {
    let nanos = (u128::from(ticks) * 1_000_000_000).div_ceil(u128::from(COUNTER_HZ));
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

impl Player {
    fn open(launch: Launch) -> Result<Self> {
        let (bridge, image) = match launch {
            Launch::Managed { data } => {
                let bridge = PlayerBridge::connect(&data)?;
                let image = launch::inherited_image(&bridge)?;
                (Some(bridge), image)
            }
            Launch::Standalone(file) => (None, launch::read_image(&file)?),
        };
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let mut process = Process::load_at(image, epoch.as_secs().try_into()?)?;
        #[cfg(target_os = "macos")]
        process.install_graphics(ryubing_metal::guest_graphics)?;
        if let Some(session) = &bridge {
            process.install_save_store(session.save_store()?)?;
        }
        let hid = Hid::new();
        process.set_input(hid.bytes())?;
        Ok(Self {
            process,
            hid,
            bridge,
            start: Instant::now(),
            next_input: Duration::ZERO,
            due: Duration::ZERO,
            exit_requested: None,
            sampling: false,
        })
    }
    fn request_exit(&mut self) -> Result<()> {
        if self.exit_requested.is_none() {
            self.process.request_exit()?;
            self.exit_requested = Some(Instant::now());
            self.due = Duration::ZERO;
        }
        Ok(())
    }
    /// One bounded guest slice. The window and return signal are serviced
    /// between slices even if the guest spins or sleeps indefinitely.
    fn advance(&mut self) -> Result<Option<Duration>> {
        let now = self.start.elapsed();
        if self
            .bridge
            .as_ref()
            .is_some_and(PlayerBridge::return_requested)
        {
            self.request_exit()?;
        }
        let active = self.process.wants_controllers();
        if now >= self.next_input || active != self.sampling {
            if let Some(bridge) = &self.bridge {
                bridge.health()?
            }
            if active || self.sampling {
                let values = if active && self.exit_requested.is_none() {
                    self.bridge
                        .as_ref()
                        .map(PlayerBridge::inputs)
                        .unwrap_or_default()
                } else {
                    [PlayerInput::default(); 8]
                };
                let pads = values.map(controls::pad);
                self.process.update_controllers(&mut self.hid, &pads)?;
            }
            self.sampling = active;
            self.next_input = now
                + if active {
                    POLL
                } else {
                    Duration::from_millis(25)
                };
        }
        if now >= self.due {
            match self.process.run(SLICE, counter(now))? {
                Run::Exited => return Ok(None),
                Run::WaitingUntil(ticks) => self.due = duration(ticks),
                // Yield to the host between compute-bound slices. Timestamp
                // after execution so a slow slice cannot consume its own rest.
                Run::Budget => self.due = self.start.elapsed() + Duration::from_millis(1),
            }
        }
        let wait = self
            .next_input
            .min(self.due)
            .saturating_sub(self.start.elapsed());
        Ok(Some(wait.max(Duration::from_micros(500))))
    }
}

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.as_slice() == [std::ffi::OsStr::new("--check-player")] {
        return match check::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(step) => ExitCode::from(step as u8),
        };
    }
    let result = Launch::parse(&args).map_err(Into::into).and_then(mac::run);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Smash Couch Player — {e}");
            ExitCode::FAILURE
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!("The Rust player needs an Apple Silicon Mac.");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kernel_ticks_round_up_sleep_deadlines() {
        assert_eq!(counter(Duration::from_secs(1)), 19_200_000);
        for ticks in [0, 1, 1111, 19_200_000, 68_000_000_000] {
            assert_eq!(counter(duration(ticks)), ticks);
        }
    }
}
