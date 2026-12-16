# Make a local review copy

This page is for people building the Rust preview from source. For the original Mac app, use the [player download](https://github.com/AOE-234/metal-backend#readme).

## What you need

Use an Apple Silicon Mac with macOS 14 or newer, the Xcode command line tools, and a current stable Rust toolchain for Apple Silicon. The source was checked with Rust 1.100.1. The first build downloads Rust libraries. You don’t need a game, an emulator installation or any Switch files to build the app.

## Build without opening the app

Open Terminal in the project folder. Choose a new output name each time. An existing copy is never replaced.

```sh
cargo run --locked --jobs 1 -p couch-package -- "Smash Couch Rust Preview.app"
```

This runs the packaging tool. It builds the Rust player first, signs that helper locally, lists every helper file and its SHA-256 fingerprint, and builds the launcher with a copy of that list inside it. It then signs the outer app and checks both bundles. It does not start either program.

The result is for local review. It is signed on the build Mac and has no Apple notarization. If macOS blocks the app, leave it closed. Keep the original app and its data.

## What goes inside

| Item | Purpose |
| --- | --- |
| `Contents/MacOS/SmashCouch` | The Mac window, setup and controller lobby |
| `Contents/Helpers/CouchPlayer.app` | The separate Rust player |
| `Contents/Resources/Runtime.json` | The list used to check the player |
| `Contents/Resources/AppIcon.icns` | The original Smash Couch icon from 59.0.0 |
| `Contents/Resources/Read me.txt` | Short English instructions |

The packaging tool uses the program, icon and resource files from this repository. It never copies an existing installation or searches your Mac for a game. It does not package a previous emulator, console files, account data, controller history or save data.

A simple build of `smash-couch` without the packaging tool has no trusted player inventory. Setup and controller work are separate from permission to launch a bundled player. Editing the list on disk cannot authorize a different player.

## Compile checks

These commands inspect formatting, compile the code and test sources, and check for common Rust mistakes. They leave app startup, audio, controllers, rendering and gameplay for a separate trial.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --jobs 1
cargo clippy --locked --workspace --all-targets --jobs 1
cargo build --locked --workspace --jobs 1
```

See [the trial checklist](CHECKS.md) before running a development build.
