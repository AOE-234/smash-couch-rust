//! An original ARM64 program sets up a display using the real application,
//! video driver and producer interfaces. No Metal backend, window, game
//! files, pre-granted guest handles or host-written registers are involved.

use ryubing_horizon::display_sample;
use ryubing_horizon::{Process, Run};
use ryubing_ipc::Response;

const DATA: u64 = 0x0850_1000;
const HEAP: u64 = 0x40_0000_0000;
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
fn slot(i: usize) -> usize {
    256 * i
}

fn run(format: u64, interval: u32, second: bool) -> Process {
    let mut p = display_sample::prepare(format, interval, second).unwrap();
    let result = p.run(512, 0);
    assert!(
        matches!(result, Ok(Run::WaitingUntil(_))),
        "{result:?} at {:x?}",
        p.cpu(0).unwrap()
    );
    for (i, size) in [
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
        let address = DATA + slot(i) as u64;
        let bytes = p.memory.bytes::<256>(address).unwrap();
        let response = Response::decode(&bytes, address, false, size)
            .unwrap_or_else(|e| panic!("request {i}, {e:?}"));
        assert_eq!(response.result, 0, "request {i}");
        if matches!(i, 2..=5) {
            assert_eq!(response.data[size - 4..], [0; 4], "video request {i}");
        }
    }
    assert_eq!(
        p.memory.bytes::<4>(DATA + 0x2054).unwrap(),
        4u32.to_le_bytes()
    );
    assert_eq!(
        p.memory.bytes::<32>(HEAP + 0x1020).unwrap().as_slice(),
        words(&PIXELS)
    );
    p
}
const RGBA: u64 = 0x0000_0001_0053_2120;
#[test]
fn an_original_program_queues_a_frame_through_the_guest_display_services() {
    let mut guest = run(RGBA, 1, false);
    assert!(guest.picture().unwrap().is_none());
    guest.display_refresh();
    let frame = guest.picture().unwrap().unwrap();
    assert_eq!((frame.width, frame.height, frame.pitch), (4, 2, 16));
    assert!(!frame.bgra && !frame.flip_x && !frame.flip_y);
    assert_eq!(frame.pixels, words(&PIXELS));
    assert!(guest.picture().unwrap().is_none());
    assert_eq!(guest.run(64, 20).unwrap(), Run::Exited);
}

fn history(guest: &Process, request: usize) -> (u64, u64, u64, u32) {
    let at = DATA + 0x2800 + (request as u64 - 14) * 0x400 + 0x200;
    let n = |off| u64::from_le_bytes(guest.memory.bytes::<8>(at + off).unwrap());
    assert_eq!(n(16), 1 << 32); // success and one returned entry
    (
        n(24),
        n(32),
        n(40),
        u32::from_le_bytes(guest.memory.bytes::<4>(at + 48).unwrap()),
    )
}

#[test]
fn reused_slot_waits_for_the_new_interval_and_receipts_only_apply_once() {
    let mut guest = run(RGBA, 0, true);
    let first = guest.picture().unwrap().unwrap();
    assert_eq!(first.pixels, words(&PIXELS));
    // This time comes from the test. No hardware was involved.
    guest.record_presentation(first.ticket, 800);
    assert_eq!(guest.run(256, 20).unwrap(), Run::WaitingUntil(40));
    assert_eq!(history(&guest, 20), (1, 0, 800, 3));
    guest.record_presentation(first.ticket, 850);
    guest.display_refresh();
    assert!(guest.picture().unwrap().is_none());
    guest.display_refresh();
    let second = guest.picture().unwrap().unwrap();
    assert_ne!(second.ticket, first.ticket);
    let mut changed = PIXELS;
    changed[0] = PIXELS[1];
    assert_eq!(second.pixels, words(&changed));
    assert_eq!(first.pixels, words(&PIXELS));
    guest.record_presentation(first.ticket, 999);
    guest.record_presentation(second.ticket, 1700);
    guest.record_presentation(second.ticket, 1800);
    assert_eq!(guest.run(256, 40).unwrap(), Run::Exited);
    assert_eq!(history(&guest, 24), (2, 1041, 1700, 3));
}

#[test]
fn an_unknown_format_is_rejected_and_cannot_return_old_pixels() {
    let mut guest = run(0x0000_0001_0066_2120, 0, false);
    assert!(matches!(
        guest.picture(),
        Err(ryubing_horizon::Error::Graphics(
            ryubing_horizon::gpu::Error::Format
        ))
    ));
    assert!(guest.picture().unwrap().is_none());
    assert_eq!(guest.run(64, 20).unwrap(), Run::Exited);
}
