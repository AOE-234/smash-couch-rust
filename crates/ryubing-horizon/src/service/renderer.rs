//! AudioRendererManager and the fixed stereo output device.
//!
//! Volume preferences belong to an applet resource ID. The virtual device
//! names never become host device selectors or file paths.
mod session;
use super::*;
use audio::ResultCode;
use ryubing_audio_config as config;
use ryubing_ipc::{BufferMode, Descriptors};

const NAME: usize = 0x100;
const TV: usize = 2;
const USB: usize = 3;
const EXTERNAL: usize = 4;
const DEVICES: [&[u8]; 5] = [
    b"AudioStereoJackOutput",
    b"AudioBuiltInSpeakerOutput",
    b"AudioTvOutput",
    b"AudioUsbDeviceOutput",
    b"AudioExternalOutput",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Device {
    applet: u64,
    usb: bool,
}

#[derive(Default)]
pub(super) struct Renderer {
    session: Option<session::Session>,
    serial: u64,
    released: Option<(u64, u64)>,
    volumes: BTreeMap<u64, [f32; DEVICES.len()]>,
    // Ryubing exposes three separate events, neither pre-signaled nor
    // signaled by a volume change. This driver has one fixed output route.
    events: [Rc<Cell<bool>>; 3],
}

fn failure(code: ResultCode) -> Answer {
    Answer {
        code: code.raw(),
        ..Default::default()
    }
}

fn buffers(d: &Descriptors, inputs: usize, outputs: usize, auto: bool) -> bool {
    let c = d.receive_list.entries();
    let x = &d.statics;
    if d.send.len() != inputs
        || d.receive.len() != outputs
        || !d.exchange.is_empty()
        || d.send
            .iter()
            .chain(&d.receive)
            .any(|b| b.mode != BufferMode::Normal)
        || matches!(d.receive_list, ryubing_ipc::ReceiveList::ModeOne)
    {
        return false;
    }
    if !auto {
        return c.is_empty() && x.is_empty();
    }
    // Each AutoSelect entry has a pointer and a mapped descriptor. One
    // of them is disabled. Two nonempty descriptors would be ambiguous.
    x.len() == inputs
        && c.len() == outputs
        && x.iter()
            .zip(&d.send)
            .all(|(x, a)| (x.address == 0 && x.size == 0) || (a.address == 0 && a.size == 0))
        && c.iter()
            .zip(&d.receive)
            .all(|(c, b)| (c.address == 0 && c.size == 0) || (b.address == 0 && b.size == 0))
}

pub(super) fn descriptors(service: Service, cmd: u32, d: &Descriptors) -> bool {
    match (service, cmd) {
        (Service::AudioRenderer(_), 4 | 10) => buffers(d, 1, 2, cmd == 10),
        (Service::AudioDevice(_), 0 | 3 | 6 | 10 | 13 | 14) => {
            buffers(d, 0, 1, matches!(cmd, 6 | 10))
        }
        (Service::AudioDevice(_), 1 | 2 | 7 | 8) => buffers(d, 1, 0, matches!(cmd, 7 | 8)),
        _ => buffers(d, 0, 0, false),
    }
}

impl Renderer {
    pub(super) fn manage(&mut self, call: &Call<'_>) -> Result<Answer> {
        Ok(match call.cmd {
            1 => {
                let bytes = call.fixed::<{ config::CONFIG_SIZE }>()?;
                match config::Config::parse(&bytes).and_then(|p| p.work_buffer_size()) {
                    Ok(size) => Answer::value(size.to_le_bytes()),
                    Err(
                        config::Error::UnsupportedRevision(_)
                        | config::Error::InvalidRevisionMagic(_),
                    ) => failure(ResultCode::OperationFailed),
                    Err(_) => failure(ResultCode::InvalidUpdateInfo),
                }
            }
            2 | 4 => {
                let (applet, usb) = if call.cmd == 2 {
                    (u64::from_le_bytes(call.fixed()?), false)
                } else {
                    let raw = call.fixed::<16>()?;
                    let rev = call.scalar()?;
                    let number = config::revision_number(rev);
                    if config::revision_magic(number as u32) != Some(rev) {
                        return Ok(failure(ResultCode::OperationFailed));
                    }
                    (
                        u64::from_le_bytes(raw[8..].try_into().map_err(|_| Error::Ipc)?),
                        number >= 4,
                    )
                };
                Answer::child(Service::AudioDevice(Device { applet, usb }))
            }
            _ => failure(ResultCode::UnsupportedOperation),
        })
    }

    pub(super) fn device(&mut self, device: Device, call: &mut Call<'_>) -> Result<Answer> {
        let cmd = call.cmd;
        Ok(match cmd {
            0 | 6 | 14 => {
                let n = call.capacity(0, DEVICES.len() * NAME)? / NAME;
                let mut block = [0u8; NAME * DEVICES.len()];
                let mut written = 0;
                for (index, &name) in DEVICES.iter().enumerate() {
                    if written == n {
                        break;
                    }
                    if !device.usb && index == USB {
                        continue;
                    }
                    let name = if cmd == 14 && matches!(index, 0 | USB | EXTERNAL) {
                        DEVICES[EXTERNAL]
                    } else {
                        name
                    };
                    let start = written * NAME;
                    block[start..start + name.len()].copy_from_slice(name);
                    written += 1;
                }
                call.put(0, &block[..written * NAME])?;
                Answer::value((written as u32).to_le_bytes())
            }
            1 | 2 | 7 | 8 => {
                let Some(raw) = call.input(0, NAME)?.filter(|b| b.len() == NAME) else {
                    return Ok(failure(ResultCode::InvalidUpdateInfo));
                };
                let name = raw.split(|&v| v == 0).next().unwrap_or_default();
                let index = DEVICES.iter().position(|&d| d == name);
                if matches!(cmd, 1 | 7) {
                    let volume = f32::from_bits(call.scalar()?);
                    if !volume.is_finite() {
                        return Ok(failure(ResultCode::InvalidUpdateInfo));
                    }
                    if let Some(index) = index {
                        let index = if index == USB && !device.usb {
                            0
                        } else {
                            index
                        };
                        if self.volumes.len() >= 16 && !self.volumes.contains_key(&device.applet) {
                            return Ok(failure(ResultCode::OperationFailed));
                        }
                        self.volumes.entry(device.applet).or_default()[index] = volume;
                    }
                    Answer::default()
                } else {
                    let volume = index
                        .filter(|&idx| idx != USB || device.usb)
                        .and_then(|idx| self.volumes.get(&device.applet).map(|v| v[idx]))
                        .unwrap_or(0.);
                    Answer::value(volume.to_le_bytes())
                }
            }
            3 | 10 | 13 => {
                if call.capacity(0, NAME)? == NAME {
                    let mut name = [0; NAME];
                    name[..DEVICES[TV].len()].copy_from_slice(DEVICES[TV]);
                    call.put(0, &name)?;
                }
                Answer::default()
            }
            4 | 11 | 12 => {
                let index = match cmd {
                    4 => 0,
                    11 => 1,
                    _ => 2,
                };
                Answer::signal(Signal::Local(self.events[index].clone()))
            }
            5 => Answer::value(2_i32.to_le_bytes()),
            _ => failure(ResultCode::UnsupportedOperation),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State};
    use ryubing_ipc::{
        BufferDescriptor as B, Command, Descriptors, ReceiveEntry, ReceiveList, Response,
    };

    struct Client {
        s: Services,
        ids: Handles<Object>,
        mem: AddressSpace,
        manager: u32,
    }
    impl Client {
        fn new() -> Self {
            let mut s = Services::new();
            let mut ids = Handles::new(32).unwrap();
            let mut mem = AddressSpace::new();
            mem.map(PAGE, PAGE * 2, State::Heap, Permissions::ReadWrite)
                .unwrap();
            let root = ids.insert(Object::Channel(Service::Manager)).unwrap();
            let mut input = [0; 256];
            Command {
                command_id: 1,
                data: b"audren:u".to_vec(),
                ..Default::default()
            }
            .write(&mut input, 0)
            .unwrap();
            let reply = s.route(&mut ids, &mut mem, root, 0, &input, 0).unwrap();
            let r = Response::decode(&reply, 0, false, 0).unwrap();
            let manager = r.descriptors.handles.unwrap().moved[0];
            assert!(matches!(
                ids.get(manager),
                Some(Object::Channel(Service::RendererManager))
            ));
            Self {
                s,
                ids,
                mem,
                manager,
            }
        }
        fn call(&mut self, target: u32, cmd: Command, n: usize) -> Result<Response> {
            let mut input = [0; 256];
            cmd.write(&mut input, 0).unwrap();
            let reply = self
                .s
                .route(&mut self.ids, &mut self.mem, target, 0, &input, 0)?;
            Response::decode(&reply, 0, false, n).map_err(|_| Error::Ipc)
        }
        fn device(&mut self, applet: u64, rev: Option<u32>) -> u32 {
            let mut data = Vec::new();
            if let Some(v) = rev {
                data.extend_from_slice(&config::revision_magic(v).unwrap().to_le_bytes());
                data.extend_from_slice(&[0; 4]);
            }
            data.extend_from_slice(&applet.to_le_bytes());
            let reply = self
                .call(
                    self.manager,
                    Command {
                        command_id: if rev.is_some() { 4 } else { 2 },
                        data,
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
            assert_eq!(reply.result, 0);
            reply.descriptors.handles.unwrap().moved[0]
        }
        fn volume(&mut self, device: u32, name: &[u8], number: Option<f32>) -> Response {
            let mut input = [0; NAME];
            input[..name.len()].copy_from_slice(name);
            self.mem.write(PAGE, &input).unwrap();
            self.call(
                device,
                Command {
                    command_id: if number.is_some() { 1 } else { 2 },
                    data: number.map_or(vec![], |v| v.to_le_bytes().to_vec()),
                    descriptors: Descriptors {
                        send: vec![B {
                            address: PAGE,
                            size: NAME as u64,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                if number.is_some() { 0 } else { 4 },
            )
            .unwrap()
        }
    }

    fn word(r: Response) -> u32 {
        assert_eq!(r.result, 0);
        u32::from_le_bytes(r.data.try_into().unwrap())
    }
    const WORK: u64 = 0x10_0000;
    const LENGTH: u64 = 0x10_000;
    const SOUND: u64 = 4 * PAGE;
    const STEP: u64 = crate::COUNTER_HZ / 200;
    fn command(id: u32) -> Command {
        Command {
            command_id: id,
            ..Default::default()
        }
    }

    impl Client {
        fn transfer(&mut self) -> u32 {
            self.mem
                .map(WORK, LENGTH, State::Heap, Permissions::None)
                .unwrap();
            self.mem
                .map(SOUND, PAGE, State::Heap, Permissions::ReadWrite)
                .unwrap();
            self.ids
                .insert(Object::Transfer {
                    start: WORK,
                    size: LENGTH,
                })
                .unwrap()
        }
        fn open(&mut self, transfer: u32, provided: u64) -> Result<Response> {
            let words = [
                48_000,
                240,
                2,
                0,
                1,
                1,
                0,
                0,
                0,
                0,
                0,
                0,
                0x3656_4552,
                0_u32,
            ];
            let mut data: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            data.extend_from_slice(&provided.to_le_bytes());
            data.extend_from_slice(&11_u64.to_le_bytes());
            self.call(
                self.manager,
                Command {
                    data,
                    descriptors: Descriptors {
                        handles: Some(Wire {
                            pid: Some(1),
                            copy: vec![transfer, CURRENT_PROCESS],
                            moved: vec![],
                        }),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                0,
            )
        }
        fn open_ok(&mut self, transfer: u32) -> u32 {
            let r = self.open(transfer, LENGTH).unwrap();
            assert_eq!(r.result, 0);
            r.descriptors.handles.unwrap().moved[0]
        }
        fn update(&mut self, handle: u32, auto: bool, capacity: u64) -> Result<Response> {
            let mut d = Descriptors {
                send: vec![B {
                    address: PAGE,
                    size: PAGE,
                    ..Default::default()
                }],
                receive: vec![
                    B {
                        address: 2 * PAGE,
                        size: capacity,
                        ..Default::default()
                    },
                    B::default(),
                ],
                ..Default::default()
            };
            let mut sizes = vec![];
            if auto {
                d.statics = vec![Default::default()];
                d.receive_list = ReceiveList::Explicit(vec![ReceiveEntry::default(); 2]);
                sizes = vec![0, 0];
            }
            self.call(
                handle,
                Command {
                    command_id: if auto { 10 } else { 4 },
                    descriptors: d,
                    out_pointer_sizes: sizes,
                    ..Default::default()
                },
                0,
            )
        }
        fn tone(&mut self, sample: i16) {
            // One REV6 voice, 480 interleaved stereo outputs, two 240-frame periods.
            let mut frame = [0; 0xd30];
            for (offset, value) in [
                (0, 0x3656_4552),
                (4, 16),
                (8, 128),
                (12, 0x170),
                (16, 0x70),
                (24, 0x930),
                (28, 0x140),
                (32, 16),
                (60, 0xd30),
                (64, 0x3656_4552),
                (80, SOUND as u32),
                (88, 4096),
                (96, 4),
                (0xd4, 1_f32.to_bits()),
                (0xd8, 0.25_f32.to_bits()),
                (0x14c, 48_000),
                (0x158, 1),
                (0x15c, 1_f32.to_bits()),
                (0x160, 1_f32.to_bits()),
                (0x17c, 1),
                (0x19c, u32::MAX),
                (0x1a0, SOUND as u32),
                (0x1a8, 960),
                (0x1b4, 480),
                (0x2b0, 1_f32.to_bits()),
                (0x2b4, 48_000),
                (0x2b8, 2),
                (0xbd4, 0x7fff_ffff),
                (0xbd8, u32::MAX),
                (0xd00, 2),
            ] {
                frame[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            for index in [
                0x134, 0x148, 0x149, 0x1f2, 0x22a, 0x262, 0x2bc, 0xbe0, 0xbe1, 0xd05,
            ] {
                frame[index] = 1;
            }
            frame[0x14b] = 2;
            frame[0x29c] = 2;
            self.mem
                .write(SOUND, &sample.to_le_bytes().repeat(480))
                .unwrap();
            self.mem.write(PAGE, &frame).unwrap();
            self.mem.write(2 * PAGE, &[0xa5; 0x200]).unwrap();
        }
    }

    #[test]
    fn renderer_takes_a_real_transfer_only_after_validating_the_work_size() {
        let mut c = Client::new();
        let transfer = c.transfer();
        assert_eq!(
            c.open(c.manager, LENGTH).unwrap().result,
            ResultCode::InvalidAddressInfo.raw()
        );
        for size in [1, LENGTH * 2] {
            assert_eq!(
                c.open(transfer, size).unwrap().result,
                ResultCode::WorkBufferTooSmall.raw()
            );
            assert!(!c.s.audio_pins(WORK, LENGTH));
        }
        let r = c.open_ok(transfer);
        assert!(c.s.audio_pins(WORK, 1));
        assert_eq!(word(c.call(r, command(0), 4).unwrap()), 48_000);
        assert_eq!(word(c.call(r, command(1), 4).unwrap()), 240);
        assert_eq!(word(c.call(r, command(2), 4).unwrap()), 2);
        assert_eq!(word(c.call(r, command(3), 4).unwrap()), 1);
        assert_ne!(c.open(transfer, LENGTH).unwrap().result, 0);
        assert!(c.s.close(&mut c.ids, transfer));
        let duplicate = c.ids.insert(c.ids.get(r).unwrap().clone()).unwrap();
        assert!(c.s.close(&mut c.ids, r));
        assert!(c.s.audio_pins(WORK, LENGTH));
        assert!(c.mem.check(WORK, 1, Permissions::Read).is_err());
        assert!(c.s.close(&mut c.ids, duplicate));
        c.s.release_audio(&c.ids, &mut c.mem).unwrap();
        assert!(!c.s.audio_pins(WORK, LENGTH));
        c.mem.check(WORK, 1, Permissions::ReadWrite).unwrap();
    }
    #[test]
    fn guest_audio_advances_on_the_clock_and_reports_real_playback_status() {
        let mut c = Client::new();
        let transfer = c.transfer();
        let r = c.open_ok(transfer);
        let event = c
            .call(r, command(7), 0)
            .unwrap()
            .descriptors
            .handles
            .unwrap()
            .copy[0];
        let Object::Signal(event) = c.ids.get(event).unwrap().clone() else {
            panic!()
        };
        c.tone(4800);
        assert_ne!(c.update(r, false, 1).unwrap().result, 0);
        assert_eq!(c.mem.bytes::<4>(PAGE * 2).unwrap(), [0xa5; 4]);
        assert_eq!(c.update(r, true, PAGE).unwrap().result, 0);
        assert_eq!(
            c.mem.bytes::<4>(PAGE * 2 + 64).unwrap(),
            5_u32.to_le_bytes()
        );
        assert_eq!(c.mem.bytes::<1>(PAGE * 2 + 0x180).unwrap(), [0xa5]);
        c.call(r, command(5), 0).unwrap();
        let stream = c.s.renderer.stream().unwrap();
        assert_eq!(word(c.call(r, command(3), 4).unwrap()), 0);
        assert!(!c.s.render_audio(STEP - 1).unwrap());
        assert!(!c.s.signaled(&event));
        assert!(c.s.render_audio(STEP).unwrap());
        assert!(c.s.signaled(&event));
        c.s.clear(&event);
        assert!(!c.s.render_audio(STEP).unwrap());
        assert!(!c.s.signaled(&event));
        let mut buf = [0_i16; 480];
        assert_eq!(c.s.renderer.mix(&mut buf), 240);
        assert_eq!(&buf[..2], &[0, 0]);
        assert!(c.s.render_audio(STEP * 2).unwrap());
        let mut buf = [0_i16; 480];
        buf[0] = 30_000;
        assert_eq!(c.s.renderer.mix(&mut buf), 240);
        assert_eq!(&buf[..4], &[i16::MAX, 1200, 4800, 1200]);
        c.mem.write(PAGE + 0x148, &[0]).unwrap();
        c.mem.write(PAGE + 0x1ba, &[1]).unwrap();
        c.mem.write(PAGE + 96, &5_u32.to_le_bytes()).unwrap();
        assert_eq!(c.update(r, false, PAGE).unwrap().result, 0);
        assert_eq!(
            c.mem.bytes::<8>(PAGE * 2 + 128).unwrap(),
            480_u64.to_le_bytes()
        );
        assert_eq!(
            c.mem.bytes::<4>(PAGE * 2 + 136).unwrap(),
            1_u32.to_le_bytes()
        );
        assert!(c.s.render_audio(STEP * 5000).unwrap());
        let mut all = [0; 480 * 8];
        assert_eq!(c.s.renderer.mix(&mut all), 480);
        c.call(r, command(6), 0).unwrap();
        assert!(c.s.renderer.stream().is_none());
        assert!(!c.s.signaled(&event));
        c.call(r, command(5), 0).unwrap();
        assert_ne!(Some(stream), c.s.renderer.stream());
    }

    #[test]
    fn timing_settings_and_invalid_parameters_are_separate_from_playback() {
        let mut c = Client::new();
        let transfer = c.transfer();
        let r = c.open_ok(transfer);
        let value = |id, n: u32| Command {
            command_id: id,
            data: n.to_le_bytes().to_vec(),
            ..Default::default()
        };
        assert_eq!(word(c.call(r, command(9), 4).unwrap()), 100);
        assert_eq!(c.call(r, value(8, 72), 0).unwrap().result, 0);
        assert_ne!(c.call(r, value(8, 101), 0).unwrap().result, 0);
        assert_eq!(word(c.call(r, command(9), 4).unwrap()), 72);
        assert_eq!(c.call(r, value(12, 4_f32.to_bits()), 0).unwrap().result, 0);
        assert_ne!(
            c.call(r, value(12, f32::NAN.to_bits()), 0).unwrap().result,
            0
        );
        assert_eq!(word(c.call(r, command(13), 4).unwrap()), 2_f32.to_bits());
        assert_eq!(
            c.call(r, command(11), 0).unwrap().result,
            ResultCode::UnsupportedOperation.raw()
        );
    }
    #[test]
    fn an_adpcm_request_reaches_stereo_and_is_returned_once() {
        let mut c = Client::new();
        let transfer = c.transfer();
        let r = c.open_ok(transfer);
        c.tone(0);
        c.mem.write(PAGE + 0x14b, &[6]).unwrap();
        for (offset, value) in [
            (0x188, SOUND + 1024),
            (0x190, 32),
            (0x1a8, 275),
            (0x1c0, SOUND + 1152),
            (0x1c8, 6),
        ] {
            c.mem.write(PAGE + offset, &value.to_le_bytes()).unwrap();
        }
        let mut data = [0x4e; 275];
        for frame in data.chunks_mut(8) {
            frame[0] = 9;
        }
        c.mem.write(SOUND, &data).unwrap();
        assert_eq!(c.update(r, true, PAGE).unwrap().result, 0);
        assert_eq!(c.call(r, command(5), 0).unwrap().result, 0);
        // An accepted update owns the entire sound, including coefficients.
        c.mem.write(SOUND, &[255; 1200]).unwrap();
        for n in [1, 2] {
            assert!(c.s.render_audio(STEP * n).unwrap());
            let mut samples = [0; 480];
            assert_eq!(c.s.renderer.mix(&mut samples), 240);
            if n == 2 {
                for pair in samples.as_chunks::<4>().0 {
                    assert_eq!(*pair, [2048, 512, -1024, -256]);
                }
            }
        }
        c.mem.write(PAGE + 0x148, &[0]).unwrap();
        c.mem.write(PAGE + 0x1ba, &[1]).unwrap();
        c.mem.write(PAGE + 96, &5_u32.to_le_bytes()).unwrap();
        assert_eq!(c.update(r, false, PAGE).unwrap().result, 0);
        let base = PAGE * 2 + 128;
        assert_eq!(c.mem.bytes::<8>(base).unwrap(), 480u64.to_le_bytes());
        assert_eq!(c.mem.bytes::<4>(base + 8).unwrap(), 1u32.to_le_bytes());
    }

    #[test]
    fn guest_sleep_does_not_suspend_the_audio_clock_or_replay_after_stop() {
        let mut c = Client::new();
        let transfer = c.transfer();
        let r = c.open_ok(transfer);
        c.tone(3200);
        assert_eq!(c.update(r, false, PAGE).unwrap().result, 0);
        assert_eq!(c.call(r, command(5), 0).unwrap().result, 0);
        let mut p = crate::scheduling::load(&[0xd503201f]);
        p.services = c.s;
        p.threads[0].life = crate::Life::Sleep(10 * STEP);
        assert!(matches!(
            p.run(1, 0).unwrap(),
            crate::Run::WaitingUntil(STEP)
        ));
        assert!(matches!(p.run(1,STEP).unwrap(),crate::Run::WaitingUntil(t) if t==2*STEP));
        assert!(p.sound_active());
        let mut pcm = [0; 480];
        assert_eq!(p.audio_samples(&mut pcm).unwrap(), 240);
        assert!(pcm.iter().any(|&v| v != 0));
        p.run(1, 2 * STEP).unwrap();
        c.s = p.services;
        assert_eq!(c.call(r, command(6), 0).unwrap().result, 0);
        p.services = c.s;
        assert!(!p.sound_active());
        assert_eq!(p.audio_samples(&mut pcm).unwrap(), 0);
        assert_eq!(pcm, [0; 480]);
        assert!(matches!(p.run(1,3*STEP).unwrap(),crate::Run::WaitingUntil(t) if t==10*STEP));
    }

    fn configuration() -> Vec<u8> {
        [
            48_000,
            240,
            2,
            0,
            64,
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            config::PROCESS_REVISION,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
    }
    #[test]
    fn renderer_query_uses_the_original_work_size_and_rejects_bad_lengths() {
        let mut c = Client::new();
        let mut cmd = Command {
            command_id: 1,
            data: configuration(),
            ..Default::default()
        };
        let r = c.call(c.manager, cmd.clone(), 8).unwrap();
        assert_eq!(r.result, 0);
        assert_eq!(r.data, 102_400u64.to_le_bytes());
        cmd.data[48] = b'x';
        let r = c.call(c.manager, cmd.clone(), 0).unwrap();
        assert_eq!(r.result, ResultCode::OperationFailed.raw());
        cmd.data.truncate(48);
        assert!(c.call(c.manager, cmd, 0).is_err());
    }
    #[test]
    fn names_follow_revision_and_do_not_overwrite_the_callers_tail() {
        let mut c = Client::new();
        let legacy = c.device(0, None);
        let modern = c.device(0, Some(4));
        c.mem.write(PAGE, &[0xad; 6 * NAME]).unwrap();
        let mut cmd = Command {
            descriptors: Descriptors {
                receive: vec![B {
                    address: PAGE,
                    size: (6 * NAME) as u64,
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(word(c.call(legacy, cmd.clone(), 4).unwrap()), 4);
        assert_eq!(
            c.mem.bytes::<19>(PAGE + 3 * 256).unwrap(),
            *b"AudioExternalOutput"
        );
        assert_eq!(c.mem.bytes::<1>(PAGE + 4 * 256).unwrap(), [0xad]);
        cmd.command_id = 6;
        assert!(c.call(modern, cmd.clone(), 4).is_err());
        cmd.descriptors.receive_list = ReceiveList::Explicit(vec![ReceiveEntry {
            address: 0,
            size: 0,
        }]);
        cmd.out_pointer_sizes = vec![0];
        assert_eq!(word(c.call(modern, cmd.clone(), 4).unwrap()), 5);
        assert_eq!(
            c.mem.bytes::<20>(PAGE + 3 * 256).unwrap(),
            *b"AudioUsbDeviceOutput"
        );
        assert_eq!(c.mem.bytes::<1>(PAGE + 5 * 256).unwrap(), [0xad]);
        cmd.descriptors.receive_list = ReceiveList::Explicit(vec![ReceiveEntry {
            address: PAGE * 2,
            size: 256,
        }]);
        cmd.out_pointer_sizes = vec![256];
        assert!(c.call(modern, cmd.clone(), 4).is_err());
        cmd.descriptors.receive[0] = B::default();
        assert_eq!(word(c.call(modern, cmd, 4).unwrap()), 1);
        assert_eq!(
            c.mem.bytes::<21>(PAGE * 2).unwrap(),
            *b"AudioStereoJackOutput"
        );
    }
    #[test]
    fn preferences_belong_to_the_applet_and_old_usb_writes_target_the_jack() {
        let mut c = Client::new();
        let a = c.device(21, None);
        let b = c.device(21, Some(4));
        let other = c.device(42, Some(4));
        assert_eq!(c.volume(a, DEVICES[USB], Some(0.25)).result, 0);
        assert_eq!(word(c.volume(b, DEVICES[0], None)), 0.25_f32.to_bits());
        assert_eq!(word(c.volume(a, DEVICES[USB], None)), 0);
        assert_eq!(word(c.volume(other, DEVICES[0], None)), 0);
        assert_ne!(c.volume(b, DEVICES[0], Some(f32::NAN)).result, 0);
        assert_eq!(word(c.volume(b, DEVICES[0], None)), 0.25_f32.to_bits());
    }
    #[test]
    fn output_reports_two_channels_and_device_events_start_clear() {
        let mut c = Client::new();
        let device = c.device(1, None);
        assert_eq!(
            word(
                c.call(
                    device,
                    Command {
                        command_id: 5,
                        ..Default::default()
                    },
                    4
                )
                .unwrap()
            ),
            2
        );
        for cmd in [4, 11, 12] {
            let r = c
                .call(
                    device,
                    Command {
                        command_id: cmd,
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
            let event = r.descriptors.handles.unwrap().copy[0];
            let Some(Object::Signal(signal)) = c.ids.get(event) else {
                panic!()
            };
            assert!(!c.s.signaled(signal));
        }
    }
}
