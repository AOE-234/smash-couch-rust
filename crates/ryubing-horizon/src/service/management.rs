//! Guest power requests (HLE/HOS/Services/Apm) and the log transport
//! (Horizon/LogManager/Ipc). No host power APIs or host log destinations.
use super::*;
pub(super) const DOCKED_MODE: u32 = 1;
const INVALID_PARAMETERS: u32 = 148 | (1 << 9);

pub(super) struct State {
    configurations: [u32; 2],
    overclock_requested: bool,
    destination: u32,
}
impl Default for State {
    fn default() -> Self {
        Self {
            // PerformanceState.DefaultPerformanceConfiguration and
            // BoostPerformanceConfiguration start at configurations 7 and 8.
            configurations: [0x20003, 0x20004],
            overclock_requested: false,
            destination: 0,
        }
    }
}
impl State {
    pub(super) fn dispatch(&mut self, service: Service, call: &mut Call<'_>) -> Result<Answer> {
        use Service::*;
        Ok(match (service, call.cmd) {
            (PowerManager, 0) => Answer::child(PowerSession),
            (PowerManager, 1) => Answer::value(DOCKED_MODE.to_le_bytes()),
            (PowerManager, 6) => Answer::value([self.overclock_requested as u8]),
            (PowerSession, 0 | 1) => {
                let mode = call.scalar()? as usize;
                let set = call.cmd == 0;
                let Some(value) = self.configurations.get_mut(mode) else {
                    return Ok(Answer {
                        code: INVALID_PARAMETERS,
                        data: if set { Vec::new() } else { vec![0; 4] },
                        child: None,
                    });
                };
                if set {
                    let bytes = call.fixed::<8>()?;
                    *value = u32::from_le_bytes(bytes[4..].try_into().map_err(|_| Error::Ipc)?);
                    Answer::default()
                } else {
                    Answer::value(value.to_le_bytes())
                }
            }
            (PowerSession, 2) => {
                // This bit is visible to other guest sessions only.
                self.overclock_requested = call.fixed::<1>()?[0] != 0;
                Answer::default()
            }
            (LogManager, 0) => Answer::child(Logger),
            (Logger, 0) => {
                // Logs are optional. Validate the complete input range but
                // never format, store or forward private diagnostic text.
                // LmLogger also acknowledges packets with mismatched sizes.
                let (a, n) = call.req.descriptors.input_buffer(0).ok_or(Error::Ipc)?;
                let n = usize::try_from(n).map_err(|_| Error::Ipc)?;
                call.memory.check(a, n, Permissions::Read)?;
                Answer::default()
            }
            (Logger, 1) => {
                self.destination = call.scalar()?;
                Answer::default()
            }
            _ => return Err(Error::Service("performance and diagnostics", call.cmd)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State as PageState};
    use ryubing_ipc::{BufferDescriptor, Command, Descriptors, Response, StaticDescriptor};
    const TLS: u64 = 0x8000;
    struct Fixture {
        s: Services,
        handles: Handles<Object>,
        root: u32,
        space: AddressSpace,
    }
    impl Fixture {
        fn new() -> Self {
            let mut handles = Handles::new(16).unwrap();
            let root = handles.insert(Object::Channel(Service::Manager)).unwrap();
            let mut space = AddressSpace::new();
            space
                .map(PAGE, PAGE, PageState::Heap, Permissions::ReadWrite)
                .unwrap();
            Self {
                s: Services::new(),
                handles,
                root,
                space,
            }
        }
        fn send(&mut self, channel: u32, command: Command, n: usize) -> Result<Response> {
            let mut raw = [0; 256];
            command.write(&mut raw, TLS).unwrap();
            let reply = self
                .s
                .route(&mut self.handles, &mut self.space, channel, TLS, &raw, 0)?;
            Response::decode(&reply, TLS, false, n).map_err(|_| Error::Ipc)
        }
        fn open(&mut self, name: &[u8]) -> u32 {
            let mut data = vec![0; 8];
            data[..name.len()].copy_from_slice(name);
            let reply = self
                .send(
                    self.root,
                    Command {
                        command_id: 1,
                        data,
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
            reply.handles().unwrap().moved[0]
        }
        fn power(&mut self, channel: u32, cmd: u32, values: &[u32], n: usize) -> Response {
            self.send(
                channel,
                Command {
                    command_id: cmd,
                    data: values.iter().copied().flat_map(u32::to_le_bytes).collect(),
                    ..Default::default()
                },
                n,
            )
            .unwrap()
        }
    }
    #[test]
    fn docked_power_settings_are_shared_by_sessions_and_private_to_the_guest() {
        let mut f = Fixture::new();
        let m = f.open(b"apm");
        let m2 = f.open(b"apm:am");
        let s = f.power(m, 0, &[], 0).handles().unwrap().moved[0];
        let second = f.power(m2, 0, &[], 0).handles().unwrap().moved[0];
        assert_eq!(f.power(m, 1, &[], 4).data, 1u32.to_le_bytes());
        assert_eq!(f.power(m, 6, &[], 1).data, [0]);
        for i in 0..=1 {
            assert_eq!(f.power(s, 1, &[i], 4).data, (0x20003 + i).to_le_bytes());
        }
        assert_eq!(f.power(s, 0, &[1, 0x30000], 0).result, 0);
        assert_eq!(f.power(second, 1, &[1], 4).data, 0x30000u32.to_le_bytes());
        assert_eq!(f.power(second, 1, &[0], 4).data, 0x20003u32.to_le_bytes());
        assert_eq!(f.power(second, 0, &[2, 0x40000], 0).result, 660);
        let bad = f.power(second, 1, &[u32::MAX], 4);
        assert_eq!(bad.result, 660);
        // The guest's ParseResponse returns at the error code. The
        // service supplies a zero placeholder, but the caller sees no data.
        assert!(bad.data.is_empty() && bad.objects.is_empty());
        assert_eq!(f.power(s, 1, &[1], 4).data, 0x30000u32.to_le_bytes());
        assert!(
            f.send(
                s,
                Command {
                    data: vec![1; 4],
                    ..Default::default()
                },
                0
            )
            .is_err()
        );
        assert_eq!(
            f.send(
                s,
                Command {
                    command_id: 2,
                    data: vec![1],
                    ..Default::default()
                },
                0
            )
            .unwrap()
            .result,
            0
        );
        assert_eq!(f.power(m2, 6, &[], 1).data, [1]);
        let mut fresh = Fixture::new();
        let mgr = fresh.open(b"apm");
        assert_eq!(fresh.power(mgr, 6, &[], 1).data, [0]);
    }

    #[test]
    fn diagnostic_input_is_readable_bounded_and_left_in_the_guest() {
        let mut f = Fixture::new();
        let root = f.open(b"lm");
        assert!(f.send(root, Command::default(), 0).is_err());
        let reply = f
            .send(
                root,
                Command {
                    descriptors: Descriptors {
                        handles: Some(Wire {
                            pid: Some(crate::PROCESS_ID),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let logger = reply.handles().unwrap().moved[0];
        assert_eq!(f.power(logger, 1, &[3], 0).result, 0);
        assert_eq!(f.s.management.destination, 3);
        let mut data = [0; 36];
        data[20..24].copy_from_slice(&12u32.to_le_bytes());
        data[24..].copy_from_slice(b"example text");
        f.space.write(PAGE, &data).unwrap();
        for (pointer, buffer, ok) in [
            (PAGE, 0, true),
            (0, PAGE, true),
            (PAGE, PAGE, false),
            (PAGE * 2 - 35, 0, false),
            (0, 0, false),
        ] {
            let message = Command {
                descriptors: Descriptors {
                    statics: vec![StaticDescriptor {
                        address: pointer,
                        size: if pointer == 0 { 0 } else { 36 },
                        index: 0,
                    }],
                    send: vec![BufferDescriptor {
                        address: buffer,
                        size: if buffer == 0 { 0 } else { 36 },
                        mode: Default::default(),
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            let reply = f.send(logger, message, 0);
            if ok {
                let reply = reply.unwrap();
                assert_eq!(reply.result, 0);
                assert!(reply.data.is_empty() && reply.handles().is_none());
            } else {
                assert!(reply.is_err());
            }
            assert_eq!(f.space.bytes::<36>(PAGE).unwrap(), data);
        }
        assert!(f.s.close(&mut f.handles, logger));
        assert!(f.send(logger, Command::default(), 0).is_err());
    }
}
