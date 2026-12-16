//! Private, offline setup for the Rust preview. No player process is started here.
//!
//! Keep one Profile alive across setup, the lobby, and the entire game session.
//! If the previous session left a temporary controller configuration, the session
//! owner must recover it under this lock before calling Profile::prepare.
#![forbid(unsafe_code)]

mod checks;
mod error;
mod files;
mod firmware;
mod preferences;
mod runtime;
mod transaction;

pub use checks::{check_game, check_keys};
pub use error::{Result, SetupError};
pub use firmware::check_firmware_zip;
pub use preferences::Preferences;
pub use runtime::{LaunchGate, RUNTIME_MANIFEST, RUNTIME_SHA256, VerifiedPlayer, verify_runtime};

use files::{Dir, invalid, read_capped};
use rustix::fs::FileType;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, TryLockError},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};
use transaction::{FIRMWARE, FW_PARENT, GAME_FILE, KEY_FILE, KEY_PARENT};

/// The compatibility settings are embedded byte-for-byte, including line endings.
pub const DEFAULTS: &[u8] = include_bytes!("../assets/Defaults.json");
pub const SEED_SHA256: &str = "c692409a4cb10ae3d06bddf80bc99ef6f4e893e89daaee4640dec4f4de648a3e";
pub const PROFILE_DIRECTORY: &str = "Library/Application Support/Smash Couch/Lab/RustPreview1";
const CONFIG: &str = "Config.json";

/// Supply only the files the player wants to change. Missing entries reuse the
/// private setup already on this Mac. Original files are never moved or changed.
#[derive(Clone, Default)]
pub struct Selections {
    pub game: Option<PathBuf>,
    pub keys: Option<PathBuf>,
    pub firmware: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub struct SetupStatus {
    pub game: Option<PathBuf>,
    pub keys: bool,
    pub firmware: bool,
}

impl SetupStatus {
    /// All three format checks passed. The separate player gate still applies.
    pub fn ready(&self) -> bool {
        self.game.is_some() && self.keys && self.firmware
    }
}

/// The open descriptor owns the exclusive lock. Dropping the last owner releases
/// it. A mutex serializes setup methods if the UI shares this handle using Arc.
pub struct Profile {
    root: PathBuf,
    dir: Dir,
    lock: File,
    operations: Mutex<()>,
}

impl Profile {
    pub fn open_default() -> Result<Self> {
        let home = std::env::home_dir().ok_or(SetupError::Profile)?;
        Self::open(home.join(PROFILE_DIRECTORY))
    }

    /// Pass a dedicated, absolute directory for isolated development. All path
    /// components must be real folders. An existing root must be private (0700).
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        if root.file_name().is_none() {
            return Err(SetupError::Profile);
        }
        let dir = Dir::absolute(root, true).map_err(|_| SetupError::Profile)?;
        dir.private().map_err(|_| SetupError::Profile)?;
        let lock = dir.lock_file().map_err(|_| SetupError::Profile)?;
        match lock.try_lock() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Err(SetupError::Busy),
            Err(TryLockError::Error(_)) => return Err(SetupError::Profile),
        }
        let profile = Self {
            root: root.to_owned(),
            dir,
            lock,
            operations: Mutex::new(()),
        };
        profile
            .confirm_location()
            .map_err(|_| SetupError::Profile)?;
        Ok(profile)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn data(&self) -> PathBuf {
        self.root.join("Data")
    }

    fn confirm_location(&self) -> io::Result<()> {
        let root = Dir::absolute(&self.root, false)?;
        root.private()?;
        if !root.same(&self.dir)? {
            return Err(invalid());
        }
        let live = root.file("launcher.lock")?.metadata()?;
        let locked = self.lock.metadata()?;
        if live.dev() != locked.dev() || live.ino() != locked.ino() {
            return Err(invalid());
        }
        Ok(())
    }

    fn access(&self) -> Result<MutexGuard<'_, ()>> {
        let guard = self.operations.lock().map_err(|_| SetupError::Recovery)?;
        self.confirm_location().map_err(|_| SetupError::Profile)?;
        Ok(guard)
    }

    fn require_clean(&self) -> Result<()> {
        if !transaction::clear(&self.dir).map_err(|_| SetupError::Recovery)? {
            return Err(SetupError::Recovery);
        }
        Ok(())
    }

    pub fn prepare(&self) -> Result<()> {
        let _guard = self.access()?;
        self.prepare_inner()
    }

    fn prepare_inner(&self) -> Result<()> {
        transaction::recover(&self.dir)?;
        check_seed()?;
        let data = self.dir.ensure("Data").map_err(|_| SetupError::Profile)?;
        if data
            .id(CONFIG, FileType::RegularFile)
            .map_err(|_| SetupError::Settings)?
            .is_none()
        {
            let draft = format!("Seed-{}.part", transaction::nonce()?);
            let result = data
                .write(&draft, DEFAULTS)
                .and_then(|()| data.install(&draft, &data, CONFIG, false));
            if result.is_err() {
                // Never touch the destination on failure.
                let _ = data.unlink(&draft, false);
                return Err(SetupError::Storage);
            }
        }
        self.check_config()
    }

    fn check_config(&self) -> Result<()> {
        check_seed()?;
        let bytes = self
            .dir
            .child("Data")
            .and_then(|dir| dir.file(CONFIG))
            .and_then(|file| read_capped(&file, DEFAULTS.len() as u64))
            .map_err(|_| SetupError::Settings)?;
        if bytes != DEFAULTS {
            return Err(SetupError::Settings);
        }
        Ok(())
    }

    fn chosen_game(&self) -> Result<PathBuf> {
        let saved = self
            .dir
            .file(GAME_FILE)
            .and_then(|f| read_capped(&f, 32_768))
            .map_err(|_| SetupError::Game)?;
        let path: PathBuf = serde_json::from_slice(&saved).map_err(|_| SetupError::Game)?;
        self.validate_game(&path)?;
        Ok(path)
    }

    fn validate_game(&self, path: &Path) -> Result<()> {
        if path.starts_with(&self.root) || path.to_str().is_none() {
            return Err(SetupError::Game);
        }
        check_game(path)
    }

    /// Read the existing private copy for this operation and wipe the buffer
    /// immediately afterwards, including on validation errors.
    pub fn with_game_keys<T>(&self, access: impl FnOnce(&[u8]) -> T) -> Result<T> {
        let _guard = self.access()?;
        self.require_clean()?;
        let file = self.keys_file()?;
        with_checked_keys(&file, access)
    }

    fn keys_file(&self) -> Result<File> {
        let file = self
            .dir
            .descendants(KEY_PARENT, false)
            .and_then(|dir| dir.file(KEY_FILE))
            .map_err(|_| SetupError::Keys)?;
        Ok(file)
    }
    fn saved_keys(&self) -> Result<()> {
        with_checked_keys(&self.keys_file()?, |_| ())
    }

    fn saved_firmware(&self) -> Result<()> {
        self.dir
            .descendants(FW_PARENT, false)
            .and_then(|dir| dir.child(FIRMWARE))
            .and_then(|dir| firmware::validate(&dir))
            .map_err(|_| SetupError::Firmware)
    }

    /// Check each selection independently so a moved game does not hide stored
    /// keys or firmware. Preparation errors are reported separately by prepare.
    pub fn status(&self) -> SetupStatus {
        let Ok(_guard) = self.access() else {
            return SetupStatus::default();
        };
        if self.require_clean().is_err() {
            return SetupStatus::default();
        }
        SetupStatus {
            game: self.chosen_game().ok(),
            keys: self.saved_keys().is_ok(),
            firmware: self.saved_firmware().is_ok(),
        }
    }

    fn validate_inner(&self) -> Result<PathBuf> {
        self.check_config()?;
        let game = self.chosen_game()?;
        self.saved_keys()?;
        self.saved_firmware()?;
        Ok(game)
    }

    /// Check the stored choices. This does not verify or start a game player.
    pub fn validate(&self) -> Result<PathBuf> {
        let _guard = self.access()?;
        self.require_clean()?;
        self.validate_inner()
    }

    /// Perform the complete import on a background thread. An error before commit
    /// restores previous files, including any that had already been swapped.
    pub fn import(&self, selections: &Selections) -> Result<SetupStatus> {
        let _guard = self.access()?;
        self.prepare_inner()?;
        if let Some(game) = &selections.game {
            self.validate_game(game)?;
        } else {
            self.chosen_game()?;
        }
        if selections.keys.is_none() {
            self.saved_keys()?;
        }
        if selections.firmware.is_none() {
            self.saved_firmware()?;
        }
        let game = transaction::replace(
            &self.dir,
            |stage| {
                if let Some(game) = &selections.game {
                    let bytes = serde_json::to_vec(game).map_err(|_| SetupError::Game)?;
                    stage.write(GAME_FILE, &bytes)?;
                }
                if let Some(keys) = &selections.keys {
                    let bytes = checks::selected_keys(keys)?;
                    stage.write(KEY_FILE, &bytes)?;
                }
                if let Some(zip) = &selections.firmware {
                    firmware::process(zip, Some(&stage.create_dir(FIRMWARE)?))?;
                }
                Ok(())
            },
            || self.validate_inner(),
        )?;
        Ok(SetupStatus {
            game: Some(game),
            keys: true,
            firmware: true,
        })
    }

    /// Call immediately before the session owner installs the temporary player
    /// controls. Keep this Profile alive until the session restores the seed.
    pub fn launch_gate(&self, resources: &Path) -> Result<LaunchGate> {
        let _guard = self.access()?;
        let player = verify_runtime(resources)?;
        self.require_clean()?;
        let game = self.validate_inner()?;
        let data = self.dir.child("Data").map_err(|_| SetupError::Profile)?;
        check_tree(&data, 0, &mut 1_000_000).map_err(|_| SetupError::Profile)?;
        self.confirm_location().map_err(|_| SetupError::Profile)?;
        let game_file = std::sync::Arc::new(checks::open_game(&game)?);
        Ok(LaunchGate {
            game_file,
            root: self.root.clone(),
            data: self.data(),
            config: self.data().join(CONFIG),
            game,
            app: player.app,
            executable: player.executable,
            manifest: player.manifest,
            manifest_sha256: RUNTIME_SHA256,
            seed_sha256: SEED_SHA256,
        })
    }
}

fn check_seed() -> Result<()> {
    if format!("{:x}", Sha256::digest(DEFAULTS)) != SEED_SHA256 {
        return Err(SetupError::Settings);
    }
    Ok(())
}

fn check_tree(dir: &Dir, depth: usize, remaining: &mut usize) -> io::Result<()> {
    if depth >= 128 {
        return Err(invalid());
    }
    dir.visit(|name, kind| {
        *remaining = remaining.checked_sub(1).ok_or_else(invalid)?;
        match kind {
            FileType::Directory => check_tree(&dir.child(name)?, depth + 1, remaining),
            FileType::RegularFile => dir.file(name).map(drop),
            _ => Err(invalid()),
        }
    })
}

/// Use only a descriptor already opened in the active profile. The player
/// never takes a key path or its contents from the command line.
pub fn with_checked_keys<T>(file: &File, access: impl FnOnce(&[u8]) -> T) -> Result<T> {
    let bytes = checks::key_bytes(file)?;
    Ok(access(&bytes))
}
