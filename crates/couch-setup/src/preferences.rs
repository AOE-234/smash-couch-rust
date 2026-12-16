//! Short, local lobby settings. Never store paths, identifiers, pairing
//! details, or button history in this file.
use super::{FileType, Profile, Result, SetupError, files::read_capped};
use serde::{Deserialize, Serialize};

const FILE: &str = "Lobby.json";
const LIMIT: u64 = 16384;

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preferences {
    pub names: [String; 8],
    pub sound: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            names: std::array::from_fn(|i| format!("Player {}", i + 1)),
            sound: true,
        }
    }
}

impl Preferences {
    fn check(&self) -> Result<()> {
        if self.names.iter().all(|s| {
            !s.trim().is_empty()
                && s.trim() == s
                && s.chars().count() <= 48
                && !s.chars().any(char::is_control)
        }) {
            Ok(())
        } else {
            Err(SetupError::Preferences)
        }
    }
}

impl Profile {
    pub fn preferences(&self) -> Result<Preferences> {
        let _guard = self.access()?;
        if self
            .dir
            .id(FILE, FileType::RegularFile)
            .map_err(|_| SetupError::Preferences)?
            .is_none()
        {
            return Ok(Preferences::default());
        }
        let bytes = self
            .dir
            .file(FILE)
            .and_then(|f| read_capped(&f, LIMIT))
            .map_err(|_| SetupError::Preferences)?;
        let prefs: Preferences =
            serde_json::from_slice(&bytes).map_err(|_| SetupError::Preferences)?;
        prefs.check()?;
        Ok(prefs)
    }

    pub fn save_preferences(&self, prefs: &Preferences) -> Result<()> {
        prefs.check()?;
        let _guard = self.access()?;
        let payload = serde_json::to_vec(prefs).map_err(|_| SetupError::Preferences)?;
        if payload.len() as u64 > LIMIT {
            return Err(SetupError::Preferences);
        }
        let exchange = self
            .dir
            .id(FILE, FileType::RegularFile)
            .map_err(|_| SetupError::Preferences)?
            .is_some();
        let mut suffix = [0u8; 16];
        getrandom::fill(&mut suffix).map_err(|_| SetupError::Storage)?;
        let temp = format!(".lobby-{:032x}", u128::from_le_bytes(suffix));
        self.dir
            .write(&temp, &payload)
            .map_err(|_| SetupError::Storage)?;
        // The profile lock excludes another cooperative writer. A failed swap
        // or directory sync keeps both versions for recovery.
        self.dir
            .install(&temp, &self.dir, FILE, exchange)
            .map_err(|_| SetupError::Storage)?;
        if exchange {
            self.dir
                .unlink(&temp, false)
                .and_then(|()| self.dir.sync())
                .map_err(|_| SetupError::Storage)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_local_labels_and_sound_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("preview");
        let profile = Profile::open(&path).unwrap();
        let mut prefs = profile.preferences().unwrap();
        prefs.names[0] = "Sam".into();
        profile.save_preferences(&prefs).unwrap();
        prefs.sound = false;
        profile.save_preferences(&prefs).unwrap();
        drop(profile);
        let profile = Profile::open(&path).unwrap();
        assert_eq!(profile.preferences().unwrap(), prefs);
        let mut invalid = prefs.clone();
        invalid.names[0] = "one\ntwo".into();
        assert!(profile.save_preferences(&invalid).is_err());
        assert_eq!(profile.preferences().unwrap(), prefs);
    }
}
