use crate::bluetooth::Wireless;
use couch_input::{Lobby, PadLayout, PadReading, player_index, player_light};
use objc2::{AnyThread, MainThreadMarker, rc::Retained};
use objc2_game_controller::*;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

struct Connected {
    pad: Retained<GCController>,
    id: u64,
    assigned: Option<usize>,
    light: Option<Retained<GCColor>>,
    index: GCControllerPlayerIndex,
    home: Option<(Retained<GCControllerButtonInput>, GCSystemGestureState)>,
}

impl Connected {
    fn attach(pad: Retained<GCController>, id: u64, lobby: &mut Lobby) -> Self {
        // All properties used here exist on the minimum supported macOS 14.
        // Retain the physical controller so a reconnect cannot reuse its address.
        unsafe {
            let name = pad
                .vendorName()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "Game controller".into());
            let category = pad.productCategory().to_string();
            let buttons = pad.physicalInputProfile().buttons();
            let symbol = GCInputButtonA
                .and_then(|k| buttons.objectForKey(k))
                .and_then(|button| {
                    button
                        .unmappedSfSymbolsName()
                        .or_else(|| button.sfSymbolsName())
                })
                .map(|v| v.to_string())
                .unwrap_or_default();
            let home = if PadLayout::for_controller(&category, &name, &symbol)
                == PadLayout::SidewaysRight
            {
                GCInputButtonHome
                    .and_then(|k| buttons.objectForKey(k))
                    .map(|button| {
                        let before = button.preferredSystemGestureState();
                        button.setPreferredSystemGestureState(GCSystemGestureState::Disabled);
                        (button, before)
                    })
            } else {
                None
            };
            lobby.connect(id, &name, &category, &symbol, sample(&pad));
            let light = pad.light().map(|v| v.color());
            let index = pad.playerIndex();
            let this = Self {
                pad,
                id,
                assigned: None,
                light,
                index,
                home,
            };
            this.indicator(None);
            this
        }
    }
    fn indicator(&self, slot: Option<usize>) {
        // Player LEDs on most hardware support four indices. RGB is independent.
        unsafe {
            self.pad
                .setPlayerIndex(GCControllerPlayerIndex(player_index(slot) as isize));
            if let Some(light) = self.pad.light() {
                if let Some(slot) = slot {
                    let [r, g, b] = player_light(slot);
                    light.setColor(&GCColor::initWithRed_green_blue(GCColor::alloc(), r, g, b));
                } else if let Some(original) = self.light.as_ref() {
                    light.setColor(original)
                }
            }
        }
    }
    fn battery(&self, lobby: &mut Lobby) {
        unsafe {
            if let Some(b) = self.pad.battery() {
                let v = b.batteryLevel();
                lobby.set_battery(
                    self.id,
                    (0.0..=1.0).contains(&v).then_some(v),
                    b.batteryState() == GCDeviceBatteryState::Charging,
                )
            }
        }
    }
}
impl Drop for Connected {
    fn drop(&mut self) {
        unsafe {
            self.pad.setPlayerIndex(self.index);
            if let (Some(l), Some(old)) = (self.pad.light(), self.light.as_ref()) {
                l.setColor(old)
            }
            if let Some((button, old)) = self.home.as_ref() {
                button.setPreferredSystemGestureState(*old)
            }
        }
    }
}
fn sample(pad: &GCController) -> PadReading {
    // Snapshot once, so axes and buttons belong to the same input sample.
    unsafe {
        let snapshot = pad.physicalInputProfile().capture();
        let buttons = snapshot.buttons();
        let dpads = snapshot.dpads();
        let mut r = PadReading::default();
        for (bit, key) in [
            (1, GCInputButtonA),
            (2, GCInputButtonB),
            (3, GCInputButtonX),
            (4, GCInputButtonY),
            (5, GCInputLeftThumbstickButton),
            (6, GCInputRightThumbstickButton),
            (7, GCInputLeftShoulder),
            (8, GCInputRightShoulder),
            (15, GCInputButtonOptions),
            (16, GCInputButtonMenu),
        ] {
            if key
                .and_then(|k| buttons.objectForKey(k))
                .is_some_and(|button| button.isPressed())
            {
                r.named |= 1 << bit;
            }
        }
        r.home = GCInputButtonHome
            .and_then(|k| buttons.objectForKey(k))
            .is_some_and(|b| b.isPressed());
        if let Some(d) = GCInputDirectionPad.and_then(|k| dpads.objectForKey(k)) {
            r.up = d.up().isPressed();
            r.down = d.down().isPressed();
            r.left = d.left().isPressed();
            r.right = d.right().isPressed();
            r.direction_x = d.xAxis().value();
            r.direction_y = d.yAxis().value();
        }
        for (axis, key) in [(0, GCInputLeftThumbstick), (2, GCInputRightThumbstick)] {
            if let Some(d) = key.and_then(|k| dpads.objectForKey(k)) {
                r.axes[axis] = d.xAxis().value();
                r.axes[axis + 1] = d.yAxis().value();
            }
        }
        for (axis, key) in [(4, GCInputLeftTrigger), (5, GCInputRightTrigger)] {
            if let Some(b) = key.and_then(|k| buttons.objectForKey(k)) {
                r.axes[axis] = b.value()
            }
        }
        r
    }
}

pub struct Controllers {
    connected: BTreeMap<usize, Connected>,
    next: u64,
    refresh: Instant,
    battery_at: Instant,
    wireless: Option<Wireless>,
    background: bool,
    main: MainThreadMarker,
}
impl Controllers {
    pub fn new(main: MainThreadMarker) -> Self {
        let now = Instant::now();
        let background = unsafe {
            let old = GCController::shouldMonitorBackgroundEvents();
            GCController::setShouldMonitorBackgroundEvents(true);
            old
        };
        Self {
            connected: BTreeMap::new(),
            next: 0,
            refresh: now,
            battery_at: now,
            wireless: None,
            background,
            main,
        }
    }
    /// Only ask for Bluetooth access when a player requests Switch 2 support.
    pub fn connect_switch_2(&mut self) {
        self.wireless
            .get_or_insert_with(|| Wireless::start(self.main))
            .start_search();
    }
    pub fn stop_search(&mut self) {
        if let Some(w) = &mut self.wireless {
            w.stop_search()
        }
    }
    pub fn bluetooth_status(&self) -> Option<String> {
        self.wireless
            .as_ref()
            .filter(|w| w.searching())
            .map(Wireless::status)
    }
    pub fn keep_connections(&mut self, lobby: &mut Lobby) {
        if let Some(w) = self.wireless.as_mut() {
            w.poll(lobby)
        }
    }
    pub fn poll(&mut self, lobby: &mut Lobby) {
        let now = Instant::now();
        if now >= self.refresh {
            self.refresh = now + Duration::from_millis(125);
            let devices = unsafe { GCController::controllers() };
            let key = |p: &GCController| p as *const GCController as usize;
            self.connected.retain(|id, pad| {
                if devices.iter().any(|p| key(&p) == *id) {
                    true
                } else {
                    lobby.disconnect(pad.id);
                    false
                }
            });
            for pad in devices.iter() {
                let id = key(&pad);
                self.connected.entry(id).or_insert_with(|| {
                    self.next += 1;
                    Connected::attach(pad, self.next, lobby)
                });
            }
        }
        for device in self.connected.values_mut() {
            lobby.read(device.id, sample(&device.pad));
            if now >= self.battery_at {
                device.battery(lobby);
            }
            let slot = lobby.slot(device.id);
            if slot != device.assigned {
                device.indicator(slot);
                device.assigned = slot;
            }
        }
        if now >= self.battery_at {
            self.battery_at = now + Duration::from_secs(5)
        }
        if let Some(w) = self.wireless.as_mut() {
            w.poll(lobby)
        }
    }
    pub fn identify(&mut self, lobby: &Lobby, id: u64) {
        if let Some(w) = self.wireless.as_mut() {
            w.identify(lobby, id);
        }
    }
}
impl Drop for Controllers {
    fn drop(&mut self) {
        unsafe { GCController::setShouldMonitorBackgroundEvents(self.background) }
    }
}
