//! Main-thread NSScreen sampling from DisplayRefreshSampler. Display
//! callbacks are owned solely by the Metal renderer, not the guest timer.
use super::Desktop;
use objc2_app_kit::NSWindowStyleMask;
use objc2_foundation::{NSNumber, ns_string};

#[derive(Clone, Copy)]
pub struct ScreenTiming {
    pub id: u32,
    pub full_screen: bool,
    pub minimum: f64,
    pub maximum: f64,
    pub granularity: f64,
}

impl Desktop {
    pub fn screen_timing(&self) -> Option<ScreenTiming> {
        let screen = self.window.screen()?;
        // The newer direct display ID property needs macOS 26. The device
        // dictionary also works on the original macOS 14 deployment target.
        let number = screen
            .deviceDescription()
            .objectForKey(ns_string!("NSScreenNumber"))?;
        let id = number.downcast_ref::<NSNumber>()?.unsignedIntValue();
        if id == 0 {
            return None;
        }
        Some(ScreenTiming {
            id,
            full_screen: self
                .window
                .styleMask()
                .contains(NSWindowStyleMask::FullScreen),
            minimum: screen.minimumRefreshInterval(),
            maximum: screen.maximumRefreshInterval(),
            granularity: screen.displayUpdateGranularity(),
        })
    }
}
