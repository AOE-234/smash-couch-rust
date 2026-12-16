//! Every mutable profile operation is relative to a pinned directory.
//! Refuse symlinks, multiply linked files, special files and parent traversal.

use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    process::geteuid,
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path},
};
use uuid::Uuid;

pub(crate) struct Dir(File);

fn valid(name: &OsStr) -> io::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
        return Err(invalid("A profile item has an unsafe name."));
    }
    Ok(())
}

pub(crate) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

pub(crate) fn optional<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(item) => Ok(Some(item)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn own_file(file: &File, replaced: bool) -> io::Result<()> {
    let info = file.metadata()?;
    if !info.is_file()
        || info.uid() != geteuid().as_raw()
        || (info.nlink() != 1 && !(replaced && info.nlink() == 0))
    {
        return Err(invalid("Expected a private file with no links."));
    }
    Ok(())
}

impl Dir {
    pub fn duplicate(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    /// Walk each component separately. Checking only the last one would
    /// still allow writes through a linked parent.
    pub fn open(path: &Path) -> io::Result<Self> {
        if !path.is_absolute()
            || path.as_os_str()
                != path
                    .components()
                    .collect::<std::path::PathBuf>()
                    .as_os_str()
        {
            return Err(invalid(
                "The profile folder needs a complete, normalized path.",
            ));
        }
        let mut dir = Self(File::open("/")?);
        for part in path.components().skip(1) {
            let Component::Normal(name) = part else {
                return Err(invalid("Unexpected folder path."));
            };
            dir = dir.open_dir(name)?;
        }
        Ok(dir)
    }

    fn open_dir(&self, name: &OsStr) -> io::Result<Self> {
        valid(name)?;
        let fd = fs::openat(
            &self.0,
            name,
            OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDONLY,
            Mode::empty(),
        )?;
        Ok(Self(fd.into()))
    }

    pub fn owned(self) -> io::Result<Self> {
        let info = self.0.metadata()?;
        if info.uid() != geteuid().as_raw() || info.mode() & 0o022 != 0 {
            return Err(invalid("Choose a private folder only you can change."));
        }
        Ok(self)
    }

    pub fn private(self) -> io::Result<Self> {
        if self.0.metadata()?.mode() & 0o077 != 0 {
            return Err(invalid("The controller folder is not private."));
        }
        self.owned()
    }

    pub fn same_as(&self, other: &Self) -> io::Result<bool> {
        let a = self.0.metadata()?;
        let b = other.0.metadata()?;
        Ok(a.dev() == b.dev() && a.ino() == b.ino())
    }

    pub fn verify_session_lock(&self, lock: &File) -> io::Result<()> {
        own_file(lock, false)?;
        let held = lock.metadata()?;
        let current = self.reader("session.lock", false)?.metadata()?;
        if held.dev() != current.dev() || held.ino() != current.ino() {
            return Err(invalid("The game’s private lock changed while playing."));
        }
        Ok(())
    }

    pub fn secure_socket(&self) -> io::Result<()> {
        if self.kind("in")? != Some(FileType::Socket) {
            return Err(invalid("The controller connection changed unexpectedly."));
        }
        fs::chmodat(
            &self.0,
            "in",
            Mode::from_raw_mode(0o600),
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        Ok(())
    }

    pub fn sub(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        self.open_dir(name.as_ref())?.owned()
    }

    pub fn create(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        let name = name.as_ref();
        valid(name)?;
        fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o700))?;
        self.sync()?;
        self.sub(name)
    }

    pub fn ensure(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        let name = name.as_ref();
        match optional(self.sub(name))? {
            Some(dir) => Ok(dir),
            None => self.create(name),
        }
    }

    pub fn kind(&self, name: impl AsRef<OsStr>) -> io::Result<Option<FileType>> {
        let name = name.as_ref();
        valid(name)?;
        match fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for entry in fs::Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name != "." && name != ".." {
                valid(name)?;
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// Separate from the launcher lock. Prevents accidental recovery from
    /// this same launcher while its worker is still finishing a session.
    pub fn lock_session(&self) -> io::Result<File> {
        let file: File = fs::openat(
            &self.0,
            "session.lock",
            OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::RDWR,
            Mode::from_raw_mode(0o600),
        )?
        .into();
        own_file(&file, false)?;
        file.try_lock().map_err(|_| {
            io::Error::new(
                ErrorKind::WouldBlock,
                "Another game is still running or finishing its save.",
            )
        })?;
        Ok(file)
    }

    pub fn reader(&self, name: impl AsRef<OsStr>, replaced: bool) -> io::Result<File> {
        let name = name.as_ref();
        valid(name)?;
        let file: File = fs::openat(
            &self.0,
            name,
            OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::RDONLY,
            Mode::empty(),
        )?
        .into();
        own_file(&file, replaced)?;
        Ok(file)
    }

    pub fn read(&self, name: impl AsRef<OsStr>, limit: usize) -> io::Result<Vec<u8>> {
        bounded(self.reader(name, false)?, limit)
    }

    pub fn writer(&self, name: impl AsRef<OsStr>) -> io::Result<File> {
        let name = name.as_ref();
        valid(name)?;
        let file: File = fs::openat(
            &self.0,
            name,
            OFlags::CLOEXEC
                | OFlags::NOFOLLOW
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::CREATE
                | OFlags::EXCL,
            Mode::from_raw_mode(0o600),
        )?
        .into();
        own_file(&file, false)?;
        Ok(file)
    }

    pub fn verify(&self, name: &str, expected: &[u8]) -> io::Result<()> {
        if self.read(name, expected.len())? != expected {
            return Err(invalid(
                "A file changed while the launcher was checking it.",
            ));
        }
        Ok(())
    }

    pub fn create_file(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut file = self.writer(name)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        self.sync()?;
        self.verify(name, bytes)
    }

    /// Exchange instead of silently overwriting. If a competing writer
    /// replaced the destination at the last moment, keep its original bytes
    /// and try to put them back. Leave both files if identity is uncertain.
    pub fn replace(&self, name: &str, previous: &[u8], bytes: &[u8]) -> io::Result<()> {
        let stage = format!(".swap-{}", Uuid::new_v4());
        self.create_file(&stage, bytes)?;
        if let Err(error) = self.verify(name, previous) {
            let _ = self.unlink(&stage, false);
            return Err(error);
        }
        let swap = || fs::renameat_with(&self.0, name, &self.0, &stage, RenameFlags::EXCHANGE);
        swap()?;
        if let Err(error) = self.verify(&stage, previous) {
            if self.verify(name, bytes).is_ok() {
                swap()?;
            }
            self.sync()?;
            return Err(error);
        }
        self.sync()?;
        self.verify(name, bytes)?;
        self.unlink(&stage, false)?;
        self.sync()
    }

    pub fn rename_new(&self, old: &str, new: &str) -> io::Result<()> {
        valid(old.as_ref())?;
        valid(new.as_ref())?;
        fs::renameat_with(&self.0, old, &self.0, new, RenameFlags::NOREPLACE)?;
        self.sync()
    }

    pub fn remove_verified(&self, name: &str, expected: &[u8]) -> io::Result<()> {
        self.verify(name, expected)?;
        let stage = format!(".retired-{}", Uuid::new_v4());
        self.rename_new(name, &stage)?;
        if let Err(error) = self.verify(&stage, expected) {
            self.rename_new(&stage, name)?;
            return Err(error);
        }
        self.unlink(&stage, false)?;
        self.sync()
    }

    pub fn unlink(&self, name: impl AsRef<OsStr>, directory: bool) -> io::Result<()> {
        let name = name.as_ref();
        valid(name)?;
        fs::unlinkat(
            &self.0,
            name,
            if directory {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            },
        )?;
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

pub(crate) fn bounded(mut file: File, limit: usize) -> io::Result<Vec<u8>> {
    let size = file.metadata()?.len();
    if size > limit as u64 {
        return Err(invalid("A profile file is larger than expected."));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(invalid("A profile file changed while it was being read."));
    }
    Ok(bytes)
}

impl Dir {
    /// The heartbeat is disposable. Publish a complete frame in one atomic
    /// step without forcing four disk flushes a second while playing.
    pub fn publish_frame(
        &self,
        name: &str,
        previous: Option<&[u8]>,
        bytes: &[u8],
    ) -> io::Result<()> {
        valid(name.as_ref())?;
        let stage = format!(".frame-{}", Uuid::new_v4());
        let mut writer = self.writer(&stage)?;
        writer.write_all(bytes)?;
        drop(writer);
        if let Some(before) = previous {
            self.verify(name, before)?;
            fs::renameat_with(&self.0, &stage, &self.0, name, RenameFlags::EXCHANGE)?;
            self.verify(&stage, before)?;
            self.unlink(&stage, false)
        } else {
            fs::renameat_with(&self.0, &stage, &self.0, name, RenameFlags::NOREPLACE)?;
            Ok(())
        }
    }
}
