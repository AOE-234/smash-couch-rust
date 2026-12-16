//! Native controller adapter. All controller objects and callbacks stay on
//! AppKit's main thread. The portable input crate contains the mapping rules.
#![cfg(target_os = "macos")]
mod bluetooth;
mod controller;
mod sounds;
pub use controller::Controllers;
pub use sounds::Sounds;
