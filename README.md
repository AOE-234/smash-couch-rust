# Smash Couch for Mac · Rust preview

**Looking for the Mac app?** [Get the original Mac preview and its instructions](https://github.com/AOE-234/metal-backend#readme). That page has the download, the three things you need from your own Switch, and help with your controllers.

This is a separate version being rebuilt in Rust. **It cannot play a retail game yet.** The green Code button on this page downloads the source files. There’s no public Rust app to install.

## What the new version is designed to do

- **Try controllers first.** Connect a controller, press a front button and look for your player card. No game files are needed for this step.
- **Play together.** Each person can have a name and a place on the screen. The lobby has space for up to eight people.
- **Keep your current setup.** The preview has its own folder for settings and saves. It leaves your old app in place.

The Mac interface, controller connections and games still need hands-on testing. Keep your working copy and your saves.

[What has been rewritten](docs/PORT.md) · [How to make a local review copy](docs/BUILD.md) · [Checks for a future trial](docs/CHECKS.md)

## Where the code comes from

This is a direct port of [Smash Couch 59.0.0](https://github.com/AOE-234/metal-backend/tree/7db1e43c83dd2754fe6c9f8d760651cc9d4e9653/smash-couch/releases/59.0.0), [Ryubing](https://github.com/skybuleli/Ryubing/tree/eb6b0e9adca0c2f010fa6ac093c806c4db199283) and the Apple Metal backend. Credit goes to the original Ryujinx, Ryubing, Metal and Smash Couch contributors. See the [MIT license](LICENSE).
