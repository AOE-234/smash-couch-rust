# Setup for the Rust preview

This part of Smash Couch helps you choose your files and remembers your choices on this Mac. It cannot play a game by itself. A build without a verified Rust player can still complete setup.

## Your three files

1. Choose your full game file ending in `.xci` or `.nsp`. Keep the original where it is. If you move it, choose it again in Setup.
2. Choose the file named `prod.keys` from your Switch. Keep it private.
3. Choose your Switch system software in a ZIP. Leave it zipped.

Setup checks the file types and basic contents. A successful check cannot establish that the game is complete, that the keys match it or that the game will run. No games, keys, firmware or player binaries come with this crate.

The game stays where you chose it. The app keeps a private copy of the keys and the firmware contents in a new profile. It leaves other versions and their saves alone. The new profile is in `~/Library/Application Support/Smash Couch/Lab/RustPreview1`. Do not share that folder.

## For developers

Keep one `Profile` alive from setup through session cleanup. The lock belongs to the open handle. A second launcher must wait until it closes. Use `Profile::open_default()` for the preview or `Profile::open(path)` with a dedicated absolute path for offline work. The profile root must be private to the current user. Use a real folder without symbolic links.

1. Under the profile lock, let the session owner restore any interrupted controller settings. Call `prepare()` afterward. It recovers unfinished file imports and creates missing default settings. It refuses to overwrite settings that differ from the approved seed.
2. Call `status()` to find the saved choices. For `import(&Selections)`, set only the fields being replaced. A missing field reuses the existing file. Perform blocking imports and verification off the UI thread.
3. Call `launch_gate(resources)` just before installing temporary controls. The argument is the launcher's `Contents/Resources` folder. Keep the handle until the session has finished and settings are restored. The caller must serialize active sessions against setup operations.

The private files are `Game.json` for the game path, `Data/Config.json` for settings, `Data/system/prod.keys` for keys and `Data/bis/system/Contents/registered/<content ID>.nca/00` for firmware. Each import uses private scratch space and a small recovery record. An interruption before commit restores the previous choices. An interruption after commit resumes cleanup. Unknown files or changed identities stop recovery.

The ZIP reader supports stored and deflated entries. It streams only recognized content into generated names. It rejects links, unsafe paths, duplicate content IDs, damaged content and size violations. It accepts up to 8,192 entries. Each imported file must contain 3,072 bytes to 1 GiB, with at least two files and at most 4 GiB of imported content in total.

## Packaging a Rust player

Ordinary builds leave the launch gate closed. For an approved player build, sign `Contents/Helpers/CouchPlayer.app` first. Create `Contents/Resources/Runtime.json` as a JSON object mapping every file path inside the signed helper to its lowercase SHA-256 digest. Paths are relative to the helper, starting with `Contents/`. Include `Contents/MacOS/CouchPlayer`, `Contents/Info.plist` and `Contents/_CodeSignature/CodeResources`.

Set `COUCH_RUNTIME_MANIFEST` to the absolute path of that reviewed manifest when compiling the launcher. The build embeds its exact bytes and digest. A manifest supplied only at launch cannot enable a player. Verification checks each file, rejects unexpected entries and links, and asks macOS to verify the signature. Keep the signed helper unchanged when wrapping the launcher.

The embedded [compatibility settings](assets/Defaults.json) are the public Smash Couch 59.0.0 defaults. The [license notice](LICENSE.txt) accompanies them. The player is a separate build input.

## Offline checks

Use `cargo check -p couch-setup --all-targets -j1` to compile the crate and test targets. When testing is authorized, `cargo test -p couch-setup -j1` runs isolated cases with temporary, synthetic files. These cases cover recovery, linked paths, format checks and player integrity. They do not launch a player, inspect a personal profile or establish gameplay compatibility.
