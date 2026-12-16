//! HLE service manager, Npad shared-memory handoff and applet resources.
//! No guest-selected names are used as host ports, files or processes.
use crate::{Error, HID_SIZE, Result, handles::Handles};
use ryubing_ipc::{Handles as Wire, Reply, Request, RequestKind};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, Debug)]
pub(super) enum Service {
    Manager,
    Hid,
    Applet,
}
#[derive(Debug, Clone)]
pub(super) enum Object {
    Thread(usize),
    Channel(Service),
    HidMemory,
    Event {
        flag: Rc<Cell<bool>>,
        writable: bool,
    },
}
pub(super) struct Services {
    pub hid: Vec<u8>,
    pub mappings: Vec<u64>,
    style: u32,
    ids: Vec<u32>,
    active: bool,
}
impl Services {
    pub fn new() -> Self {
        Self {
            hid: vec![0; HID_SIZE],
            mappings: Vec::new(),
            style: 0,
            ids: (0..8).collect(),
            active: false,
        }
    }
    pub fn route(
        &mut self,
        objects: &mut Handles<Object>,
        handle: u32,
        tls: u64,
        input: &[u8],
        ids: Option<Vec<u32>>,
    ) -> Result<Vec<u8>> {
        let Some(Object::Channel(service)) = objects.get(handle).cloned() else {
            return Err(Error::Ipc);
        };
        let req = Request::decode(input, tls, false).map_err(|_| Error::Ipc)?;
        if matches!(req.kind, RequestKind::CloseSession | RequestKind::TipcClose) {
            objects.close(handle);
            return Ok(Vec::new());
        }
        let cmd = req.command_id.ok_or(Error::Ipc)?;
        let mut response = Reply {
            token: req.token,
            ..Reply::default()
        };
        let mut obj = None;
        let mut copy = false;
        if req.kind == RequestKind::Control {
            match cmd {
                2 | 4 => obj = Some(Object::Channel(service)),
                3 => response.data.extend(0x400u16.to_le_bytes()),
                _ => return Err(Error::Service("session control", cmd)),
            }
        } else if req.kind == RequestKind::Command {
            match service {
                Service::Manager => match cmd {
                    0 => {}
                    1 => {
                        let field = req.data.get(..8).ok_or(Error::Ipc)?;
                        let end = field.iter().position(|v| *v == 0).unwrap_or(8);
                        let name = &field[..end];
                        match name {
                            b"hid" => obj = Some(Object::Channel(Service::Hid)),
                            _ => return Err(Error::Service("service manager", cmd)),
                        }
                    }
                    _ => return Err(Error::Service("service manager", cmd)),
                },
                Service::Hid => match cmd {
                    0 => obj = Some(Object::Channel(Service::Applet)),
                    100 => {
                        self.style = u32::from_le_bytes(
                            req.data
                                .get(..4)
                                .ok_or(Error::Ipc)?
                                .try_into()
                                .map_err(|_| Error::Ipc)?,
                        )
                    }
                    101 => response.data.extend(self.style.to_le_bytes()),
                    102 => self.ids = ids.ok_or(Error::Ipc)?,
                    103 | 109 => self.active = true,
                    104 => self.active = false,
                    _ => return Err(Error::Service("controller", cmd)),
                },
                Service::Applet => match cmd {
                    0 => {
                        obj = Some(Object::HidMemory);
                        copy = true
                    }
                    _ => return Err(Error::Service("controller memory", cmd)),
                },
            }
        } else {
            return Err(Error::Ipc);
        }
        let mut inserted = None;
        if let Some(object) = obj {
            let id = objects.insert(object).ok_or(Error::Resource)?;
            inserted = Some(id);
            let mut handles = Wire::default();
            if copy {
                handles.copy.push(id)
            } else {
                handles.moved.push(id)
            }
            response.handles = Some(handles);
        }
        match response.encode(tls) {
            Ok(v) if v.len() <= input.len() => Ok(v),
            _ => {
                if let Some(h) = inserted {
                    objects.close(h);
                }
                Err(Error::Ipc)
            }
        }
    }
}
