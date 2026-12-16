# Checks for a future trial

**Status** — The Rust software has not been opened for a live trial. Compiling the test files does not tell us whether the tests pass. There is no new gameplay or performance result.

Keep each trial separate from the current Mac app. Record the source revision, build fingerprints, Mac model, macOS version, expected behavior and actual result. Keep personal information, game content, keys and private logs out of public reports.

## Start with the smallest checks

1. Use a separate account or a disposable profile on a test Mac. Keep the original app and its settings in place.
2. Run the synthetic Rust tests when ready. Use `cargo test --locked --workspace --jobs 1`. Keep the first failing case and the exact build for comparison.
3. Check the app signature, the embedded list of player files and the helper signature before opening anything. A modified, missing or extra helper file must block the player.
4. Open the review app from Finder without any game files. Check the welcome screen, file chooser cancellation, keyboard navigation, Bluetooth prompt timing, help, and closing the window.
5. Confirm the original profile has not changed. The new folder should be under `~/Library/Application Support/Smash Couch/Lab/RustPreview1`.

## Controllers

Start with one controller and then try two, four and eight. Record the controller model and whether it was connected by cable or Bluetooth. Each person should get one place. Press each front button and check the printed name, then check sticks, triggers, joining, leaving, reconnecting, renaming and returning to the window.

Check Xbox, PlayStation, Switch Pro, single and paired Joy-Con, Joy-Con 2, and a generic controller that macOS recognizes. Confirm that losing focus or a stream of Bluetooth reports cannot leave an action held. Test two halves of a pair separately. Controller support stays unconfirmed until each physical device is checked.

## Setup and recovery

Use disposable, non-secret examples for validation failures. Cancel every step. Try an update package, a broken ZIP, a moved game, an interrupted file copy, a second copy of the app, an unexpected file link and a missing drive. Each failure should preserve the prior selections and name a useful next action.

Test interrupted config replacement and recovery. Check that empty or keys-only folders cannot displace a real backup. Close the player normally, then separately exercise the stuck-player warning with a controlled helper. Verify that only the owned player is affected.

## Emulator and graphics

First use a small original test program with a known result. Check exit, fault, pause, input, event delivery and audio separately. For rendering, compare known pixels from a real guest frame. Record the Metal device, successful command completion, visible image, resize behavior and actual presentation. A successful build or an open window alone cannot establish rendering.

Retail archives, complete guest services and graphics are unfinished. Leave game testing and speed comparisons until these requirements are met and a separate session is approved. Do not use the ordinary save folder for experiments.
