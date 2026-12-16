//! Process-local HLE transport. Guest names are matched exactly, never used
//! as host file names, network destinations, or operating system handles.
mod application;
mod renderer;
mod saves;
mod sound;
mod storage;
mod video;
mod wire;
use crate::{
    Error, HID_SIZE, Result,
    handles::{CURRENT_PROCESS, Handles},
    memory::{AddressSpace, Permissions},
};
use ryubing_accounts as user;
use ryubing_applet as am;
use ryubing_audio_out as audio;
use ryubing_clock as time;
use ryubing_cpu::Memory;
use ryubing_display as vi;
use ryubing_ipc::{Handles as Wire, Reply, Request, RequestKind};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Service {
    Manager,
    FileSystem,
    ProgramData,
    Save(saves::Endpoint),
    LocalUser(user::Service),
    Clock(time::Service),
    Hid,
    HidResource,
    Application(am::Service),
    Display(vi::Service),
    Video,
    RendererManager,
    AudioRenderer(u64),
    AudioDevice(renderer::Device),
    AudioManager,
    Audio(audio::SessionId),
}
#[derive(Clone, Debug)]
pub(super) enum Signal {
    Audio(audio::BufferEvent),
    Applet(am::Event),
    Local(Rc<Cell<bool>>),
    Display(vi::Event),
}
#[derive(Debug, Clone)]
pub(super) enum Object {
    Thread(usize),
    Channel(Service),
    Domain(Rc<RefCell<Domain>>),
    HidMemory,
    TimeMemory,
    Transfer {
        start: u64,
        size: u64,
    },
    Event {
        flag: Rc<Cell<bool>>,
        writable: bool,
    },
    Signal(Signal),
}
#[derive(Debug)]
pub(super) struct Domain {
    services: BTreeMap<u32, Service>,
    next: u32,
}
impl Domain {
    fn open(root: Service) -> Self {
        Self {
            services: BTreeMap::from([(1, root)]),
            next: 2,
        }
    }
    fn add(&mut self, child: Service) -> Result<u32> {
        if self.services.len() >= 256 {
            return Err(Error::Resource);
        }
        let id = self.next;
        self.next = self.next.checked_add(1).ok_or(Error::Resource)?;
        self.services.insert(id, child);
        Ok(id)
    }
}

pub(super) struct Services {
    pub hid: Vec<u8>,
    pub clock: time::State,
    pub time_pages: Vec<u64>,
    pub account: user::State,
    pub storage: storage::Storage,
    saves: saves::Saves,
    pub mappings: Vec<u64>,
    pub style: u32,
    pub ids: Vec<u32>,
    pub active: bool,
    pub applet: am::Applet<application::Host>,
    copied_events: BTreeMap<am::Event, std::rc::Weak<Cell<bool>>>,
    renderer: renderer::Renderer,
    pub sound: Option<audio::Manager>,
    pub video: video::Video,
}
#[derive(Default)]
struct Answer {
    code: u32,
    data: Vec<u8>,
    child: Option<Object>,
}
impl Answer {
    fn child(service: Service) -> Self {
        Self {
            child: Some(Object::Channel(service)),
            ..Self::default()
        }
    }
    fn value(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            data: bytes.into(),
            ..Self::default()
        }
    }
    fn signal(signal: Signal) -> Self {
        Self {
            child: Some(Object::Signal(signal)),
            ..Self::default()
        }
    }
}

struct Call<'a> {
    req: &'a Request,
    memory: &'a mut AddressSpace,
    cmd: u32,
    counter: u64,
}
impl Call<'_> {
    fn fixed<const N: usize>(&self) -> Result<[u8; N]> {
        self.req
            .data
            .get(..N)
            .and_then(|s| s.try_into().ok())
            .ok_or(Error::Ipc)
    }
    fn scalar(&self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.fixed()?))
    }
    fn input(&mut self, index: usize, limit: usize) -> Result<Option<Vec<u8>>> {
        let Some((adr, n)) = self.req.descriptors.input_buffer(index) else {
            return Ok(None);
        };
        if n == 0 {
            return Ok(None);
        }
        let n = usize::try_from(n).map_err(|_| Error::Ipc)?;
        if n > limit {
            return Err(Error::Ipc);
        }
        self.memory.check(adr, n, Permissions::Read)?;
        let mut b = vec![0; n];
        self.memory.read(adr, &mut b)?;
        Ok(Some(b))
    }
    fn capacity(&mut self, index: usize, limit: usize) -> Result<usize> {
        let Some((addr, len)) = self.req.descriptors.output_buffer(index) else {
            return Ok(0);
        };
        if len == 0 {
            return Ok(0);
        }
        let n = usize::try_from(len).map_err(|_| Error::Ipc)?.min(limit);
        self.memory.reserve_output(addr, n)?;
        Ok(n)
    }
    fn put(&mut self, index: usize, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let (addr, len) = self
            .req
            .descriptors
            .output_buffer(index)
            .ok_or(Error::Ipc)?;
        if bytes.len() as u64 > len {
            return Err(Error::Ipc);
        }
        self.memory.write(addr, bytes)?;
        Ok(())
    }
    fn inline(&self, n: usize) -> Result<&[u8]> {
        self.req.data.get(..n).ok_or(Error::Ipc)
    }
}

impl Services {
    pub fn new() -> Self {
        Self {
            hid: vec![0; HID_SIZE],
            clock: time::State::new(0, *b"Smash Couch time"),
            time_pages: vec![],
            account: user::State::default(),
            storage: Default::default(),
            saves: Default::default(),
            mappings: vec![],
            style: ryubing_hid::DEFAULT_STYLE_MASK,
            ids: (0..8).collect(),
            active: false,
            applet: application::new(),
            copied_events: BTreeMap::new(),
            renderer: Default::default(),
            sound: None,
            video: video::Video::default(),
        }
    }
    pub fn signaled(&self, signal: &Signal) -> bool {
        match signal {
            Signal::Local(e) => e.get(),
            Signal::Audio(e) => e.is_signaled(),
            Signal::Applet(e) => self.applet.signaled(*e),
            Signal::Display(e) => self.applet.host.signaled(*e),
        }
    }
    pub fn clear(&mut self, signal: &Signal) {
        match signal {
            Signal::Local(e) => e.set(false),
            Signal::Audio(e) => {
                e.clear();
            }
            Signal::Applet(e) => self.applet.clear(*e),
            Signal::Display(e) => self.applet.host.clear(*e),
        }
    }
    fn dispose(&mut self, objects: &Handles<Object>, service: Service) {
        // A duplicated handle and domain conversion keep the same underlying
        // resource live. Release it only when the last reference is gone.
        if objects.values().any(|v| match v {
            Object::Channel(s) => *s == service,
            Object::Domain(d) => d.borrow().services.values().any(|&s| s == service),
            _ => false,
        }) {
            return;
        }
        match service {
            Service::Application(s) if s != am::ROOT => {
                self.applet.close(s);
                self.copied_events.retain(|e, weak| {
                    !matches!(e,am::Event::Local(owner,_) if *owner==s) && weak.strong_count() != 0
                });
            }
            Service::Save(endpoint) => self.close_save(objects, endpoint),
            Service::AudioRenderer(id) => self.renderer.close_session(id),
            Service::Audio(id) => {
                if let Some(a) = &mut self.sound {
                    let _ = a.close(id);
                }
            }
            _ => {}
        }
    }
    pub fn close(&mut self, objects: &mut Handles<Object>, id: u32) -> bool {
        let Some(obj) = objects.close(id) else {
            return false;
        };
        match obj {
            Object::Channel(s) => self.dispose(objects, s),
            Object::Domain(d) if Rc::strong_count(&d) == 1 => {
                for &s in d.borrow().services.values() {
                    self.dispose(objects, s)
                }
            }
            _ => {}
        }
        true
    }
    fn dispatch(
        &mut self,
        service: Service,
        call: &mut Call<'_>,
        objects: &Handles<Object>,
    ) -> Result<Answer> {
        let cmd = call.cmd;
        let answer = match service {
            Service::Manager => match cmd {
                0 => Answer::default(),
                1 => {
                    let name = call.fixed::<8>()?;
                    let n = name.iter().position(|&v| v == 0).unwrap_or(8);
                    if name[n..].iter().any(|&v| v != 0) {
                        return Err(Error::Ipc);
                    }
                    Answer::child(match &name[..n] {
                        b"nvdrv" => Service::Video,
                        b"fsp-srv" => Service::FileSystem,
                        b"acc:u0" => Service::LocalUser(user::Service::Account),
                        b"set" => Service::LocalUser(user::Service::Settings),
                        b"time:u" => Service::Clock(time::Service::Root),
                        b"hid" => Service::Hid,
                        b"appletOE" => Service::Application(am::ROOT),
                        b"vi:u" => Service::Display(vi::Service::Root),
                        b"audren:u" => Service::RendererManager,
                        b"audout:u" => Service::AudioManager,
                        _ => return Err(Error::Service("service manager", cmd)),
                    })
                }
                _ => return Err(Error::Service("service manager", cmd)),
            },
            Service::Video => self.video(call, objects)?,
            Service::FileSystem if call.cmd == 51 => self.mount_save(call)?,
            Service::Save(endpoint) => self.save(endpoint, call)?,
            Service::FileSystem | Service::ProgramData => self.program_data(service, call)?,
            Service::LocalUser(s) => {
                if call
                    .req
                    .descriptors
                    .output_buffer(0)
                    .is_some_and(|(_, n)| n > user::MAX_IMAGE_BYTES as u64)
                {
                    return Err(Error::Resource);
                }
                let cap = call.capacity(0, user::MAX_IMAGE_BYTES)?;
                let reply = self.account.dispatch(s, cmd, &call.req.data, cap);
                match reply.code {
                    user::MALFORMED_REQUEST => return Err(Error::Ipc),
                    user::UNSUPPORTED => return Err(Error::Service("profile and settings", cmd)),
                    user::STORAGE_UNAVAILABLE => return Err(Error::Resource),
                    _ => {}
                }
                call.put(0, &reply.buffer)?;
                Answer {
                    code: reply.code,
                    data: reply.data,
                    child: reply
                        .child
                        .map(|id| Object::Channel(Service::LocalUser(id))),
                }
            }
            Service::Clock(s) => {
                let reply = self.clock.dispatch(s, cmd, &call.req.data, call.counter);
                let child = if reply.shared_memory {
                    Some(Object::TimeMemory)
                } else {
                    reply.child.map(|id| Object::Channel(Service::Clock(id)))
                };
                Answer {
                    code: reply.code,
                    data: reply.data,
                    child,
                }
            }
            Service::Hid => match cmd {
                0 => Answer::child(Service::HidResource),
                100 => {
                    let style = call.scalar()?;
                    if style & !ryubing_hid::IMPLEMENTED_STYLE_MASK != 0 {
                        // Services/Hid/ResultCode.cs, InvalidNpadDeviceType.
                        Answer {
                            code: (122 << 9) | 202,
                            ..Answer::default()
                        }
                    } else {
                        self.style = style;
                        Answer::default()
                    }
                }
                101 => Answer::value(self.style.to_le_bytes()),
                102 => {
                    let data = call.input(0, 40)?.ok_or(Error::Ipc)?;
                    if !data.len().is_multiple_of(4) {
                        return Err(Error::Ipc);
                    }
                    let mut ids = Vec::new();
                    for item in data.as_chunks::<4>().0 {
                        let v = u32::from_le_bytes(*item);
                        if !matches!(v, 0..=7 | 0x10 | 0x20) {
                            return Err(Error::Ipc);
                        }
                        ids.push(v);
                    }
                    self.ids = ids;
                    Answer::default()
                }
                103 | 109 => {
                    self.active = true;
                    Answer::default()
                }
                104 => {
                    self.active = false;
                    Answer::default()
                }
                _ => return Err(Error::Service("controller", cmd)),
            },
            Service::HidResource if cmd == 0 => Answer {
                child: Some(Object::HidMemory),
                ..Default::default()
            },
            Service::HidResource => return Err(Error::Service("controller memory", cmd)),
            Service::Application(s) => self.application(s, call)?,
            Service::Display(s) => self.display(s, call)?,
            Service::RendererManager if cmd == 0 => self.renderer.open(call, objects)?,
            Service::RendererManager => self.renderer.manage(call)?,
            Service::AudioRenderer(id) => self.renderer.command(id, call)?,
            Service::AudioDevice(dev) => self.renderer.device(dev, call)?,
            Service::AudioManager | Service::Audio(_) => self.sound(service, call)?,
        };
        Ok(answer)
    }

    pub fn route(
        &mut self,
        objects: &mut Handles<Object>,
        memory: &mut AddressSpace,
        handle: u32,
        tls: u64,
        input: &[u8],
        counter: u64,
    ) -> Result<Vec<u8>> {
        let endpoint = objects.get(handle).cloned().ok_or(Error::Ipc)?;
        let is_domain = matches!(endpoint, Object::Domain(_));
        let initial = Request::decode(input, tls, is_domain).map_err(|_| Error::Ipc)?;
        let (req, cmd, origin) = self.prepare_request(initial, &endpoint, objects, input, tls)?;
        if matches!(req.kind, RequestKind::CloseSession | RequestKind::TipcClose) {
            drop(endpoint);
            self.close(objects, handle);
            return Ok(Vec::new());
        }
        if req.kind == RequestKind::CloseDomain {
            let Object::Domain(d) = endpoint else {
                return Err(Error::Ipc);
            };
            let id = req.domain.as_ref().ok_or(Error::Ipc)?.object_id;
            let reply = Reply {
                token: req.token,
                domain: true,
                ..Default::default()
            }
            .encode(tls)
            .map_err(|_| Error::Ipc)?;
            if reply.len() > input.len() {
                return Err(Error::Ipc);
            }
            let removed = d.borrow_mut().services.remove(&id).ok_or(Error::Ipc)?;
            self.dispose(objects, removed);
            return Ok(reply);
        }
        let mut convert = None;
        let mut call = Call {
            req: &req,
            cmd,
            memory,
            counter,
        };
        let mut answer = if req.kind == RequestKind::Control {
            match cmd {
                0 => {
                    let Object::Channel(s) = endpoint else {
                        return Err(Error::Ipc);
                    };
                    convert = Some(s);
                    Answer::value(1u32.to_le_bytes())
                }
                1 => {
                    let Object::Domain(d) = &endpoint else {
                        return Err(Error::Ipc);
                    };
                    let svc = d
                        .borrow()
                        .services
                        .get(&call.scalar()?)
                        .copied()
                        .ok_or(Error::Ipc)?;
                    Answer::child(svc)
                }
                2 | 4 => Answer {
                    child: Some(endpoint.clone()),
                    ..Default::default()
                },
                3 => Answer::value(0x400u16.to_le_bytes()),
                _ => return Err(Error::Service("session control", cmd)),
            }
        } else if matches!(req.kind, RequestKind::Command | RequestKind::Tipc) {
            let service = origin.ok_or(Error::Ipc)?;
            self.dispatch(service, &mut call, objects)?
        } else {
            return Err(Error::Ipc);
        };
        let mut reply = Reply {
            token: req.token,
            domain: req.domain.is_some(),
            result: answer.code,
            data: answer.data,
            ..Default::default()
        };
        let mut inserted = None;
        let mut inserted_domain = None;
        if let Some(object) = answer.child.take() {
            if let (Object::Domain(d), Object::Channel(service), true) =
                (&endpoint, &object, reply.domain)
            {
                let created = d.borrow_mut().add(*service);
                let id = match created {
                    Ok(id) => id,
                    Err(e) => {
                        self.dispose(objects, *service);
                        return Err(e);
                    }
                };
                reply.objects.push(id);
                inserted_domain = Some((Rc::clone(d), id, *service));
            } else {
                let copy = matches!(
                    object,
                    Object::HidMemory | Object::TimeMemory | Object::Signal(_)
                );
                let Some(id) = objects.insert(object.clone()) else {
                    if let Object::Channel(service) = object {
                        self.dispose(objects, service);
                    }
                    return Err(Error::Resource);
                };
                inserted = Some(id);
                let mut handles = Wire::default();
                if copy {
                    handles.copy.push(id)
                } else {
                    handles.moved.push(id)
                }
                reply.handles = Some(handles);
            }
        }
        let wire = if req.kind == RequestKind::Tipc {
            let mut data = answer.code.to_le_bytes().to_vec();
            data.extend(reply.data);
            let mut raw = vec![0; input.len()];
            ryubing_ipc::write_tipc(&mut raw, tls, req.message_type, reply.handles, &data).map(
                |n| {
                    raw.truncate(n);
                    raw
                },
            )
        } else {
            reply.encode(tls)
        };
        match wire {
            Ok(v) if v.len() <= input.len() => {
                if let Some(root) = convert {
                    *objects.get_mut(handle).ok_or(Error::Ipc)? =
                        Object::Domain(Rc::new(RefCell::new(Domain::open(root))));
                }
                Ok(v)
            }
            _ => {
                if let Some(id) = inserted {
                    self.close(objects, id);
                }
                if let Some((d, id, s)) = inserted_domain {
                    d.borrow_mut().services.remove(&id);
                    self.dispose(objects, s);
                }
                Err(Error::Ipc)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State};
    use ryubing_ipc::{Command, Domain as WireDomain, Response};
    fn call(
        service: &mut Services,
        table: &mut Handles<Object>,
        channel: u32,
        request: Command,
        n: usize,
    ) -> Response {
        let domain = request.domain.is_some();
        let mut raw = [0; 256];
        let tls = 0x8000;
        request.write(&mut raw, tls).unwrap();
        let result = service
            .route(table, &mut AddressSpace::new(), channel, tls, &raw, 0)
            .unwrap();
        Response::decode(&result, tls, domain, n).unwrap()
    }
    #[test]
    fn get_service_and_account_return_a_consistent_offline_identity() {
        let mut s = Services::new();
        let mut table = Handles::new(8).unwrap();
        let root = table.insert(Object::Channel(Service::Manager)).unwrap();
        let child = call(
            &mut s,
            &mut table,
            root,
            Command {
                command_id: 1,
                data: b"acc:u0\0\0".to_vec(),
                ..Default::default()
            },
            0,
        )
        .handles()
        .unwrap()
        .moved[0];
        let user = call(
            &mut s,
            &mut table,
            child,
            Command {
                command_id: 4,
                ..Default::default()
            },
            16,
        );
        assert_eq!(user.data, s.account.user_id());
        let profile = call(
            &mut s,
            &mut table,
            child,
            Command {
                command_id: 5,
                data: user.data,
                ..Default::default()
            },
            0,
        )
        .handles()
        .unwrap()
        .moved[0];
        let info = call(
            &mut s,
            &mut table,
            profile,
            Command {
                command_id: 1,
                ..Default::default()
            },
            user::PROFILE_BASE_SIZE,
        );
        assert_eq!(&info.data[..16], &s.account.user_id());
        assert_eq!(&info.data[24..33], b"RyuPlayer");
    }
    #[test]
    fn domain_children_and_copied_shared_memory_use_separate_namespaces() {
        let mut s = Services::new();
        let mut table = Handles::new(32).unwrap();
        let h = table.insert(Object::Channel(Service::Hid)).unwrap();
        let response = call(
            &mut s,
            &mut table,
            h,
            Command {
                control: true,
                ..Default::default()
            },
            4,
        );
        assert_eq!(response.data, 1u32.to_le_bytes());
        let target = |id| {
            Some(WireDomain {
                object_id: id,
                ..Default::default()
            })
        };
        let child = call(
            &mut s,
            &mut table,
            h,
            Command {
                domain: target(1),
                data: crate::PROCESS_ID.to_le_bytes().to_vec(),
                ..Default::default()
            },
            0,
        );
        assert_eq!(&child.objects, &[2]);
        let shared = call(
            &mut s,
            &mut table,
            h,
            Command {
                domain: target(2),
                ..Default::default()
            },
            0,
        );
        let id = shared.handles().unwrap().copy[0];
        assert!(matches!(table.get(id), Some(Object::HidMemory)));
        assert!(s.close(&mut table, h));
        assert!(table.get(id).is_some());
    }
    #[test]
    fn service_cannot_write_to_executable_memory() {
        let mut space = AddressSpace::new();
        space
            .map(PAGE, PAGE, State::CodeStatic, Permissions::ReadExecute)
            .unwrap();
        let mut req = Request::decode(
            &Command::default().message(0).unwrap().encode(0).unwrap(),
            0,
            false,
        )
        .unwrap();
        req.descriptors.receive_list =
            ryubing_ipc::ReceiveList::Explicit(vec![ryubing_ipc::ReceiveEntry {
                address: PAGE,
                size: 4,
            }]);
        let mut req = Call {
            req: &req,
            memory: &mut space,
            cmd: 0,
            counter: 0,
        };
        assert!(req.put(0, &[1; 4]).is_err());
    }
}
