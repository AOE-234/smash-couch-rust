//! Player-side counterpart to Session. Call connect immediately on startup,
//! check health and return_requested on every frame, and drop after saving.

use crate::{
    Result, SessionError,
    config::{BACKUP, CONFIG, LIMIT, Settings, approved},
    files::{Dir, invalid},
    input::{self, Clock, PACKET_BYTES, PlayerInput, Receiver, capture_ticks},
    lease::Lease,
    lock,
    telemetry::{self, Sample},
};
use rustix::process::{Pid, getppid};
use std::{
    env, io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn variable(name: &str) -> Result<String> {
    env::var(name).map_err(|_| SessionError::new("Open Smash Couch to start a private game."))
}

fn parent_pid() -> Option<u32> {
    getppid()
        .map(Pid::as_raw_pid)
        .and_then(|pid| pid.try_into().ok())
}

struct QuitSignal(signal_hook_registry::SigId);

impl QuitSignal {
    fn install(requested: Arc<AtomicBool>) -> io::Result<Self> {
        // SAFETY: The signal handler performs only a lock-free atomic store.
        // All saving, joining and other work stays in the regular game loop.
        unsafe {
            signal_hook_registry::register(libc::SIGINT, move || {
                requested.store(true, Ordering::Release)
            })
            .map(Self)
        }
    }
}

impl Drop for QuitSignal {
    fn drop(&mut self) {
        signal_hook_registry::unregister(self.0);
    }
}

struct Worker {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
    done: Mutex<mpsc::Receiver<()>>,
}

impl Worker {
    fn start(name: &str, work: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (finished, done) = mpsc::sync_channel(1);
        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            work(flag);
            let _ = finished.send(());
        })?;
        Ok(Self {
            stop,
            handle,
            done: Mutex::new(done),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.handle.thread().unpark();
        // Do not hang a closing player if the kernel blocks a memory sample.
        // No detached work holds a reference to the game or the save files.
        let _ = lock(&self.done).recv_timeout(Duration::from_millis(500));
    }
}

pub struct PlayerBridge {
    profile: Dir,
    player_count: usize,
    input: Arc<Mutex<Receiver>>,
    quit: Arc<AtomicBool>,
    receiver: Worker,
    heartbeat: Worker,
    _signal: QuitSignal,
}

impl PlayerBridge {
    /// The private save backend keeps its own reference to this exact
    /// authenticated directory. Standalone programs do not get one.
    pub fn save_store(&self) -> io::Result<Box<dyn ryubing_fs::snapshot::Store>> {
        Ok(Box::new(crate::saves::PrivateSaves(
            self.profile.duplicate()?,
        )))
    }
    /// Open only the system folder in the authenticated profile, even if an
    /// ancestor directory has been renamed since the player connected.
    pub fn game_keys(&self) -> std::io::Result<std::fs::File> {
        self.profile
            .sub("system")?
            .owned()?
            .reader("prod.keys", false)
    }

    /// Accept only the exact profile assigned by this parent. Admit one
    /// socket and one heartbeat file, neither of which may already exist.
    pub fn connect(data: &Path) -> Result<Self> {
        let folder = Dir::open(data)?.owned()?;
        let root = Dir::open(
            data.parent()
                .ok_or_else(|| invalid("Missing profile folder."))?,
        )?
        .owned()?;
        let wrong_session =
            || SessionError::new("This game belongs to another session. Reopen Smash Couch.");
        let started = Instant::now();
        let lease = loop {
            let lease = Lease::read(&root)?;
            if Some(lease.launcher_pid) != parent_pid() {
                return Err(wrong_session());
            }
            match lease.child_pid {
                Some(pid) if pid == process::id() => break lease,
                None if started.elapsed() < Duration::from_secs(2) => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => return Err(wrong_session()),
            }
        };
        let profile = root.sub("Data")?.owned()?;
        if !profile.same_as(&folder)?
            || variable("SMASH_COUCH_REQUIRE_NATIVE_METAL")? != "1"
            || env::var_os("SMASH_COUCH_PRIVATE_DATA").as_deref() != Some(data.as_os_str())
        {
            return Err(wrong_session());
        }

        let count = variable("SMASH_COUCH_PLAYER_COUNT")?
            .parse::<usize>()
            .map_err(|_| wrong_session())?;
        let settings = Settings::new(
            root.read(BACKUP, LIMIT)?,
            &variable("SMASH_COUCH_SEED_SHA256")?,
            count,
        )?;
        let observed = folder.read(CONFIG, LIMIT)?;
        if observed != settings.prepared
            || !approved(&observed, &variable("SMASH_COUCH_CONFIG_SHA256")?)
        {
            return Err(wrong_session());
        }

        let frame = lease.telemetry_name();
        let nonce = variable("SMASH_COUCH_SELF_TELEMETRY_NONCE")?;
        input::decode(&nonce)?;
        if env::var_os("SMASH_COUCH_SELF_TELEMETRY_PATH").as_deref()
            != Some(data.join(&frame).as_os_str())
            || folder.kind(&frame)?.is_some()
        {
            return Err(wrong_session());
        }
        let token = input::decode(&variable("SMASH_COUCH_TOKEN")?)?;
        let path = PathBuf::from(variable("SMASH_COUCH_SOCKET")?);
        let socket_dir = input::socket_dir(&path)?;
        if socket_dir.kind("in")?.is_some() {
            return Err(wrong_session());
        }
        let socket = UnixDatagram::bind(&path)?;
        socket_dir.secure_socket()?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;

        let quit = Arc::new(AtomicBool::new(false));
        let signal = QuitSignal::install(quit.clone())?;
        let input = Arc::new(Mutex::new(Receiver::new(Clock::new()?, token, count)));
        let state = input.clone();
        let receiver = Worker::start("couch-input", move |stop| {
            let mut buffer = [0_u8; PACKET_BYTES + 1];
            while !stop.load(Ordering::Acquire) {
                match socket.recv(&mut buffer) {
                    Ok(PACKET_BYTES) => {
                        lock(&state).offer(&buffer[..PACKET_BYTES], capture_ticks());
                    }
                    Ok(_) => (),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::Interrupted
                        ) || e.raw_os_error() == Some(libc::EMSGSIZE) =>
                    {
                        ()
                    }
                    Err(_) => break,
                }
            }
        })?;

        let returning = quit.clone();
        let heartbeat = Worker::start("couch-memory", move |stop| {
            let mut previous: Option<Vec<u8>> = None;
            for sequence in 1..=u64::MAX {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if parent_pid() != Some(lease.launcher_pid) {
                    // A crashed launcher cannot supervise us. Give the player
                    // the same chance to save that an orderly return would.
                    returning.store(true, Ordering::Release);
                }
                let Ok(memory) = telemetry::footprint() else {
                    break;
                };
                let sample = Sample::new(&nonce, process::id(), sequence, memory);
                let Ok(next) = serde_json::to_vec(&sample) else {
                    break;
                };
                if stop.load(Ordering::Acquire)
                    || folder
                        .publish_frame(&frame, previous.as_deref(), &next)
                        .is_err()
                {
                    break;
                }
                previous = Some(next);
                thread::park_timeout(telemetry::PERIOD);
            }
        })?;
        Ok(Self {
            profile,
            player_count: count,
            input,
            quit,
            _signal: signal,
            receiver,
            heartbeat,
        })
    }

    pub fn player_count(&self) -> usize {
        self.player_count
    }

    pub fn return_requested(&self) -> bool {
        self.quit.load(Ordering::Acquire)
    }

    /// Consume at most one distinct transition per player per game frame.
    pub fn inputs(&self) -> [PlayerInput; 8] {
        if self.health().is_err() || self.return_requested() {
            return Default::default();
        }
        lock(&self.input).read(capture_ticks())
    }

    pub fn health(&self) -> Result<()> {
        if self.receiver.handle.is_finished() || self.heartbeat.handle.is_finished() {
            return Err(SessionError::new(
                "The connection to Smash Couch stopped. Close the game and reopen the app.",
            ));
        }
        Ok(())
    }
}
