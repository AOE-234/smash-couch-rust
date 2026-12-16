//! Build and sign two fresh bundles. This tool never opens either program,
//! reads a profile, runs games, uploads a file or replaces an existing app.
#![forbid(unsafe_code)]
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    error::Error,
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn checked(cmd: &mut Command) -> Result<()> {
    if !cmd.status()?.success() {
        return Err(format!(
            "{} stopped before packaging finished.",
            cmd.get_program().to_string_lossy()
        )
        .into());
    }
    Ok(())
}

fn build(root: &Path, package: &str, manifest: Option<&Path>) -> Result<PathBuf> {
    let target = root.join("target");
    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .current_dir(root)
        .args([
            "build",
            "--locked",
            "--release",
            "--jobs",
            "1",
            "--package",
            package,
            "--target-dir",
        ])
        .arg(&target)
        .env("MACOSX_DEPLOYMENT_TARGET", "14.0")
        .env_remove("COUCH_RUNTIME_MANIFEST")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("RUSTFLAGS")
        .env("CARGO_PROFILE_RELEASE_STRIP", "symbols");
    // No source path in an embedded panic or file!() diagnostic should
    // identify the person who made the local build.
    let mut args = Vec::new();
    let mut remap = |from: &Path, to: &str| {
        args.push(format!("--remap-path-prefix={}={to}", from.display()));
    };
    if let Some(home) = env::home_dir() {
        remap(&home, "/build/user");
    }
    remap(root, "/build/source");
    command.env("CARGO_ENCODED_RUSTFLAGS", args.join("\x1f"));
    if let Some(file) = manifest {
        command.env("COUCH_RUNTIME_MANIFEST", file);
    }
    checked(&mut command)?;
    let binary = target.join("release").join(package);
    if !fs::symlink_metadata(&binary)?.is_file() {
        return Err("The compiler did not make a regular executable.".into());
    }
    Ok(binary)
}

fn bundle(path: &Path, name: &str, binary: &Path, plist: &str) -> Result<()> {
    let dir = path.join("Contents/MacOS");
    fs::create_dir_all(&dir)?;
    fs::copy(binary, dir.join(name))?;
    let info = path.join("Contents/Info.plist");
    fs::write(&info, plist.replace("@VERSION@", env!("CARGO_PKG_VERSION")))?;
    checked(Command::new("/usr/bin/plutil").arg("-lint").arg(&info))?;
    Ok(())
}
fn sign(bundle: &Path) -> Result<()> {
    // Only newly staged binaries are re-signed. The linker signs arm64
    // executables once before the bundle and its resources exist.
    checked(
        Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(bundle),
    )?;
    checked(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--deep"])
            .arg(bundle),
    )
}
fn digest(file: &Path) -> Result<String> {
    let mut input = fs::File::open(file)?;
    let mut hash = Sha256::new();
    let mut window = [0u8; 65536];
    loop {
        let n = input.read(&mut window)?;
        if n == 0 {
            break;
        }
        hash.update(&window[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn inventory(root: &Path, path: &Path, hashes: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let file = entry.path();
        if kind.is_dir() {
            inventory(root, &file, hashes)?;
        } else if kind.is_file() {
            let relative = file
                .strip_prefix(root)?
                .to_str()
                .ok_or("An unexpected file name was found.")?;
            hashes.insert(relative.to_owned(), digest(&file)?);
        } else {
            return Err("A link or device cannot go into the player.".into());
        }
    }
    Ok(())
}
fn manifest_bytes(helper: &Path) -> Result<Vec<u8>> {
    let mut files = BTreeMap::new();
    inventory(helper, helper, &mut files)?;
    for item in [
        "Contents/Info.plist",
        "Contents/MacOS/CouchPlayer",
        "Contents/_CodeSignature/CodeResources",
    ] {
        if !files.contains_key(item) {
            return Err(format!("The player is missing {item}.").into());
        }
    }
    Ok(serde_json::to_vec_pretty(&files)?)
}

#[cfg(target_os = "macos")]
fn finish(src: &Path, dest: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, src, CWD, dest, RenameFlags::NOREPLACE)?;
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn finish(_: &Path, _: &Path) -> Result<()> {
    Err("Use an Apple Silicon Mac.".into())
}

fn package() -> Result<()> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Err("Use an Apple Silicon Mac.".into());
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?;
    let mut args = env::args_os().skip(1);
    let dest = PathBuf::from(
        args.next()
            .ok_or("Choose a new output path ending in .app.")?,
    );
    if args.next().is_some() || dest.extension() != Some(OsStr::new("app")) || dest.try_exists()? {
        return Err("Choose one unused name ending in .app. Existing copies stay in place.".into());
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let dest = parent.join(dest.file_name().ok_or("Choose an app name.")?);
    let scratch = tempfile::Builder::new()
        .prefix(".couch-build-")
        .tempdir_in(&parent)?;
    let app = scratch.path().join("Smash Couch Rust Preview.app");
    let helper = app.join("Contents/Helpers/CouchPlayer.app");
    let player = build(&root, "couch-player", None)?;
    bundle(
        &helper,
        "CouchPlayer",
        &player,
        include_str!("../Player.plist"),
    )?;
    sign(&helper)?;
    let runtime = manifest_bytes(&helper)?;
    let resources = app.join("Contents/Resources");
    fs::create_dir_all(&resources)?;
    let manifest = resources.join("Runtime.json");
    fs::write(&manifest, &runtime)?;
    fs::write(
        resources.join("AppIcon.icns"),
        include_bytes!("../AppIcon.icns"),
    )?;
    fs::write(
        resources.join("LICENSE.txt"),
        include_bytes!("../../../LICENSE"),
    )?;
    fs::write(
        resources.join("Read me.txt"),
        include_bytes!("../Read me.txt"),
    )?;
    let launcher = build(&root, "smash-couch", Some(&manifest))?;
    bundle(
        &app,
        "SmashCouch",
        &launcher,
        include_str!("../Lobby.plist"),
    )?;
    sign(&app)?;
    if manifest_bytes(&helper)? != runtime || fs::read(&manifest)? != runtime {
        return Err("The player changed while signing. No app was delivered.".into());
    }
    let binary = fs::read(app.join("Contents/MacOS/SmashCouch"))?;
    if !binary.windows(runtime.len()).any(|s| s == runtime) {
        return Err("The launcher was compiled without the correct player inventory.".into());
    }
    finish(&app, &dest)?;
    println!("Local review copy saved at {}", dest.display());
    println!(
        "Both signatures and the embedded player inventory were checked. The apps were not opened."
    );
    Ok(())
}

fn main() -> ExitCode {
    match package() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Could not make the app. {e}");
            ExitCode::FAILURE
        }
    }
}
