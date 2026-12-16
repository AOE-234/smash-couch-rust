#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod connect;
#[cfg(target_os = "macos")]
mod sample;
#[cfg(target_os = "macos")]
mod view;
#[cfg(target_os = "macos")]
fn main() {
    use couch_window::{Desktop, MainThreadMarker, autoreleasepool};
    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    autoreleasepool(|_| {
        let desktop = Desktop::new(main, "Smash Couch · Rust Preview", [860., 570.], false);
        let mut model = app::App::new(&desktop);
        model.render(&desktop);
        desktop.show();
        while autoreleasepool(|_| model.step(&desktop)) {}
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Smash Couch needs an Apple Silicon Mac with macOS 14 or newer.");
}
