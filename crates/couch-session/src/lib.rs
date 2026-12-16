//! One player session per private profile, with an independent supervisor.
//! The caller retains the setup layer's launcher lock until tick returns an
//! exit report. Dropping a live Session requests an emergency shutdown.

mod backup;
mod config;
mod files;
mod input;
mod lease;
mod player;
mod run;
mod saves;
mod telemetry;

pub use input::{InputChannel, PlayerInput, capture_ticks};
pub use lease::recover;
pub use player::PlayerBridge;

/// Exit values reserved for the self-contained player sample. A signal,
/// unexpected error or launch failure cannot stand in for a completed step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SampleFailure {
    ControlsAndSound = 70,
    Pictures = 71,
}

impl SampleFailure {
    pub fn from_status(status: Option<i32>) -> Option<Self> {
        [Self::ControlsAndSound, Self::Pictures]
            .into_iter()
            .find(|step| Some(*step as i32) == status)
    }
}

use std::{
    fmt, io,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

#[derive(Debug)]
pub struct SessionError(String);

impl SessionError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}
impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SessionError {}
impl From<io::Error> for SessionError {
    fn from(e: io::Error) -> Self {
        let text = match e.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::WouldBlock => e.to_string(),
            io::ErrorKind::NotFound => {
                "A required file is missing. Reopen setup and check the selected files.".into()
            }
            io::ErrorKind::PermissionDenied => {
                "Smash Couch needs access to its private files. Check the folder permissions."
                    .into()
            }
            io::ErrorKind::AlreadyExists => {
                "A previous file is in the way. Close the game and reopen Smash Couch.".into()
            }
            io::ErrorKind::StorageFull => {
                "Your Mac is out of space. Make room for the game and its saves.".into()
            }
            _ => format!("Smash Couch could not complete a local file or player operation ({e})."),
        };
        Self::new(text)
    }
}
impl From<serde_json::Error> for SessionError {
    fn from(_: serde_json::Error) -> Self {
        Self::new("A settings or game record could not be read.")
    }
}

type Result<T> = std::result::Result<T, SessionError>;

fn utc() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// All paths and the seed digest must come from the signed setup gate.
/// The slot count covers the highest occupied or held seat in the lobby.
#[derive(Clone, Debug)]
pub struct LaunchOptions {
    pub root: PathBuf,
    pub runtime_app: PathBuf,
    /// Already-open, checked regular file. No game path goes into process arguments.
    pub game: Arc<std::fs::File>,
    pub seed_sha256: String,
    pub player_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionStatus {
    Running,
    Stopping(String),
    NeedsAttention(String),
    Finished,
}

#[derive(Clone, Debug)]
pub struct SessionExit {
    pub success: bool,
    pub message: String,
    pub backup: Option<PathBuf>,
}

struct Control {
    status: Mutex<SessionStatus>,
    stop: AtomicBool,
    return_to_lobby: AtomicBool,
}

impl Control {
    fn status(&self, status: SessionStatus) {
        *lock(&self.status) = status;
    }
}

pub struct Session {
    pid: u32,
    input: InputChannel,
    control: Arc<Control>,
    worker: Option<JoinHandle<Result<SessionExit>>>,
}

fn worker_error() -> SessionError {
    SessionError::new(
        "The launcher lost contact with the game. Close the player before reopening Smash Couch.",
    )
}

impl Session {
    /// A dedicated worker owns the process from creation through cleanup.
    /// No supervision thread is created after the settings have changed.
    pub fn spawn(options: LaunchOptions) -> Result<Self> {
        let control = Arc::new(Control {
            status: Mutex::new(SessionStatus::Running),
            stop: AtomicBool::new(false),
            return_to_lobby: AtomicBool::new(false),
        });
        let peer = control.clone();
        let (send, ready) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("couch-session".into())
            .spawn(move || {
                let active = run::Active::start(options)?;
                if send.send((active.pid(), active.input())).is_err() {
                    peer.stop.store(true, Ordering::Release);
                }
                drop(send);
                Ok(active.supervise(peer))
            })?;
        match ready.recv() {
            Ok((pid, input)) => Ok(Self {
                pid,
                input,
                control,
                worker: Some(worker),
            }),
            Err(_) => Err(match worker.join() {
                Ok(Err(error)) => error,
                _ => worker_error(),
            }),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn input(&self) -> InputChannel {
        self.input.clone()
    }

    /// Ask the game to save and close through its ordinary frame loop.
    /// The supervisor continues checking memory until the child exits.
    pub fn request_return(&self) {
        self.control.return_to_lobby.store(true, Ordering::Release);
    }

    /// Emergency stop. Use request_return for a normal trip back to the lobby.
    pub fn request_stop(&self) {
        self.control.stop.store(true, Ordering::Release);
    }

    pub fn status(&self) -> SessionStatus {
        if self.worker.as_ref().is_none_or(JoinHandle::is_finished) {
            SessionStatus::Finished
        } else {
            lock(&self.control.status).clone()
        }
    }

    /// Poll without waiting for the game or its backup. Returns one exit
    /// report after the worker has finished releasing every owned resource.
    pub fn tick(&mut self) -> Option<SessionExit> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        let result = self
            .worker
            .take()?
            .join()
            .unwrap_or_else(|_| Err(worker_error()));
        Some(result.unwrap_or_else(|error| SessionExit {
            success: false,
            message: error.to_string(),
            backup: None,
        }))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.request_stop();
        }
    }
}
