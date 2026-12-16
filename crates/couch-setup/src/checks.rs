use crate::{Result, SetupError, files::selected};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};
use zeroize::Zeroizing;

/// A format screen, not a title, ownership, or playability check.
pub fn check_game(path: &Path) -> Result<()> {
    open_game(path).map(drop)
}

/// Validate the same no-follow descriptor that will go to the player.
pub(crate) fn open_game(path: &Path) -> Result<File> {
    use SetupError::Game;
    let ext = path.extension().ok_or(Game)?;
    let (offset, signature) = if ext.eq_ignore_ascii_case("xci") {
        (256, *b"HEAD")
    } else if ext.eq_ignore_ascii_case("nsp") {
        (0, *b"PFS0")
    } else {
        return Err(Game);
    };
    let mut file = selected(path).map_err(|_| Game)?;
    if file.metadata().map_err(|_| Game)?.len() <= 1_000_000_000 {
        return Err(Game);
    }
    let mut header = [0; 4];
    file.seek(SeekFrom::Start(offset)).map_err(|_| Game)?;
    file.read_exact(&mut header).map_err(|_| Game)?;
    if header != signature {
        return Err(Game);
    }
    file.rewind().map_err(|_| Game)?;
    Ok(file)
}

/// Check a selected file without keeping its contents.
pub fn check_keys(path: &Path) -> Result<()> {
    selected_keys(path).map(drop)
}

pub(crate) fn selected_keys(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    if !path
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("prod.keys"))
    {
        return Err(SetupError::Keys);
    }
    key_bytes(&selected(path).map_err(|_| SetupError::Keys)?)
}

pub(crate) fn key_bytes(mut file: &File) -> Result<Zeroizing<Vec<u8>>> {
    use SetupError::Keys;
    let len = file.metadata().map_err(|_| Keys)?.len();
    if !(1..4_194_304).contains(&len) {
        return Err(Keys);
    }
    // Allocate once. Even a short read or a concurrent size change wipes the
    // entire input buffer before returning an error.
    let mut bytes = Zeroizing::new(vec![0; len as usize + 1]);
    file.read_exact(&mut bytes[..len as usize])
        .map_err(|_| Keys)?;
    if file.read(&mut bytes[len as usize..]).map_err(|_| Keys)? != 0 {
        return Err(Keys);
    }
    bytes.truncate(len as usize);
    let text = std::str::from_utf8(&bytes).map_err(|_| Keys)?;
    let mut found = false;
    for line in text.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("header_key") {
            continue;
        }
        let value = value.trim();
        if found || value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Keys);
        }
        found = true;
    }
    if !found || text.contains('\0') {
        return Err(Keys);
    }
    Ok(bytes)
}
