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
    Managed { data: PathBuf },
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
                    && game == "--game-stdin" =>
            {
                Ok(Self::Managed { data: data.into() })
            }
            _ => Err(
                "Open Smash Couch to use the player. Developers can use --program with a single executable or an unpacked code package.",
            ),
        }
    }
}
const MAX_MODULE: u64 = 256 * 1024 * 1024;

/// stdin is a duplicate of the read-only descriptor selected by the parent.
/// Seek back to the beginning after preflight inspected the package directory.
pub fn inherited_image(bridge: &couch_session::PlayerBridge) -> Result<ProcessImage, Error> {
    use std::io::Seek;
    let mut stream = File::from(rustix::io::dup(std::io::stdin()).map_err(std::io::Error::from)?);
    if !stream.metadata()?.is_file() {
        return Err(Error::Unsupported);
    }
    stream.rewind()?;
    if !ryubing_loader::Partition::open(&mut stream)?.has_archives() {
        return ProcessImage::package(&mut stream);
    }
    let file = bridge.game_keys().map_err(|_| Error::KeyFile)?;
    couch_setup::with_checked_keys(&file, |bytes| ProcessImage::game(stream, bytes))
        .map_err(|_| Error::KeyFile)?
}

pub fn read_image(file: &Path) -> Result<ProcessImage, Error> {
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
    if file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "nsp" | "xci" | "pfs0" | "hfs0"
            )
        })
    {
        return ProcessImage::game(f, &[]);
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
        assert!(parse("-r /Data --graphics-backend metal --fullscreen --game-stdin").is_ok());
        assert!(parse("--program own.nro").is_ok());
        for bad in [
            "-r /Data --graphics-backend metal --fullscreen /game.nsp",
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
