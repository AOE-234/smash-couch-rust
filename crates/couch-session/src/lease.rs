//! The setup layer holds launcher.lock throughout startup, play and cleanup.
//! A durable lease additionally survives crashes and identifies one child.

use crate::{
    Result, SessionError,
    config::{BACKUP, CONFIG, LIMIT, Settings, approved, hash},
    files::{Dir, bounded, optional},
    stamp, utc,
};
use rustix::process::{Pid, test_kill_process};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    process::{self, Command, Stdio},
};
use uuid::Uuid;

const NAME: &str = "native-metal-preview-active-session.json";
const MAX: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lease {
    #[serde(rename = "schemaVersion")]
    version: u8,
    #[serde(rename = "sessionID")]
    pub session_id: String,
    #[serde(rename = "claimedAtUTC")]
    claimed_at: String,
    #[serde(rename = "launcherPID")]
    pub launcher_pid: u32,
    #[serde(rename = "childPID", skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
}

impl Lease {
    pub fn new() -> Self {
        Self {
            version: 1,
            session_id: Uuid::new_v4().to_string(),
            claimed_at: utc(),
            launcher_pid: process::id(),
            child_pid: None,
        }
    }

    pub fn telemetry_name(&self) -> String {
        format!("native-self-memory-{}.json", self.session_id)
    }

    pub fn read(root: &Dir) -> Result<Self> {
        // The parent atomically exchanges its initial record for the
        // child-specific one during startup. A pinned reader can still see
        // the previous complete record after the exchange.
        let lease: Self = serde_json::from_slice(&bounded(root.reader(NAME, true)?, MAX)?)?;
        if lease.version != 1
            || lease.launcher_pid == 0
            || lease.child_pid == Some(0)
            || !Uuid::parse_str(&lease.session_id)
                .is_ok_and(|id| id.to_string() == lease.session_id)
        {
            return Err(SessionError::new("The current game record is incomplete."));
        }
        Ok(lease)
    }

    pub fn acquire(&self, root: &Dir) -> Result<()> {
        if root.kind(NAME)?.is_some() {
            return Err(SessionError::new(
                "The previous game has not finished. Close it and reopen Smash Couch.",
            ));
        }
        root.create_file(NAME, &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub fn record_child(&mut self, root: &Dir, pid: u32) -> Result<()> {
        if self.child_pid.is_some() || self.launcher_pid != process::id() || pid == 0 {
            return Err(SessionError::new(
                "The player’s identity could not be confirmed.",
            ));
        }
        let before = serde_json::to_vec(self)?;
        self.child_pid = Some(pid);
        root.replace(NAME, &before, &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub fn verify(&self, root: &Dir) -> Result<()> {
        if self.launcher_pid != process::id() {
            return Err(SessionError::new(
                "This game was started in another window.",
            ));
        }
        root.verify(NAME, &serde_json::to_vec(self)?)?;
        Ok(())
    }

    pub fn release(&self, root: &Dir, exited: Option<u32>) -> Result<()> {
        if self.child_pid != exited || exited == Some(0) {
            return Err(SessionError::new("The game has not finished closing."));
        }
        self.verify(root)?;
        root.remove_verified(NAME, &serde_json::to_vec(self)?)?;
        Ok(())
    }
}

pub(crate) fn no_player() -> Result<()> {
    // Closed standard streams also prevent an inherited terminal from
    // receiving another application's process list.
    let status = Command::new("/usr/bin/pgrep")
        .env_clear()
        .args(["-x", "^(CouchPlayer|Ryujinx)$"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status.map(|s| s.code()) {
        Ok(Some(1)) => Ok(()),
        Ok(Some(0)) => Err(SessionError::new(
            "Close the other game window before starting Smash Couch.",
        )),
        _ => Err(SessionError::new(
            "Could not check whether a game is still open. Try again.",
        )),
    }
}

fn unavailable() -> SessionError {
    SessionError::new(
        "Another session may still be using this profile. Close the game and try again.",
    )
}

// A process ID found in an old record is never a signal target. If checking
// for its existence is inconclusive, leave the old profile in place.
fn previous_owner_gone(bytes: &[u8]) -> Result<()> {
    let Ok(lease) = serde_json::from_slice::<Lease>(bytes) else {
        // A crash while writing a lease can leave it empty or incomplete.
        // The live launcher lock, worker lock and game check are still required.
        return Ok(());
    };
    for raw in [Some(lease.launcher_pid), lease.child_pid]
        .into_iter()
        .flatten()
    {
        if raw == process::id() {
            continue;
        }
        let pid = i32::try_from(raw)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(unavailable)?;
        if !matches!(test_kill_process(pid), Err(rustix::io::Errno::SRCH)) {
            return Err(unavailable());
        }
    }
    Ok(())
}

/// Recover one interrupted game while the caller holds the profile lock.
/// Returns false for a clean or newly created profile. Every changed file
/// is copied into its own recovery folder before restoration.
pub fn recover(root: &Path, approved_seed_hash: &str) -> Result<bool> {
    recover_if(root, approved_seed_hash, no_player)
}

fn recover_if(path: &Path, seed_hash: &str, check: impl Fn() -> Result<()>) -> Result<bool> {
    let root = Dir::open(path)?.owned()?;
    let guard = root.lock_session()?;
    let lease = optional(root.read(NAME, MAX))?;
    let data = optional(root.sub("Data"))?;
    let peek = match &data {
        Some(data) => optional(data.read(CONFIG, LIMIT))?,
        None => None,
    };
    let (Some(data), Some(peek)) = (data, peek) else {
        if lease.is_none() {
            return Ok(false);
        }
        return Err(SessionError::new(
            "Settings for a previous game are missing. Your other files were left alone.",
        ));
    };
    if lease.is_none() && approved(&peek, seed_hash) {
        return Ok(false);
    }
    check()?;
    if let Some(bytes) = &lease {
        previous_owner_gone(bytes)?;
    }
    let current = data.read(CONFIG, LIMIT)?;
    let (seed, form) = if approved(&current, seed_hash) {
        (current.clone(), "seed".to_owned())
    } else {
        let backup = root.read(BACKUP, LIMIT).map_err(|_| {
            SessionError::new(
                "The original settings backup is missing. Your current settings were kept.",
            )
        })?;
        if !approved(&backup, seed_hash) {
            return Err(SessionError::new(
                "The settings backup does not match this app. Both files were kept.",
            ));
        }
        let mut recognized = None;
        for count in 1..=8 {
            let settings = Settings::new(backup.clone(), seed_hash, count)?;
            if let Some(form) = settings.matches(&current) {
                recognized = Some(format!("{form}_capacity_{count}"));
                break;
            }
        }
        let form = recognized.ok_or_else(|| SessionError::new(
            "These settings differ from every version this launcher creates. Both files were kept."))?;
        (backup, form)
    };

    let recovery = root.create(format!("recovered-session-{}-{}", stamp(), Uuid::new_v4()))?;
    recovery.create_file(CONFIG, &current)?;
    if let Some(bytes) = &lease {
        recovery.create_file("lease.bin", bytes)?;
    }
    let record = serde_json::json!({
        "schema": "smash-couch-recovery-v1", "recoveredAtUTC": utc(),
        "configSHA256Before": hash(&current), "configForm": form,
        "leasePresent": lease.is_some(), "recoveringLauncherPID": process::id()
    });
    recovery.create_file("record.json", &serde_json::to_vec_pretty(&record)?)?;
    recovery.sync()?;
    root.sync()?;

    check()?;
    root.verify_session_lock(&guard)?;
    if !root.same_as(&Dir::open(path)?.owned()?)?
        || !data.same_as(&root.sub("Data")?)?
        || optional(root.read(NAME, MAX))? != lease
    {
        return Err(unavailable());
    }
    data.verify(CONFIG, &current)?;
    if current != seed {
        root.verify(BACKUP, &seed)?;
        data.replace(CONFIG, &current, &seed)?;
    }
    data.verify(CONFIG, &seed)?;
    if let Some(bytes) = lease {
        check()?;
        root.verify_session_lock(&guard)?;
        data.verify(CONFIG, &seed)?;
        root.remove_verified(NAME, &bytes)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sample;
    use std::{cell::Cell, fs, os::unix::fs::symlink};

    fn profile() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        (temp, path)
    }

    #[test]
    fn fresh_profile_and_interrupted_round_trip() {
        let (_tmp, path) = profile();
        let seed = sample();
        let digest = hash(&seed);
        assert!(!recover_if(&path, &digest, || panic!()).unwrap());
        let root = Dir::open(&path).unwrap();
        let data = root.create("Data").unwrap();
        assert!(!recover_if(&path, &digest, || panic!()).unwrap());
        data.create_file(CONFIG, &seed).unwrap();
        let settings = Settings::new(seed.clone(), &digest, 8).unwrap();
        settings.apply(&root, &data).unwrap();
        data.replace(CONFIG, &settings.prepared, &settings.canonical)
            .unwrap();
        root.create_file(NAME, b"partial lease").unwrap();
        assert!(recover_if(&path, &digest, || Ok(())).unwrap());
        data.verify(CONFIG, &seed).unwrap();
        assert!(root.kind(NAME).unwrap().is_none());
        let folder = root
            .names()
            .unwrap()
            .into_iter()
            .find(|n| n.to_string_lossy().starts_with("recovered-session-"))
            .unwrap();
        let evidence = root.sub(folder).unwrap();
        evidence.verify(CONFIG, &settings.canonical).unwrap();
        evidence.verify("lease.bin", b"partial lease").unwrap();
        assert!(!recover_if(&path, &digest, || panic!()).unwrap());
    }

    #[test]
    fn unexpected_change_or_running_game_preserves_both_files() {
        let (_tmp, path) = profile();
        let root = Dir::open(&path).unwrap();
        let data = root.create("Data").unwrap();
        let seed = sample();
        data.create_file(CONFIG, &seed).unwrap();
        let digest = hash(&seed);
        let settings = Settings::new(seed, &digest, 3).unwrap();
        settings.apply(&root, &data).unwrap();
        root.create_file(NAME, b"unfinished").unwrap();
        let count = Cell::new(0);
        assert!(
            recover_if(&path, &digest, || {
                count.set(count.get() + 1);
                if count.get() == 2 {
                    Err(unavailable())
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        data.verify(CONFIG, &settings.prepared).unwrap();
        data.replace(CONFIG, &settings.prepared, b"{}").unwrap();
        assert!(recover_if(&path, &digest, || Ok(())).is_err());
        data.verify(CONFIG, b"{}").unwrap();
        root.verify(NAME, b"unfinished").unwrap();
    }

    #[test]
    fn refuses_changed_claim_another_worker_and_links() {
        let (_tmp, path) = profile();
        let root = Dir::open(&path).unwrap();
        let lease = Lease::new();
        lease.acquire(&root).unwrap();
        assert!(Lease::new().acquire(&root).is_err());
        assert!(lease.release(&root, Some(42)).is_err());
        let _worker = root.lock_session().unwrap();
        assert!(recover_if(&path, "", || Ok(())).is_err());
        root.replace(NAME, &serde_json::to_vec(&lease).unwrap(), b"changed")
            .unwrap();
        assert!(lease.release(&root, None).is_err());
        let data = root.create("Data").unwrap();
        symlink(path.join(NAME), path.join("Data").join(CONFIG)).unwrap();
        assert!(data.read(CONFIG, LIMIT).is_err());
        fs::hard_link(path.join(NAME), path.join(BACKUP)).unwrap();
        assert!(root.read(BACKUP, LIMIT).is_err());
    }
}
