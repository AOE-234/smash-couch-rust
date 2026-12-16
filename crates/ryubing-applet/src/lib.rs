#![forbid(unsafe_code)]
//! One appletOE instance per emulated system. Serialize calls and scope IDs to it.
//! The parent validates descriptors, strips CMIF framing and trailing padding,
//! maps returned IDs and copies only the bytes returned in Output::Buffer.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

pub const SERVICE_NAME: &str = "appletOE";
pub const MAX_BUFFER: usize = 65536;
pub const MAX_OBJECTS: usize = 128;
pub const MAX_MESSAGES: usize = 64;
pub const MAX_CHANNEL: usize = 16;

const fn am(n: u32) -> u32 {
    (n << 9) | 128
}
pub const NOT_AVAILABLE: u32 = am(2);
pub const NO_MESSAGES: u32 = am(3);
pub const OBJECT_INVALID: u32 = am(500);
pub const OUT_OF_BOUNDS: u32 = am(503);
pub const INVALID_PARAMETERS: u32 = am(506);
pub const UNBALANCED_FATAL_SECTION: u32 = am(512);
pub const MEMORY_ALLOCATION_FAILED: u32 = am(600);
pub const NOT_IMPLEMENTED: u32 = am(998);
pub type AmResult<T> = Result<T, u32>;
type Response = AmResult<Reply>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Service(u32);
pub const ROOT: Service = Service(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Event {
    Messages,
    Resolution,
    /// Owner and getter command. Repeated getters copy the same event.
    Local(Service, u32),
}

#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    None,
    /// Verified PID descriptor and one validated copy handle. The raw u64 is ignored.
    Open {
        pid: u64,
    },
    RecordingCopy, // One validated copy handle for application command 66.
    Storage(Service),
    Send(&'a [u8]),
    Receive(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    Child(Service),
    Readable(Event),
    Buffer(Vec<u8>),
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Reply {
    pub code: u32,
    pub data: Vec<u8>,
    pub output: Option<Output>,
}

fn data(bytes: impl Into<Vec<u8>>) -> Response {
    Ok(Reply {
        data: bytes.into(),
        ..Reply::default()
    })
}
fn output(value: Output) -> Response {
    Ok(Reply {
        output: Some(value),
        ..Reply::default()
    })
}
fn event(e: Event) -> Response {
    output(Output::Readable(e))
}
fn done() -> Response {
    Ok(Reply::default())
}

fn check(valid: bool) -> AmResult<()> {
    if valid {
        Ok(())
    } else {
        Err(INVALID_PARAMETERS)
    }
}
fn exact<const N: usize>(d: &[u8]) -> AmResult<[u8; N]> {
    d.try_into().map_err(|_| INVALID_PARAMETERS)
}
fn word(d: &[u8]) -> AmResult<u32> {
    Ok(u32::from_le_bytes(exact(d)?))
}
fn wide(d: &[u8]) -> AmResult<u64> {
    Ok(u64::from_le_bytes(exact(d)?))
}
fn flag(d: &[u8]) -> AmResult<bool> {
    match d {
        [0] => Ok(false),
        [1] => Ok(true),
        _ => Err(INVALID_PARAMETERS),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    Execute,
    SubApplication,
    Restart,
}

/// Bind to the parent's emulated services. Errors carry nonzero result codes.
pub trait Host {
    fn add_resource_user_id(&mut self, _pid: u64) -> AmResult<i64> {
        Err(NOT_IMPLEMENTED)
    }
    fn create_layer(&mut self, _pid: u64) -> AmResult<i64> {
        Err(NOT_IMPLEMENTED)
    }
    fn set_render_layer(&mut self, _id: i64) -> AmResult<()> {
        Err(NOT_IMPLEMENTED)
    }
    fn set_vr(&mut self, _on: bool) -> AmResult<()> {
        Err(NOT_IMPLEMENTED)
    }
    fn performance_mode(&mut self) -> AmResult<u32> {
        Err(NOT_IMPLEMENTED)
    }
    fn performance_configuration(&mut self) -> AmResult<u32> {
        Err(NOT_IMPLEMENTED)
    }
    fn set_cpu_boost(&mut self, _mode: u32) -> AmResult<()> {
        Err(NOT_IMPLEMENTED)
    }

    /// Convert the raw account UID and use the active NACP.
    /// Return the FS result and required size, including on FS failure.
    fn ensure_save_data(&mut self, _app: u64, _uid: [u8; 16]) -> AmResult<(u32, i64)> {
        Err(NOT_IMPLEMENTED)
    }

    /// Use the active NACP. Return target media and required size on success.
    fn create_cache(
        &mut self,
        _app: u64,
        _index: u16,
        _save: i64,
        _journal: i64,
    ) -> AmResult<(u64, i64)> {
        Err(NOT_IMPLEMENTED)
    }

    fn execute(&mut self, _kind: Program, _value: u64) -> AmResult<()> {
        Err(NOT_IMPLEMENTED)
    }
}
impl Host for () {}

/// The extract names these enum members but omits their numeric values.
pub struct RegionCodes {
    pub desired: u32,
    pub china: u32,
    pub platform_china: u8,
    pub platform_global: u8,
}

pub struct Language {
    pub desired: [u8; 8],
    pub desired_title: u8,
    pub supported: u32,
    /// System codes in TitleLanguage order through BrazilianPortuguese.
    pub codes: Vec<[u8; 8]>,
}

impl Language {
    fn select(&self) -> AmResult<[u8; 8]> {
        check((1..=32).contains(&self.codes.len()) && self.desired_title < 32)?;
        let first = self.supported.trailing_zeros() as usize;
        if self.supported & (1u32 << self.desired_title) == 0 && first < self.codes.len() {
            Ok(self.codes[first])
        } else {
            Ok(self.desired)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Focus {
    In = 1,
    Out = 2,
}

/// State changes normally enqueue one message. Focus has only a latest state.
#[derive(Clone, Copy, Debug)]
pub enum Notice {
    Foreground,
    Background,
    Exit,
    ApplicationExited,
    FocusChanged(Focus),
    Resume,
    OperationChanged(bool),
    PerformanceChanged,
    RequestToDisplay,
}

#[derive(Default)]
struct Common {
    vr: bool,
    backlight_off: bool,
    exit_to_library: bool,
}

#[derive(Default, Debug)]
pub struct Controller {
    pub fatal_depth: i32,
    pub screenshot: bool,
    pub operation_notice: bool,
    pub performance_notice: bool,
    pub restart_message: bool,
    pub suspend_unfocused: bool,
    pub orientation: u32,
    pub handles_display: bool,
    pub idle_extension: u32,
    pub auto_sleep_disabled: bool,
    pub album_notice: bool,
    pub record_muted: bool,
    tick_opened: bool,
}

struct AppFunctions {
    save: i64,
    journal: i64,
    recording: bool,
}

type Bytes = Arc<Mutex<Box<[u8]>>>;

#[derive(Clone)]
struct Storage {
    bytes: Bytes,
    read_only: bool,
}

enum Object {
    Proxy(u64),
    Common(Common),
    Controller(u64, Controller),
    Window(u64),
    Audio,
    Functions(AppFunctions),
    Storage(Storage),
    Accessor(Storage),
}

/// May be moved between application instances by the parent.
#[derive(Default)]
pub struct UserChannel {
    stack: Vec<Bytes>,
    pub previous_index: Option<i32>,
}

pub struct Applet<H = ()> {
    pub host: H,
    /// Last opened UserId, exactly as serialized by UserId.Write.
    pub user: Option<[u8; 16]>,
    pub program_id: Option<u64>,
    pub language: Option<Language>,
    pub region: Option<RegionCodes>,
    /// Raw NACP display version. Missing NACP yields zero bytes.
    pub display_version: [u8; 16],
    pub resolution: Option<(u32, u32)>,
    pub channel: UserChannel,
    /// Exposes the value logged by SetTerminateResult.
    pub terminate_result: Option<u32>,
    focus: Focus,
    docked: bool,
    messages: VecDeque<u32>,
    signals: BTreeSet<Event>,
    objects: BTreeMap<Service, Object>,
    last: u32,
}

impl<H: Host> Applet<H> {
    pub fn new(host: H, focus: Focus, docked: bool) -> Self {
        Self {
            host,
            focus,
            docked,
            user: None,
            program_id: None,
            language: None,
            region: None,
            display_version: [0; 16],
            resolution: None,
            channel: UserChannel::default(),
            terminate_result: None,
            messages: VecDeque::new(),
            signals: BTreeSet::new(),
            objects: BTreeMap::new(),
            last: 0,
        }
    }

    /// Multiple focus changes before a read need only one pending notification.
    pub fn notify(&mut self, notice: Notice) -> AmResult<()> {
        if let Notice::FocusChanged(focus) = notice
            && self.messages.contains(&15)
        {
            self.focus = focus;
            self.signals.insert(Event::Messages);
            return Ok(());
        }
        if self.messages.len() >= MAX_MESSAGES {
            return Err(MEMORY_ALLOCATION_FAILED);
        }
        let id = match notice {
            Notice::Foreground => {
                self.focus = Focus::In;
                1
            }
            Notice::Background => {
                self.focus = Focus::Out;
                2
            }
            Notice::Exit => 4,
            Notice::ApplicationExited => 6,
            Notice::FocusChanged(f) => {
                self.focus = f;
                15
            }
            Notice::Resume => 16,
            Notice::OperationChanged(docked) => {
                self.docked = docked;
                30
            }
            Notice::PerformanceChanged => 31,
            Notice::RequestToDisplay => 51,
        };
        self.messages.push_back(id);
        self.signals.insert(Event::Messages);
        Ok(())
    }

    pub fn resolution_changed(&mut self, width: u32, height: u32) {
        self.resolution = Some((width, height));
        self.signals.insert(Event::Resolution);
    }

    pub fn signaled(&self, e: Event) -> bool {
        self.signals.contains(&e)
    }
    pub fn clear(&mut self, e: Event) {
        self.signals.remove(&e);
    }

    pub fn controller(&self, id: Service) -> Option<&Controller> {
        match self.objects.get(&id)? {
            Object::Controller(_, c) => Some(c),
            _ => None,
        }
    }

    /// Call once the last mapping (including local event copies) is gone.
    pub fn close(&mut self, id: Service) -> bool {
        self.signals
            .retain(|e| !matches!(*e, Event::Local(owner, _) if owner == id));
        self.objects.remove(&id).is_some()
    }

    fn add(&mut self, object: Object) -> AmResult<Service> {
        if self.objects.len() >= MAX_OBJECTS {
            return Err(MEMORY_ALLOCATION_FAILED);
        }
        self.last = self.last.checked_add(1).ok_or(MEMORY_ALLOCATION_FAILED)?;
        let id = Service(self.last);
        self.objects.insert(id, object);
        Ok(id)
    }

    /// Import bounded storage from another parent-managed applet service.
    pub fn storage(&mut self, bytes: &[u8], read_only: bool) -> AmResult<Service> {
        check(bytes.len() <= MAX_BUFFER)?;
        let bytes: Bytes = Arc::new(Mutex::new(Box::from(bytes)));
        self.add(Object::Storage(Storage { bytes, read_only }))
    }

    fn pop(&mut self, kind: u32) -> AmResult<Service> {
        match kind {
            1 => {
                let bytes = self.channel.stack.last().ok_or(NOT_AVAILABLE)?.clone();
                let id = self.add(Object::Storage(Storage {
                    bytes,
                    read_only: false,
                }))?;
                let _ = self.channel.stack.pop();
                Ok(id)
            }
            2 => {
                let mut b = [0u8; 0x88];
                b[..4].copy_from_slice(&0xc79497cau32.to_le_bytes());
                b[4] = 1;
                b[8..24].copy_from_slice(&self.user.ok_or(NOT_AVAILABLE)?);
                self.storage(&b, false)
            }
            3 => Err(NOT_IMPLEMENTED),
            _ => Err(OBJECT_INVALID),
        }
    }

    /// Dispatch one command with its exact little-endian CMIF argument bytes.
    /// CMIF aligns payloads to words, but a non-domain message has no
    /// separate data length. Interpret only this command's defined fields.
    pub fn inline_size(&self, id: Service, cmd: u32) -> usize {
        if id == ROOT {
            return 8;
        }
        match self.objects.get(&id) {
            Some(Object::Accessor(_)) if matches!(cmd, 10 | 11) => 8,
            Some(Object::Common(_)) => match cmd {
                51 | 52 => 1,
                66 => 4,
                _ => 0,
            },
            Some(Object::Audio) => match cmd {
                0 => 8,
                3 => 12,
                4 => 4,
                _ => 0,
            },
            Some(Object::Controller(..)) => match cmd {
                11 | 12 | 14 | 16 | 50 | 68 | 100 | 130 => 1,
                13 => 3,
                10 | 19 | 62 | 80 | 120 => 4,
                _ => 0,
            },
            Some(Object::Functions(_)) => match cmd {
                1 | 22 | 67 => 4,
                12 | 32 | 66 => 8,
                20 | 120 => 16,
                25 => 40,
                26 | 27 => 24,
                60 | 90 => 1,
                _ => 0,
            },
            _ => 0,
        }
    }

    /// Some(false) returns a child service. Some(true) returns a readable event.
    /// The kernel reserves the destination before a request can remove an
    /// item from the user channel or allocate a service.
    pub fn returned_object(&self, id: Service, cmd: u32) -> Option<bool> {
        if id == ROOT && cmd == 0 {
            return Some(false);
        }
        match self.objects.get(&id)? {
            Object::Proxy(_) if matches!(cmd, 0..=3 | 20) => Some(false),
            Object::Storage(_) if cmd == 0 => Some(false),
            Object::Functions(_) if cmd == 1 => Some(false),
            Object::Common(_) if matches!(cmd, 0 | 61) => Some(true),
            Object::Controller(..) if matches!(cmd, 9 | 91) => Some(true),
            Object::Functions(_) if matches!(cmd, 130 | 140 | 150 | 160) => Some(true),
            _ => None,
        }
    }
    /// Do not advertise source stubs as working services to a live guest.
    /// The reference dispatcher below also preserves the source responses
    /// for comparison when the backing services are implemented.
    pub fn dispatch_guest(&mut self, id: Service, cmd: u32, d: &[u8], input: Input<'_>) -> Reply {
        let unavailable = match self.objects.get(&id) {
            Some(Object::Common(_)) => matches!(cmd, 10 | 13),
            Some(Object::Functions(_)) => matches!(cmd, 25 | 26 | 28 | 66 | 67),
            Some(Object::Audio) => matches!(cmd, 0 | 3 | 4),
            Some(Object::Controller(..)) => matches!(cmd, 1 | 2 | 44),
            _ => false,
        };
        if unavailable {
            return Reply {
                code: NOT_IMPLEMENTED,
                ..Default::default()
            };
        }
        self.dispatch(id, cmd, d, input)
    }
    pub fn dispatch(&mut self, id: Service, cmd: u32, d: &[u8], input: Input<'_>) -> Reply {
        self.run(id, cmd, d, input).unwrap_or_else(|code| Reply {
            code,
            ..Reply::default()
        })
    }

    fn run(&mut self, id: Service, cmd: u32, d: &[u8], input: Input<'_>) -> Response {
        use crate::Object as O;
        check(d.len() <= 40)?;
        if id == ROOT {
            if cmd != 0 {
                return Err(NOT_IMPLEMENTED);
            }
            let Input::Open { pid } = input else {
                return Err(INVALID_PARAMETERS);
            };
            wide(d)?;
            return output(Output::Child(self.add(O::Proxy(pid))?));
        }
        let obj = self.objects.get_mut(&id).ok_or(OBJECT_INVALID)?;
        let child = match obj {
            O::Accessor(s) => return s.access(cmd, d, input),
            O::Functions(_) if cmd == 66 => {
                check(matches!(input, Input::RecordingCopy))?;
                wide(d)?;
                return done(); // Source initialization stub does not start a recorder.
            }
            O::Functions(_) if cmd == 122 => {
                check(d.is_empty())?;
                let Input::Storage(other) = input else {
                    return Err(INVALID_PARAMETERS);
                };
                let Some(O::Storage(s)) = self.objects.get(&other) else {
                    return Err(OBJECT_INVALID);
                };
                if self.channel.stack.len() >= MAX_CHANNEL {
                    return Err(MEMORY_ALLOCATION_FAILED);
                }
                self.channel.stack.push(s.bytes.clone());
                return done();
            }
            _ if !matches!(input, Input::None) => return Err(INVALID_PARAMETERS),
            O::Proxy(pid) => {
                check(d.is_empty())?;
                match cmd {
                    0 => O::Common(Default::default()),
                    1 => O::Controller(*pid, Default::default()),
                    2 => O::Window(*pid),
                    3 => O::Audio,
                    20 => O::Functions(AppFunctions {
                        save: 200_000_000,
                        journal: 200_000_000,
                        recording: false,
                    }),
                    _ => return Err(NOT_IMPLEMENTED),
                }
            }
            O::Storage(s) => {
                if cmd != 0 {
                    return Err(NOT_IMPLEMENTED);
                }
                check(d.is_empty())?;
                O::Accessor(s.clone())
            }
            O::Window(pid) => {
                check(d.is_empty())?;
                return match cmd {
                    1 => data(self.host.add_resource_user_id(*pid)?.to_le_bytes()),
                    10 => done(), // AcquireForegroundRights only logs.
                    _ => Err(NOT_IMPLEMENTED),
                };
            }
            O::Audio => return audio(cmd, d),
            O::Controller(pid, c) => {
                return c.call(&mut self.host, &mut self.signals, *pid, id, cmd, d);
            }
            O::Common(_) => return self.common(id, cmd, d),
            O::Functions(_) => return self.functions(id, cmd, d),
        };
        output(Output::Child(self.add(child)?))
    }

    fn common(&mut self, id: Service, cmd: u32, d: &[u8]) -> Response {
        let Some(Object::Common(c)) = self.objects.get_mut(&id) else {
            return Err(OBJECT_INVALID);
        };
        match cmd {
            51 | 53 | 54 => {
                let on = if cmd == 51 {
                    flag(d)?
                } else {
                    check(d.is_empty())?;
                    cmd == 53
                };
                if c.vr != on {
                    self.host.set_vr(on)?;
                    c.vr = on;
                }
                return done();
            }
            52 => {
                c.backlight_off = flag(d)?;
                return done();
            }
            66 => {
                let mode = word(d)?;
                check(mode <= 1)?;
                self.host.set_cpu_boost(mode)?;
                return done();
            }
            _ => check(d.is_empty())?,
        }
        match cmd {
            0 => event(Event::Messages),
            1 => {
                let m = self.messages.pop_front().ok_or(NO_MESSAGES)?;
                if self.messages.is_empty() {
                    self.signals.remove(&Event::Messages);
                } else {
                    self.signals.insert(Event::Messages);
                }
                data(m.to_le_bytes())
            }
            5 => data([self.docked as u8]),
            6 => data(self.host.performance_mode()?.to_le_bytes()),
            8 => data([0]), // Source boot mode stub.
            9 => data([self.focus as u8]),
            10 => done(), // No sleep lock is taken. Event 13 stays unsignaled.
            13 => event(Event::Local(id, cmd)),
            50 => data([c.vr as u8]),
            60 => {
                let (w, h) = self.resolution.ok_or(NOT_AVAILABLE)?;
                data([w.to_le_bytes(), h.to_le_bytes()].concat())
            }
            61 => event(Event::Resolution),
            62 => data(0i32.to_le_bytes()), // HDCP stub.
            91 => data(self.host.performance_configuration()?.to_le_bytes()),
            300 => {
                let r = self.region.as_ref().ok_or(NOT_AVAILABLE)?;
                data([if r.desired == r.china {
                    r.platform_china
                } else {
                    r.platform_global
                }])
            }
            900 => {
                c.exit_to_library = true;
                done()
            }
            _ => Err(NOT_IMPLEMENTED),
        }
    }

    fn functions(&mut self, id: Service, cmd: u32, d: &[u8]) -> Response {
        let Some(Object::Functions(f)) = self.objects.get_mut(&id) else {
            return Err(OBJECT_INVALID);
        };
        match cmd {
            1 => return output(Output::Child(self.pop(word(d)?)?)),
            12 => {
                if wide(d)? != 0 {
                    return Err(NOT_IMPLEMENTED);
                }
                self.host.execute(Program::Restart, 0)?;
                return done();
            }
            20 => {
                let uid = exact(d)?;
                let app = self.program_id.ok_or(NOT_AVAILABLE)? & !15;
                let (code, size) = self.host.ensure_save_data(app, uid)?;
                return Ok(Reply {
                    code,
                    data: size.to_le_bytes().to_vec(),
                    output: None,
                });
            }
            22 => {
                self.terminate_result = Some(word(d)?);
                return done();
            }
            // Source size stubs share one pair per object across save types and users.
            25 | 26 => {
                check(d.len() == if cmd == 25 { 40 } else { 24 })?;
                check(wide(&d[..8])? <= 255)?; // u8 type in an eight-byte slot, then UID.
                if cmd == 25 {
                    let save = i64::from_le_bytes(exact(&d[24..32])?);
                    let journal = i64::from_le_bytes(exact(&d[32..])?);
                    check(save >= 0 && journal >= 0)?;
                    f.save = save;
                    f.journal = journal;
                    return data(0u32.to_le_bytes());
                }
            }
            27 => {
                check(d.len() == 24)?;
                let index = u16::try_from(wide(&d[..8])?).map_err(|_| INVALID_PARAMETERS)?;
                let save = i64::from_le_bytes(exact(&d[8..16])?);
                let journal = i64::from_le_bytes(exact(&d[16..])?);
                check(save >= 0 && journal >= 0)?;
                let app = self.program_id.ok_or(NOT_AVAILABLE)? & !15;
                let (target, size) = self.host.create_cache(app, index, save, journal)?;
                return data([target.to_le_bytes(), size.to_le_bytes()].concat());
            }
            32 => {
                wide(d)?;
                return done();
            } // Timed home blocking only logs.
            60 | 90 => {
                flag(d)?;
                return done();
            } // Media playback and crash report stubs.
            67 => {
                f.recording = word(d)? != 0;
                return done();
            } // Source tests nonzero.
            120 => {
                check(d.len() == 16 && word(&d[4..8])? == 0)?;
                let kind = match word(&d[..4])? {
                    0 => Program::Execute,
                    1 => Program::SubApplication,
                    2 => Program::Restart,
                    _ => return Err(INVALID_PARAMETERS),
                };
                self.host.execute(kind, wide(&d[8..])?)?;
                return done();
            }
            21 | 23 | 28 | 30 | 31 | 33 | 40 | 50 | 65 | 121 | 123 | 130 | 140 | 141 | 150
            | 160 => check(d.is_empty())?,
            _ => return Err(NOT_IMPLEMENTED),
        }
        match cmd {
            21 => data(self.language.as_ref().ok_or(NOT_AVAILABLE)?.select()?),
            23 => data(self.display_version),
            26 | 28 => data([f.save.to_le_bytes(), f.journal.to_le_bytes()].concat()),
            30 | 31 | 33 => done(), // Home blocking stubs, no effects.
            40 => data([1]),        // NotifyRunning always writes true.
            50 => data([0; 16]),    // Source pseudo-device UUID stub.
            65 => data([f.recording as u8]), // State only, no recorder.
            121 => {
                self.channel.stack.clear();
                done()
            }
            123 => data(
                self.channel
                    .previous_index
                    .ok_or(NOT_AVAILABLE)?
                    .to_le_bytes(),
            ),
            130 | 140 | 150 | 160 => event(Event::Local(id, cmd)), // No producers in extract.
            141 => Err(NOT_AVAILABLE), // Friend channel is always empty.
            _ => Err(NOT_IMPLEMENTED),
        }
    }
}

impl Controller {
    fn call(
        &mut self,
        host: &mut impl Host,
        signals: &mut BTreeSet<Event>,
        pid: u64,
        id: Service,
        cmd: u32,
        d: &[u8],
    ) -> Response {
        let e = Event::Local(id, cmd);
        match cmd {
            // ReadBoolean in the source, u32 in its signature.
            10 => {
                self.screenshot = match d {
                    [b, 0, 0, 0] => flag(&[*b])?,
                    _ => flag(d)?,
                }
            }
            11 => self.operation_notice = flag(d)?,
            12 => self.performance_notice = flag(d)?,
            13 => check(d.len() == 3 && d.iter().all(|&v| v <= 1))?, // Only logged.
            14 => self.restart_message = flag(d)?,
            16 => self.suspend_unfocused = flag(d)?,
            19 => self.orientation = word(d)?,
            50 => self.handles_display = flag(d)?,
            62 => self.idle_extension = word(d)?,
            68 => self.auto_sleep_disabled = flag(d)?,
            80 => check(word(d)? <= 2)?, // Wireless priority stub.
            100 => self.album_notice = flag(d)?,
            120 => check(word(d)? <= 3)?, // Screenshot stub, no capture.
            130 => self.record_muted = flag(d)?,
            _ => {
                check(d.is_empty())?;
                match cmd {
                    0..=2 | 65 => {} // Exit, exit locks and user activity only log.
                    3 => self.fatal_depth = self.fatal_depth.checked_add(1).ok_or(OUT_OF_BOUNDS)?,
                    4 => {
                        if self.fatal_depth == 0 {
                            return Err(UNBALANCED_FATAL_SECTION);
                        }
                        self.fatal_depth -= 1;
                    }
                    9 => {
                        signals.insert(e);
                        return event(e);
                    }
                    40 | 44 => {
                        let display = host.create_layer(pid)?;
                        let mut ids = display.to_le_bytes().to_vec();
                        if cmd == 44 {
                            ids.extend_from_slice(&host.create_layer(pid)?.to_le_bytes());
                        }
                        host.set_render_layer(display)?;
                        return data(ids);
                    }
                    41 => return Err(NOT_IMPLEMENTED),
                    63 => return data(self.idle_extension.to_le_bytes()),
                    67 => return data([1]), // Source assumes illuminance available.
                    69 => return data([self.auto_sleep_disabled as u8]),
                    // Source illuminance stub writes an s32 followed by 10000 lux.
                    71 => return data([1i32.to_le_bytes(), 10000f32.to_le_bytes()].concat()),
                    90 => return data(0u64.to_le_bytes()), // No suspension accounting.
                    91 => {
                        if !self.tick_opened {
                            signals.insert(e);
                            self.tick_opened = true;
                        }
                        return event(e);
                    }
                    _ => return Err(NOT_IMPLEMENTED),
                }
            }
        }
        done()
    }
}

// All five audio calls are source stubs. Setters consume fields but never affect getters.
fn audio(cmd: u32, d: &[u8]) -> Response {
    let volume = |b: &[u8]| check(f32::from_le_bytes(exact(b)?).is_finite());
    match cmd {
        0 => {
            check(d.len() == 8)?;
            volume(&d[..4])?;
            volume(&d[4..])?;
        }
        1 | 2 => {
            check(d.is_empty())?;
            return data(1f32.to_le_bytes());
        }
        3 => {
            check(d.len() == 12)?;
            volume(&d[..4])?;
            let _duration = i64::from_le_bytes(exact(&d[4..])?);
        }
        4 => volume(d)?,
        _ => return Err(NOT_IMPLEMENTED),
    }
    done()
}

impl Storage {
    fn access(&self, cmd: u32, d: &[u8], input: Input<'_>) -> Response {
        let mut bytes = self.bytes.lock().map_err(|_| OBJECT_INVALID)?;
        match (cmd, input) {
            (0, Input::None) => {
                check(d.is_empty())?;
                data((bytes.len() as u64).to_le_bytes())
            }
            (10, Input::Send(src)) => {
                if self.read_only {
                    return Err(OBJECT_INVALID);
                }
                check(src.len() <= MAX_BUFFER)?;
                let offset = usize::try_from(wide(d)?).map_err(|_| OUT_OF_BOUNDS)?;
                let tail = bytes.get_mut(offset..).ok_or(OUT_OF_BOUNDS)?;
                let n = tail.len().min(src.len());
                tail[..n].copy_from_slice(&src[..n]);
                done()
            }
            (11, Input::Receive(len)) => {
                check(len <= MAX_BUFFER as u64)?;
                let offset = usize::try_from(wide(d)?).map_err(|_| OUT_OF_BOUNDS)?;
                let tail = bytes.get(offset..).ok_or(OUT_OF_BOUNDS)?;
                output(Output::Buffer(
                    tail[..tail.len().min(len as usize)].to_vec(),
                ))
            }
            (0 | 10 | 11, _) => Err(INVALID_PARAMETERS),
            _ => Err(NOT_IMPLEMENTED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(r: Reply) -> Service {
        assert_eq!(r.code, 0);
        match r.output {
            Some(Output::Child(s)) => s,
            _ => panic!("expected child"),
        }
    }
    fn open<H: Host>(a: &mut Applet<H>) -> Service {
        child(a.dispatch(ROOT, 0, &[0; 8], Input::Open { pid: 17 }))
    }
    fn get<H: Host>(a: &mut Applet<H>, s: Service, n: u32) -> Reply {
        a.dispatch(s, n, &[], Input::None)
    }
    fn setup(n: u32) -> (Applet, Service) {
        let mut a = Applet::new((), Focus::Out, false);
        let p = open(&mut a);
        let s = child(get(&mut a, p, n));
        (a, s)
    }

    #[test]
    fn fifo_and_limits() {
        let (mut a, g) = setup(0);
        assert_eq!(get(&mut a, g, 1).code, 0x680);
        a.notify(Notice::Foreground).unwrap();
        a.notify(Notice::Exit).unwrap();
        assert_eq!(get(&mut a, g, 9).data, [1]);
        assert!(a.signaled(Event::Messages));
        a.clear(Event::Messages);
        assert_eq!(get(&mut a, g, 1).data, [1, 0, 0, 0]);
        assert!(a.signaled(Event::Messages));
        assert_eq!(get(&mut a, g, 1).data, [4, 0, 0, 0]);
        assert!(!a.signaled(Event::Messages));
        for _ in 0..MAX_MESSAGES {
            a.notify(Notice::Resume).unwrap();
        }
        assert_eq!(a.notify(Notice::Background), Err(0x4b080));
        assert_eq!(get(&mut a, g, 9).data, [1]);
    }

    #[test]
    fn a_busy_guest_observes_the_latest_focus_and_can_still_receive_exit() {
        let (mut a, s) = setup(0);
        for i in 0..MAX_MESSAGES * 4 {
            a.notify(Notice::FocusChanged(if i % 2 == 0 {
                Focus::Out
            } else {
                Focus::In
            }))
            .unwrap();
        }
        a.notify(Notice::Exit).unwrap();
        assert_eq!(get(&mut a, s, 9).data, [1]);
        assert_eq!(get(&mut a, s, 1).data, 15u32.to_le_bytes());
        assert_eq!(get(&mut a, s, 1).data, 4u32.to_le_bytes());
        assert_eq!(get(&mut a, s, 1).code, NO_MESSAGES);
        assert_eq!(
            a.dispatch_guest(s, 10, &[], Input::None).code,
            NOT_IMPLEMENTED
        );
        assert_eq!(
            a.dispatch_guest(s, 13, &[], Input::None).code,
            NOT_IMPLEMENTED
        );
        let (mut a, f) = setup(20);
        assert_eq!(
            a.dispatch_guest(f, 25, &[0; 40], Input::None).code,
            NOT_IMPLEMENTED
        );
        assert_eq!(
            a.dispatch_guest(f, 67, &1u32.to_le_bytes(), Input::None)
                .code,
            NOT_IMPLEMENTED
        );
        assert_eq!(a.dispatch_guest(f, 65, &[], Input::None).data, [0]);
    }
    #[test]
    fn permission_wire_argument_uses_all_four_bytes() {
        let (mut a, s) = setup(1);
        assert_eq!(a.inline_size(s, 10), 4);
        assert_eq!(a.inline_size(s, 11), 1);
        assert_eq!(
            a.dispatch_guest(s, 10, &1u32.to_le_bytes(), Input::None)
                .code,
            0
        );
        assert_ne!(
            a.dispatch_guest(s, 10, &257u32.to_le_bytes(), Input::None)
                .code,
            0
        );
    }
    #[test]
    fn controller_order() {
        let (mut a, s) = setup(1);
        assert_eq!(get(&mut a, s, 4).code, 0x40080);
        for n in [3, 3, 4, 4] {
            assert_eq!(get(&mut a, s, n).code, 0);
        }
        assert_eq!(a.dispatch(s, 68, &[2], Input::None).code, 0x3f480);
        assert_eq!(get(&mut a, s, 69).data, [0]);
        assert_eq!(get(&mut a, s, 71).data, [1, 0, 0, 0, 0, 64, 28, 70]);
        for n in [9, 91] {
            let e = Event::Local(s, n);
            assert_eq!(get(&mut a, s, n).output, Some(Output::Readable(e)));
            assert!(a.signaled(e));
            a.clear(e);
            assert_eq!(get(&mut a, s, n).code, 0);
            assert_eq!(a.signaled(e), n == 9);
        }
        assert_eq!(get(&mut a, s, 40).code, 0x7cc80);
        assert!(a.close(s));
        assert_eq!(get(&mut a, s, 9).code, 0x3e880);
    }

    #[test]
    fn launch_and_channel() {
        let (mut a, f) = setup(20);
        let pop = |a: &mut Applet, k: u8| a.dispatch(f, 1, &[k, 0, 0, 0], Input::None);
        assert_eq!(pop(&mut a, 2).code, 0x480);
        a.user = Some(*b"0123456789abcdef");
        let s = child(pop(&mut a, 2));
        let r = child(get(&mut a, s, 0));
        assert_eq!(get(&mut a, r, 0).data, [136, 0, 0, 0, 0, 0, 0, 0]);
        let mut want = vec![202, 151, 148, 199, 1, 0, 0, 0];
        want.extend_from_slice(b"0123456789abcdef");
        want.resize(136, 0);
        let read = |a: &mut Applet, id, off: u64, n| {
            a.dispatch(id, 11, &off.to_le_bytes(), Input::Receive(n))
        };
        assert_eq!(read(&mut a, r, 0, 150).output, Some(Output::Buffer(want)));
        assert_eq!(a.dispatch(f, 122, &[], Input::Storage(s)).code, 0);
        assert!(a.close(s));
        assert_eq!(
            a.dispatch(r, 10, &135u64.to_le_bytes(), Input::Send(&[7, 8]))
                .code,
            0
        );
        let t = child(pop(&mut a, 1));
        let u = child(get(&mut a, t, 0));
        assert_eq!(
            read(&mut a, u, 135, 2).output,
            Some(Output::Buffer(vec![7]))
        );
        assert_eq!(read(&mut a, u, 136, 1).output, Some(Output::Buffer(vec![])));
        assert_eq!(read(&mut a, u, u64::MAX, 1).code, 0x3ee80);
        assert_eq!(read(&mut a, u, 0, u64::MAX).code, 0x3f480);
        assert_eq!(pop(&mut a, 1).code, 0x480);
    }

    #[test]
    fn storage_limits_and_retry() {
        let (mut a, f) = setup(20);
        let s = a.storage(&[3], true).unwrap();
        let r = child(get(&mut a, s, 0));
        assert_eq!(
            a.dispatch(r, 10, &[0; 8], Input::Send(&[0])).code,
            OBJECT_INVALID
        );
        let push = |a: &mut Applet| a.dispatch(f, 122, &[], Input::Storage(s)).code;
        for _ in 0..MAX_CHANNEL {
            assert_eq!(push(&mut a), 0);
        }
        assert_eq!(push(&mut a), MEMORY_ALLOCATION_FAILED);
        while a.objects.len() < MAX_OBJECTS {
            a.storage(&[], false).unwrap();
        }
        let pop = |a: &mut Applet| a.dispatch(f, 1, &[1, 0, 0, 0], Input::None);
        assert_eq!(pop(&mut a).code, MEMORY_ALLOCATION_FAILED);
        assert_eq!(a.channel.stack.len(), MAX_CHANNEL);
        assert!(a.close(s));
        assert_ne!(child(pop(&mut a)), s);
        assert_eq!(a.channel.stack.len(), MAX_CHANNEL - 1);
    }

    #[test]
    fn sizes_and_language() {
        let (mut a, f) = setup(20);
        assert_eq!(
            &get(&mut a, f, 28).data[..8],
            &[0, 194, 235, 11, 0, 0, 0, 0]
        );
        let mut d = [0; 40];
        d[24] = 7;
        d[32] = 9;
        assert_eq!(a.dispatch(f, 25, &d, Input::None).data, [0; 4]);
        d[24] = 8;
        d[39] = 128;
        assert_eq!(a.dispatch(f, 25, &d, Input::None).code, INVALID_PARAMETERS);
        assert_eq!(
            get(&mut a, f, 28).data,
            [7, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0]
        );
        a.language = Some(Language {
            desired: [1; 8],
            desired_title: 0,
            supported: 2,
            codes: vec![[1; 8], [2; 8]],
        });
        assert_eq!(get(&mut a, f, 21).data, [2; 8]);
    }

    #[derive(Default)]
    struct Layers(Vec<i64>);
    impl Host for Layers {
        fn add_resource_user_id(&mut self, pid: u64) -> AmResult<i64> {
            assert_eq!(pid, 17);
            Ok(513)
        }
        fn create_layer(&mut self, pid: u64) -> AmResult<i64> {
            assert_eq!(pid, 17);
            self.0.push(0);
            Ok(self.0.len() as i64)
        }
        fn set_render_layer(&mut self, id: i64) -> AmResult<()> {
            self.0.push(id);
            Ok(())
        }
    }

    #[test]
    fn layer_order_and_framing() {
        let mut a = Applet::new(Layers::default(), Focus::In, true);
        assert_eq!(get(&mut a, ROOT, 0).code, INVALID_PARAMETERS);
        let p = open(&mut a);
        let w = child(get(&mut a, p, 2));
        assert_eq!(get(&mut a, w, 1).data, [1, 2, 0, 0, 0, 0, 0, 0]);
        let s = child(get(&mut a, p, 1));
        assert_eq!(
            a.dispatch(s, 44, &[0], Input::None).code,
            INVALID_PARAMETERS
        );
        assert_eq!(
            get(&mut a, s, 44).data,
            [1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(a.host.0, [0, 0, 1]);
        let audio = child(get(&mut a, p, 3));
        assert_eq!(
            a.dispatch(audio, 0, &[0; 7], Input::None).code,
            INVALID_PARAMETERS
        );
        assert_eq!(a.dispatch(audio, 0, &[0; 8], Input::None).code, 0);
        assert_eq!(get(&mut a, audio, 1).data, [0, 0, 128, 63]);
    }
}
