//! Keep the macOS event loop responsive while a worker validates files.
//! Only the main thread touches AppKit, the controller adapter or the lobby.
use crate::connect::{self, Guide};
use crate::view;
use couch_input::{Action, ButtonCheck, Controller, Lobby, LobbyTone, SLOT_COUNT, Scene};
use couch_mac::{Controllers, Sounds};
use couch_session::{LaunchOptions, Session, SessionStatus, capture_ticks};
use couch_setup::{Preferences, Profile, SEED_SHA256, Selections, SetupStatus};
use couch_window::{Desktop, ESCAPE, QUIT, RETURN};
use std::{
    path::PathBuf,
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Connect(Guide),
    Files,
    Lobby,
    Playing,
}
pub const CHECK_PLAYER: isize = 18;
pub const CLOSE_PLAYER: isize = 19;
pub const HOME: isize = 1;
pub const CONTROLLERS: isize = 2;
pub const SETUP: isize = 3;
pub const HELP: isize = 4;
pub const PAIR: isize = 5;
pub const SWITCH_TWO: isize = 6;
pub const SOUND: isize = 7;
pub const IMPORT: isize = 8;
pub const CHECK_GAME: isize = 9;
pub const BACK: isize = 10;
pub const GAME: isize = 11;
pub const KEYS: isize = 12;
pub const FIRMWARE: isize = 13;
pub const EDIT: isize = 20;
pub const REMOVE: isize = 30;
pub const CHECK: isize = 50;
pub const CHECK_WAITING: isize = CHECK + 8;
pub const FINISH_CHECK: isize = 59;
pub const RESET_CHECK: isize = 60;
pub const IDENTIFY: isize = 61;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Task {
    Sample,
    SaveFiles,
    CheckGame,
    OpenPlayer,
}

impl Task {
    pub fn instructions(self) -> (&'static str, &'static str) {
        match self {
            Self::Sample => (
                "Trying a built-in sample. You don’t need to connect anything.",
                "The sample works in the background. You won’t see or hear it.",
            ),
            Self::SaveFiles => (
                "Saving your choices on this Mac…",
                "Keep the drive connected. Your game stays in its original location.",
            ),
            Self::CheckGame => (
                "Reading the startup information in your saved game…",
                "Leave the drive connected. This step won’t start a game.",
            ),
            Self::OpenPlayer => (
                "Opening the player…",
                "Keep the drive connected until you’re back at the controller screen.",
            ),
        }
    }
}

// Reading the startup details needs only the saved files. Only the lobby
// may offer to start a standalone program. A separate alert confirms it.
fn can_offer_program(page: Page, can_launch: bool, closing: bool) -> bool {
    !closing && page == Page::Lobby && can_launch
}

type Work = Result<Completed, String>;
enum Completed {
    Sample,
    Imported(SetupStatus),
    CheckedGame(Option<ryubing_loader::Control>),
    Inspected(LaunchOptions),
    Started(Session),
}

pub struct App {
    pub page: Page,
    pub prefs: Preferences,
    pending_prefs: bool,
    writing_prefs: Option<JoinHandle<bool>>,
    pub saved: SetupStatus,
    scan_saved: Option<JoinHandle<Result<SetupStatus, String>>>,
    pub profile_error: Option<String>,
    pub needs_attention: bool,
    pub selected: Selections,
    pub note: String,
    pub can_save: bool,
    pub scan: Option<String>,
    pub scene: Scene,
    pub test: Option<ButtonCheck>,
    new_press: bool,
    pub working: Option<Task>,
    profile: Option<Arc<Profile>>,
    work: Option<JoinHandle<Work>>,
    session: Option<Session>,
    sequence: u64,
    lobby: Lobby,
    hardware: Controllers,
    sound: Sounds,
    now: Instant,
    next_draw: Duration,
    notice_until: Duration,
    redraw: bool,
    closing: bool,
}

impl App {
    pub fn new(desktop: &Desktop) -> Self {
        let mut lobby = Lobby::default();
        let now = Instant::now();
        let mut note = String::new();
        let mut prefs = Preferences::default();
        let mut can_save = false;
        let mut scan_saved = None;
        let profile = match Profile::open_default() {
            Ok(p) => {
                match p.preferences() {
                    Ok(old) => {
                        prefs = old;
                        can_save = true;
                    }
                    Err(e) => note = e.to_string(),
                }
                // Do not import anything or touch an earlier release's data on launch.
                match couch_session::recover(p.root(), SEED_SHA256).map_err(|e| e.to_string()) {
                    Err(e) => {
                        note = e;
                        None
                    }
                    Ok(_) => {
                        let p = Arc::new(p);
                        let reader = Arc::clone(&p);
                        scan_saved = std::thread::Builder::new()
                            .name("read-setup".into())
                            .spawn(move || {
                                reader
                                    .prepare()
                                    .map(|_| reader.status())
                                    .map_err(|e| e.to_string())
                            })
                            .ok();
                        if scan_saved.is_none() {
                            note="Your Mac could not check your setup. Reopen the preview to try again.".into();
                            None
                        } else {
                            Some(p)
                        }
                    }
                }
            }
            Err(e) => {
                note = e.to_string();
                None
            }
        };
        for (i, s) in prefs.names.iter().enumerate() {
            lobby.set_label(i, s);
        }
        Self {
            page: Page::Home,
            prefs,
            pending_prefs: false,
            writing_prefs: None,
            saved: SetupStatus::default(),
            scan_saved,
            selected: Selections::default(),
            note: note.clone(),
            can_save,
            scan: None,
            scene: lobby.scene(Duration::ZERO),
            test: None,
            new_press: false,
            profile_error: if profile.is_none() {
                Some(note.clone())
            } else {
                None
            },
            needs_attention: false,
            profile,
            work: None,
            working: None,
            session: None,
            sequence: 0,
            lobby,
            hardware: Controllers::new(desktop.main),
            sound: Sounds::new(desktop.main),
            now,
            next_draw: Duration::ZERO,
            notice_until: Duration::from_secs(10),
            redraw: true,
            closing: false,
        }
    }
    pub fn checking_setup(&self) -> bool {
        self.scan_saved.is_some()
    }
    pub fn can_setup(&self) -> bool {
        self.profile.is_some() && self.scan_saved.is_none()
    }
    pub fn selected_all(&self) -> bool {
        (self.selected.game.is_some() || self.saved.game.is_some())
            && (self.selected.keys.is_some() || self.saved.keys)
            && (self.selected.firmware.is_some() || self.saved.firmware)
    }
    fn tell(&mut self, s: impl Into<String>) {
        self.note = s.into();
        self.notice_until = self.now.elapsed() + Duration::from_secs(9);
        self.redraw = true;
    }
    pub fn checking(&self) -> Option<(&ButtonCheck, &Controller)> {
        let test = self.test.as_ref()?;
        let pad = self
            .scene
            .slots
            .iter()
            .filter_map(|s| s.controller.as_ref())
            .chain(&self.scene.waiting)
            .find(|p| p.id == test.id())?;
        Some((test, pad))
    }
    fn goto(&mut self, page: Page) {
        self.test = None;
        self.new_press = false;
        if !matches!(page, Page::Lobby | Page::Connect(_)) {
            self.hardware.stop_search();
            self.scan = None;
        }
        self.page = page;
        self.tell("");
        self.next_draw = Duration::ZERO;
        self.lobby.tick(self.now.elapsed(), false, false);
    }
    fn play(&self, n: LobbyTone) {
        if self.prefs.sound {
            self.sound.play(n)
        }
    }
    fn save(&mut self) {
        self.redraw = true;
        if self.can_save && self.profile.is_some() {
            self.pending_prefs = true;
        } else {
            self.tell("This change lasts until you close the window. Your saved names are safe.");
        }
    }
    /// At most one pending write, coalescing fast edits. A slow external
    /// drive being checked by Setup should not block the AppKit event loop.
    fn save_if_needed(&mut self) {
        if self
            .writing_prefs
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(task) = self.writing_prefs.take()
            && !task.join().unwrap_or(false)
        {
            self.tell("Your Mac could not save those names and sound choices.");
        }
        if self.pending_prefs && self.writing_prefs.is_none() && self.scan_saved.is_none() {
            self.pending_prefs = false;
            if let Some(p) = self.profile.clone() {
                let next = self.prefs.clone();
                self.writing_prefs = std::thread::Builder::new()
                    .name("save-names".into())
                    .spawn(move || p.save_preferences(&next).is_ok())
                    .ok();
                if self.writing_prefs.is_none() {
                    self.tell("Your changes will last until you close this window.");
                }
            }
        }
    }
    fn background(&mut self, task: Task, job: impl FnOnce() -> Work + Send + 'static) {
        match std::thread::Builder::new()
            .name("check-files".into())
            .spawn(job)
        {
            Ok(worker) => {
                self.working = Some(task);
                self.work = Some(worker);
                self.redraw = true;
            }
            Err(_) => self.tell("Your Mac is busy. Wait a moment and try again."),
        }
    }
    fn import(&mut self) {
        let Some(p) = self.profile.clone() else {
            return;
        };
        if !self.selected_all() {
            self.tell("Choose the missing files before you continue.");
            return;
        }
        let selection = self.selected.clone();
        if selection.game.is_none() && selection.keys.is_none() && selection.firmware.is_none() {
            self.goto(Page::Lobby);
            return;
        }
        self.background(Task::SaveFiles, move || {
            p.prepare()
                .and_then(|_| p.import(&selection))
                .map(Completed::Imported)
                .map_err(|e| e.to_string())
        });
    }
    fn check_game(&mut self) {
        if self.work.is_some() || self.session.is_some() || self.closing {
            return;
        }
        if !matches!(self.page, Page::Home | Page::Lobby) || self.checking_setup() {
            return;
        }
        if !self.saved.ready() {
            self.tell(
                "Choose Optional setup to check a game. You can try controllers without any files.",
            );
            return;
        }
        let Some(p) = self.profile.clone() else {
            return;
        };
        self.background(Task::CheckGame, move || inspect_player(&p));
    }
    fn collect(&mut self, d: &Desktop) {
        if !self.work.as_ref().is_some_and(JoinHandle::is_finished) {
            return;
        }
        let Some(worker) = self.work.take() else {
            return;
        };
        self.working = None;
        self.redraw = true;
        match worker.join().unwrap_or_else(|_| {
            Err("The file check stopped early. Reopen the window and try again.".into())
        }) {
            Ok(Completed::Sample) => {
                if !self.closing {
                    d.message(
                        "The player passed both checks",
                        "It read eight pretend controllers, checked a short sound and compared two tiny pictures. Everything happened inside the app.\n\nTo try your own buttons, choose Try controllers. This sample can’t tell you how a game will look or sound on your Mac."
                    );
                }
            }
            Ok(Completed::Imported(status)) => {
                self.saved = status;
                self.selected = Selections::default();
                self.goto(Page::Lobby);
                self.tell("Setup saved. Choose Check game now, even without a controller.");
            }
            Ok(Completed::CheckedGame(control)) => {
                if !self.closing {
                    let title = control.as_ref().and_then(|c| c.english_title.as_deref());
                    let version = control.as_ref().and_then(|c| c.version_text());
                    let heading = title.map_or_else(
                        || "Your game file opened".to_owned(),
                        |name| format!("Found {name}"),
                    );
                    let version =
                        version.map_or_else(String::new, |v| format!("Game version {v}\n\n"));
                    d.message(&heading,&format!("{version}Smash Couch could read the startup files. This Rust preview can’t play the full game yet.\n\nYou can try your controllers here. Your game and saves haven’t changed."));
                }
            }
            Ok(Completed::Inspected(options)) => {
                if !can_offer_program(self.page, self.lobby.can_launch(), self.closing) {
                    if !self.closing {
                        d.message("Found a separate program",
                          "This file contains a program for the preview player. Nothing was started.\n\nTo try it, choose Try controllers, join with a controller and choose Check game again. Only open programs you trust.");
                    }
                } else if d.confirm_open() {
                    self.background(Task::OpenPlayer, move || {
                        Session::spawn(options)
                            .map(Completed::Started)
                            .map_err(|e| e.to_string())
                    });
                }
            }
            Ok(Completed::Started(session)) => {
                self.lobby.begin_session(self.now.elapsed(), SLOT_COUNT);
                self.sequence = 0;
                self.session = Some(session);
                self.goto(Page::Playing);
                self.play(LobbyTone::Start);
                if self.closing {
                    self.stop()
                }
            }
            Err(why) => {
                if !self.closing {
                    d.message("Smash Couch", &why);
                }
            }
        }
    }
    fn stop(&mut self) {
        if let Some(session) = &self.session {
            session.request_return();
            self.lobby.suspend();
            self.tell("Returning to your controllers. Please keep this window open.");
        }
    }
    fn close(&mut self, d: &Desktop) {
        if self.closing {
            return;
        }
        self.closing = true;
        if self.session.is_some() {
            self.stop();
        }
        if self.session.is_some() || self.working.is_some() {
            d.show();
            self.tell("Finishing safely. This window will close when that’s done.");
        }
    }
    fn choose(&mut self, d: &Desktop, index: isize) {
        let options: (&str, &[&str], &mut Option<PathBuf>) = match index {
            GAME => (
                "Choose your full game, ending in .xci or .nsp.",
                &["xci", "nsp"],
                &mut self.selected.game,
            ),
            KEYS => (
                "Choose the file named prod.keys from your own Switch.",
                &["keys"],
                &mut self.selected.keys,
            ),
            _ => (
                "Choose your Switch system software. Leave the ZIP closed.",
                &["zip"],
                &mut self.selected.firmware,
            ),
        };
        if let Some(file) = d.pick_file(options.0, options.1) {
            *options.2 = Some(file);
            self.tell("");
        }
    }
    fn click(&mut self, d: &Desktop, tag: isize) {
        if tag == QUIT {
            self.close(d);
            return;
        }
        if tag == CLOSE_PLAYER && self.needs_attention {
            if let Some(session) = &self.session
                && matches!(session.status(), SessionStatus::NeedsAttention(_))
                && d.confirm_stop()
            {
                session.request_stop();
                self.needs_attention = false;
                self.tell("Closing the player and checking your settings…");
            }
            return;
        }
        if self.working.is_some() || self.closing {
            return;
        }
        if self.session.is_some() {
            if tag == BACK || tag == ESCAPE || tag == RETURN {
                self.stop()
            }
            return;
        }
        if let Some(test) = &self.test {
            match tag {
                FINISH_CHECK | ESCAPE | RETURN => self.goto(Page::Lobby),
                RESET_CHECK => {
                    self.test = Some(ButtonCheck::new(test.id()));
                    self.redraw = true;
                }
                HELP => view::check_help(d),
                IDENTIFY => self.hardware.identify(&self.lobby, test.id()),
                _ => {}
            }
            return;
        }
        let tag = if let Page::Connect(current) = self.page {
            match tag {
                connect::FIRST..=connect::LAST => {
                    if let Some(guide) = Guide::from_action(tag) {
                        self.goto(Page::Connect(guide));
                    }
                    return;
                }
                CONTROLLERS | ESCAPE => {
                    self.goto(Page::Lobby);
                    return;
                }
                RETURN | PAIR | SWITCH_TWO => {
                    self.goto(Page::Lobby);
                    let action = current.action();
                    if action == SWITCH_TWO && self.hardware.bluetooth_status().is_some() {
                        self.tell(
                            "Still looking. Hold the small sync button until the lights move.",
                        );
                        return;
                    }
                    action
                }
                _ => return,
            }
        } else {
            tag
        };
        match tag {
            CHECK_PLAYER if self.page == Page::Home => {
                self.background(Task::Sample, || {
                    crate::sample::check().map(|_| Completed::Sample)
                });
            }
            HELP if self.page == Page::Lobby => self.goto(Page::Connect(Guide::FIRST)),
            HOME | ESCAPE => self.goto(Page::Home),
            RETURN => match self.page {
                Page::Home => self.goto(Page::Lobby),
                Page::Files => self.import(),
                Page::Lobby => self.check_game(),
                _ => {}
            },
            CONTROLLERS => self.goto(Page::Lobby),
            SETUP if self.can_setup() => self.goto(Page::Files),
            HELP => view::help(d, self.page),
            PAIR => {
                if d.bluetooth_settings() {
                    self.tell("In Bluetooth, choose your controller. Come back here and press a front button.");
                } else {
                    self.tell("Open System Settings on your Mac, then choose Bluetooth.");
                }
            }
            SWITCH_TWO if self.page == Page::Lobby => {
                if self.hardware.bluetooth_status().is_some() {
                    self.hardware.stop_search();
                    self.tell("Search stopped. Connected controllers stay connected.");
                } else {
                    self.hardware.connect_switch_2();
                    self.tell("Hold the small sync button until the lights move. Allow Bluetooth if your Mac asks.");
                }
                self.scan = self.hardware.bluetooth_status();
            }
            CHECK..=CHECK_WAITING if self.page == Page::Lobby => {
                let pad = if tag == CHECK_WAITING {
                    self.scene.waiting.first()
                } else {
                    self.scene.slots[(tag - CHECK) as usize].controller.as_ref()
                };
                if let Some(id) = pad.map(|p| p.id) {
                    self.test = Some(ButtonCheck::new(id));
                    self.lobby.tick(self.now.elapsed(), false, false);
                    self.tell("");
                }
            }
            SOUND => {
                self.prefs.sound = !self.prefs.sound;
                self.save();
                self.play(LobbyTone::Join);
            }
            GAME | KEYS | FIRMWARE => self.choose(d, tag),
            IMPORT => self.import(),
            CHECK_GAME => self.check_game(),
            _ if (EDIT..EDIT + 8).contains(&tag) => {
                let i = (tag - EDIT) as usize;
                if let Some(name) =
                    d.rename(&format!("Name for player {}", i + 1), &self.prefs.names[i])
                {
                    if self.lobby.set_label(i, &name) {
                        self.prefs.names[i] = name.trim().into();
                        self.save();
                        self.next_draw = Duration::ZERO;
                    } else {
                        self.tell("Type a name on one line using 1 to 48 letters or numbers.");
                    }
                }
            }
            _ if (REMOVE..REMOVE + 8).contains(&tag) => {
                if self.lobby.remove_player((tag - REMOVE) as usize).is_some() {
                    self.play(LobbyTone::Leave);
                }
                self.next_draw = Duration::ZERO;
            }
            _ => {}
        }
    }
    fn session_tick(&mut self, d: &Desktop, captured: u64) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Some(report) = session.tick() {
            self.session = None;
            self.needs_attention = false;
            self.lobby.end_session(self.now.elapsed());
            self.goto(Page::Lobby);
            if !self.closing {
                d.show();
                if report.success {
                    self.tell(report.message)
                } else {
                    d.message("The player closed", &report.message)
                }
            }
            return;
        }
        let status = session.status();
        let needs = matches!(status, SessionStatus::NeedsAttention(_));
        if self.needs_attention != needs {
            self.needs_attention = needs;
            self.redraw = true;
            if needs {
                d.show();
            }
        }
        match status {
            SessionStatus::Running => {
                if self.closing {
                    return;
                }
                let channel = session.input();
                self.sequence = self.sequence.saturating_add(1);
                let frame = self.lobby.packet(channel.token(), self.sequence, captured);
                if channel.send(&frame).is_err() {
                    self.stop();
                }
            }
            SessionStatus::Stopping(status) | SessionStatus::NeedsAttention(status) => {
                self.lobby.suspend();
                if self.note != status {
                    self.tell(status);
                }
            }
            SessionStatus::Finished => {}
        }
    }
    pub fn render(&mut self, d: &Desktop) {
        view::draw(d, self);
        self.redraw = false;
    }
    pub fn step(&mut self, d: &Desktop) -> bool {
        let in_lobby = self.page == Page::Lobby && d.is_front() && self.working.is_none();
        let wait = if in_lobby || self.session.is_some() {
            self.lobby.poll_interval(in_lobby)
        } else {
            Duration::from_millis(100)
        };
        d.events(wait);

        while let Some(tag) = d.click() {
            self.click(d, tag)
        }
        if self
            .scan_saved
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(reader) = self.scan_saved.take()
        {
            match reader.join().unwrap_or_else(|_| {
                Err("Your setup check stopped early. Please reopen the app.".into())
            }) {
                Ok(status) => self.saved = status,
                Err(why) => {
                    self.profile = None;
                    self.can_save = false;
                    self.profile_error = Some(why.clone());
                    self.tell(why);
                }
            }
            self.redraw = true;
        }
        self.collect(d);
        self.save_if_needed();
        if self.closing
            && self.work.is_none()
            && self.session.is_none()
            && !self.pending_prefs
            && self.writing_prefs.is_none()
        {
            return false;
        }
        let now = self.now.elapsed();
        // SCINPUT2 capture time precedes hardware sampling, even when a
        // slow platform call delays the remainder of this update.
        let captured = capture_ticks().max(1);
        if !self.closing && (self.page == Page::Lobby || self.session.is_some()) {
            self.hardware.poll(&mut self.lobby);
            let front = self
                .session
                .as_ref()
                .is_some_and(|s| d.front_pid() == Some(s.pid()));
            let lobby_front = self.page == Page::Lobby && d.is_front() && self.working.is_none();
            let active = lobby_front && self.test.is_none();
            if let Some(test) = &mut self.test {
                match test.observe(&self.lobby, lobby_front) {
                    Some(changed) => self.new_press |= changed,
                    None => {
                        self.goto(Page::Lobby);
                        self.tell("Your controller disconnected. Turn it back on and press a front button to rejoin.");
                    }
                }
            }
            for event in self.lobby.tick(now, active, front) {
                match event {
                    Action::Joined { .. } | Action::Paired { .. } => self.play(LobbyTone::Join),
                    Action::Left { .. } => self.play(LobbyTone::Leave),
                    Action::Start if active => self.check_game(),
                    Action::Return if front => self.stop(),
                    Action::Return => {}
                    Action::TooSoon => {
                        self.tell("Everyone’s joining. Wait a moment, then press Start again.")
                    }
                    Action::Full => {
                        self.tell("All eight places are taken. Choose Leave to free one.")
                    }
                    _ => {}
                }
            }
        } else if !self.closing {
            // Drain existing Bluetooth callbacks when the file chooser or
            // welcome page is active. No search or lobby actions on these pages.
            self.hardware.keep_connections(&mut self.lobby);
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| d.front_pid() != Some(s.pid()))
        {
            self.lobby.pause_for_focus();
        }
        self.session_tick(d, captured);
        if self.notice_until <= now && !self.note.is_empty() && self.session.is_none() {
            self.tell("");
        }
        if now >= self.next_draw && matches!(self.page, Page::Lobby | Page::Playing) {
            self.next_draw = now + Duration::from_millis(33);
            let scene = self.lobby.scene(now);
            let scan = self.hardware.bluetooth_status();
            if scene != self.scene || scan != self.scan || self.new_press {
                self.new_press = false;
                if self.scan.is_some()
                    && scan.is_none()
                    && self.page == Page::Lobby
                    && self.test.is_none()
                {
                    self.tell("The Switch 2 search finished. To look again, choose Find Switch 2.");
                }
                self.scene = scene;
                self.scan = scan;
                self.redraw = true;
            }
        }
        if self.redraw {
            self.render(d)
        }
        true
    }
}

fn inspect_player(profile: &Profile) -> Work {
    let resources = crate::sample::resources()?;
    let gate = profile.launch_gate(&resources).map_err(|e| e.to_string())?;
    // Inspect the same read-only descriptor that the child inherits.
    let mut file = gate
        .game_file
        .try_clone()
        .map_err(|_| "Reconnect the drive with your game and try again.")?;
    let partition = ryubing_loader::Partition::open(&mut file).map_err(|e| e.to_string())?;
    if partition.has_archives() {
        // Check only startup data. Do not open a game session, prepare save
        // backups or run commercial code until the rest of the player is ready.
        let details = profile
            .with_game_keys(|keys| {
                ryubing_loader::ArchiveSet::open(&mut file, &partition, keys)?
                    .inspect_game(&mut file)
            })
            .map_err(|e| e.to_string())?
            .map_err(|e| {
                format!(
                    "{}\n\nYour setup is saved. You can still try your controllers.",
                    e
                )
            })?;
        return Ok(Completed::CheckedGame(details.control));
    }
    partition.inspect_program(&mut file)
        .map_err(|_|"The player can’t read the startup information in this file. Check that you chose the full game. Your original file is safe.".to_owned())?;
    Ok(Completed::Inspected(LaunchOptions {
        root: gate.root,
        runtime_app: gate.app,
        game: gate.game_file,
        seed_sha256: gate.seed_sha256.to_owned(),
        player_count: SLOT_COUNT,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_file_check_at_home_cannot_start_a_program_even_with_a_joined_pad() {
        for page in [
            Page::Home,
            Page::Files,
            Page::Connect(Guide::FIRST),
            Page::Playing,
            Page::Lobby,
        ] {
            for joined in [false, true] {
                for closing in [false, true] {
                    assert_eq!(
                        can_offer_program(page, joined, closing),
                        (page, joined, closing) == (Page::Lobby, true, false)
                    );
                }
            }
        }
    }
    #[test]
    fn progress_instructions_match_what_is_open() {
        let (sample, hint) = Task::Sample.instructions();
        assert!(sample.contains("sample") && !hint.contains("drive"));
        for task in [Task::CheckGame, Task::SaveFiles, Task::OpenPlayer] {
            let (_, hint) = task.instructions();
            assert!(hint.contains("drive"));
        }
        assert!(Task::CheckGame.instructions().1.contains("won’t start"));
    }
}
