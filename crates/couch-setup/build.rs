//! Only the packager can pin a player. The app never learns a new hash from disk.
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=COUCH_RUNTIME_MANIFEST");
    let mut bytes = Vec::new();
    let mut pin = String::new();
    if let Some(path) = env::var_os("COUCH_RUNTIME_MANIFEST") {
        let path = PathBuf::from(path);
        let metadata =
            fs::symlink_metadata(&path).expect("Cannot read the requested player manifest");
        assert!(
            metadata.is_file() && (2..=4_194_304).contains(&metadata.len()),
            "Choose a regular player manifest between 2 bytes and 4 MiB"
        );
        println!("cargo:rerun-if-changed={}", path.display());
        bytes = fs::read(path).expect("Cannot read the requested player manifest");
        pin = format!("{:x}", Sha256::digest(&bytes));
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("player-manifest.json"), bytes).expect("Cannot embed the player manifest");
    println!("cargo:rustc-env=COUCH_RUNTIME_PIN={pin}");
}
