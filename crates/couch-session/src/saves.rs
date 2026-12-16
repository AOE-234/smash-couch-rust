//! Persist only the private Rust format below the managed player's own Data
//! folder. All lookups are relative to the validated, open profile directory.
use crate::files::{Dir, invalid, optional};
use ryubing_fs::snapshot::{Fingerprint, Location, MAX_BYTES, Store, fingerprint};
use std::io;
use uuid::Uuid;

pub(crate) struct PrivateSaves(pub Dir);
impl PrivateSaves {
    fn folder(&self, create: bool) -> io::Result<Dir> {
        let sub = |parent: &Dir, name: &str| {
            if create {
                parent.ensure(name)?.private()
            } else {
                parent.sub(name)?.private()
            }
        };
        let bis = sub(&self.0, "bis")?;
        let user = sub(&bis, "user")?;
        let saves = sub(&user, "save")?;
        sub(&saves, "Rust1")
    }
}
impl Store for PrivateSaves {
    fn read(&self, key: Location) -> io::Result<Option<Vec<u8>>> {
        let Some(dir) = optional(self.folder(false))? else {
            return Ok(None);
        };
        optional(dir.read(&key.name(), MAX_BYTES))
    }
    fn replace(
        &mut self,
        key: Location,
        expected: Option<Fingerprint>,
        bytes: &[u8],
    ) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            return Err(invalid("This save is too large."));
        }
        let dir = self.folder(expected.is_none())?;
        let name = key.name();
        match expected {
            Some(hash) => {
                let previous = dir.read(&name, MAX_BYTES)?;
                if fingerprint(&previous) != hash {
                    return Err(invalid("The existing save changed. It was left alone."));
                }
                dir.replace(&name, &previous, bytes)?;
            }
            None => {
                let draft = format!(".new-save-{}", Uuid::new_v4());
                dir.create_file(&draft, bytes)?;
                if let Err(e) = dir.rename_new(&draft, &name) {
                    // No-replace prevents a simultaneous first commit from
                    // displacing an existing save. Only remove our own draft.
                    let _ = dir.remove_verified(&draft, bytes);
                    return Err(e);
                }
                dir.verify(&name, bytes)?;
            }
        }
        if !dir.same_as(&self.folder(false)?)? {
            return Err(invalid("The save folder moved."));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_fs::{FileMode, snapshot::Volume};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn snapshots_are_private_and_a_failed_commit_preserves_newer_bytes() {
        let base = tempfile::tempdir().unwrap();
        let dir = Dir::open(&base.path().canonicalize().unwrap())
            .unwrap()
            .owned()
            .unwrap();
        let mut saves = PrivateSaves(dir.create("Data").unwrap());
        let key = Location::account(19, [1; 16]).unwrap();
        let separate = Location::device(19).unwrap();
        let mut volume = Volume::open(key, &saves).unwrap();
        assert!(saves.read(key).unwrap().is_none());
        assert!(!base.path().join("Data/bis").exists());
        volume.fs.create_file("/progress", 5, 0).unwrap();
        let file = volume
            .fs
            .open_file("/progress", FileMode::ReadWrite)
            .unwrap();
        volume.fs.write(file, 0, b"first", 0).unwrap();
        volume.fs.close_file(file).unwrap();
        volume.commit(&mut saves).unwrap();
        let old = saves.read(key).unwrap().unwrap();
        assert!(saves.read(separate).unwrap().is_none());
        let mut second = Volume::open(key, &saves).unwrap();
        let file = second
            .fs
            .open_file("/progress", FileMode::ReadWrite)
            .unwrap();
        assert_eq!(second.fs.read(file, 0, 5, 0).unwrap(), b"first");
        second.fs.write(file, 0, b"later", 0).unwrap();
        second.fs.close_file(file).unwrap();
        second.commit(&mut saves).unwrap();
        volume.fs.delete_file("/progress").unwrap();
        assert!(volume.commit(&mut saves).is_err());
        assert!(saves.replace(key, None, &old).is_err());
        let folder = saves.folder(false).unwrap();
        assert_eq!(folder.names().unwrap().len(), 1);
        assert_ne!(saves.read(key).unwrap().unwrap(), old);
        assert!(
            Volume::open(key, &saves)
                .unwrap()
                .fs
                .entry_type("/progress")
                .is_ok()
        );
    }
    #[test]
    fn linked_folders_and_linked_files_never_redirect_a_save() {
        let home = tempfile::tempdir().unwrap();
        let root = Dir::open(&home.path().canonicalize().unwrap())
            .unwrap()
            .owned()
            .unwrap();
        let mut store = PrivateSaves(root.create("Data").unwrap());
        let outside = home.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let key = Location::device(21).unwrap();
        let alias = home.path().join("Data/bis");
        symlink(&outside, &alias).unwrap();
        assert!(store.replace(key, None, b"draft").is_err());
        assert_eq!(outside.read_dir().unwrap().count(), 0);
        fs::remove_file(alias).unwrap();
        store.folder(true).unwrap();
        let manual = outside.join("original");
        fs::write(&manual, b"old").unwrap();
        let name = home
            .path()
            .join("Data/bis/user/save/Rust1")
            .join(key.name());
        symlink(&manual, &name).unwrap();
        assert!(store.read(key).is_err());
        assert!(
            store
                .replace(key, Some(fingerprint(b"old")), b"new")
                .is_err()
        );
        assert_eq!(fs::read(&manual).unwrap(), b"old");
    }
}
