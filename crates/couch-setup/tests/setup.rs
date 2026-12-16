//! Synthetic, offline fixtures only. No player, game data, real keys, or saves.
use couch_setup::{
    DEFAULTS, Profile, RUNTIME_SHA256, SEED_SHA256, Selections, SetupError, check_firmware_zip,
    check_game, check_keys, verify_runtime,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
};
use tempfile::{TempDir, tempdir};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const FIRST: &str = "0123456789abcdef0123456789ABCDEF";
const SECOND: &str = "12345678901234567890123456789012";

struct Fixture {
    _lifetime: TempDir,
    base: PathBuf,
    profile: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let lifetime = tempdir().unwrap();
        // The macOS temporary-directory alias may itself be a symbolic link.
        let base = lifetime.path().canonicalize().unwrap();
        let profile = base.join("RustPreview1");
        Self {
            _lifetime: lifetime,
            base,
            profile,
        }
    }

    fn files(&self) -> Selections {
        let game = self.base.join("Game.XCI");
        game_file(&game, 256, b"HEAD");
        let keys = self.base.join("prod.keys");
        fs::write(&keys, keys_text("0")).unwrap();
        let firmware = self.base.join("Firmware.zip");
        firmware_file(&firmware, false, CompressionMethod::Deflated);
        Selections {
            game: Some(game),
            keys: Some(keys),
            firmware: Some(firmware),
        }
    }
}

fn keys_text(symbol: &str) -> String {
    format!(" header_KEY = {} \r\n", symbol.repeat(64))
}

fn game_file(path: &Path, offset: u64, header: &[u8]) {
    // A sparse header fixture. No payload is generated or downloaded.
    let mut file = File::create(path).unwrap();
    file.set_len(1_000_000_001).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(header).unwrap();
}

fn firmware_file(path: &Path, duplicate: bool, mode: CompressionMethod) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    let options = SimpleFileOptions::default().compression_method(mode);
    let second = if duplicate { FIRST } else { SECOND };
    for (name, fill) in [
        (format!("firmware/{FIRST}.cnmt.nca"), 11),
        (format!("{second}.nca/00"), 22),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(&[fill; 4096]).unwrap();
    }
    zip.start_file("__MACOSX/._metadata", options).unwrap();
    zip.write_all(b"ignored").unwrap();
    zip.finish().unwrap();
}

#[test]
fn setup_is_private_survives_reopen_and_reuses_unchanged_files() {
    let f = Fixture::new();
    let files = f.files();
    let sibling = f.base.join("Portable59");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("save"), b"untouched").unwrap();
    {
        let profile = Profile::open(&f.profile).unwrap();
        profile.prepare().unwrap();
        assert!(!profile.status().ready());
        assert_eq!(
            fs::read(profile.data().join("Config.json")).unwrap(),
            DEFAULTS
        );
        assert_eq!(format!("{:x}", Sha256::digest(DEFAULTS)), SEED_SHA256);
        assert!(profile.import(&files).unwrap().ready());
        assert_eq!(profile.validate().unwrap(), *files.game.as_ref().unwrap());
        assert_eq!(
            fs::read(profile.data().join("system/prod.keys")).unwrap(),
            keys_text("0").as_bytes()
        );
        assert_eq!(
            fs::metadata(profile.data().join("system/prod.keys"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        let registered = profile.data().join("bis/system/Contents/registered");
        assert_eq!(fs::read_dir(&registered).unwrap().count(), 2);
        assert_eq!(
            fs::read(registered.join(format!("{}.nca/00", FIRST.to_lowercase()))).unwrap(),
            vec![11; 4096]
        );
        assert!(!profile.root().join("Setup.pending").exists());
        assert!(!profile.root().join("Setup.finished").exists());
        assert_eq!(fs::read(sibling.join("save")).unwrap(), b"untouched");
        assert!(files.firmware.as_ref().unwrap().is_file());
        assert!(files.keys.as_ref().unwrap().is_file());
        if RUNTIME_SHA256.is_empty() {
            assert!(matches!(
                profile.launch_gate(&f.base),
                Err(SetupError::PlayerMissing)
            ));
        }
    }
    let profile = Profile::open(&f.profile).unwrap();
    profile.prepare().unwrap();
    assert!(profile.status().ready());
    let moved = f.base.join("moved.xci");
    fs::rename(files.game.unwrap(), &moved).unwrap();
    let status = profile.status();
    assert!(status.game.is_none() && status.keys && status.firmware);
    let result = profile
        .import(&Selections {
            game: Some(moved.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(result.game, Some(moved));
    assert!(result.ready());
}

#[test]
fn rejected_replacement_preserves_all_three_choices() {
    let f = Fixture::new();
    let initial = f.files();
    let profile = Profile::open(&f.profile).unwrap();
    profile.import(&initial).unwrap();
    let replacement = f.base.join("replacement.nsp");
    game_file(&replacement, 0, b"PFS0");
    fs::write(initial.keys.as_ref().unwrap(), keys_text("f")).unwrap();
    firmware_file(
        initial.firmware.as_ref().unwrap(),
        true,
        CompressionMethod::Stored,
    );
    let changed = Selections {
        game: Some(replacement),
        ..initial.clone()
    };
    assert!(matches!(
        profile.import(&changed),
        Err(SetupError::Firmware)
    ));
    assert_eq!(profile.validate().unwrap(), initial.game.unwrap());
    assert_eq!(
        fs::read(profile.data().join("system/prod.keys")).unwrap(),
        keys_text("0").as_bytes()
    );
    assert!(profile.status().ready());
    firmware_file(
        changed.firmware.as_ref().unwrap(),
        false,
        CompressionMethod::Stored,
    );
    assert!(profile.import(&changed).unwrap().ready());
    assert_eq!(profile.validate().unwrap(), changed.game.unwrap());
    assert_eq!(
        fs::read(profile.data().join("system/prod.keys")).unwrap(),
        keys_text("f").as_bytes()
    );
}

#[test]
fn profile_lock_is_exclusive_and_never_follows_links() {
    let f = Fixture::new();
    let profile = Profile::open(&f.profile).unwrap();
    assert!(matches!(Profile::open(&f.profile), Err(SetupError::Busy)));
    drop(profile);
    let lock = f.profile.join("launcher.lock");
    let original = f.base.join("original");
    fs::rename(&lock, &original).unwrap();
    symlink(&original, &lock).unwrap();
    assert!(matches!(
        Profile::open(&f.profile),
        Err(SetupError::Profile)
    ));
    assert!(fs::read(&original).unwrap().is_empty());
    let alias = f.base.join("alias");
    symlink(&f.profile, &alias).unwrap();
    assert!(Profile::open(alias.join("other")).is_err());
    assert!(!f.profile.join("other").exists());
}

#[test]
fn setup_never_replaces_a_changed_config_or_writes_through_a_link() {
    let f = Fixture::new();
    let profile = Profile::open(&f.profile).unwrap();
    profile.prepare().unwrap();
    let config = profile.data().join("Config.json");
    fs::write(&config, b"existing session").unwrap();
    assert_eq!(profile.prepare(), Err(SetupError::Settings));
    assert_eq!(fs::read(&config).unwrap(), b"existing session");
    fs::write(&config, DEFAULTS).unwrap();
    let external = f.base.join("elsewhere");
    fs::create_dir(&external).unwrap();
    symlink(&external, profile.data().join("system")).unwrap();
    assert!(profile.import(&f.files()).is_err());
    assert!(!external.join("prod.keys").exists());
    assert!(!f.profile.join("Game.json").exists());
}

#[test]
fn headers_sizes_names_and_parent_links_are_checked() {
    let f = Fixture::new();
    let files = f.files();
    let game = files.game.unwrap();
    let key = files.keys.unwrap();
    check_game(&game).unwrap();
    check_keys(&key).unwrap();
    let link = f.base.join("linked.xci");
    symlink(&game, &link).unwrap();
    assert_eq!(check_game(&link), Err(SetupError::Game));
    game_file(&game, 0, b"PFS0");
    assert_eq!(check_game(&game), Err(SetupError::Game));
    let nsp = f.base.join("a.nsp");
    game_file(&nsp, 0, b"PFS0");
    check_game(&nsp).unwrap();
    File::options()
        .write(true)
        .open(&nsp)
        .unwrap()
        .set_len(1_000_000_000)
        .unwrap();
    assert_eq!(check_game(&nsp), Err(SetupError::Game));
    for bad in [
        keys_text("z"),
        keys_text("0").repeat(2),
        "header_key = 01234".into(),
    ] {
        fs::write(&key, &bad).unwrap();
        let error = check_keys(&key).unwrap_err();
        assert_eq!(error, SetupError::Keys);
        assert!(!error.to_string().contains(&bad));
    }
    File::create(&key).unwrap().set_len(4_194_304).unwrap();
    assert_eq!(check_keys(&key), Err(SetupError::Keys));
    let other = f.base.join("keys.txt");
    fs::write(&other, keys_text("0")).unwrap();
    assert_eq!(check_keys(&other), Err(SetupError::Keys));
}

#[test]
fn corrupt_data_and_symbolic_link_entries_are_rejected() {
    let f = Fixture::new();
    let zip = f.base.join("firmware.zip");
    firmware_file(&zip, false, CompressionMethod::Stored);
    check_firmware_zip(&zip).unwrap();
    let mut bytes = fs::read(&zip).unwrap();
    let first = bytes.windows(32).position(|v| v == [11u8; 32]).unwrap();
    bytes[first] ^= 1;
    fs::write(&zip, bytes).unwrap();
    assert_eq!(check_firmware_zip(&zip), Err(SetupError::Firmware));
    let mut archive = ZipWriter::new(File::create(&zip).unwrap());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for name in [FIRST, SECOND] {
        archive.start_file(format!("{name}.nca"), options).unwrap();
        archive.write_all(&[22; 4096]).unwrap();
    }
    archive.add_symlink("link", "outside", options).unwrap();
    archive.finish().unwrap();
    assert_eq!(check_firmware_zip(&zip), Err(SetupError::Firmware));
}

#[test]
fn unpinned_builds_always_decline_the_player() {
    let f = Fixture::new();
    if RUNTIME_SHA256.is_empty() {
        assert_eq!(
            verify_runtime(&f.base).unwrap_err(),
            SetupError::PlayerMissing
        );
    }
}

#[test]
fn checking_a_game_reads_only_the_saved_copy_and_rejects_a_replaced_link() {
    let f = Fixture::new();
    let p = Profile::open(&f.profile).unwrap();
    p.prepare().unwrap();
    let files = f.files();
    p.import(&files).unwrap();
    let selected = files.keys.unwrap();
    fs::write(&selected, keys_text("8")).unwrap();
    assert!(
        p.with_game_keys(|b| b == keys_text("0").as_bytes())
            .unwrap()
    );
    let path = p.data().join("system/prod.keys");
    fs::remove_file(&path).unwrap();
    symlink(&selected, &path).unwrap();
    assert!(matches!(
        p.with_game_keys(|_| panic!("followed the link")),
        Err(SetupError::Keys)
    ));
}
