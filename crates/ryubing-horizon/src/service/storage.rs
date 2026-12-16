//! The process-local portion of IFileSystemProxy and IStorage.
//! Program data is immutable. Only the loader can supply it. No API here
//! accepts host file names or forwards guest paths to the operating system.
use super::*;

const NOT_FOUND: u32 = (1001 << 9) | 2;
const BAD_INPUT: u32 = (6001 << 9) | 2;
const MAX_READ: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Storage {
    pub image: Option<ryubing_loader::ProgramData>,
    pub(super) initialized: bool,
}

fn error(code: u32) -> Answer {
    Answer {
        code,
        ..Default::default()
    }
}

impl Services {
    pub(super) fn program_data(&mut self, service: Service, call: &mut Call<'_>) -> Result<Answer> {
        match (service, call.cmd) {
            (Service::FileSystem, 1) => {
                // The kernel has already authenticated the PID descriptor.
                // Never trust the user-provided placeholder in the body.
                self.storage.initialized = true;
                Ok(Answer::default())
            }
            (Service::FileSystem, 1005) => Ok(Answer::value(0u32.to_le_bytes())),
            (Service::FileSystem, 200 | 205) => {
                if !self.storage.initialized {
                    return Ok(error(BAD_INPUT));
                }
                let index = self.applet.program_id.unwrap_or(0) & 15;
                if self.storage.image.is_none()
                    || call.cmd == 205 && u64::from(call.fixed::<1>()?[0]) != index
                {
                    return Ok(error(NOT_FOUND));
                }
                Ok(Answer::child(Service::ProgramData))
            }
            (Service::ProgramData, 0 | 4) => {
                let Some(image) = self.storage.image.as_mut() else {
                    return Ok(error(NOT_FOUND));
                };
                if call.cmd == 4 {
                    return Ok(Answer::value(image.len().to_le_bytes()));
                }
                let args = call.fixed::<16>()?;
                let start = u64::from_le_bytes(args[..8].try_into().map_err(|_| Error::Ipc)?);
                let count = u64::from_le_bytes(args[8..].try_into().map_err(|_| Error::Ipc)?);
                let Some((_, capacity)) = call.req.descriptors.output_buffer(0) else {
                    return Ok(error(BAD_INPUT));
                };
                let n = count.min(capacity);
                if n > MAX_READ as u64 || start.checked_add(n).is_none_or(|end| end > image.len()) {
                    return Ok(error(BAD_INPUT));
                }
                let Ok(slice) = image.read_at(start, n as usize) else {
                    return Ok(error((4011 << 9) | 2));
                };
                call.put(0, &slice)?;
                Ok(Answer::default())
            }
            _ => Err(Error::Service("read-only program data", call.cmd)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State};
    use ryubing_ipc::{BufferDescriptor, Command, Descriptors, Response};

    #[test]
    fn open_read_and_bounds_use_guest_descriptors() {
        let mut s = Services::new();
        s.storage.image = Some(b"sample!".to_vec().into_boxed_slice().into());
        let mut tab = Handles::new(8).unwrap();
        let root = tab.insert(Object::Channel(Service::FileSystem)).unwrap();
        let mut mem = AddressSpace::new();
        mem.map(PAGE, PAGE, State::Heap, Permissions::ReadWrite)
            .unwrap();
        mem.write(PAGE, &[0x55; 8]).unwrap();
        let mut dispatch = |h: u32, request: Command, len: usize| {
            let mut buf = [0; 256];
            request.write(&mut buf, 0).unwrap();
            let raw = s.route(&mut tab, &mut mem, h, 0, &buf, 0).unwrap();
            Response::decode(&raw, 0, false, len).unwrap()
        };
        let open = Command {
            command_id: 200,
            ..Default::default()
        };
        assert_eq!(dispatch(root, open.clone(), 0).result, BAD_INPUT);
        let init = Command {
            command_id: 1,
            data: vec![0; 8],
            descriptors: Descriptors {
                handles: Some(Wire {
                    pid: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(dispatch(root, init, 0).result, 0);
        let storage = dispatch(root, open, 0).handles().unwrap().moved[0];
        assert_eq!(
            dispatch(
                storage,
                Command {
                    command_id: 4,
                    ..Default::default()
                },
                8
            )
            .data,
            7u64.to_le_bytes()
        );
        let read = |at: u64| Command {
            command_id: 0,
            data: [at.to_le_bytes(), 6u64.to_le_bytes()].concat(),
            descriptors: Descriptors {
                receive: vec![BufferDescriptor {
                    address: PAGE,
                    size: 3,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(dispatch(storage, read(2), 0).result, 0);
        assert_eq!(dispatch(storage, read(5), 0).result, BAD_INPUT);
        assert_eq!(dispatch(storage, read(u64::MAX), 0).result, BAD_INPUT);
        assert_eq!(mem.bytes::<4>(PAGE).unwrap(), *b"mplU");
    }
}
