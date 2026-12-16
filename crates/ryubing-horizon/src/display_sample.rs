//! An original ARM64 program sets up a display using the real application,
//! video driver and producer interfaces. No Metal backend, window, game
//! files, pre-granted guest handles or host-written registers are involved.

use crate::{Process, Run};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
use ryubing_ipc::{
    BufferDescriptor, Command, Descriptors, Handles, MessageType, Response, write_tipc,
};
use ryubing_loader::ProcessImage;

const DATA: u64 = 0x0850_1000;
const PROCESS: u32 = 0xffff_8001;
const PIXELS: [u32; 8] = [
    0xff00_00ff,
    0xff00_ff00,
    0xffff_0000,
    0xff00_0000,
    0xffff_ffff,
    0xff33_2211,
    0xff66_5544,
    0xff99_8877,
];

fn words(a: &[u32]) -> Vec<u8> {
    a.iter().copied().flat_map(u32::to_le_bytes).collect()
}
fn write32(data: &mut [u8], off: usize, x: u32) {
    data[off..off + 4].copy_from_slice(&x.to_le_bytes());
}
fn buffer(offset: usize, size: usize) -> BufferDescriptor {
    BufferDescriptor {
        address: DATA + offset as u64,
        size: size as u64,
        ..Default::default()
    }
}
fn identity(copy: Vec<u32>) -> Descriptors {
    Descriptors {
        handles: Some(Handles {
            pid: Some(0),
            copy,
            ..Default::default()
        }),
        ..Default::default()
    }
}
fn slot(i: usize) -> usize {
    256 * i
}
fn svc(n: u32) -> u32 {
    0xd400_0001 | (n << 5)
}
fn mov(rd: u32, rs: u32) -> u32 {
    0xaa00_03e0 | (rs << 16) | rd
}
fn load(rt: u32, offset: usize) -> u32 {
    debug_assert!(offset.is_multiple_of(4) && offset < 0x4000);
    0xb940_0000 | ((offset as u32 / 4) << 10) | (20 << 5) | rt
}
fn store(rt: u32, rn: u32, offset: usize) -> u32 {
    debug_assert!(offset.is_multiple_of(4) && offset < 0x4000);
    0xb900_0000 | ((offset as u32 / 4) << 10) | (rn << 5) | rt
}

struct Program {
    code: Vec<u32>,
    data: Vec<u8>,
}
impl Program {
    fn new() -> Self {
        let mut p = Self {
            code: vec![
                0xd2a0_0401,
                svc(1),
                mov(19, 1), // 2 MiB heap
                0xd282_0002,
                0xd280_0003,
                svc(0x15),
                mov(26, 1), // transfer the first page
                0xd282_0014,
                0xf2a1_0a14, // X20 = writable data at 0x08501000
                mov(1, 20),
                svc(0x1f),
                mov(25, 1), // connect to sm:
            ],
            data: vec![0; 0x6000],
        };
        p.data[..4].copy_from_slice(b"sm:\0");
        p
    }
    fn send(&mut self, i: usize, handle: u32, out: Option<u32>) {
        let address = slot(i) as u32;
        debug_assert!(address < 0x10000);
        self.code.extend([
            mov(2, handle),
            0xd280_2001, // input buffer size = 256
            0xd280_0000 | (address << 5),
            0x8b00_0280,
            svc(0x22), // x0 = x20 + address
        ]);
        if let Some(dest) = out {
            self.code.push(load(dest, slot(i) + 12));
        }
    }
    fn service(&mut self, i: usize, name: &[u8], reg: u32) -> Result<()> {
        let mut n = [0; 8];
        n[..name.len()].copy_from_slice(name);
        let at = slot(i);
        write_tipc(
            &mut self.data[at..at + 256],
            DATA + at as u64,
            MessageType(17),
            None,
            &n,
        )?;
        self.send(i, 25, Some(reg));
        Ok(())
    }
    fn request(
        &mut self,
        i: usize,
        reg: u32,
        id: u32,
        data: Vec<u8>,
        descriptors: Descriptors,
        out: Option<u32>,
    ) -> Result<()> {
        let at = slot(i);
        Command {
            command_id: id,
            data,
            descriptors,
            ..Default::default()
        }
        .write(&mut self.data[at..at + 256], DATA + at as u64)?;
        self.send(i, reg, out);
        Ok(())
    }
    fn store_data(&mut self, at: usize, bytes: &[u8]) -> BufferDescriptor {
        self.data[at..at + bytes.len()].copy_from_slice(bytes);
        buffer(at, bytes.len())
    }

    fn producer(&mut self, i: usize, op: u32, args: &[u8], cap: usize) -> Result<()> {
        let token = "android.gui.IGraphicBufferProducer";
        let mut payload = words(&[0, token.len() as u32]);
        payload.extend(token.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        payload.resize(payload.len().next_multiple_of(4), 0);
        payload.extend(args);
        let size = payload.len() as u32;
        let mut parcel = words(&[size, 16, 0, size + 16]);
        parcel.extend(payload);
        let offset = 0x2800 + (i - 14) * 0x400;
        let input = self.store_data(offset, &parcel);
        self.request(
            i,
            24,
            0,
            words(&[1, op, 0]),
            Descriptors {
                send: vec![input],
                receive: vec![buffer(offset + 0x200, cap)],
                ..Default::default()
            },
            None,
        )?;
        Ok(())
    }

    fn video(&mut self) -> Result<()> {
        self.service(1, b"nvdrv", 21)?;
        // The second copy handle is the returned transfer memory object.
        self.code.push(store(26, 20, slot(2) + 16));
        let desc = Descriptors {
            handles: Some(Handles {
                copy: vec![PROCESS, 0],
                ..Default::default()
            }),
            ..Default::default()
        };
        self.request(2, 21, 3, words(&[4096]), desc, None)?;
        let name = self.store_data(0x2000, b"/dev/nvmap\0");
        self.request(
            3,
            21,
            0,
            vec![],
            Descriptors {
                send: vec![name],
                ..Default::default()
            },
            None,
        )?;
        // First open returns descriptor 1. The new nvmap object is 4.
        let create = self.store_data(0x2040, &words(&[4096, 0]));
        self.request(
            4,
            21,
            1,
            words(&[1, 0xc008_0101]),
            Descriptors {
                send: vec![create],
                receive: vec![buffer(0x2050, 8)],
                ..Default::default()
            },
            None,
        )?;
        let alloc = self.store_data(0x2060, &words(&[4, 0, 0, 0x1000, 0, 0, 0x1000, 0x40]));
        self.request(
            5,
            21,
            1,
            words(&[1, 0xc020_0104]),
            Descriptors {
                send: vec![alloc],
                receive: vec![buffer(0x2080, 32)],
                ..Default::default()
            },
            None,
        )?;
        self.store_data(0x2100, &words(&PIXELS));
        self.code.push(0x9140_0669); // add x9,x19,#4096
        for i in 0..PIXELS.len() {
            self.code
                .extend([load(10, 0x2100 + i * 4), store(10, 9, 32 + i * 4)]);
        }
        Ok(())
    }
    fn display(&mut self) -> Result<()> {
        self.service(6, b"appletOE", 22)?;
        self.request(7, 22, 0, vec![0; 8], identity(vec![PROCESS]), Some(22))?;
        self.request(8, 22, 1, vec![], Descriptors::default(), Some(22))?;
        self.request(9, 22, 40, vec![], Descriptors::default(), None)?; // create managed layer
        self.service(10, b"vi:u", 23)?;
        self.request(11, 23, 0, vec![0; 4], Descriptors::default(), Some(23))?;
        self.request(12, 23, 1011, vec![], Descriptors::default(), None)?; // open Default
        let mut args = vec![0; 80];
        args[..7].copy_from_slice(b"Default");
        write32(&mut args, 64, 1);
        write32(&mut args, 72, 0x51);
        self.request(
            13,
            23,
            2020,
            args,
            Descriptors {
                receive: vec![buffer(0x2200, 60)],
                ..identity(vec![])
            },
            None,
        )?;
        self.request(14, 23, 100, vec![], Descriptors::default(), Some(24))?; // get binder
        self.producer(15, 10, &words(&[0, 1, 0]), 36)?; // connect
        Ok(())
    }

    fn frame(&mut self, format: u64, interval: u32) -> Result<()> {
        // A 4x2 image starts 32 bytes into the second heap page.
        let mut graphic = [0u8; 0x16c];
        for (at, n) in [
            (4, 4),
            (8, 2),
            (12, 4),
            (16, 1),
            (20, 0xff),
            (0x24, 0x51),
            (0x2c, 4),
            (0x40, 0xff),
            (0x4c, 4),
            (0x50, 0x40),
            (0x54, 1),
            (0x5c, 4),
            (0x60, 2),
            (0x6c, 1),
            (0x70, 16),
            (0x74, 4),
            (0x78, 32),
            (0x94, 32),
        ] {
            write32(&mut graphic, at, n);
        }
        graphic[0x64..0x6c].copy_from_slice(&format.to_le_bytes());
        let mut args = words(&[0, 1, 0x16c, 0]);
        args.extend(graphic);
        self.producer(16, 14, &args, 20)?; // set preallocated buffer
        self.producer(17, 3, &words(&[0, 4, 2, 1, 0]), 72)?; // dequeue
        self.producer(18, 1, &words(&[0]), 396)?; // request
        let mut input = vec![0; 0x54];
        write32(&mut input, 20, 4);
        write32(&mut input, 24, 2);
        write32(&mut input, 44, interval);
        let mut args = words(&[0, 0x54, 0]);
        args.extend(input);
        self.producer(19, 7, &args, 44)?;
        self.code.extend([0xd280_7d00, svc(0xb)]);
        Ok(())
    }

    fn another_frame(&mut self) -> Result<()> {
        // Frame one was captured. Read its guest-visible presentation
        // record, then reuse the same slot with a different first pixel.
        self.producer(20, 17, &words(&[1]), 52)?;
        self.producer(21, 3, &words(&[0, 4, 2, 1, 0]), 72)?;
        self.producer(22, 1, &words(&[0]), 396)?;
        self.code
            .extend([0x9140_0669, load(10, 0x2104), store(10, 9, 32)]);
        let mut input = vec![0; 0x54];
        write32(&mut input, 20, 4);
        write32(&mut input, 24, 2);
        write32(&mut input, 44, 2);
        let mut args = words(&[0, 0x54, 0]);
        args.extend(input);
        self.producer(23, 7, &args, 36)?;
        self.code.extend([0xd280_7d00, svc(0xb)]);
        self.producer(24, 17, &words(&[1]), 52)?;
        Ok(())
    }

    fn load(mut self) -> Result<Process> {
        self.code.push(svc(7));
        let code = words(&self.code);
        if code.len() >= 4096 {
            return Err("The sample does not fit in one code page.".into());
        }
        let mut image = vec![0; 256];
        image[..4].copy_from_slice(b"NSO0");
        for (at, n) in [
            (0x10, 256),
            (0x18, code.len()),
            (0x24, 4096),
            (0x30, 256 + code.len()),
            (0x34, 4096),
            (0x38, self.data.len()),
        ] {
            write32(&mut image, at, n as u32);
        }
        image.extend(code);
        image.extend(self.data);
        Ok(Process::load_at(
            ProcessImage::standalone(&image)?,
            1_700_000_000,
        )?)
    }
}

/// Assemble the same fixed guest for the player and the independent integration
/// checks, which also change the interval and try an unsupported pixel format.
/// The guest starts without a renderer, audio device, session or save store.
pub fn prepare(format: u64, interval: u32, second: bool) -> Result<Process> {
    let mut example = Program::new();
    example.video()?;
    example.display()?;
    example.frame(format, interval)?;
    if second {
        example.another_frame()?;
    }
    example.load()
}

const RGBA: u64 = 0x0000_0001_0053_2120;

/// Two 4 by 2 pictures use the same slot. Their pixels and emulated
/// presentation reports must remain independent even when a report is late.
/// All times here are invented and nothing is sent to the Mac screen.
pub fn check() -> Result<()> {
    exercise(prepare(RGBA, 0, true)?)
}

fn history(p: &Process, request: usize, expected: [u64; 3]) -> Result<()> {
    let at = DATA + 0x2800 + (request as u64 - 14) * 0x400 + 0x200;
    let reply = p.memory.bytes::<52>(at)?;
    let mut info = Vec::new();
    info.extend((1u64 << 32).to_le_bytes());
    info.extend(expected.into_iter().flat_map(u64::to_le_bytes));
    info.extend(3u32.to_le_bytes());
    if reply[16..] != info {
        return Err("The sample picture history was different.".into());
    }
    Ok(())
}

fn success(p: &Process, n: usize, size: usize) -> Result<()> {
    let address = DATA + slot(n) as u64;
    let bytes = p.memory.bytes::<256>(address)?;
    let reply = Response::decode(&bytes, address, false, size)?;
    if reply.result != 0
        || ((2..=5).contains(&n) && reply.data.get(size - 4..) != Some(&[0u8; 4][..]))
    {
        return Err("The player could not prepare the sample pictures.".into());
    }
    Ok(())
}

fn exercise(mut p: Process) -> Result<()> {
    if p.run(512, 0)? != Run::WaitingUntil(20) {
        return Err("The first sample picture did not finish.".into());
    }
    for (index, size) in [
        (2, 4),
        (3, 8),
        (4, 4),
        (5, 4),
        (7, 0),
        (8, 0),
        (9, 8),
        (11, 0),
        (12, 8),
        (13, 8),
        (14, 0),
        (15, 0),
        (16, 0),
        (17, 0),
        (18, 0),
        (19, 0),
    ] {
        success(&p, index, size)?;
    }
    let first = p
        .picture()?
        .ok_or("The first sample picture was missing.")?;
    if (first.width, first.height, first.pitch) != (4, 2, 16)
        || first.bgra
        || first.flip_x
        || first.flip_y
        || first.pixels != words(&PIXELS)
        || first.interval != 0
    {
        return Err("The first sample picture was different.".into());
    }
    p.record_presentation(first.ticket, 800);
    if p.run(256, 20)? != Run::WaitingUntil(40) {
        return Err("The second sample picture did not finish.".into());
    }
    for n in 20..=23 {
        success(&p, n, 0)?;
    }
    history(&p, 20, [1, 0, 800])?;
    p.record_presentation(first.ticket, 850);
    p.display_refresh();
    if p.picture()?.is_some() {
        return Err("A sample picture arrived too early.".into());
    }
    p.display_refresh();
    let second = p
        .picture()?
        .ok_or("The second sample picture was missing.")?;
    let mut changed = PIXELS;
    changed[0] = PIXELS[1];
    if (second.width, second.height, second.pitch) != (4, 2, 16)
        || second.interval != 2
        || second.ticket == first.ticket
        || second.pixels != words(&changed)
        || first.pixels != words(&PIXELS)
        || second.bgra
        || second.flip_x
        || second.flip_y
        || p.picture()?.is_some()
    {
        return Err("The second sample picture was different.".into());
    }
    p.record_presentation(first.ticket, 999);
    p.record_presentation(second.ticket, 1700);
    p.record_presentation(second.ticket, 1800);
    if p.run(256, 40)? != Run::Exited {
        return Err("The picture sample did not close normally.".into());
    }
    success(&p, 24, 0)?;
    history(&p, 24, [2, 1041, 1700])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_cpu::Memory;

    #[test]
    fn substituted_pixel_cannot_pass_the_built_in_check() {
        let mut p = prepare(RGBA, 0, true).unwrap();
        p.memory
            .write(DATA + 0x2104, &PIXELS[0].to_le_bytes())
            .unwrap();
        assert_eq!(
            exercise(p).unwrap_err().to_string(),
            "The first sample picture was different."
        );
    }
    #[test]
    fn a_missing_second_frame_fails_the_check() {
        assert_eq!(
            exercise(prepare(RGBA, 0, false).unwrap())
                .unwrap_err()
                .to_string(),
            "The second sample picture did not finish."
        );
    }
    #[test]
    fn completing_both_frames_and_their_history_passes() {
        check().unwrap();
    }
}
