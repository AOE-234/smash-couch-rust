//! Verify a separate Rust player against the packager's compile-time manifest.
//! A disk-only manifest cannot admit a player, even if its own hashes match.
use crate::{
    Result, SetupError,
    files::{Dir, invalid, read_capped},
};
use rustix::fs::FileType;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub const RUNTIME_MANIFEST: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/player-manifest.json"));
/// Empty for a setup-only build.
pub const RUNTIME_SHA256: &str = env!("COUCH_RUNTIME_PIN");
const EXECUTABLE: &str = "Contents/MacOS/CouchPlayer";
const HELPER: &str = "CouchPlayer.app";
const MANIFEST: &str = "Runtime.json";

#[derive(Debug, Clone)]
pub struct VerifiedPlayer {
    pub app: PathBuf,
    pub executable: PathBuf,
    pub manifest: PathBuf,
    pub manifest_sha256: &'static str,
}

#[derive(Clone)]
pub struct LaunchGate {
    pub root: PathBuf,
    pub data: PathBuf,
    pub config: PathBuf,
    pub game: PathBuf,
    pub game_file: std::sync::Arc<std::fs::File>,
    pub app: PathBuf,
    pub executable: PathBuf,
    pub manifest: PathBuf,
    pub manifest_sha256: &'static str,
    pub seed_sha256: &'static str,
}

struct Manifest {
    files: BTreeMap<String, String>,
    folders: BTreeSet<String>,
}

impl<'de> Deserialize<'de> for Manifest {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = Manifest;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("relative player file paths and lowercase SHA-256 digests")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Manifest, M::Error> {
                let mut files = BTreeMap::new();
                let mut folders = BTreeSet::new();
                while let Some((path, hash)) = map.next_entry::<String, String>()? {
                    if files.len() >= 16384
                        || path.len() > 1024
                        || !path.starts_with("Contents/")
                        || path.contains(['\\', ':', '\0'])
                        || path.split('/').count() > 32
                        || path.split('/').any(|v| matches!(v, "" | "." | ".."))
                        || path.eq_ignore_ascii_case("Contents/MacOS/Config.json")
                        || hash.len() != 64
                        || !hash
                            .bytes()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    {
                        return Err(de::Error::custom("Invalid player manifest"));
                    }
                    for (i, _) in path.match_indices('/') {
                        folders.insert(path[..i].to_owned());
                    }
                    if files.insert(path, hash).is_some() {
                        return Err(de::Error::custom("Duplicate player file"));
                    }
                }
                if [
                    EXECUTABLE,
                    "Contents/Info.plist",
                    "Contents/_CodeSignature/CodeResources",
                ]
                .iter()
                .any(|key| !files.contains_key(*key))
                    || files.keys().any(|key| folders.contains(key))
                {
                    return Err(de::Error::custom("Incomplete player app"));
                }
                Ok(Manifest { files, folders })
            }
        }
        de.deserialize_map(Entries)
    }
}

fn verify_files(dir: &Dir, prefix: &str, entries: &mut Manifest, buf: &mut [u8]) -> io::Result<()> {
    dir.visit(|name, kind| {
        let relative = format!("{prefix}{name}");
        match kind {
            FileType::Directory if entries.folders.remove(&relative) => {
                verify_files(&dir.child(name)?, &format!("{relative}/"), entries, buf)
            }
            FileType::RegularFile => {
                let expected = entries.files.remove(&relative).ok_or_else(invalid)?;
                let mut file = dir.file(name)?;
                let metadata = file.metadata()?;
                if relative == EXECUTABLE
                    && (metadata.len() == 0 || metadata.permissions().mode() & 0o111 == 0)
                {
                    return Err(invalid());
                }
                let mut digest = Sha256::new();
                let mut left = metadata.len();
                loop {
                    let n = file.read(buf)?;
                    if n == 0 {
                        break;
                    }
                    left = left.checked_sub(n as u64).ok_or_else(invalid)?;
                    digest.update(&buf[..n]);
                }
                if left != 0 || format!("{:x}", digest.finalize()) != expected {
                    return Err(invalid());
                }
                Ok(())
            }
            _ => Err(invalid()),
        }
    })
}

fn inspect(resources: &Path, embedded: &[u8], digest: &str) -> io::Result<(PathBuf, Dir)> {
    if embedded.is_empty()
        || format!("{:x}", Sha256::digest(embedded)) != digest
        || resources.file_name().is_none_or(|v| v != "Resources")
    {
        return Err(invalid());
    }
    let contents = resources.parent().ok_or_else(invalid)?;
    if contents.file_name().is_none_or(|v| v != "Contents") {
        return Err(invalid());
    }
    let outer = Dir::absolute(contents, false)?;
    let file = outer.child("Resources")?.file(MANIFEST)?;
    if read_capped(&file, embedded.len() as u64)? != embedded {
        return Err(invalid());
    }
    let mut entries: Manifest = serde_json::from_slice(embedded).map_err(|_| invalid())?;
    let app = outer.child("Helpers")?.child(HELPER)?;
    verify_files(&app, "", &mut entries, &mut vec![0; 256 * 1024])?;
    if !entries.files.is_empty() || !entries.folders.is_empty() {
        return Err(invalid());
    }
    Ok((contents.join("Helpers").join(HELPER), app))
}

#[cfg(target_os = "macos")]
fn verify_signature(app: &Path) -> bool {
    use std::process::{Command, Stdio};
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(target_os = "macos"))]
fn verify_signature(_: &Path) -> bool {
    false
}

/// Pass Contents/Resources inside the launcher. The player is always its sibling
/// Contents/Helpers/CouchPlayer.app. The player is never run during verification.
pub fn verify_runtime(resources: &Path) -> Result<VerifiedPlayer> {
    use SetupError::{PlayerChanged, PlayerMissing, Signature};
    if RUNTIME_SHA256.is_empty() || RUNTIME_MANIFEST.is_empty() {
        return Err(PlayerMissing);
    }
    let (app, opened) =
        inspect(resources, RUNTIME_MANIFEST, RUNTIME_SHA256).map_err(|_| PlayerChanged)?;
    if !verify_signature(&app) {
        return Err(Signature);
    }
    let current = Dir::absolute(&app, false).map_err(|_| PlayerChanged)?;
    if !opened.same(&current).map_err(|_| PlayerChanged)? {
        return Err(PlayerChanged);
    }
    Ok(VerifiedPlayer {
        executable: app.join(EXECUTABLE),
        app,
        manifest: resources.join(MANIFEST),
        manifest_sha256: RUNTIME_SHA256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn disk_manifest_cannot_admit_modified_extra_or_linked_files() {
        let temp = tempfile::tempdir().unwrap();
        let contents = temp.path().canonicalize().unwrap().join("Contents");
        let app = contents.join("Helpers").join(HELPER);
        let resources = contents.join("Resources");
        fs::create_dir_all(&resources).unwrap();
        let mut entries = BTreeMap::new();
        for name in [
            EXECUTABLE,
            "Contents/Info.plist",
            "Contents/_CodeSignature/CodeResources",
        ] {
            let path = app.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, name).unwrap();
            entries.insert(name, format!("{:x}", Sha256::digest(name)));
        }
        let manifest = serde_json::to_vec(&entries).unwrap();
        let pin = format!("{:x}", Sha256::digest(&manifest));
        fs::write(resources.join(MANIFEST), &manifest).unwrap();
        let executable = app.join(EXECUTABLE);
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_err());
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_ok());
        let extra = app.join("Contents/MacOS/Config.json");
        fs::write(&extra, b"settings").unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_err());
        fs::remove_file(extra).unwrap();
        fs::write(&executable, b"changed").unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_err());
        entries.insert(EXECUTABLE, format!("{:x}", Sha256::digest(b"changed")));
        fs::write(
            resources.join(MANIFEST),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_err());
        fs::write(resources.join(MANIFEST), &manifest).unwrap();
        fs::remove_file(&executable).unwrap();
        let outside = contents.join("outside");
        fs::write(&outside, EXECUTABLE).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&outside, executable).unwrap();
        assert!(inspect(&resources, &manifest, &pin).is_err());
    }
}
