# What’s been rewritten

[Player guide](../README.md) · [Build](BUILD.md) · [Test coverage](CHECKS.md)

This is a direct Rust port of the Smash Couch app, Ryubing emulator and Apple Metal backend. No other emulator is bundled or launched. The implementation is partial. A working retail game still needs substantial work across all three parts.

## From a controller to a program

1. [The Mac adapter](../crates/couch-mac/src/) receives Apple Game Controller input and manages the optional direct Switch 2 Bluetooth search.
2. [The lobby](../crates/couch-input/src/) assigns up to eight places, pairs Joy-Con 2 halves and tracks held and released buttons. [The Mac window](../crates/couch-window/src/form.rs) updates changed controls and keeps keyboard focus on enabled actions.
3. [The session](../crates/couch-session/src/) checks player messages, manages the child process and protects the previous settings. [The player](../crates/couch-player/src/controls.rs) applies the 59.0.0 layout.
4. [The input service](../crates/ryubing-hid/src/) writes the controller history that a guest program reads. [Check player](../crates/couch-player/src/check.rs) runs two small ARM64 programs with invented inputs, sound and [pictures](../crates/ryubing-horizon/src/display_sample.rs). It skips the live connection, game setup and save store.

## Source map

| Area | What is in the port | Main limits |
| --- | --- | --- |
| First use | [Launcher](../crates/smash-couch/src/), [private setup](../crates/couch-setup/), [app builder](../crates/couch-package/) | Finder startup, accessibility, permissions and recovery need a live trial. |
| Program files | [Loader](../crates/ryubing-loader/src/), [base archive reader](../crates/ryubing-loader/src/archive/) and [game labels](../crates/ryubing-loader/src/archive/control.rs) | Incomplete retail startup. Patches, compressed archive sections, multiple titles and personalized tickets are outside the supported path. |
| CPU | [AArch64 interpreter](../crates/ryubing-cpu/), [memory transfers](../crates/ryubing-cpu-transfers/src/), [vectors](../crates/ryubing-cpu-vector/src/), [floating point](../crates/ryubing-cpu-float/src/), [conversion](../crates/ryubing-cpu-convert/src/), [hash and CRC operations](../crates/ryubing-cpu-hash/src/) | Selected instructions only. No AArch32 or dynamic compiler. |
| System services | [Horizon](../crates/ryubing-horizon/src/), [memory](../crates/ryubing-horizon/src/memory.rs), [messages](../crates/ryubing-ipc/src/), [applications](../crates/ryubing-applet/src/), [accounts](../crates/ryubing-accounts/), [time](../crates/ryubing-clock/) and [files](../crates/ryubing-fs/) | One host thread schedules the virtual processors. The process budget is 512 MiB. Many system and installation services are missing. |
| Controller requests | [Player change events and settings](../crates/ryubing-horizon/src/service/controllers.rs), [touch and other input records](../crates/ryubing-hid/src/peripherals.rs) | One primary click inside the active player picture acts as one finger. Keyboard and mouse devices return neutral records. Guest motion and vibration remain incomplete. |
| Sound | [Guest sound requests](../crates/ryubing-horizon/src/service/renderer.rs), [audio configuration](../crates/ryubing-audio-config/), [voice renderer](../crates/ryubing-audio-renderer/src/), [mixer](../crates/ryubing-audio/), [output queue](../crates/ryubing-audio-out/src/), [Mac output](../crates/ryubing-audio-mac/src/) | A limited automatic stereo path with PCM and GC-ADPCM. More mixing, effects, device behavior and real playback need work. |
| GPU requests | [Driver](../crates/ryubing-nvdrv/src/), [address translation](../crates/ryubing-nvmap/src/), [command processor](../crates/ryubing-fifo/), [copies](../crates/ryubing-dma/src/) and [synchronization](../crates/ryubing-sync/) | A subset of driver commands and waits. General compute remains open. |
| Drawing | [Shaders](../crates/ryubing-shader-msl/src/), [triangle draws](../crates/ryubing-draw/src/), [blend and viewport state](../crates/ryubing-color/), [sampled textures](../crates/ryubing-sampled/) | Straight-line programs, selected [floating-point operations](../crates/ryubing-shader-msl/src/float.rs), stage constants, one 2D texture and one color target. No general game renderer. |
| Display | [Window requests](../crates/ryubing-display/src/), [frame queue](../crates/ryubing-surface/src/), [layout conversion](../crates/ryubing-texture/), [Metal backend](../crates/ryubing-metal/src/) and [resource rules](../crates/ryubing-metal-state/) | One layer. Native shader compilation, device behavior, displayed frames and gameplay remain unverified. |

## Working with more than one task

The [scheduler](../crates/ryubing-horizon/src/supervisor/threads.rs) handles virtual processor preferences and pausing and resuming another task. A program can read the 800-byte CPU record of a task it paused. Sleep timers and other waits keep their own state while paused. The [settings and diagnostic services](../crates/ryubing-horizon/src/service/management.rs) keep performance preferences in the simulated console and discard diagnostic text. They never change Mac power settings.

## Which pictures the player can read

The [graphics translator](../crates/ryubing-shader-msl/src/) can express selected calculations for lighting and color, including multiply and add, minimum and maximum, absolute values, limits, roots, reciprocals, exponentials and trigonometry. It rejects unsupported rounding modes, conditional math and 64-bit operations.

The [texture reader](../crates/ryubing-sampled/src/lib.rs) handles ordinary RGBA and BGRA images and [BC1 through BC5](../crates/ryubing-texture/src/bc.rs) compressed images. It accepts linear rows and tiled blocks, including partial blocks at the edges, signed single and dual channels, and sRGB color when both descriptors request it. The [Metal upload](../crates/ryubing-metal/src/native/sampling.rs) also supports [19 native block layouts](../crates/ryubing-sampled/src/blocks.rs) on compatible hardware. They include 14 ASTC sizes, two ETC2 layouts, signed and unsigned BC6H and BC7. These stay compressed. The backend checks [device support](https://developer.apple.com/metal/Metal-Feature-Set-Tables.pdf) and includes whole edge blocks in the [row stride](https://developer.apple.com/documentation/metal/mtltexture/replace%28region%3Amipmaplevel%3Awithbytes%3Abytesperrow%3A%29).

The current draw path supports a single 2D image at one resolution. It still lacks arrays, multiple resolutions and other compression schemes.

Each draw checks the memory range, the drawing destination, the settings and the full image bytes. A matching image can reuse the decoded pixels and the last completed upload. The [reader](../crates/ryubing-draw/src/bindings.rs) keeps at most one match, with an 8 MiB total limit on saved source and pixel buffers. A single encoded or decoded image over 32 MiB is rejected before the image is read.

## How the player schedules pictures

The [game clock](../crates/ryubing-metal/src/pacing/clock.rs) advances at 60 ticks per second independently of the host display. The [timing code](../crates/ryubing-metal/src/pacing/) ports the default Ryubing 59.0.0 display rules. Three consistent presentation reports on a fixed screen near 60 or 120 Hz can shift the next tick by up to a tenth of a millisecond. Missing, stale or unreliable feedback leaves the timer running on its own.

The original timed presentation target is a prediction here. The [Mac player](../crates/couch-player/src/mac/screen.rs) uses feedback to time preparation. The [renderer](../crates/ryubing-metal/src/native.rs) calls `present()` on the drawable in the callback, as required by [Apple’s display link instructions](https://developer.apple.com/documentation/quartzcore/cametaldisplaylinkdelegate/metaldisplaylink%28_%3Aneedsupdate%3A%29). Only a matching drawable with an actual presentation time can update guest history. The hardware behavior still needs a live trial.

## Game checks and private files

With the three files saved, **Home → Check game** reads the program settings and [main program header](../crates/ryubing-loader/src/executable.rs) for a single base game. A controller is optional for this step. When available, it reads the English title and version from control data. It doesn’t authenticate a publisher, install firmware or try to play a retail game. The loader checks the storage blocks it uses against their recorded hashes.

The Rust profile lives at `~/Library/Application Support/Smash Couch/Lab/RustPreview1`. The game stays in its original location. The setup code keeps a private copy of the keys and imported firmware contents. The separate save store is under `Data/bis/user/save/Rust1` in that profile. A managed player receives an already-open game file. The standalone developer path has no live lobby connection.

## Reference sources

The [59.0.0 source recipe](https://github.com/AOE-234/metal-backend/tree/82c6fe94d66311b266107af5e06738f68d634396/smash-couch/runtime) starts with [Ryubing at its pinned revision](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283). It applies the changes through r21, then the [59.0.0 update and file inventory](https://github.com/AOE-234/metal-backend/tree/82c6fe94d66311b266107af5e06738f68d634396/smash-couch/releases/59.0.0). The verified reference tree has 5,201 files. The Rust port covers part of that code.

The archive reader follows Ryubing’s selection rules and [LibHac 0.19.0](https://www.nuget.org/packages/LibHac/0.19.0). Public format references include [NSO](https://www.switchbrew.org/wiki/NSO), [KIP1](https://switchbrew.org/wiki/KIP1), [NRO](https://github.com/switchbrew/libnx/blob/master/nx/include/switch/nro.h), [XCI](https://www.switchbrew.org/wiki/XCI), [game labels](https://github.com/switchbrew/libnx/blob/master/nx/include/switch/nacp.h) and [RomFS](https://github.com/switchbrew/libnx/blob/master/nx/source/runtime/devices/romfs_dev.c).

The [libnx controller requests](https://github.com/switchbrew/libnx/blob/master/nx/source/services/hid.c) help check the order and sizes of the fields sent to the player. The sound and display work also uses [libnx audio requests](https://github.com/switchbrew/libnx/blob/master/nx/source/services/audren.c), [display buffer layouts](https://github.com/switchbrew/libnx/blob/master/nx/include/switch/nvidia/types.h), Apple’s [audio queue interfaces](https://developer.apple.com/library/archive/documentation/MusicAudio/Conceptual/AudioQueueProgrammingGuide/AQPlayback/PlayingAudio.html) and [Metal display link](https://developer.apple.com/documentation/quartzcore/cametaldisplaylink).
