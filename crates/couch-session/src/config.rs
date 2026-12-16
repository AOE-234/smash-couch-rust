//! Temporary settings are derived from an approved seed. Never guess which
//! settings to discard when another program has changed this file.

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;

use crate::{
    Result, SessionError,
    files::{Dir, optional},
};

pub(crate) const CONFIG: &str = "Config.json";
pub(crate) const BACKUP: &str = "seed-config-backup.json";
pub(crate) const LIMIT: usize = 1 << 20;

pub(crate) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn approved(bytes: &[u8], hash_hex: &str) -> bool {
    hash(bytes).eq_ignore_ascii_case(hash_hex)
}

// JSON objects with repeated names cannot be compared reliably. Normal
// deserialization to Value silently drops the earlier value.
struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Parse;
        impl<'de> Visitor<'de> for Parse {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("settings with one value per name")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut input: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut object = Map::new();
                while let Some(name) = input.next_key::<String>()? {
                    if object.contains_key(&name) {
                        return Err(de::Error::custom("a setting appears twice"));
                    }
                    object.insert(name, input.next_value::<Unique>()?.0);
                }
                Ok(Unique(Value::Object(object)))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut input: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut array = Vec::new();
                while let Some(item) = input.next_element::<Unique>()? {
                    array.push(item.0);
                }
                Ok(Unique(Value::Array(array)))
            }
            fn visit_unit<E>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(v.into()))
            }
        }
        deserializer.deserialize_any(Parse)
    }
}

fn parse(bytes: &[u8]) -> Result<Value> {
    let Unique(mut object) = serde_json::from_slice(bytes).map_err(|_| {
        SessionError::new(
            "The settings file has unreadable or repeated entries. It has been left alone.",
        )
    })?;
    object.sort_all_objects();
    Ok(object)
}

pub(crate) struct Settings {
    pub seed: Vec<u8>,
    pub prepared: Vec<u8>,
    pub canonical: Vec<u8>,
    pub count: usize,
}

impl Settings {
    pub fn new(seed: Vec<u8>, expected_hash: &str, count: usize) -> Result<Self> {
        if !(1..=8).contains(&count) {
            return Err(SessionError::new("Choose between one and eight players."));
        }
        if !approved(&seed, expected_hash) {
            return Err(SessionError::new(
                "The original settings changed. Reopen setup before trying again.",
            ));
        }
        let mut value = parse(&seed)?;
        let template = &value["input_config"][0];
        let face = &template["right_joycon"];
        if value["version"] != 67
            || value["graphics_backend"] != "Metal"
            || value["vsync_mode"] != 0
            || value["enable_custom_vsync_interval"] != false
            || value["docked_mode"] != true
            || value["use_hypervisor"] != true
            || value.get("use_input_global_config").is_some()
            || value["remember_window_state"] != true
            || value["input_config"].as_array().map(Vec::len) != Some(1)
            || template.get("name").is_some()
            || template["version"] != 1
            || template["backend"] != "GamepadSDL2"
            || template["id"] != "couch-1"
            || template["player_index"] != "Player1"
            || template["controller_type"] != "ProController"
            || face["button_a"] != "B"
            || face["button_b"] != "A"
            || face["button_x"] != "Y"
            || face["button_y"] != "X"
        {
            return Err(SessionError::new(
                "These settings are for a different player or controller layout.",
            ));
        }

        // Keep unrecognized settings and the full positional mapping. Lobby
        // names and physical controller identities never enter the profile.
        let profiles = (1..=count)
            .map(|slot| {
                let mut profile = template.clone();
                profile["id"] = format!("couch-{slot}").into();
                profile["player_index"] = format!("Player{slot}").into();
                profile
            })
            .collect();
        value["input_config"] = Value::Array(profiles);
        for name in [
            "remember_window_state",
            "start_fullscreen",
            "show_confirm_exit",
        ] {
            value[name] = false.into();
        }
        value.sort_all_objects();
        let prepared = serde_json::to_vec_pretty(&value)?;
        let canonical = serde_json::to_vec(&value)?;
        if prepared.len() > LIMIT || parse(&prepared)? != value {
            return Err(SessionError::new(
                "The temporary player settings could not be verified.",
            ));
        }
        Ok(Self {
            seed,
            prepared,
            canonical,
            count,
        })
    }

    pub fn apply(&self, root: &Dir, data: &Dir) -> Result<()> {
        match optional(root.read(BACKUP, LIMIT))? {
            None => {
                // Keep a partial first write out of the one file trusted for
                // recovery. A crash can strand a unique temporary file only.
                let staging = format!(".seed-{}.part", uuid::Uuid::new_v4());
                root.create_file(&staging, &self.seed)?;
                if let Err(e) = root.rename_new(&staging, BACKUP) {
                    let _ = root.remove_verified(&staging, &self.seed);
                    return Err(e.into());
                }
                root.verify(BACKUP, &self.seed)?;
            }
            Some(previous) if previous == self.seed => (),
            Some(_) => {
                return Err(SessionError::new(
                    "The settings backup differs from this version. It was kept unchanged.",
                ));
            }
        }
        data.replace(CONFIG, &self.seed, &self.prepared)?;
        Ok(())
    }

    pub fn matches(&self, current: &[u8]) -> Option<&'static str> {
        if current == self.prepared {
            return Some("exact_prepared");
        }
        let value = parse(current).ok()?;
        (serde_json::to_vec(&value).ok()? == self.canonical).then_some("canonical_round_trip")
    }

    pub fn restore(&self, data: &Dir, current: &[u8], child_exited: bool) -> Result<&'static str> {
        let form = if child_exited {
            self.matches(current)
        } else if current == self.seed {
            data.verify(CONFIG, &self.seed)?;
            return Ok("unchanged_seed");
        } else {
            (current == self.prepared).then_some("exact_prepared")
        }.ok_or_else(|| SessionError::new(
            "The game settings changed unexpectedly. The current file and the backup were kept."))?;
        data.replace(CONFIG, current, &self.seed)?;
        data.verify(CONFIG, &self.seed)?;
        Ok(form)
    }
}

#[cfg(test)]
pub(crate) fn sample() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "version": 67, "graphics_backend": "Metal", "vsync_mode": 0,
        "enable_custom_vsync_interval": false, "use_hypervisor": true,
        "docked_mode": true, "remember_window_state": true, "show_confirm_exit": true,
        "start_fullscreen": true, "unchanged": [null, {"x": 0.5}],
        "input_config": [{
            "version": 1, "backend": "GamepadSDL2", "id": "couch-1", "player_index": "Player1",
            "controller_type": "ProController", "right_joycon": {
                "button_a": "B", "button_b": "A", "button_x": "Y", "button_y": "X"
            }, "motion": {"enable_motion": false}
        }]
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_only_positions_and_keeps_unknown_options() {
        let seed = sample();
        let expected = parse(&seed).unwrap();
        for count in 1..=8 {
            let config = Settings::new(seed.clone(), &hash(&seed), count).unwrap();
            let mut output = parse(&config.prepared).unwrap();
            assert_eq!(output["unchanged"], expected["unchanged"]);
            assert_eq!(output["remember_window_state"], false);
            assert_eq!(output["start_fullscreen"], false);
            assert_eq!(output["show_confirm_exit"], false);
            let profiles = output["input_config"].as_array().unwrap();
            assert_eq!(profiles.len(), count);
            for (i, profile) in profiles.iter().enumerate() {
                assert_eq!(profile["id"], format!("couch-{}", i + 1));
                assert_eq!(profile["player_index"], format!("Player{}", i + 1));
                assert_eq!(profile["motion"], expected["input_config"][0]["motion"]);
                assert!(profile.get("name").is_none());
            }
            assert_eq!(
                config.matches(&config.canonical),
                Some("canonical_round_trip")
            );
            output["input_config"][0]["motion"]["enable_motion"] = true.into();
            assert!(
                config
                    .matches(&serde_json::to_vec(&output).unwrap())
                    .is_none()
            );
        }
        for count in [0, 9, usize::MAX] {
            assert!(Settings::new(seed.clone(), &hash(&seed), count).is_err());
        }
        assert!(Settings::new(seed, &"0".repeat(64), 1).is_err());
    }

    #[test]
    fn duplicate_keys_and_unsupported_fields_are_refused() {
        assert!(parse(br#"{"a":{"x":false,"\u0078":true}}"#).is_err());
        for (field, value) in [
            ("version", 66.into()),
            ("use_input_global_config", false.into()),
        ] {
            let mut altered = parse(&sample()).unwrap();
            altered[field] = value;
            let seed = serde_json::to_vec(&altered).unwrap();
            assert!(Settings::new(seed.clone(), &hash(&seed), 2).is_err());
        }
    }
}
