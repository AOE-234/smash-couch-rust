//! The standalone path is for a developer's own executable. It never
//! claims a lobby, uses the normal saves, or opens files named by the guest.
use rustix::fs::{Mode, OFlags, open};
use ryubing_loader::{Error, ProcessImage};
use std::{
    ffi::OsString,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub enum Launch {
    Managed { data: PathBuf, game: PathBuf },
    Standalone(PathBuf),
}
impl Launch {
    pub fn parse(args: &[OsString]) -> Result<Self, &'static str> {
        match args {
            [flag, file] if flag == "--program" && !file.is_empty() => {
                Ok(Self::Standalone(file.into()))
            }
            [root, data, backend, name, fullscreen, game]
                if root == "-r"
                    && backend == "--graphics-backend"
                    && name == "metal"
                    && fullscreen == "--fullscreen"
                    && Path::new(data).is_absolute()
                    && Path::new(game).is_absolute() =>
            {
                Ok(Self::Managed {
                    data: data.into(),
                    game: game.into(),
                })
            }
            _ => Err(
                "Open Smash Couch to use the player. Developers can use --program with a single executable or an unpacked code package.",
            ),
        }
    }
}
const MAX_MODULE: u64 = 256 * 1024 * 1024;

pub fn read_image(file: &Path, package: bool) -> Result<ProcessImage, Error> {
    let mut f = File::from(
        open(
            file,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    let metadata = f.metadata()?;
    if !metadata.is_file() {
        return Err(Error::Unsupported);
    }
    if package
        || file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "nsp" | "xci" | "pfs0" | "hfs0"
                )
            })
    {
        return ProcessImage::package(&mut f);
    }
    let len = metadata.len();
    if len > MAX_MODULE {
        return Err(Error::Limit("program"));
    }
    if len < 16 {
        return Err(Error::Invalid("program header"));
    }
    let mut data = Vec::new();
    data.try_reserve_exact(len as usize)
        .map_err(|_| Error::Limit("program"))?;
    data.resize(len as usize, 0);
    f.read_exact(&mut data)?;
    ProcessImage::standalone(&data)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_incomplete_or_redirected_invocations() {
        let parse = |s: &str| {
            Launch::parse(
                &s.split_ascii_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
        };
        assert!(parse("-r /Data --graphics-backend metal --fullscreen /game.nsp").is_ok());
        assert!(parse("--program own.nro").is_ok());
        for bad in [
            "",
            "--program",
            "-r Data --graphics-backend metal --fullscreen /test",
            "-r /Data --graphics-backend vulkan --fullscreen /test",
            "--program a b",
        ] {
            assert!(parse(bad).is_err());
        }
    }
}
