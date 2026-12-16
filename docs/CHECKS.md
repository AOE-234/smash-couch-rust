# What’s been checked

[Back to Smash Couch](../README.md) · [Test a controller](CONTROLLERS.md) · [Repeat the automated checks](BUILD.md#run-the-software-checks)

**The Rust preview is unfinished.** The tests below use small programs and made-up data. No commercial game, controller, Mac audio device or graphics device was used to get these results. There’s no gameplay or speed result for the Rust version.

## What each check can tell you

| Check | What it covers | What still needs a person |
| --- | --- | --- |
| **Check player** | Two short samples read eight distinct button presses and releases, send four stereo frames and compare two tiny pictures in memory. | Opening the packaged app from Finder and choosing the button on a Mac. The check is silent and doesn’t show the pictures on the screen. |
| **Test** on a player card | Simulated reports cover button names, movement, joining, leaving and focus changes. | Pairing a real device, comparing printed labels, checking movement and trying a group. |
| **Check game** | After setup, Home can check the file without a controller. Sample files cover program headers, English titles, version numbers, broken data and incorrect keys. | A check of a particular game’s startup information says nothing about how it will play. |
| Timing | A separate game clock issues 60 signals each simulated second. The player can adjust the next tick using recent display reports. | Testing a fixed or variable refresh screen, trying sleep and wake, and measuring actual frame delivery. |
| Drawing | The test renderer records the commands, vertices, settings and pixels that would go to Metal. | Compiling the generated Metal shaders, displaying an actual frame, checking the colors and measuring motion on a Mac. |

## Software results

On December 16, 2026, all **720 tests passed** at [this source revision](https://github.com/AOE-234/smash-couch-rust/tree/dd451dea447094ece3e7c44dffa72d2d87a688d5). The full workspace ran one job and one test thread at a time. No tests were ignored. Formatting and Clippy checks also passed. Newer revisions can have a different test count.

- The [player sample](../crates/couch-player/src/check.rs) has four deliberate failure cases. They change a sound sample, skip a controller write, miss the second pass or run an endless loop. Each case stops without reporting success.
- The [picture sample](../crates/ryubing-horizon/src/display_sample.rs) sends two 4 by 2 pictures through the same slot. The guest changes one pixel and waits two display ticks for the second picture. The checks reject a wrong pixel or missing picture. [Separate tests](../crates/ryubing-horizon/tests/display.rs) verify the time recorded for each frame and reject a format the player doesn’t know.
- The [input checks](../crates/ryubing-horizon/src/service/controllers/tests.rs) cover controller changes, all eight player light patterns, single and paired Joy-Con settings, touch release on focus loss and input shared across two memory locations. Eight [sample records](../crates/ryubing-hid/src/peripherals.rs) matched all 59,144 bytes from the original Ryubing data structures.
- The [timing checks](../crates/ryubing-metal/src/pacing/tests.rs) matched the original 59.0.0 calculations for 63,000 simulated frame decisions and 96,000 clock corrections. The comparison folded the targets rounded to nanoseconds, state counters and timing summaries into repeated checksums. At eight simulated screen rates from 30 to 1,000 Hz the player issued 600 game ticks over ten seconds. No actual screen refreshes or response times were measured.
- A separate [sample program](../crates/ryubing-horizon/tests/package.rs) opens its own data, reads across a storage boundary and exits. Corrupting the program or its data has distinct checks. The [thread example](../crates/ryubing-horizon/tests/process.rs) starts a second thread, then recovers the value it put on the stack.
- The [sound settings](../crates/ryubing-audio-config/) matched the original Ryubing calculations for 468 work buffer sizes. The [file reader](../crates/ryubing-loader/src/archive/) was also compared with a small file system made using LibHac 0.19.0. These comparisons cover the selected layouts.
- The [graphics checks](../crates/ryubing-horizon/src/gpu.rs) change the picture and two sets of drawing values while keeping the same addresses and program. They also check that a failed draw leaves the original picture alone.
- The [compressed image checks](../crates/ryubing-texture/src/bc/tests.rs) cover transparency, clipped blocks, signed colors and damaged input. An additional comparison used Ryubing 59.0.0 to decode 77 generated images across seven formats. All 1,249,794 visible image bytes matched. The [draw checks](../crates/ryubing-draw/src/bindings.rs) also change one block or the color settings at the same address. These checks run in memory. They do not establish what Metal displays.
- All 6,489,600 compressed bytes matched the original layout converter for 912 synthetic images across [19 formats](../crates/ryubing-sampled/src/blocks.rs), eight sizes and six tiling heights. These bytes are the input for a Metal upload. The samples did not run on a graphics device.
- For 522 combinations across 20 instruction forms, the [graphics translator](../crates/ryubing-shader-msl/src/float.rs) produced the expected expressions using fields read from the original decoder. The comparison checks which calculations are requested. The generated Metal code still needs to be compiled and tried on a device.
- The 800-byte [paused task record](../crates/ryubing-horizon/src/supervisor/threads.rs) follows the size and field offsets measured in the original 59.0.0 player. [Tests](../crates/ryubing-horizon/src/scheduling.rs) cover a pause that overlaps a timer, different virtual cores and refusing an incomplete destination without changing its contents.

## Checklist for a hands-on trial

Use a separate test account or disposable profile. Keep the original Mac app, settings and saves. Record the exact source revision, app fingerprints, Mac model, macOS version, expected behavior and actual result. Leave games, keys, file paths, names and private logs out of public reports.

1. **Start without files.** Check both app signatures and the player inventory. Open the review copy from Finder. Try **Check player**. Confirm there’s no sound or unexpected file picker. Check that modified or missing player files block the check.
2. **Try the controls.** Check the Tab key, Return, Escape, VoiceOver labels and closing the window. Focus should stay on the same action when a player presses a button. Reading pairing help should never start Bluetooth discovery by itself.
3. **Try 1, 2, 4 and 8 players.** Record models and connection methods. Check single and paired halves, button labels, triggers, sticks, identification, names, reconnecting and leaving. Change windows during a held press. Confirm a search can stop and time out.
4. **Check recovery.** After setup, use **Home → Check game** with no controllers. Confirm the result only describes what the player could read. Use disposable examples for a wrong file, an update in place of a full game, a damaged ZIP, a moved file and a missing drive. Cancel each step. Interrupt a copy or settings change, then reopen the preview and check the previous choices. Never use the only copy of important files.
5. **Check the player separately.** Start with an original program with known input, audio and frame results. Verify guest exit, display refreshes, Metal command completion, visible pixels, resizing and presentation. Confirm that a stuck-player warning only affects the player this app opened.
6. **Check timing and touch.** With a program designed for the test, try a fixed 60 or 120 Hz display and a variable refresh display. Move the window, hide it, restore it and resize it. Test a click, drag and release in each corner. Check that the borders don’t act as touches and that switching apps releases the last touch.

A retail trial needs more work on program loading, system services, sound and graphics. Passing these checks does not establish that a game is playable.
