//! A small journal for the three setup choices. Changes are staged on the same
//! volume. A pending journal rolls back after an interruption. A finished journal
//! means only the private copies in the scratch directory still need cleanup.
use crate::{
    Result, SetupError,
    files::{Dir, Id, invalid, read_capped},
    firmware,
};
use rustix::fs::FileType::{self, Directory, RegularFile};
use serde::{Deserialize, Serialize};
use std::{fs::File, io};

const PENDING: &str = "Setup.pending";
const FINISHED: &str = "Setup.finished";
const PLAN: &str = "Plan.json";
const DRAFT: &str = "Plan.part";
pub(crate) const GAME_FILE: &str = "Game.json";
pub(crate) const KEY_FILE: &str = "prod.keys";
pub(crate) const FIRMWARE: &str = "registered";
pub(crate) const KEY_PARENT: &[&str] = &["Data", "system"];
pub(crate) const FW_PARENT: &[&str] = &["Data", "bis", "system", "Contents"];

#[derive(Serialize, Deserialize, Clone, Copy, Eq, PartialEq)]
enum Choice {
    Game,
    Keys,
    Firmware,
}
use Choice::*;
const CHOICES: [Choice; 3] = [Game, Keys, Firmware];

impl Choice {
    fn target(self) -> (&'static [&'static str], &'static str, FileType) {
        match self {
            Game => (&[], GAME_FILE, RegularFile),
            Keys => (KEY_PARENT, KEY_FILE, RegularFile),
            Firmware => (FW_PARENT, FIRMWARE, Directory),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    item: Choice,
    previous: Option<Id>,
    incoming: Id,
}

impl Change {
    fn stage(root: &Dir, dir: &Dir, item: Choice) -> io::Result<Option<Self>> {
        let (parents, name, kind) = item.target();
        let Some(incoming) = dir.id(name, kind)? else {
            return Ok(None);
        };
        let live = root.descendants(parents, true)?;
        let previous = live.id(name, kind)?;
        if previous.is_some() {
            // Only replace data in the exact layout this app creates.
            match item {
                Firmware => {
                    firmware::stage_items(&live.child(name)?)?;
                }
                Game | Keys => {
                    live.file(name)?;
                }
            }
        }
        if previous == Some(incoming) {
            return Err(invalid());
        }
        Ok(Some(Self {
            item,
            previous,
            incoming,
        }))
    }

    fn apply(&self, root: &Dir, dir: &Dir, rollback: bool) -> io::Result<()> {
        let (parents, name, kind) = self.item.target();
        let live = root.descendants(parents, false)?;
        let pair = (live.id(name, kind)?, dir.id(name, kind)?);
        let before = (self.previous, Some(self.incoming));
        let after = (Some(self.incoming), self.previous);
        if rollback {
            if pair == before {
                return Ok(());
            } // already restored, or never swapped
            if pair != after {
                return Err(invalid());
            }
            live.install(name, dir, name, self.previous.is_some())
        } else {
            if pair != before {
                return Err(invalid());
            }
            dir.install(name, &live, name, self.previous.is_some())
        }
    }
}

pub(crate) fn nonce() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| invalid())?;
    let bytes = u128::from_le_bytes(bytes);
    Ok(format!("{bytes:032x}"))
}

fn stage_name(marker: File) -> io::Result<String> {
    let id = read_capped(&marker, 32)?;
    if id.len() != 32 || !id.iter().all(|v| v.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    Ok(format!(
        "Setup-{}",
        std::str::from_utf8(&id).map_err(|_| invalid())?
    ))
}

fn clean(root: &Dir) -> io::Result<()> {
    let name = stage_name(root.file(FINISHED)?)?;
    if root.id(&name, Directory)?.is_some() {
        let dir = root.child(&name)?;
        dir.private()?;
        for item in CHOICES {
            let (_, child, kind) = item.target();
            if dir.id(child, kind)?.is_some() {
                if item == Firmware {
                    firmware::clean_stage(&dir.child(child)?)?;
                }
                dir.unlink(child, kind == Directory)?;
            }
        }
        for child in [PLAN, DRAFT] {
            if dir.id(child, RegularFile)?.is_some() {
                dir.unlink(child, false)?;
            }
        }
        root.unlink(&name, true)?;
    }
    root.unlink(FINISHED, false)
}

pub(crate) fn clear(root: &Dir) -> io::Result<bool> {
    Ok(root.id(PENDING, RegularFile)?.is_none() && root.id(FINISHED, RegularFile)?.is_none())
}

fn recover_inner(root: &Dir) -> io::Result<()> {
    let finished = root.id(FINISHED, RegularFile)?.is_some();
    if root.id(PENDING, RegularFile)?.is_some() {
        if finished {
            return Err(invalid());
        }
        let dir = root.child(stage_name(root.file(PENDING)?)?)?;
        dir.private()?;
        // No plan means the copies were incomplete. No swaps could have started.
        if dir.id(PLAN, RegularFile)?.is_some() {
            let bytes = read_capped(&dir.file(PLAN)?, 4096)?;
            let plan: Vec<Change> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if plan.len() > CHOICES.len()
                || CHOICES
                    .iter()
                    .any(|v| plan.iter().filter(|c| c.item == *v).count() > 1)
            {
                return Err(invalid());
            }
            for change in plan.iter().rev() {
                change.apply(root, &dir, true)?;
            }
        }
        root.install(PENDING, root, FINISHED, false)?;
    } else if !finished {
        return Ok(());
    }
    clean(root)
}

pub(crate) fn recover(root: &Dir) -> Result<()> {
    recover_inner(root).map_err(|_| SetupError::Recovery)
}

fn begin(root: &Dir) -> io::Result<Dir> {
    if !clear(root)? {
        return Err(invalid());
    }
    let id = nonce()?;
    let dir = root.create_dir(&format!("Setup-{id}"))?;
    dir.write("Receipt.part", id.as_bytes())?;
    dir.install("Receipt.part", root, PENDING, false)?;
    Ok(dir)
}

fn plan(root: &Dir, dir: &Dir) -> io::Result<Vec<Change>> {
    let mut changes = Vec::new();
    for item in CHOICES {
        if let Some(change) = Change::stage(root, dir, item)? {
            changes.push(change);
        }
    }
    let bytes = serde_json::to_vec(&changes).map_err(|_| invalid())?;
    dir.write(DRAFT, &bytes)?;
    dir.install(DRAFT, dir, PLAN, false)?;
    Ok(changes)
}

pub(crate) fn replace<T>(
    root: &Dir,
    stage: impl FnOnce(&Dir) -> Result<()>,
    validate: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let result = (|| {
        let dir = begin(root)?;
        stage(&dir)?;
        for change in plan(root, &dir)? {
            change.apply(root, &dir, false)?;
        }
        let result = validate()?;
        root.install(PENDING, root, FINISHED, false)?;
        Ok(result)
    })();
    // This is also the restart path. A failed cleanup never triggers a second
    // swap of committed data. An interrupted rollback can safely resume.
    recover(root)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_between_swaps_restores_originals_and_removes_new_files() {
        for swaps in 0..=3 {
            let temp = tempfile::tempdir().unwrap();
            let root = Dir::absolute(&temp.path().canonicalize().unwrap(), false).unwrap();
            root.write(GAME_FILE, b"old game").unwrap();
            let old = root
                .descendants(FW_PARENT, true)
                .unwrap()
                .create_dir(FIRMWARE)
                .unwrap();
            let name = "10000000000000000000000000000000.nca";
            old.create_dir(name)
                .unwrap()
                .write("00", b"old content")
                .unwrap();
            {
                let stage = begin(&root).unwrap();
                stage.write(GAME_FILE, b"new game").unwrap();
                stage.write(KEY_FILE, b"new keys").unwrap();
                stage
                    .create_dir(FIRMWARE)
                    .unwrap()
                    .create_dir(name)
                    .unwrap()
                    .write("00", b"new content")
                    .unwrap();
                for change in plan(&root, &stage).unwrap().iter().take(swaps) {
                    change.apply(&root, &stage, false).unwrap();
                }
                // Simulate a restart before the commit marker.
            }
            recover(&root).unwrap();
            recover(&root).unwrap();
            assert!(clear(&root).unwrap());
            assert_eq!(
                read_capped(&root.file(GAME_FILE).unwrap(), 32).unwrap(),
                b"old game"
            );
            assert!(
                root.descendants(KEY_PARENT, false)
                    .unwrap()
                    .info(KEY_FILE)
                    .unwrap()
                    .is_none()
            );
            let restored = root
                .descendants(FW_PARENT, false)
                .unwrap()
                .child(FIRMWARE)
                .unwrap();
            let contents = restored.child(name).unwrap().file("00").unwrap();
            assert_eq!(read_capped(&contents, 32).unwrap(), b"old content");
        }
    }

    #[test]
    fn interrupted_cleanup_keeps_the_committed_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = Dir::absolute(&temp.path().canonicalize().unwrap(), false).unwrap();
        root.write(GAME_FILE, b"before").unwrap();
        let stage = begin(&root).unwrap();
        stage.write(GAME_FILE, b"after").unwrap();
        for change in plan(&root, &stage).unwrap() {
            change.apply(&root, &stage, false).unwrap();
        }
        root.install(PENDING, &root, FINISHED, false).unwrap();
        recover(&root).unwrap();
        assert_eq!(
            read_capped(&root.file(GAME_FILE).unwrap(), 32).unwrap(),
            b"after"
        );
        assert!(clear(&root).unwrap());
    }

    #[test]
    fn an_unknown_marker_is_preserved_for_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let root = Dir::absolute(&temp.path().canonicalize().unwrap(), false).unwrap();
        root.write(PENDING, b"../other").unwrap();
        assert_eq!(recover(&root), Err(SetupError::Recovery));
        assert_eq!(
            read_capped(&root.file(PENDING).unwrap(), 32).unwrap(),
            b"../other"
        );
    }
}
