//! Every lookup is relative to an open directory, one component at a time.
//! A replaced parent or a symlink cannot redirect a write to another profile.
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path},
};

const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);
const SAFE: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Id {
    device: u64,
    inode: u64,
}

pub(crate) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn component(name: &OsStr) -> io::Result<&OsStr> {
    if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
        Err(invalid())
    } else {
        Ok(name)
    }
}

pub(crate) struct Dir(File);

impl Dir {
    pub(crate) fn absolute(path: &Path, create: bool) -> io::Result<Self> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir)
            || parts.clone().any(|v| !matches!(v, Component::Normal(_)))
        {
            return Err(invalid());
        }
        let mut dir = Self(File::open("/")?);
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            dir = if create {
                dir.ensure(name)?
            } else {
                dir.child(name)?
            };
        }
        Ok(dir)
    }

    pub(crate) fn private(&self) -> io::Result<()> {
        let info = self.0.metadata()?;
        if info.uid() != rustix::process::geteuid().as_raw() || info.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    pub(crate) fn same(&self, other: &Self) -> io::Result<bool> {
        let (a, b) = (self.0.metadata()?, other.0.metadata()?);
        Ok(a.dev() == b.dev() && a.ino() == b.ino())
    }

    pub(crate) fn child(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        let fd = fs::openat(
            &self.0,
            component(name.as_ref())?,
            SAFE | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        Ok(Self(File::from(fd)))
    }

    pub(crate) fn create_dir(&self, name: &str) -> io::Result<Self> {
        fs::mkdirat(&self.0, component(name.as_ref())?, Mode::RWXU)?;
        self.sync()?;
        self.child(name)
    }

    pub(crate) fn ensure(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        let name = component(name.as_ref())?;
        match self.child(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::mkdirat(&self.0, name, Mode::RWXU) {
                    Ok(()) => self.sync()?,
                    Err(Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                self.child(name)
            }
            other => other,
        }
    }

    pub(crate) fn descendants(&self, names: &[&str], create: bool) -> io::Result<Self> {
        let mut dir = Self(self.0.try_clone()?);
        for name in names {
            dir = if create {
                dir.ensure(name)?
            } else {
                dir.child(name)?
            };
        }
        Ok(dir)
    }

    pub(crate) fn file(&self, name: impl AsRef<OsStr>) -> io::Result<File> {
        let name = component(name.as_ref())?;
        let before = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1
        {
            return Err(invalid());
        }
        let fd = fs::openat(&self.0, name, SAFE | OFlags::RDONLY, Mode::empty())?;
        let file = File::from(fd);
        let info = file.metadata()?;
        if !info.is_file()
            || info.nlink() != 1
            || info.dev() != before.st_dev as u64
            || info.ino() != before.st_ino as u64
        {
            return Err(invalid());
        }
        Ok(file)
    }

    pub(crate) fn lock_file(&self) -> io::Result<File> {
        self.id("launcher.lock", FileType::RegularFile)?;
        let file = File::from(fs::openat(
            &self.0,
            "launcher.lock",
            SAFE | OFlags::RDWR | OFlags::CREATE,
            PRIVATE,
        )?);
        let m = file.metadata()?;
        if !m.is_file()
            || m.nlink() != 1
            || m.uid() != rustix::process::geteuid().as_raw()
            || m.mode() & 0o077 != 0
        {
            return Err(invalid());
        }
        Ok(file)
    }

    pub(crate) fn create_file(&self, name: &str) -> io::Result<File> {
        let flags = SAFE | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
        Ok(File::from(fs::openat(
            &self.0,
            component(name.as_ref())?,
            flags,
            PRIVATE,
        )?))
    }

    pub(crate) fn write(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let mut file = self.create_file(name)?;
        file.write_all(bytes)?;
        fs::fsync(&file)?;
        self.sync()
    }

    pub(crate) fn info(&self, name: &str) -> io::Result<Option<(FileType, Id)>> {
        match fs::statat(
            &self.0,
            component(name.as_ref())?,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(Some((
                FileType::from_raw_mode(stat.st_mode),
                Id {
                    device: stat.st_dev as u64,
                    inode: stat.st_ino as u64,
                },
            ))),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn id(&self, name: &str, kind: FileType) -> io::Result<Option<Id>> {
        match self.info(name)? {
            None => Ok(None),
            Some((found, id)) if found == kind => Ok(Some(id)),
            Some(_) => Err(invalid()),
        }
    }

    /// Never overwrite a destination without keeping the original in its place.
    pub(crate) fn install(
        &self,
        src: &str,
        destination: &Self,
        name: &str,
        exchange: bool,
    ) -> io::Result<()> {
        let flags = if exchange {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        fs::renameat_with(
            &self.0,
            component(src.as_ref())?,
            &destination.0,
            component(name.as_ref())?,
            flags,
        )?;
        destination.sync()?;
        self.sync()
    }

    pub(crate) fn unlink(&self, name: &str, directory: bool) -> io::Result<()> {
        let flags = if directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        fs::unlinkat(&self.0, component(name.as_ref())?, flags)?;
        self.sync()
    }

    pub(crate) fn sync(&self) -> io::Result<()> {
        fs::fsync(&self.0)?;
        Ok(())
    }

    /// Bounds are checked while iterating, without allocating a list of names.
    pub(crate) fn visit(
        &self,
        mut visit: impl FnMut(&str, FileType) -> io::Result<()>,
    ) -> io::Result<()> {
        for item in fs::Dir::read_from(&self.0)? {
            let item = item?;
            let bytes = item.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let name = std::str::from_utf8(bytes).map_err(|_| invalid())?;
            let (kind, _) = self.info(name)?.ok_or_else(invalid)?;
            visit(name, kind)?;
        }
        Ok(())
    }
}

pub(crate) fn selected(path: &Path) -> io::Result<File> {
    let parent = path.parent().ok_or_else(invalid)?;
    Dir::absolute(parent, false)?.file(path.file_name().ok_or_else(invalid)?)
}

/// Reading one extra byte detects growth after the size check.
pub(crate) fn read_capped(file: &File, max: u64) -> io::Result<Vec<u8>> {
    let n = file.metadata()?.len();
    if n > max {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(n as usize);
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != n {
        return Err(invalid());
    }
    Ok(bytes)
}
