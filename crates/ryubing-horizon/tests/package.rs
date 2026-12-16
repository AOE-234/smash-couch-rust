//! End-to-end, entirely in memory. The miniature executable, requests, stack
//! and data are our own. No guest keys, binary assets or hardware are used.
use ryubing_horizon::{Process, Run};
use ryubing_ipc::{BufferDescriptor, Command, Descriptors, Handles, MessageType, write_tipc};
use ryubing_loader::{ArchiveSet, Partition, ProcessImage};
use sha2::{Digest, Sha256};
use std::io::Cursor;

const TITLE: u64 = 0x0100_0000_0000_5000;
const DATA: u64 = 0x0850_1000;
const VALUE: &[u8; 8] = b"Bluebell";
const EMPTY: &[u8; 8] = b"--------";

// This program uses the service manager, file system and read-only storage.
// There are no host-assisted register changes between startup and exit.
// Assembled with clang for arm64. x20 points at the writable data page.
const PROGRAM: [u32; 24] = [
    0x1000_02e1,
    0xd400_03e1, // adr x1, port / svc ConnectToNamedPort
    0x2a01_03e2,
    0x1000_7fb4, // mov w2,w1 / adr x20, data
    0xd280_2001,
    0xaa14_03e0,
    0xd400_0441, // GetService("fsp-srv")
    0xb940_0e93, // ldr w19,[x20,#12]    file system handle
    0x2a13_03e2,
    0xd280_2001,
    0x9104_0280,
    0xd400_0441, // SetCurrentProcess
    0x2a13_03e2,
    0xd280_2001,
    0x9108_0280,
    0xd400_0441, // OpenDataStorageByCurrentProcess
    0xb942_0e82, // ldr w2,[x20,#524]    storage handle
    0xd280_2001,
    0x910c_0280,
    0xd400_0441, // Read(510,8)
    0xb943_1a95,
    0xf942_0296, // ldr w21,[x20,#792] / ldr x22,[x20,#1024]
    0xd400_00e1,
    0x003a_6d73, // svc ExitProcess / port: .asciz "sm:"
];

fn word(out: &mut [u8], i: usize, n: u32) {
    out[i..i + 4].copy_from_slice(&n.to_le_bytes());
}
fn long(out: &mut [u8], i: usize, n: u64) {
    out[i..i + 8].copy_from_slice(&n.to_le_bytes());
}
fn hash(src: &[u8]) -> [u8; 32] {
    Sha256::digest(src).into()
}

fn executable() -> Vec<u8> {
    let mut state = [0; 1032];
    write_tipc(&mut state[..256], DATA, MessageType(17), None, b"fsp-srv\0").unwrap();
    Command {
        command_id: 1,
        data: vec![0; 8],
        descriptors: Descriptors {
            handles: Some(Handles {
                pid: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
    .write(&mut state[256..512], DATA + 256)
    .unwrap();
    Command {
        command_id: 200,
        ..Default::default()
    }
    .write(&mut state[512..768], DATA + 512)
    .unwrap();
    Command {
        data: [510u64.to_le_bytes(), 8u64.to_le_bytes()].concat(),
        descriptors: Descriptors {
            receive: vec![BufferDescriptor {
                address: DATA + 1024,
                size: 8,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    }
    .write(&mut state[768..1024], DATA + 768)
    .unwrap();
    state[1024..].copy_from_slice(EMPTY);

    let mut code = vec![0; 256];
    code[..4].copy_from_slice(b"NSO0");
    let n = (PROGRAM.len() * 4) as u32;
    for (at, value) in [
        (0x10, 256),
        (0x18, n),
        (0x24, 4096),
        (0x30, 256 + n),
        (0x34, 4096),
        (0x38, state.len() as u32),
    ] {
        word(&mut code, at, value);
    }
    code.extend(PROGRAM.into_iter().flat_map(u32::to_le_bytes));
    code.extend(state);
    code
}

fn metadata() -> [u8; 832] {
    let mut doc = [0; 832];
    doc[..4].copy_from_slice(b"META");
    doc[12] = 1;
    doc[14] = 44;
    doc[0x20..0x28].copy_from_slice(VALUE);
    for (at, value) in [
        (0x1c, 4096),
        (0x70, 128),
        (0x74, 64),
        (0x78, 192),
        (0x7c, 640),
    ] {
        word(&mut doc, at, value);
    }
    doc[0x80..0x84].copy_from_slice(b"ACI0");
    doc[0x2c0..0x2c4].copy_from_slice(b"ACID");
    for at in [0x90, 0x2d0, 0x2d8] {
        long(&mut doc, at, TITLE);
    }
    doc
}

fn pfs(files: &[(&str, &[u8])]) -> Vec<u8> {
    let names: Vec<_> = files
        .iter()
        .flat_map(|(name, _)| name.bytes().chain([0]))
        .collect();
    let mut out = Vec::from(b"PFS0".as_slice());
    for n in [files.len(), names.len(), 0] {
        out.extend((n as u32).to_le_bytes());
    }
    let (mut offset, mut label) = (0u64, 0u32);
    for &(name, data) in files {
        out.extend(offset.to_le_bytes());
        out.extend((data.len() as u64).to_le_bytes());
        out.extend(label.to_le_bytes());
        out.extend([0; 4]);
        offset += data.len() as u64;
        label += name.len() as u32 + 1;
    }
    out.extend(names);
    for &(_, data) in files {
        out.extend(data);
    }
    out
}

// The file spans two data blocks. Hashes include the zero-filled tail.
// Both the loader and the emulated file service must respect these checks.
fn archive() -> Vec<u8> {
    let dir = pfs(&[("main", &executable()), ("main.npdm", &metadata())]);
    assert!(dir.len() <= 0xc00);
    let mut out = vec![0; 0x2000];
    out[0x200..0x204].copy_from_slice(b"NCA3");
    long(&mut out, 0x208, 0x2000);
    long(&mut out, 0x210, TITLE);
    for (at, n) in [
        (0x240, 6),
        (0x244, 13),
        (0x250, 13),
        (0x254, 16),
        (0x428, 512),
        (0x42c, 2),
        (0x60c, 0x20000),
        (0x610, 32),
        (0x614, 3),
        (0x628, 9),
        (0x640, 9),
    ] {
        word(&mut out, at, n);
    }
    let table: Vec<u8> = dir.chunks(512).flat_map(hash).collect();
    out[0x402..0x405].copy_from_slice(&[1, 2, 1]);
    out[0x408..0x428].copy_from_slice(&hash(&table));
    for (at, n) in [
        (0x438, table.len() as u64),
        (0x440, 512),
        (0x448, dir.len() as u64),
        (0x620, 64),
        (0x630, 512),
        (0x638, 518),
    ] {
        long(&mut out, at, n);
    }
    out[0xc00..0xc00 + table.len()].copy_from_slice(&table);
    out[0xe00..0xe00 + dir.len()].copy_from_slice(&dir);
    out[0x602..0x605].copy_from_slice(&[0, 3, 1]);
    out[0x608..0x60c].copy_from_slice(b"IVFC");
    out[0x1dfe..0x1e06].copy_from_slice(VALUE);
    for (to, from) in [
        (0x1a00, 0x1c00),
        (0x1a20, 0x1e00),
        (0x6c8, 0x1a00),
        (0x280, 0x400),
        (0x2a0, 0x600),
    ] {
        let digest = hash(&out[from..from + 512]);
        out[to..to + 32].copy_from_slice(&digest);
    }
    out
}

fn start(bytes: &[u8]) -> Process {
    let mut stream = Cursor::new(pfs(&[("tiny.nca", bytes)]));
    let p = Partition::open(&mut stream).unwrap();
    let details = ArchiveSet::open(&mut stream, &p, &[])
        .unwrap()
        .inspect(&mut stream)
        .unwrap();
    assert_eq!(details.title_id, TITLE);
    assert_eq!(details.name, "Bluebell");
    let image = ProcessImage::game(stream, &[]).unwrap();
    let mut guest = Process::load(image).unwrap();
    assert_eq!(guest.title_id(), TITLE);
    assert_eq!(guest.memory.bytes::<8>(DATA + 1024).unwrap(), *EMPTY);
    assert_eq!(guest.run(16, 0).unwrap(), Run::Budget);
    assert_eq!(guest.memory.bytes::<8>(DATA + 1024).unwrap(), *EMPTY);
    assert_eq!(guest.run(7, 1).unwrap(), Run::Exited);
    guest
}

#[test]
fn a_guest_can_read_its_own_verified_data_across_a_block_boundary() {
    let guest = start(&archive());
    assert_eq!(guest.cpu(0).unwrap().x[21], 0);
    assert_eq!(guest.cpu(0).unwrap().x[22].to_le_bytes(), *VALUE);
}

#[test]
fn one_bad_block_does_not_expose_even_the_good_part_of_the_read() {
    let mut bytes = archive();
    bytes[0x1e01] ^= 1;
    let guest = start(&bytes);
    assert_eq!(guest.cpu(0).unwrap().x[21], (4011 << 9) | 2);
    assert_eq!(guest.cpu(0).unwrap().x[22].to_le_bytes(), *EMPTY);
}

#[test]
fn a_damaged_executable_never_enters_the_scheduler() {
    let mut bytes = archive();
    bytes[0xe00 + 80 + 256] ^= 1;
    let stream = Cursor::new(pfs(&[("tiny.nca", &bytes)]));
    assert!(ProcessImage::game(stream, &[]).is_err());
}

#[test]
fn npdm_system_resources_are_read_from_the_header_before_loading() {
    let mut doc = metadata();
    word(&mut doc, 0x14, 0x2000);
    let meta = ryubing_loader::ProcessMetadata::parse(&doc).unwrap();
    assert_eq!(meta.system_resource_size, 0x2000);
    assert_eq!(meta.stack_size, 4096);
    let mut image = ProcessImage::standalone(&executable()).unwrap();
    word(&mut doc, 0x14, 0x4000_0000);
    image.metadata = Some(ryubing_loader::ProcessMetadata::parse(&doc).unwrap());
    assert!(matches!(
        Process::load(image),
        Err(ryubing_horizon::Error::Resource)
    ));
}
