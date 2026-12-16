# Smash Couch for Mac

**Looking for the download?** [Get the original Mac preview and setup guide](https://github.com/AOE-234/metal-backend#readme). That version includes the player. You need a Mac with an M-series chip, macOS 14 or later and three files from your own Switch.

This page is for the **Rust preview**. It’s a new version of Smash Couch that’s still being built. **It can’t play a full game yet.** The green Code button downloads the source files for developers. There’s no public Rust app to install yet.

## If you have a Rust review copy

You can try the first two options without a game, keys or system software.

| Choose | What happens |
| --- | --- |
| **Try controllers** | Connect a controller and press a button on the front to join. Each person gets a card. Choose **Test** to try buttons and sticks. |
| **Check player** | The app checks eight pretend controllers, a sound and two tiny pictures in the background. Wait for the result. You won’t see or hear the sample. |
| **Optional setup** | Choose your own game, keys and system software. The app remembers the files on this Mac. |

**Need help connecting?** Open **Try controllers → Pairing help** and choose your controller. You can also [look it up here](docs/CONTROLLERS.md).

After setup, choose **Check game** on Home or the controller screen. You don’t need to connect a controller first. When the player recognizes a base game, it can show the title and version if the file includes them. This check stops before gameplay.

Keep your current app and saves. The Rust preview uses a separate folder and leaves the original game file in place. Never share your game, keys, system software or private setup folder.

[What’s been checked](docs/CHECKS.md) · [How to build a review copy](docs/BUILD.md) · [What’s been rewritten](docs/PORT.md)

## Credits

This project is a direct port of [Smash Couch 59.0.0](https://github.com/AOE-234/metal-backend/tree/82c6fe94d66311b266107af5e06738f68d634396/smash-couch/releases/59.0.0), [Ryubing](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283) and the Apple Metal backend. Thanks to the Ryujinx, Ryubing, Metal and Smash Couch contributors. See the [MIT license](LICENSE).
