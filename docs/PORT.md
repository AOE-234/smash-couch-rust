# What has been rewritten

The new Mac app, the emulator and the graphics backend are all part of this project. The code follows the original Ryubing and Metal implementations. No other emulator is bundled or launched. There is still substantial work between this source preview and a playable game.

## Follow a controller through the app

1. [The Mac adapter](../crates/couch-mac/src/) reads Apple Game Controller devices and handles the optional Joy-Con 2 Bluetooth connection.
2. [The lobby](../crates/couch-input/src/) maps physical buttons, assigns seats, tracks pairs and prepares an eight-player message.
3. [The session code](../crates/couch-session/src/) authenticates the message, checks its age, manages the player process and protects the settings used before launch.
4. [The player](../crates/couch-player/src/) applies the 59.0.0 controller layout. [The input service](../crates/ryubing-hid/src/) writes the Switch controller history used by a running guest.

## Source map

| Part | Code in this repository | What still needs work |
| --- | --- | --- |
| First use and the Mac window | [Lobby](../crates/smash-couch/src/), [window and file picker](../crates/couch-window/src/), [private setup](../crates/couch-setup/), [packaging](../crates/couch-package/) | Finder startup, accessibility, permissions and recovery still need a live trial. |
| Program files | [Executable and package reader](../crates/ryubing-loader/src/) | The reader handles standalone programs and some base game archives. It can check a program directory, load code and read program data in small pieces. Retail startup, patches, compressed archive sections and personalized tickets remain unavailable. |
| CPU | [AArch64 interpreter](../crates/ryubing-cpu/), [ordered and vector memory operations](../crates/ryubing-cpu-transfers/src/), [vector operations](../crates/ryubing-cpu-vector/src/) | The supported instruction set is partial. There is no JIT or AArch32 execution. |
| Guest operating system | [Horizon kernel](../crates/ryubing-horizon/src/), [message formats](../crates/ryubing-ipc/src/), [application services](../crates/ryubing-applet/src/) | The scheduler is cooperative. Filesystem, account, installation and many other services are incomplete or absent. |
| Sound | [Decoder and mixer](../crates/ryubing-audio/), [output sessions](../crates/ryubing-audio-out/src/), [Mac output](../crates/ryubing-audio-mac/src/) | The basic audio output path and mixer exist. The complete guest audio renderer and device behavior remain unverified. |
| GPU requests | [Driver](../crates/ryubing-nvdrv/src/), [GPU address translation](../crates/ryubing-nvmap/src/), [command processor](../crates/ryubing-fifo/), [memory copies](../crates/ryubing-dma/src/) | Device operations, scheduling, waits, syncpoints, compute and drawing cover only a subset. |
| Display | [Window service](../crates/ryubing-display/src/), [frame queue](../crates/ryubing-surface/src/), [texture layouts](../crates/ryubing-texture/), [Metal](../crates/ryubing-metal/src/), [Metal resource rules](../crates/ryubing-metal-state/) | The display path targets a single layer. Complex drawing, complete shader translation, resource reuse and on-device verification remain open. |

The Metal renderer uses Rust bindings to Apple’s graphics frameworks and a small Metal shading language program for presenting an image. It has no Vulkan fallback. Native presentation still has to be observed on a Mac.

## Where the original behavior comes from

The [59.0.0 build notes](https://github.com/AOE-234/metal-backend/tree/7db1e43c83dd2754fe6c9f8d760651cc9d4e9653/smash-couch/releases/59.0.0) describe the 58.9.2 launcher base, 59.0.0 changes and the exact Ryubing source reconstruction. The base uses the [58.4.0 file inventory](https://github.com/AOE-234/metal-backend/blob/7db1e43c83dd2754fe6c9f8d760651cc9d4e9653/smash-couch/releases/58.4.0/emulator/SOURCE-MANIFEST.json) followed by the [13-file change for 59.0.0](https://github.com/AOE-234/metal-backend/blob/7db1e43c83dd2754fe6c9f8d760651cc9d4e9653/smash-couch/releases/59.0.0/runtime-from-r21.patch). The earlier source lives in [Ryubing at the pinned revision](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283).

The loader and display code also refer to public descriptions of [NSO](https://www.switchbrew.org/wiki/NSO), [KIP1](https://switchbrew.org/wiki/KIP1), [NRO](https://github.com/switchbrew/libnx/blob/master/nx/include/switch/nro.h), [XCI](https://www.switchbrew.org/wiki/XCI) and [display buffer layouts](https://github.com/switchbrew/libnx/blob/master/nx/include/switch/nvidia/types.h). The Mac sound adapter uses Apple’s [audio queue interfaces](https://developer.apple.com/library/archive/documentation/MusicAudio/Conceptual/AudioQueueProgrammingGuide/AQPlayback/PlayingAudio.html).

### Game files

The [archive reader](../crates/ryubing-loader/src/archive/) follows Ryubing’s program selection and the MIT-licensed [LibHac 0.19.0](https://www.nuget.org/packages/LibHac/0.19.0) it uses. The reference package has SHA-256 checksum 1431267861db5ff68216315b164f10c0edab4df162cedf5429bf8a143b76de19. No .NET software is needed to use the Rust reader.

**Check game** reads the startup information of one base application. A successful check means the player understood that information. It does not authenticate a publisher, install firmware or start a game. The full reader checks each block it uses against the checksums in the file. Tests use small, invented files and include damaged files, extra applications and a key mismatch.

## What stays private

The launcher stores the game location and private setup on the Mac. The player receives an already-open game file. Game names and paths stay out of its command line. The developer’s standalone program mode is separate from this managed session. It has no access to a lobby through that mode.

See the [future trial checklist](CHECKS.md) for the difference between compiling an implementation and demonstrating it on hardware.
