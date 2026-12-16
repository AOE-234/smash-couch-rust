//! CoreBluetooth transport for the four Switch 2 report types in JoyCon2.swift.
//! The delegate is retained for the central's entire lifetime. Native callbacks
//! enqueue owned values on the main queue. They never borrow the lobby or UI.
use couch_input::{JoyCon2Kind, JoyCon2Report, Lobby, joycon, switch2_lights};
use objc2::Message;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
};
use objc2_core_bluetooth::*;
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    time::Instant,
};

type Peripheral = Retained<CBPeripheral>;
type Characteristic = Retained<CBCharacteristic>;
enum Event {
    State(CBManagerState),
    Found(Peripheral, JoyCon2Kind),
    Connected(Peripheral),
    Failed(Peripheral),
    Disconnected(Peripheral),
    Services(Peripheral),
    Characteristics(Peripheral, Retained<CBService>),
    Subscribed(Peripheral),
    Report(Peripheral, Vec<u8>, Instant),
}
#[derive(Default)]
struct Inbox {
    events: RefCell<VecDeque<Event>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars=Inbox]
    #[name = "SmashCouchBluetoothCallbacks"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}
    unsafe impl CBCentralManagerDelegate for Delegate {
        #[unsafe(method(centralManagerDidUpdateState:))]
        fn state_changed(&self, central: &CBCentralManager) {
            self.push(Event::State(unsafe { central.state() }));
        }

        #[unsafe(method(centralManager:didDiscoverPeripheral:advertisementData:RSSI:))]
        fn found(
            &self,
            _: &CBCentralManager,
            p: &CBPeripheral,
            ad: &NSDictionary<NSString, AnyObject>,
            _: &NSNumber,
        ) {
            // Filter by vendor and product before retaining anything. No device
            // names, addresses or other advertisements are kept.
            unsafe {
                let Some(v) = ad.objectForKey(CBAdvertisementDataManufacturerDataKey) else {
                    return;
                };
                let Ok(data) = v.downcast::<NSData>() else {
                    return;
                };
                if let Some(kind) = JoyCon2Kind::from_advertisement(&data.to_vec()) {
                    self.push(Event::Found(p.retain(), kind))
                }
            }
        }
        #[unsafe(method(centralManager:didConnectPeripheral:))]
        fn connected(&self, _: &CBCentralManager, p: &CBPeripheral) {
            self.push(Event::Connected(p.retain()))
        }
        #[unsafe(method(centralManager:didFailToConnectPeripheral:error:))]
        fn failed(&self, _: &CBCentralManager, p: &CBPeripheral, _: Option<&NSError>) {
            self.push(Event::Disconnected(p.retain()))
        }
        #[unsafe(method(centralManager:didDisconnectPeripheral:error:))]
        fn gone(&self, _: &CBCentralManager, p: &CBPeripheral, _: Option<&NSError>) {
            self.push(Event::Disconnected(p.retain()))
        }
    }
    unsafe impl CBPeripheralDelegate for Delegate {
        #[unsafe(method(peripheral:didDiscoverServices:))]
        fn services(&self, p: &CBPeripheral, e: Option<&NSError>) {
            self.push(if e.is_some() {
                Event::Failed(p.retain())
            } else {
                Event::Services(p.retain())
            })
        }
        #[unsafe(method(peripheral:didDiscoverCharacteristicsForService:error:))]
        fn characteristics(&self, p: &CBPeripheral, s: &CBService, e: Option<&NSError>) {
            self.push(if e.is_some() {
                Event::Failed(p.retain())
            } else {
                Event::Characteristics(p.retain(), s.retain())
            })
        }
        #[unsafe(method(peripheral:didUpdateNotificationStateForCharacteristic:error:))]
        fn notification(&self, p: &CBPeripheral, c: &CBCharacteristic, e: Option<&NSError>) {
            if !matches_uuid(c, joycon::INPUT_UUID) {
                return;
            }
            self.push(if e.is_none() && unsafe { c.isNotifying() } {
                Event::Subscribed(p.retain())
            } else {
                Event::Failed(p.retain())
            })
        }
        #[unsafe(method(peripheral:didUpdateValueForCharacteristic:error:))]
        fn read(&self, p: &CBPeripheral, c: &CBCharacteristic, e: Option<&NSError>) {
            if e.is_some() || !matches_uuid(c, joycon::INPUT_UUID) {
                return;
            }
            if let Some(data) = unsafe { c.value() } {
                if data.length() > 512 {
                    return;
                }
                let bytes = data.to_vec();
                if JoyCon2Report::decode(&bytes).is_some() {
                    self.push(Event::Report(p.retain(), bytes, Instant::now()))
                }
            }
        }
    }
);
impl Delegate {
    fn new(m: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(m).set_ivars(Inbox::default());
        unsafe { msg_send![super(this), init] }
    }
    fn push(&self, e: Event) {
        let mut q = self.ivars().events.borrow_mut();
        if q.len() >= 256 {
            if let Some(i) = q
                .iter()
                .position(|e| matches!(e, Event::Found(..) | Event::Report(..)))
            {
                q.remove(i);
            } else {
                return;
            }
        }
        q.push_back(e);
    }
}
fn uuid(s: &str) -> Retained<CBUUID> {
    unsafe { CBUUID::UUIDWithString(&NSString::from_str(s)) }
}
fn matches_uuid(a: &CBAttribute, s: &str) -> bool {
    unsafe { a.UUID().UUIDString().to_string().eq_ignore_ascii_case(s) }
}
fn key(p: &CBPeripheral) -> usize {
    p as *const CBPeripheral as usize
}

struct Device {
    native: Peripheral,
    id: u64,
    kind: JoyCon2Kind,
    command: Option<Characteristic>,
    input: Option<Characteristic>,
    since: Instant,
    subscribed: Option<Instant>,
    received: bool,
    last_report: Option<Instant>,
    enable_step: usize,
    mask: Option<u8>,
    closing: bool,
}
impl Device {
    fn write(&self, bytes: &[u8]) -> bool {
        let Some(c) = self.command.as_ref() else {
            return false;
        };
        unsafe {
            if self.closing
                || self.native.state() != CBPeripheralState::Connected
                || !self.native.canSendWriteWithoutResponse()
            {
                return false;
            }
            self.native.writeValue_forCharacteristic_type(
                &NSData::with_bytes(bytes),
                c,
                CBCharacteristicWriteType::WithoutResponse,
            );
        }
        true
    }
}
/// A search is an explicit, time-limited action. Existing controllers stay
/// connected when it ends. Delayed discovery callbacks cannot restart it.
#[derive(Default)]
struct Search(Option<Instant>);

impl Search {
    fn start(&mut self, now: Instant) {
        self.0 = Some(now + std::time::Duration::from_secs(60));
    }
    fn active(&self, now: Instant) -> bool {
        self.0.is_some_and(|end| now < end)
    }
    fn stop(&mut self) {
        self.0 = None;
    }
}

pub(super) struct Wireless {
    search: Search,
    manager: Retained<CBCentralManager>,
    delegate: Retained<Delegate>,
    devices: BTreeMap<usize, Device>,
    next: u64,
    state: CBManagerState,
}
impl Wireless {
    pub(super) fn start(main: MainThreadMarker) -> Self {
        let delegate = Delegate::new(main);
        // Passing nil as the queue restricts every callback to the main queue.
        let manager = unsafe {
            CBCentralManager::initWithDelegate_queue(
                CBCentralManager::alloc(),
                Some(ProtocolObject::from_ref(&*delegate)),
                None,
            )
        };
        Self {
            search: Search::default(),
            manager,
            delegate,
            devices: BTreeMap::new(),
            next: 1 << 63,
            state: CBManagerState::Unknown,
        }
    }
    pub(super) fn start_search(&mut self) {
        self.search.start(Instant::now());
    }
    pub(super) fn searching(&self) -> bool {
        self.search.active(Instant::now())
    }
    pub(super) fn stop_search(&mut self) {
        self.search.stop();
        unsafe {
            if self.manager.isScanning() {
                self.manager.stopScan();
            }
        }
    }
    pub(super) fn status(&self) -> String {
        match self.state {
            CBManagerState::PoweredOff => "Turn on Bluetooth in System Settings.".into(),
            CBManagerState::Unauthorized => {
                "Allow Smash Couch in System Settings → Privacy & Security → Bluetooth.".into()
            }
            CBManagerState::Unsupported => {
                "This Mac cannot connect to Switch 2 controllers over Bluetooth.".into()
            }
            CBManagerState::PoweredOn
                if self.devices.values().any(|d| !d.received && !d.closing) =>
            {
                "Connecting to a Switch 2 controller…".into()
            }
            CBManagerState::PoweredOn
                if self.devices.values().any(|d| d.received && !d.closing) =>
            {
                "Switch 2 connected. Hold L and R on two unjoined Joy-Con 2 to use them together."
                    .into()
            }
            CBManagerState::PoweredOn => {
                "Hold the small sync button until the controller lights move.".into()
            }
            _ => "Waiting for Bluetooth…".into(),
        }
    }
    fn cancel(&mut self, k: usize, lobby: &mut Lobby) {
        if let Some(d) = self.devices.get_mut(&k) {
            if d.closing {
                return;
            }
            d.closing = true;
            lobby.disconnect(d.id);
            unsafe {
                d.native.setDelegate(None);
                self.manager.cancelPeripheralConnection(&d.native)
            }
        }
    }
    pub(super) fn poll(&mut self, lobby: &mut Lobby) {
        let events = std::mem::take(&mut *self.delegate.ivars().events.borrow_mut());
        // Retained objects come only from the CBCentralManager that we own.
        for event in events {
            unsafe { self.receive(event, lobby) }
        }
        let mut expired = Vec::new();
        for (&key, d) in self.devices.iter_mut() {
            if d.closing {
                continue;
            }
            // A notification can stop without a disconnect callback. Do not
            // send the last pressed state under fresh packet timestamps.
            if d.last_report
                .is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(150))
            {
                lobby.silence_switch2_part(d.id);
                d.last_report = None;
            }
            if !d.received {
                if d.since.elapsed() >= joycon::CONNECT_TIMEOUT {
                    expired.push(key);
                    continue;
                }
                if d.subscribed
                    .is_some_and(|t| t.elapsed() >= joycon::FIRST_REPORT_DEADLINE)
                    && let Some(bytes) = joycon::ENABLE_COMMANDS.get(d.enable_step)
                    && d.write(bytes)
                {
                    d.enable_step += 1;
                }
            } else {
                let slot = lobby.parts(d.id).first().and_then(|id| lobby.slot(*id));
                let mask = switch2_lights(slot);
                if d.mask != Some(mask) && d.write(&joycon::light_command(mask)) {
                    d.mask = Some(mask);
                }
            }
        }
        for k in expired {
            self.cancel(k, lobby)
        }
        if self.state != CBManagerState::PoweredOn {
            return;
        }
        let scan = self.searching()
            && self.devices.len() < 16
            && !self.devices.values().any(|d| !d.received && !d.closing);
        unsafe {
            if scan && !self.manager.isScanning() {
                self.manager
                    .scanForPeripheralsWithServices_options(None, None)
            } else if !scan && self.manager.isScanning() {
                self.manager.stopScan()
            }
        }
    }
    unsafe fn receive(&mut self, event: Event, lobby: &mut Lobby) {
        // CoreBluetooth invokes on the main queue. A stale notification cannot
        // resurrect a disconnected device because reports never insert entries.
        unsafe {
            match event {
                Event::State(s) => {
                    self.state = s;
                    if s != CBManagerState::PoweredOn {
                        for (_, d) in std::mem::take(&mut self.devices) {
                            lobby.disconnect(d.id);
                            d.native.setDelegate(None);
                        }
                    }
                }
                Event::Found(p, kind) => {
                    if !self.searching()
                        || self.state != CBManagerState::PoweredOn
                        || self.devices.len() >= 16
                        || self
                            .devices
                            .values()
                            .any(|d| d.native.identifier() == p.identifier())
                    {
                        return;
                    }
                    self.next += 1;
                    p.setDelegate(Some(ProtocolObject::from_ref(&*self.delegate)));
                    self.manager.connectPeripheral_options(&p, None);
                    self.devices.insert(
                        key(&p),
                        Device {
                            native: p,
                            kind,
                            id: self.next,
                            command: None,
                            input: None,
                            since: Instant::now(),
                            subscribed: None,
                            received: false,
                            last_report: None,
                            enable_step: 0,
                            mask: None,
                            closing: false,
                        },
                    );
                }
                Event::Connected(p) => {
                    if self.devices.get(&key(&p)).is_some_and(|d| !d.closing) {
                        p.discoverServices(Some(&NSArray::from_retained_slice(&[uuid(
                            joycon::SERVICE_UUID,
                        )])));
                    }
                }
                Event::Services(p) => {
                    if !self.devices.get(&key(&p)).is_some_and(|d| !d.closing) {
                        return;
                    }
                    let service = p
                        .services()
                        .and_then(|a| a.iter().find(|s| matches_uuid(s, joycon::SERVICE_UUID)));
                    if let Some(s) = service {
                        p.discoverCharacteristics_forService(
                            Some(&NSArray::from_retained_slice(&[
                                uuid(joycon::INPUT_UUID),
                                uuid(joycon::COMMAND_UUID),
                            ])),
                            &s,
                        );
                    } else {
                        self.cancel(key(&p), lobby)
                    }
                }
                Event::Characteristics(p, s) => {
                    if !matches_uuid(&s, joycon::SERVICE_UUID) {
                        return;
                    }
                    let Some(d) = self.devices.get_mut(&key(&p)).filter(|d| !d.closing) else {
                        return;
                    };
                    if let Some(cs) = s.characteristics() {
                        for c in cs.iter() {
                            if matches_uuid(&c, joycon::COMMAND_UUID) {
                                d.command = Some(c)
                            } else if matches_uuid(&c, joycon::INPUT_UUID) {
                                d.input = Some(c)
                            }
                        }
                    }
                    if let Some(input) = d.input.as_ref() {
                        p.setNotifyValue_forCharacteristic(true, input)
                    } else {
                        self.cancel(key(&p), lobby)
                    }
                }
                Event::Subscribed(p) => {
                    if let Some(d) = self.devices.get_mut(&key(&p)) {
                        d.subscribed = Some(Instant::now())
                    }
                }
                Event::Report(p, bytes, at) => {
                    if let Some(d) = self.devices.get_mut(&key(&p)).filter(|d| !d.closing)
                        && at.elapsed() < std::time::Duration::from_millis(150)
                        && lobby.switch2_report(d.id, d.kind, &bytes)
                    {
                        d.received = true;
                        d.last_report = Some(at);
                    }
                }
                Event::Failed(p) => self.cancel(key(&p), lobby),
                Event::Disconnected(p) => {
                    if let Some(d) = self.devices.remove(&key(&p)) {
                        p.setDelegate(None);
                        lobby.disconnect(d.id);
                    }
                }
            }
        }
    }
    pub(super) fn identify(&self, lobby: &Lobby, id: u64) {
        for d in self
            .devices
            .values()
            .filter(|d| lobby.parts(id).contains(&d.id))
        {
            d.write(&joycon::BUZZ_COMMAND);
        }
    }
}
impl Drop for Wireless {
    fn drop(&mut self) {
        unsafe {
            self.manager.setDelegate(None);
            if self.manager.isScanning() {
                self.manager.stopScan()
            }
            for d in self.devices.values() {
                d.write(&joycon::light_command(0));
                d.native.setDelegate(None);
                self.manager.cancelPeripheralConnection(&d.native);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Search;
    use std::time::{Duration, Instant};

    #[test]
    fn switch_two_search_is_opt_in_and_can_be_restarted() {
        let t = Instant::now();
        let mut scan = Search::default();
        assert!(!scan.active(t));
        scan.start(t);
        assert!(scan.active(t + Duration::from_secs(59)));
        assert!(!scan.active(t + Duration::from_secs(60)));
        scan.start(t + Duration::from_secs(61));
        assert!(scan.active(t + Duration::from_secs(62)));
        scan.stop();
        assert!(!scan.active(t + Duration::from_secs(62)));
    }
}
