# Build a local review copy

[Looking for a download? Get the original Mac preview](https://github.com/AOE-234/metal-backend#readme).

This page is for people building the Rust version. Use an Apple Silicon Mac with macOS 14 or later, the Xcode command line tools and a current stable Rust toolchain for Apple Silicon. The project was checked with Rust 1.100.1. The first build downloads the libraries listed in `Cargo.lock`. No game, keys, firmware or existing player installation is needed.

Run the commands from the folder containing the top-level `Cargo.toml`.

## Run the software checks

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --jobs 1
cargo clippy --locked --workspace --all-targets --jobs 1 -- -D warnings
cargo test --locked --workspace --jobs 1 -- --test-threads=1
```

These run one build job at a time. The tests use invented inputs, temporary directories and a recording graphics backend. The Rust compiler checks the Mac bindings. Generated Metal shader text still needs a Metal compiler and a separate rendering trial.

## Make the app

Choose a new destination each time. The packager refuses to replace an existing copy.

```sh
cargo run --locked --jobs 1 -p couch-package -- "Smash Couch Rust Preview.app"
```

The packager builds and signs the player first. It records every helper file and its SHA-256 fingerprint, builds the launcher with that list embedded, signs the app and verifies both bundles. It leaves both apps closed.

The result is signed locally. Apple hasn’t notarized it. If macOS blocks it, leave it closed. Keep your original app and saves.

## What goes inside

| Item | Purpose |
| --- | --- |
| `Contents/MacOS/SmashCouch` | The Mac window, setup and controller lobby |
| `Contents/Helpers/CouchPlayer.app` | The separate Rust player, including the silent sample |
| `Contents/Resources/Runtime.json` | The file list checked against the launcher’s embedded copy |
| `Contents/Resources/AppIcon.icns` | The Smash Couch icon from 59.0.0 |
| `Contents/Resources/Read me.txt` | Short English instructions |
| `Contents/Resources/LICENSE.txt` | The license and contributor notices |

The packager takes its inputs from this project. It doesn’t search your Mac for games, installed players, profiles or saves. A simple build of `smash-couch` without the packager has no trusted player list. Editing the disk copy of the list cannot approve another player.

## Verify without opening either app

```sh
app="Smash Couch Rust Preview.app"
player="$app/Contents/Helpers/CouchPlayer.app"
codesign --verify --deep --strict "$app"
codesign --verify --deep --strict "$player"
plutil -lint "$app/Contents/Info.plist" "$player/Contents/Info.plist"
shasum -a 256 "$app/Contents/MacOS/SmashCouch" "$player/Contents/MacOS/CouchPlayer"
```

See [what the checks cover](CHECKS.md) before a hands-on trial. The code for the standalone `--program` developer path lives in [the player](../crates/couch-player/src/launch.rs). It accepts a single executable or compatible unpacked program package. It runs separately from the controller lobby.
