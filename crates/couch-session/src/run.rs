use crate::{
    Control, InputChannel, LaunchOptions, Result, SessionError, SessionExit, SessionStatus, backup,
    config::{CONFIG, LIMIT, Settings, hash},
    files::Dir,
    input::{Endpoint, encode, secret},
    lease::{Lease, no_player},
    stamp,
    telemetry::{self, Reason, Watch},
    utc,
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{self, Child, Command, ExitStatus, Stdio},
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

struct Journal {
    name: String,
    content: Value,
    saved: Option<Vec<u8>>,
}

impl Journal {
    fn new(lease: &Lease, settings: &Settings) -> Self {
        Self {
            name: format!(
                "session-{}-{}.launch-receipt.json",
                stamp(),
                lease.session_id
            ),
            content: json!({
                "receiptVersion": 1, "sessionID": lease.session_id,
                "createdAtUTC": utc(), "launcherPID": process::id(), "appSignatureVerified": true,
                "seedConfigSHA256": hash(&settings.seed), "capacity": settings.count,
                "expectedPreparedConfigSHA256": hash(&settings.prepared),
                "expectedNativeRoundTripConfigSHA256": hash(&settings.canonical),
                "player": "CouchPlayer", "selfTelemetryFile": lease.telemetry_name(),
            }),
            saved: None,
        }
    }

    fn save(&mut self, root: &Dir, state: &str) -> Result<()> {
        self.content["updatedAtUTC"] = utc().into();
        self.content["state"] = state.into();
        let bytes = serde_json::to_vec_pretty(&self.content)?;
        match &self.saved {
            Some(previous) => root.replace(&self.name, previous, &bytes)?,
            None => root.create_file(&self.name, &bytes)?,
        }
        self.saved = Some(bytes);
        Ok(())
    }
}

struct Profile {
    path: PathBuf,
    root: Dir,
    data: Dir,
    guard: File,
    lease: Lease,
    settings: Settings,
    journal: Journal,
}

impl Profile {
    fn open(options: &LaunchOptions) -> Result<Self> {
        let root = Dir::open(&options.root)?.owned()?;
        let guard = root.lock_session()?;
        let data = root.sub("Data")?;
        let lease = Lease::new();
        let settings = Settings::new(
            data.read(CONFIG, LIMIT)?,
            &options.seed_sha256,
            options.player_count,
        )?;
        let mut journal = Journal::new(&lease, &settings);
        journal.save(&root, "preflight")?;
        Ok(Self {
            path: options.root.clone(),
            root,
            data,
            guard,
            lease,
            settings,
            journal,
        })
    }

    fn verify_identity(&self) -> Result<()> {
        self.root.verify_session_lock(&self.guard)?;
        self.lease.verify(&self.root)?;
        if !self.root.same_as(&Dir::open(&self.path)?.owned()?)?
            || !self.data.same_as(&self.root.sub("Data")?)?
        {
            return Err(SessionError::new(
                "The location of the game settings changed. Reopen Smash Couch.",
            ));
        }
        Ok(())
    }

    fn require_absent_frame(&self) -> Result<()> {
        if self.data.kind(self.lease.telemetry_name())?.is_some() {
            return Err(SessionError::new(
                "The game’s safety record already exists. Try starting again.",
            ));
        }
        Ok(())
    }

    fn launch(&mut self, command: &mut Command) -> Result<Child> {
        self.require_absent_frame()?;
        self.verify_identity()?;
        no_player()?;
        self.settings.apply(&self.root, &self.data)?;
        let prepared = self.data.read(CONFIG, LIMIT)?;
        self.journal.content["observedPreparedConfigSHA256"] = hash(&prepared).into();
        if prepared != self.settings.prepared {
            return Err(SessionError::new(
                "The controller settings changed before the game could start.",
            ));
        }
        self.journal.save(&self.root, "prepared")?;
        no_player()?;
        self.verify_identity()?;
        self.require_absent_frame()?;
        // No policy check, logging or other filesystem work between the
        // final exact settings comparison and creation of the one child.
        self.data.verify(CONFIG, &self.settings.prepared)?;
        command.spawn().map_err(Into::into)
    }

    fn restore(&mut self, child_exited: bool) -> Result<()> {
        self.verify_identity()?;
        let observed = self.data.read(CONFIG, LIMIT)?;
        let field = if child_exited {
            "observedConfigSHA256AtExit"
        } else {
            "observedConfigSHA256AtFailure"
        };
        self.journal.content[field] = hash(&observed).into();
        let form = self.settings.restore(&self.data, &observed, child_exited)?;
        self.journal.content["nativeRoundTripStatus"] = form.into();
        self.journal.content["rollbackOutcome"] = "seed_verified".into();
        Ok(())
    }

    fn release(&self, exited: Option<u32>) -> Result<()> {
        self.verify_identity()?;
        self.data.verify(CONFIG, &self.settings.seed)?;
        self.lease.release(&self.root, exited)
    }

    fn failed_start(&mut self, cause: SessionError) -> SessionError {
        self.journal.content["failure"] = cause.to_string().into();
        let restored = self.restore(false);
        if let Err(error) = &restored {
            self.journal.content["rollbackOutcome"] = error.to_string().into();
        }
        let saved = self.journal.save(&self.root, "refused_before_child");
        if let Err(error) = restored.and(saved).and_then(|_| self.release(None)) {
            return SessionError::new(format!(
                "{cause} Reopen Smash Couch to finish restoring the settings. {error}"
            ));
        }
        cause
    }
}

fn verified_executable(options: &LaunchOptions) -> Result<PathBuf> {
    let app = &options.runtime_app;
    let folder = app.join("Contents/MacOS");
    let executable = folder.join("CouchPlayer");
    if app.file_name().is_none_or(|name| name != "CouchPlayer.app")
        || !options.game.metadata()?.is_file()
    {
        return Err(SessionError::new(
            "Check the game and the player included with Smash Couch.",
        ));
    }
    Dir::open(&folder)?;
    let metadata = fs::symlink_metadata(&executable)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(SessionError::new(
            "The included player is missing or cannot start.",
        ));
    }
    // The setup gate already authenticated the package manifest. Repeat
    // the system signature check immediately before preparing the session.
    let signature = Command::new("/usr/bin/codesign")
        .env_clear()
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !signature.success() {
        return Err(SessionError::new(
            "The included player could not be verified. Get a fresh copy of Smash Couch.",
        ));
    }
    Ok(executable)
}

fn player_command(
    executable: &Path,
    game: &std::fs::File,
    profile: &Profile,
    channel: &InputChannel,
    nonce: &str,
) -> Result<Command> {
    let mut child = Command::new(executable);
    let data = profile.path.join("Data");
    child.current_dir(
        executable
            .parent()
            .ok_or_else(|| SessionError::new("Missing player folder."))?,
    );
    child
        .arg("-r")
        .arg(&data)
        .args(["--graphics-backend", "metal", "--fullscreen"])
        .arg("--game-stdin");
    // Only inherit the small set needed by a Mac application. Old debugging,
    // loader, library and emulation settings cannot override this session.
    child.env_clear();
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "__CF_USER_TEXT_ENCODING",
    ] {
        if let Some(value) = env::var_os(key) {
            child.env(key, value);
        }
    }
    child
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SMASH_COUCH_REQUIRE_NATIVE_METAL", "1")
        .env("SMASH_COUCH_PRIVATE_DATA", &data)
        .env(
            "SMASH_COUCH_CONFIG_SHA256",
            hash(&profile.settings.prepared),
        )
        .env("SMASH_COUCH_SEED_SHA256", hash(&profile.settings.seed))
        .env(
            "SMASH_COUCH_PLAYER_COUNT",
            profile.settings.count.to_string(),
        )
        .env(
            "SMASH_COUCH_SELF_TELEMETRY_PATH",
            data.join(profile.lease.telemetry_name()),
        )
        .env("SMASH_COUCH_SELF_TELEMETRY_NONCE", nonce)
        .env("SMASH_COUCH_SOCKET", &channel.path)
        .env("SMASH_COUCH_TOKEN", encode(channel.token()));
    for setting in [
        "MTL_DEBUG_LAYER",
        "MTL_SHADER_VALIDATION",
        "MTL_HUD_ENABLED",
        "MTL_CAPTURE_ENABLED",
        "MTLCAPTURE_WAIT_FOR_SIGNAL",
    ] {
        child.env(setting, "0");
    }
    let log = profile.root.writer(format!(
        "session-{}-{}.log",
        stamp(),
        profile.lease.session_id
    ))?;
    child
        .stdin(Stdio::from(game.try_clone()?))
        .stdout(log.try_clone()?)
        .stderr(log);
    Ok(child)
}

pub(crate) struct Active {
    profile: Profile,
    child: Child,
    endpoint: Endpoint,
    watch: Watch,
    started: Instant,
}

impl Active {
    pub fn start(options: LaunchOptions) -> Result<Self> {
        no_player()?;
        let executable = verified_executable(&options)?;
        let ram = telemetry::physical_ram()?;
        let mut profile = Profile::open(&options)?;
        let nonce = encode(secret()?);
        let endpoint = Endpoint::open()?;
        let mut command = player_command(
            &executable,
            &options.game,
            &profile,
            &endpoint.channel,
            &nonce,
        )?;
        profile.lease.acquire(&profile.root)?;
        let child = profile
            .launch(&mut command)
            .map_err(|e| profile.failed_start(e))?;
        let started = Instant::now();
        // There is no fallible return path after spawn. Session ownership
        // remains with this worker even if a later record cannot be saved.
        let watch = Watch::new(nonce, child.id(), ram);
        Ok(Self {
            profile,
            child,
            endpoint,
            watch,
            started,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    pub fn input(&self) -> InputChannel {
        self.endpoint.channel.clone()
    }

    fn record_started(&mut self) -> Result<()> {
        let pid = self.pid();
        let profile = &mut self.profile;
        profile.journal.content["childPID"] = pid.into();
        profile.lease.record_child(&profile.root, pid)?;
        profile.journal.save(&profile.root, "started")
    }

    fn record_watch(&mut self, state: &str) -> Result<()> {
        let p = &mut self.profile;
        p.journal.content["selfTelemetry"] = serde_json::to_value(&self.watch.summary)?;
        p.journal.save(&p.root, state)
    }

    pub fn supervise(mut self, control: Arc<Control>) -> SessionExit {
        let pid = self.pid();
        let telemetry_name = self.profile.lease.telemetry_name();
        let mut reason = self.record_started().err().map(|error| {
            self.profile.journal.content["failure"] = error.to_string().into();
            Reason::LauncherFailure
        });
        self.watch.summary.stop_reason = reason;
        let mut stopping = Stop::default();
        let mut returning = None;
        let mut next_sample = Duration::ZERO;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if pid > 0 && self.pid() == pid => (),
                _ => {
                    // Never signal or restore a profile without ownership.
                    self.endpoint.suspend();
                    control.status(SessionStatus::NeedsAttention(
                        "Could not confirm that the game closed. Close the player window to continue.".into()));
                    thread::sleep(telemetry::PERIOD);
                    continue;
                }
            }
            let now = self.started.elapsed();
            if reason.is_none() && control.stop.load(Ordering::Acquire) {
                reason = Some(Reason::RequestedStop);
            }
            if reason.is_none() && now >= next_sample {
                let frame = self.watch.read(&self.profile.data, &telemetry_name);
                let sampled = self.started.elapsed();
                reason = self.watch.observe(sampled, frame);
                next_sample = sampled + telemetry::PERIOD;
            }

            if let Some(why) = reason {
                match stopping.action(self.started.elapsed()) {
                    Action::Terminate => {
                        self.endpoint.suspend();
                        self.watch.summary.stop_reason = Some(why);
                        control.status(SessionStatus::Stopping(format!(
                            "{} Closing the game.",
                            why.message()
                        )));
                        let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
                        let _ = self.record_watch("stopping");
                    }
                    Action::Kill => {
                        let _ = self.child.kill();
                    }
                    Action::Hold => {
                        self.watch.summary.survivor_observed = true;
                        control.status(SessionStatus::NeedsAttention(
                            "The player is still open. Wait for it to finish or close its window."
                                .into(),
                        ));
                        let _ = self.record_watch("waiting_for_owned_child");
                    }
                    Action::Wait => (),
                }
            } else if control.return_to_lobby.load(Ordering::Acquire) {
                // The first valid sample proves the player installed its
                // graceful interrupt handler before receiving this request.
                if returning.is_none() && self.watch.summary.sample_count > 0 {
                    self.endpoint.suspend();
                    returning = Some(now);
                    let sent = kill_process(Pid::from_child(&self.child), Signal::INT);
                    let status = if sent.is_ok() {
                        SessionStatus::Stopping(
                            "Waiting for the program to close before returning to your controllers.".into(),
                        )
                    } else {
                        SessionStatus::NeedsAttention(
                            "Use the game window to close the player.".into(),
                        )
                    };
                    control.status(status);
                }
                if returning.is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(10)) {
                    control.status(SessionStatus::NeedsAttention(
                        "The game is taking longer to close. Check its window before quitting."
                            .into(),
                    ));
                }
            }
            thread::sleep(Duration::from_millis(50));
        };
        self.endpoint.suspend();
        control.status(SessionStatus::Stopping(
            "Finishing your game and checking your saves.".into(),
        ));
        self.finish(status, pid)
    }

    fn finish(&mut self, status: ExitStatus, pid: u32) -> SessionExit {
        if status.success() && self.watch.summary.stop_reason.is_none() {
            let frame = self
                .watch
                .read(&self.profile.data, &self.profile.lease.telemetry_name());
            let result = self.watch.observe(self.started.elapsed(), frame);
            self.watch.summary.stop_reason = result.or_else(|| {
                (self.watch.summary.sample_count == 0).then_some(Reason::TelemetryMissing)
            });
        }
        let reason = self.watch.summary.stop_reason;
        let normal = status.success() && reason.is_none();
        let mut message = match reason {
            Some(why) => why.message().to_owned(),
            None if normal => "Game closed.".into(),
            None => "The game stopped. Check your game, keys and system files in setup.".into(),
        };
        let mut backup_path = None;
        let mut warning = false;
        let p = &mut self.profile;
        p.journal.content["childExitStatus"] = status.code().into();
        p.journal.content["childExitSignal"] = status.signal().into();
        let cleanup = if p.lease.child_pid == Some(pid) && pid > 0 {
            no_player().and_then(|_| p.restore(true))
        } else {
            Err(SessionError::new(
                "Could not match the closed player to its settings.",
            ))
        };
        if let Err(error) = &cleanup {
            p.journal.content["rollbackOutcome"] = error.to_string().into();
        }
        if self
            .watch
            .remove_owned_frame(&p.data, &p.lease.telemetry_name())
            .is_err()
        {
            p.journal.content["unexpectedSafetyRecordKept"] = true.into();
        }
        if normal && cleanup.is_ok() {
            match no_player()
                .and_then(|_| backup::snapshot(&p.path, &p.root, &p.data).map_err(Into::into))
            {
                Ok(path) => {
                    if let Some(saved) = &path {
                        p.journal.content["saveBackup"] =
                            saved.file_name().and_then(|n| n.to_str()).into();
                    }
                    backup_path = path;
                }
                Err(error) => {
                    warning = true;
                    p.journal.content["backupWarning"] = error.to_string().into();
                    message.push_str(" The automatic backup could not finish. Your original saves were left alone.");
                }
            }
        }
        let recorded = self.record_watch("exited");
        if let Err(error) = cleanup
            .and(recorded)
            .and_then(|_| self.profile.release(Some(pid)))
        {
            warning = true;
            message.push_str(&format!(
                " {error} Reopen Smash Couch before playing again."
            ));
        }
        if normal && !warning {
            message.push_str(" You can start another game.");
        }
        SessionExit {
            success: normal && !warning,
            message,
            backup: backup_path,
        }
    }
}

#[derive(Default)]
struct Stop {
    term: Option<Duration>,
    kill: Option<Duration>,
    held: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum Action {
    Wait,
    Terminate,
    Kill,
    Hold,
}

impl Stop {
    fn action(&mut self, now: Duration) -> Action {
        let Some(term) = self.term else {
            self.term = Some(now);
            return Action::Terminate;
        };
        if let Some(kill) = self.kill {
            if !self.held && now.saturating_sub(kill) >= Duration::from_secs(1) {
                self.held = true;
                return Action::Hold;
            }
        } else if now.saturating_sub(term) >= Duration::from_secs(1) {
            self.kill = Some(now);
            return Action::Kill;
        }
        Action::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sample;

    fn fixture() -> (tempfile::TempDir, Profile) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let seed = sample();
        Dir::open(&root)
            .unwrap()
            .create("Data")
            .unwrap()
            .create_file(CONFIG, &seed)
            .unwrap();
        let profile = Profile::open(&LaunchOptions {
            root,
            runtime_app: "CouchPlayer.app".into(),
            game: tempfile::tempfile().unwrap().into(),
            player_count: 3,
            seed_sha256: hash(&seed),
        })
        .unwrap();
        (tmp, profile)
    }

    #[test]
    fn child_arguments_and_private_values_are_kept_separate() {
        use std::{collections::BTreeMap, ffi::OsStr};
        let (_tmp, profile) = fixture();
        let endpoint = Endpoint::open().unwrap();
        let nonce = encode(secret().unwrap());
        let game_file = profile.path.join("My game & friends.xci");
        fs::write(&game_file, b"sample").unwrap();
        let game = fs::File::open(&game_file).unwrap();
        let executable = profile.path.join("Contents/MacOS/CouchPlayer");
        let command =
            player_command(&executable, &game, &profile, &endpoint.channel, &nonce).unwrap();
        assert_eq!(command.get_program(), executable.as_os_str());
        assert_eq!(command.get_current_dir(), executable.parent());
        let data = profile.path.join("Data");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-r"),
                data.as_os_str(),
                OsStr::new("--graphics-backend"),
                OsStr::new("metal"),
                OsStr::new("--fullscreen"),
                OsStr::new("--game-stdin"),
            ]
        );
        let vars: BTreeMap<_, _> = command
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_string_lossy()))
            .collect();
        assert_eq!(vars["SMASH_COUCH_PLAYER_COUNT"], "3");
        assert_eq!(vars["SMASH_COUCH_REQUIRE_NATIVE_METAL"], "1");
        assert_eq!(vars["SMASH_COUCH_SELF_TELEMETRY_NONCE"], nonce);
        assert_eq!(vars["SMASH_COUCH_TOKEN"], encode(endpoint.channel.token()));
        assert_eq!(
            vars["SMASH_COUCH_CONFIG_SHA256"],
            hash(&profile.settings.prepared)
        );
        assert!(!vars.contains_key("DYLD_INSERT_LIBRARIES"));
        assert!(!vars.contains_key("SMASH_COUCH_INPUT_QUEUE"));
        let receipt = profile.journal.content.to_string();
        for value in [
            nonce.as_str(),
            &encode(endpoint.channel.token()),
            "My game & friends.xci",
        ] {
            assert!(!receipt.contains(value));
        }
    }

    #[test]
    fn only_an_exited_child_may_have_reserialized_the_config() {
        let (_tmp, mut p) = fixture();
        p.lease.acquire(&p.root).unwrap();
        p.settings.apply(&p.root, &p.data).unwrap();
        p.data
            .replace(CONFIG, &p.settings.prepared, &p.settings.canonical)
            .unwrap();
        assert!(p.restore(false).is_err());
        p.data.verify(CONFIG, &p.settings.canonical).unwrap();
        p.lease.record_child(&p.root, 42).unwrap();
        p.restore(true).unwrap();
        p.data.verify(CONFIG, &p.settings.seed).unwrap();
        p.journal.save(&p.root, "exited").unwrap();
        assert!(p.release(Some(41)).is_err());
        p.release(Some(42)).unwrap();
    }

    #[test]
    fn replaced_lock_preserves_settings_and_the_lease() {
        let (_tmp, mut p) = fixture();
        p.lease.acquire(&p.root).unwrap();
        p.settings.apply(&p.root, &p.data).unwrap();
        p.root.rename_new("session.lock", "old.lock").unwrap();
        p.root.create_file("session.lock", b"").unwrap();
        assert!(p.restore(false).is_err());
        p.lease.verify(&p.root).unwrap();
        p.data.verify(CONFIG, &p.settings.prepared).unwrap();
    }

    #[test]
    fn sends_each_emergency_action_once_and_never_retries_after_hold() {
        let mut stop = Stop::default();
        for (ms, expected) in [
            (5, Action::Terminate),
            (1004, Action::Wait),
            (1005, Action::Kill),
            (2004, Action::Wait),
            (2005, Action::Hold),
            (60000, Action::Wait),
        ] {
            assert_eq!(stop.action(Duration::from_millis(ms)), expected);
        }
    }
}
