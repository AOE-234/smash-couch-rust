# What’s been checked

[Back to Smash Couch](../README.md) · [Test a controller](CONTROLLERS.md) · [Repeat the automated checks](BUILD.md#run-the-software-checks)

**The Rust preview is unfinished.** The tests below use small programs and made-up data. No commercial game, controller, Mac audio device or graphics device was used to get these results. There’s no gameplay or speed result for the Rust version.

## What each check can tell you

| Check | What it covers | What still needs a person |
| --- | --- | --- |
| **Check player** | The included sample opens the controller and sound services, reads eight distinct button presses and releases, sends four stereo frames in memory and exits. | Opening the packaged app from Finder and choosing the button on a Mac. The sample never plays sound through speakers. |
| **Test** on a player card | Simulated reports cover button names, movement, joining, leaving and focus changes. | Pairing a real device, comparing printed labels, checking movement and trying a group. |
| **Check game** | Sample packages exercise the file reader and optional English title and version. Broken data and wrong keys have separate failure cases. | A check of a particular game’s startup information says nothing about how it will play. |
| Drawing | The test renderer records the commands, vertices, settings and pixels that would go to Metal. | Compiling the generated Metal shaders, displaying an actual frame, checking the colors and measuring motion on a Mac. |

## Software results

On December 16, 2026, all **661 tests passed** at [this source revision](https://github.com/AOE-234/smash-couch-rust/tree/a4322c1a8bac260500919ad1449ae8dd015cf2cd). The full workspace ran one job and one test thread at a time. No tests were ignored. Formatting and Clippy checks also passed. Newer revisions can have a different test count.

- The [player sample](../crates/couch-player/src/check.rs) has four deliberate failure cases. They change a sound sample, skip a controller write, miss the second pass or run an endless loop. Each case stops without reporting success.
- A separate [sample program](../crates/ryubing-horizon/tests/package.rs) opens its own data, reads across a storage boundary and exits. Corrupting the program or its data has distinct checks. The [thread example](../crates/ryubing-horizon/tests/process.rs) starts a second thread, then recovers the value it put on the stack.
- The [sound settings](../crates/ryubing-audio-config/) matched the original Ryubing calculations for 468 work buffer sizes. The [file reader](../crates/ryubing-loader/src/archive/) was also compared with a small file system made using LibHac 0.19.0. These comparisons cover the selected layouts.
- The [graphics checks](../crates/ryubing-horizon/src/gpu.rs) change the picture and two sets of drawing values while keeping the same addresses and program. They also check that a failed draw leaves the original picture alone.

## Checklist for a hands-on trial

Use a separate test account or disposable profile. Keep the original Mac app, settings and saves. Record the exact source revision, app fingerprints, Mac model, macOS version, expected behavior and actual result. Leave games, keys, file paths, names and private logs out of public reports.

1. **Start without files.** Check both app signatures and the player inventory. Open the review copy from Finder. Try **Check player**. Confirm there’s no sound or unexpected file picker. Check that modified or missing player files block the check.
2. **Try the controls.** Check the Tab key, Return, Escape, VoiceOver labels and closing the window. Focus should stay on the same action when a player presses a button. Reading pairing help should never start Bluetooth discovery by itself.
3. **Try 1, 2, 4 and 8 players.** Record models and connection methods. Check single and paired halves, button labels, triggers, sticks, identification, names, reconnecting and leaving. Change windows during a held press. Confirm a search can stop and time out.
4. **Check recovery.** Use disposable examples for a wrong file, an update in place of a full game, a damaged ZIP, a moved file and a missing drive. Cancel each step. Interrupt a copy or settings change, then reopen the preview and check the previous choices. Never use the only copy of important files.
5. **Check the player separately.** Start with an original program with known input, audio and frame results. Verify guest exit, display refreshes, Metal command completion, visible pixels, resizing and presentation. Confirm that a stuck-player warning only affects the player this app opened.

A retail trial needs more work on program loading, system services, sound and graphics. Passing these checks does not establish that a game is playable.
