//! Only copy the four save locations after a successful exit. Never follow
//! links, include key files or prune an edited or unrecognized backup.

use crate::{
    files::{Dir, invalid, optional},
    stamp,
};
use rustix::fs::FileType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

const SOURCES: &[&[&str]] = &[
    &["bis", "user", "save"],
    &["bis", "user", "saveMeta"],
    &["bis", "system", "save"],
    &["system"],
];
const KEEP: usize = 10;
const DEST: &str = "launcher-backups/saves-auto";
const MARKER: &str = ".couch-backup.json";
const README: &[u8] =
    b"Smash Couch keeps the ten newest automatic save copies from this version.\n\
Each folder is named with the date and time in UTC. Key files are excluded.\n\
To restore a copy, quit Smash Couch first. Keep a copy of the current Data folder.\n\
Copy the save folders from your chosen backup to the same places inside Data.\n\
Merge the system folder to keep your own prod.keys file. Keep your original\n\
files until you have checked that the game can open your restored save.\n";

fn excluded(name: &OsStr) -> bool {
    // Includes nested key files, common backup suffixes and mixed case.
    let lower = name.as_bytes().to_ascii_lowercase();
    lower.windows(5).any(|x| x == b".keys") || lower.ends_with(b".key")
}

fn enter(dir: &Dir, path: &[&str], create: bool) -> io::Result<Dir> {
    let (name, remaining) = path
        .split_first()
        .ok_or_else(|| invalid("Missing save folder."))?;
    let next = if create {
        dir.ensure(name)?
    } else {
        dir.sub(name)?
    };
    if remaining.is_empty() {
        Ok(next)
    } else {
        enter(&next, remaining, create)
    }
}

fn check_depth(depth: usize) -> io::Result<()> {
    if depth > 64 {
        return Err(invalid("The save folder is too deeply nested."));
    }
    Ok(())
}

fn copy_tree(source: &Dir, target: &Dir, depth: usize, saved: &mut bool) -> io::Result<()> {
    check_depth(depth)?;
    for name in source.names()? {
        if excluded(&name) {
            continue;
        }
        match source.kind(&name)? {
            Some(FileType::Directory) => {
                copy_tree(
                    &source.sub(&name)?,
                    &target.create(&name)?,
                    depth + 1,
                    saved,
                )?;
            }
            Some(FileType::RegularFile) => {
                let mut reader = source.reader(&name, false)?;
                let size = reader.metadata()?.len();
                let mut file = target.writer(&name)?;
                let copied = io::copy(&mut (&mut reader).take(size.saturating_add(1)), &mut file)?;
                if size != copied
                    || reader.metadata()?.len() != size
                    || file.metadata()?.len() != size
                {
                    return Err(invalid("A save changed while it was being copied."));
                }
                file.sync_all()?;
                *saved |= copied > 0;
            }
            _ => {
                return Err(invalid(
                    "A linked or unusual file was found in the save folder.",
                ));
            }
        }
    }
    target.sync()
}

// Hash the complete inventory so a user's extra files, changed saves,
// manual folders and backups from other versions cannot be removed.
fn digest(tree: &Dir, depth: usize) -> io::Result<[u8; 32]> {
    check_depth(depth)?;
    let mut hash = Sha256::new();
    let mut names = tree.names()?;
    names.sort();
    for name in names {
        if depth == 0 && name == MARKER {
            continue;
        }
        hash.update((name.as_bytes().len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        match tree.kind(&name)? {
            Some(FileType::Directory) => {
                hash.update(b"D");
                hash.update(digest(&tree.sub(name)?, depth + 1)?);
            }
            Some(FileType::RegularFile) => {
                hash.update(b"F");
                let mut reader = tree.reader(name, false)?;
                let mut contents = Sha256::new();
                io::copy(&mut reader, &mut contents)?;
                hash.update(contents.finalize());
            }
            _ => {
                return Err(invalid(
                    "This backup contains a link or another unfamiliar item.",
                ));
            }
        }
    }
    Ok(hash.finalize().into())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u8,
    name: String,
    digest: [u8; 32],
}

fn is_auto_name(name: &str) -> bool {
    name.len() == 21
        && name.strip_prefix("auto-").is_some_and(|time| {
            chrono::NaiveDateTime::parse_from_str(time, "%Y%m%dT%H%M%SZ").is_ok()
        })
}

fn remove_copy(tree: &Dir, depth: usize) -> io::Result<()> {
    check_depth(depth)?;
    for name in tree.names()? {
        match tree.kind(&name)? {
            Some(FileType::Directory) => {
                remove_copy(&tree.sub(&name)?, depth + 1)?;
                tree.unlink(name, true)?;
            }
            Some(FileType::RegularFile) => tree.unlink(name, false)?,
            _ => return Err(invalid("A backup changed during cleanup.")),
        }
    }
    Ok(())
}

fn prune(dest: &Dir, keep: usize) -> io::Result<()> {
    let mut copies = Vec::new();
    for name in dest.names()? {
        let Some(name) = name.to_str().filter(|n| is_auto_name(n)) else {
            continue;
        };
        let Ok(tree) = dest.sub(name) else {
            continue;
        };
        let Ok(bytes) = tree.read(MARKER, 1024) else {
            continue;
        };
        let Ok(marker) = serde_json::from_slice::<Marker>(&bytes) else {
            continue;
        };
        if marker.version == 1 && marker.name == name {
            copies.push(marker);
        }
    }
    copies.sort_by(|a, b| b.name.cmp(&a.name));
    for marker in copies.into_iter().skip(keep.max(1)) {
        let tree = dest.sub(&marker.name)?;
        if digest(&tree, 0).ok() != Some(marker.digest) {
            continue;
        }
        let retired = format!(".retired-{}", Uuid::new_v4());
        dest.rename_new(&marker.name, &retired)?;
        if !tree.same_as(&dest.sub(&retired)?)?
            || tree.verify(MARKER, &serde_json::to_vec(&marker)?).is_err()
            || digest(&tree, 0).ok() != Some(marker.digest)
        {
            dest.rename_new(&retired, &marker.name)?;
            return Err(invalid("A backup changed during cleanup."));
        }
        remove_copy(&tree, 0)?;
        dest.unlink(&retired, true)?;
    }
    dest.sync()
}

pub(crate) fn snapshot(path: &Path, root: &Dir, data: &Dir) -> io::Result<Option<PathBuf>> {
    snapshot_at(path, root, data, &format!("auto-{}", stamp()), KEEP)
}

fn snapshot_at(
    path: &Path,
    root: &Dir,
    data: &Dir,
    name: &str,
    keep: usize,
) -> io::Result<Option<PathBuf>> {
    if !is_auto_name(name) {
        return Err(invalid("Invalid save backup date."));
    }
    let mut sources = Vec::new();
    for parts in SOURCES {
        if let Some(folder) = optional(enter(data, parts, false))? {
            sources.push((parts, folder));
        }
    }
    if sources.is_empty() {
        return Ok(None);
    }

    let dest = root.ensure("launcher-backups")?.ensure("saves-auto")?;
    if dest.kind("README.txt")?.is_none() {
        dest.create_file("README.txt", README)?;
    }
    if dest.kind(name)?.is_some() {
        return Ok(None);
    }

    let partial = format!(".partial-{}", Uuid::new_v4());
    let tree = dest.create(&partial)?;
    let mut has_save_bytes = false;
    let result = (|| {
        for (parts, folder) in sources {
            let mut copied = false;
            copy_tree(&folder, &enter(&tree, parts, true)?, 0, &mut copied)?;
            // System files and save metadata accompany a real save. They
            // must never evict a copy of actual user progress on their own.
            has_save_bytes |= copied && *parts == SOURCES[0];
        }
        if !has_save_bytes {
            return Ok(());
        }
        let record = Marker {
            version: 1,
            name: name.to_owned(),
            digest: digest(&tree, 0)?,
        };
        tree.create_file(MARKER, &serde_json::to_vec(&record)?)?;
        tree.sync()
    })();
    if let Err(error) = result {
        if let Ok(current) = dest.sub(&partial)
            && tree.same_as(&current).unwrap_or(false)
            && remove_copy(&tree, 0).is_ok()
        {
            let _ = dest.unlink(&partial, true);
        }
        return Err(error);
    }
    if !has_save_bytes {
        if !tree.same_as(&dest.sub(&partial)?)? {
            return Err(invalid("Backup staging folder changed."));
        }
        remove_copy(&tree, 0)?;
        dest.unlink(&partial, true)?;
        dest.sync()?;
        return Ok(None);
    }
    dest.rename_new(&partial, name)?;
    prune(&dest, keep)?;
    Ok(Some(path.join(DEST).join(name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn a_keys_only_session_cannot_replace_the_only_real_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let root = Dir::open(&path).unwrap();
        let data = root.create("Data").unwrap();
        let system = data.create("system").unwrap();
        system.create_file("prod.keys", b"excluded").unwrap();
        let save = enter(&data, SOURCES[0], true).unwrap();
        save.create_file("progress", b"saved").unwrap();
        let saved = snapshot_at(&path, &root, &data, "auto-20261127T034112Z", 1)
            .unwrap()
            .unwrap();
        save.unlink("progress", false).unwrap();
        system.create_file("accounts.bin", b"metadata").unwrap();
        let meta = enter(&data, SOURCES[1], true).unwrap();
        meta.create_file("title", b"metadata").unwrap();
        assert!(
            snapshot_at(&path, &root, &data, "auto-20261127T034113Z", 1)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fs::read(saved.join("bis/user/save/progress")).unwrap(),
            b"saved"
        );
    }
    #[test]
    fn scope_excludes_keys_and_pruning_protects_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let root = Dir::open(&path).unwrap();
        let data = root.create("Data").unwrap();
        data.create_file("Config.json", b"private").unwrap();
        let system = data.create("system").unwrap();
        system.create_file("prod.keys", b"excluded").unwrap();
        let child = system.create("accounts").unwrap();
        child.create_file("title.KeYs.bak", b"excluded").unwrap();
        child.create_file("name", b"test").unwrap();
        let save = enter(&data, SOURCES[0], true).unwrap();
        save.create_file("game", b"saved").unwrap();
        let make = |day: usize| {
            snapshot_at(
                &path,
                &root,
                &data,
                &format!("auto-202601{day:02}T080000Z"),
                1,
            )
            .unwrap()
            .unwrap()
        };
        let first = make(1);
        assert!(!first.join("system/prod.keys").exists());
        assert!(!first.join("system/accounts/title.KeYs.bak").exists());
        assert!(!first.join("Config.json").exists());
        assert_eq!(
            fs::read(first.join("bis/user/save/game")).unwrap(),
            b"saved"
        );
        fs::write(first.join("keep-me"), b"manual").unwrap();
        let manual = path.join(DEST).join("auto-20240101T010203Z");
        fs::create_dir(&manual).unwrap();
        let second = make(2);
        let third = make(3);
        assert!(first.join("keep-me").exists());
        assert!(manual.exists());
        assert!(!second.exists());
        assert!(third.exists());
    }

    #[test]
    fn symlink_out_of_save_folder_is_never_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let root = Dir::open(&path).unwrap();
        let data = root.create("Data").unwrap();
        data.create("system").unwrap();
        symlink(&path, path.join("Data/system/escape")).unwrap();
        assert!(snapshot_at(&path, &root, &data, "auto-20261127T034113Z", KEEP).is_err());
        assert!(!path.join(DEST).join("auto-20261127T034113Z").exists());
    }
}
