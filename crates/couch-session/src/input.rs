//! SCINPUT2 uses the controller's capture time, including time asleep.
//! Arrival time never renews the lifetime of an old button press.

use crate::{
    Result, SessionError,
    files::{Dir, invalid},
    lock,
};
use rustix::{fs::FileType, process::geteuid};
use std::{
    collections::VecDeque,
    io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(crate) const PACKET_BYTES: usize = 40 + 8 * 32;
const MAX_NS: u128 = 150_000_000;
const QUEUE_DEPTH: usize = 8;

#[cfg(target_os = "macos")]
const TEMP: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
const TEMP: &str = "/tmp";

/// Darwin's continuous clock, in raw ticks on macOS. Capture once before
/// sampling the controllers and encode directly in the SCINPUT2 header.
#[cfg(target_os = "macos")]
pub fn capture_ticks() -> u64 {
    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
    }
    // SAFETY: The system's continuous clock takes no arguments.
    unsafe { mach_continuous_time() }
}

#[cfg(not(target_os = "macos"))]
pub fn capture_ticks() -> u64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    (time.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(time.tv_nsec as u64)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Clock {
    numer: u32,
    denom: u32,
}

impl Clock {
    pub fn new() -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn mach_timebase_info(scale: *mut Clock) -> i32;
            }
            let mut scale = Clock { numer: 0, denom: 0 };
            // SAFETY: Clock has the two uint32_t fields, in order, from
            // mach/mach_time.h. The pointer is valid for this entire call.
            if unsafe { mach_timebase_info(&mut scale) } != 0
                || scale.numer == 0
                || scale.denom == 0
            {
                return Err(invalid("The controller clock is unavailable."));
            }
            Ok(scale)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self { numer: 1, denom: 1 })
        }
    }

    fn fresh(self, capture: u64, now: u64) -> bool {
        capture > 0
            && now >= capture
            && u128::from(now - capture) * u128::from(self.numer) <= MAX_NS * u128::from(self.denom)
    }
}

pub(crate) fn secret() -> Result<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| SessionError::new("Could not secure the local connection."))?;
    Ok(bytes)
}

pub(crate) fn encode(bytes: [u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(bytes))
}

pub(crate) fn decode(hex: &str) -> Result<[u8; 16]> {
    if hex.len() == 32
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && let Ok(value) = u128::from_str_radix(hex, 16)
    {
        return Ok(value.to_be_bytes());
    }
    Err(SessionError::new(
        "The private connection details are invalid. Reopen Smash Couch.",
    ))
}

fn prefix() -> String {
    format!("scn-{}-", geteuid().as_raw())
}

pub(crate) fn socket_dir(path: &Path) -> io::Result<Dir> {
    let directory = path
        .parent()
        .ok_or_else(|| invalid("Missing input folder."))?;
    let name = directory.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let suffix = name.strip_prefix(&prefix()).unwrap_or("");
    if suffix.len() != 32
        || !suffix.as_bytes().iter().all(u8::is_ascii_hexdigit)
        || path != Path::new(TEMP).join(name).join("in")
    {
        return Err(invalid(
            "The controller connection uses an unexpected folder.",
        ));
    }
    Dir::open(directory)?.private()
}

pub(crate) struct Endpoint {
    parent: Dir,
    folder: Dir,
    name: String,
    pub channel: InputChannel,
}

impl Endpoint {
    pub fn open() -> Result<Self> {
        let token = secret()?;
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        let name = format!("{}{}", prefix(), encode(secret()?));
        let parent = Dir::open(Path::new(TEMP))?;
        let folder = parent.create(&name)?.private()?;
        let path = Path::new(TEMP).join(&name).join("in");
        let channel = InputChannel {
            token,
            path,
            socket: Arc::new(Mutex::new(Some(socket))),
        };
        Ok(Self {
            parent,
            folder,
            name,
            channel,
        })
    }

    pub fn suspend(&self) {
        lock(&self.channel.socket).take();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.suspend();
        if self.folder.kind("in").ok() == Some(Some(FileType::Socket)) {
            let _ = self.folder.unlink("in", false);
        }
        if let Ok(dir) = self.parent.sub(&self.name)
            && self.folder.same_as(&dir).unwrap_or(false)
        {
            // Only remove our empty directory, never traverse unknown items.
            let _ = self.parent.unlink(&self.name, true);
        }
    }
}

/// All clones close together when the supervised game stops.
#[derive(Clone)]
pub struct InputChannel {
    pub(crate) path: PathBuf,
    token: [u8; 16],
    socket: Arc<Mutex<Option<UnixDatagram>>>,
}

impl InputChannel {
    pub fn token(&self) -> [u8; 16] {
        self.token
    }

    /// Returns false while the game is starting, on a full queue, or after
    /// shutdown. Never block controller polling waiting for a reader.
    pub fn send(&self, packet: &[u8]) -> io::Result<bool> {
        if Packet::decode(packet, self.token).is_none() {
            return Err(invalid(
                "The controller packet is malformed or belongs to another game.",
            ));
        }
        let guard = lock(&self.socket);
        let Some(socket) = guard.as_ref() else {
            return Ok(false);
        };
        match socket.send_to(packet, &self.path) {
            Ok(n) => Ok(n == PACKET_BYTES),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::Interrupted
                ) || e.raw_os_error() == Some(libc::ENOBUFS) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerInput {
    pub live: bool,
    pub buttons: u32,
    pub left: [f32; 2],
    pub right: [f32; 2],
    pub triggers: [f32; 2],
}

impl PlayerInput {
    fn key(self) -> u64 {
        fn zone(axis: f32) -> u64 {
            if axis < -0.5 {
                1
            } else if axis > 0.5 {
                2
            } else {
                0
            }
        }
        u64::from(self.buttons)
            | (u64::from(self.live) << 32)
            | (u64::from(self.triggers[0] > 0.5) << 33)
            | (u64::from(self.triggers[1] > 0.5) << 34)
            | (zone(self.left[0]) << 35)
            | (zone(self.left[1]) << 37)
            | (zone(self.right[0]) << 39)
            | (zone(self.right[1]) << 41)
    }
}

struct Packet {
    seq: u64,
    captured: u64,
    slots: [PlayerInput; 8],
}

impl Packet {
    fn decode(bytes: &[u8], token: [u8; 16]) -> Option<Self> {
        if bytes.len() != PACKET_BYTES || &bytes[..8] != b"SCINPUT2" || bytes[8..24] != token {
            return None;
        }
        let seq = u64::from_le_bytes(bytes[24..32].try_into().ok()?);
        let captured = u64::from_le_bytes(bytes[32..40].try_into().ok()?);
        if captured == 0 {
            return None;
        }
        let mut slots = [PlayerInput::default(); 8];
        for (slot, raw) in slots.iter_mut().zip(bytes[40..].chunks_exact(32)) {
            let live = u32::from_le_bytes(raw[..4].try_into().ok()?);
            let buttons = u32::from_le_bytes(raw[4..8].try_into().ok()?);
            if live > 1 || buttons & !0x1fffe != 0 {
                return None;
            }
            let mut axes = [0.0; 6];
            for (i, raw) in raw[8..].chunks_exact(4).enumerate() {
                let value = f32::from_le_bytes(raw.try_into().ok()?);
                if !value.is_finite() || value.abs() > 1.0 || (i >= 4 && value < 0.0) {
                    return None;
                }
                axes[i] = value;
            }
            if live == 1 {
                *slot = PlayerInput {
                    live: true,
                    buttons,
                    left: [axes[0], axes[1]],
                    right: [axes[2], axes[3]],
                    triggers: [axes[4], axes[5]],
                };
            }
        }
        Some(Self {
            seq,
            captured,
            slots,
        })
    }
}

#[derive(Default)]
struct Slot {
    delivered: u64,
    changes: VecDeque<(u64, PlayerInput)>,
}

impl Slot {
    fn offer(&mut self, stamp: u64, next: PlayerInput) {
        let previous = self
            .changes
            .back()
            .map(|s| s.1.key())
            .unwrap_or(self.delivered);
        if previous == next.key() || self.changes.len() == QUEUE_DEPTH {
            // Preserve the oldest distinct transitions. On overflow the
            // last entry always catches up with the current hardware state.
            if let Some(tail) = self.changes.back_mut() {
                *tail = (stamp, next);
            }
        } else {
            self.changes.push_back((stamp, next));
        }
    }

    fn read(&mut self, clock: Clock, now: u64, latest: PlayerInput) -> PlayerInput {
        while self.changes.front().is_some_and(|s| !clock.fresh(s.0, now)) {
            self.changes.pop_front();
        }
        let value = self.changes.pop_front().map(|s| s.1).unwrap_or(latest);
        self.delivered = value.key();
        value
    }
}

pub(crate) struct Receiver {
    clock: Clock,
    token: [u8; 16],
    slots: [Slot; 8],
    last: Option<Packet>,
    count: usize,
}

impl Receiver {
    pub fn new(clock: Clock, token: [u8; 16], count: usize) -> Self {
        Self {
            clock,
            token,
            count,
            slots: Default::default(),
            last: None,
        }
    }

    pub fn offer(&mut self, raw: &[u8], now: u64) -> bool {
        let Some(packet) = Packet::decode(raw, self.token) else {
            return false;
        };
        if !self.clock.fresh(packet.captured, now)
            || self
                .last
                .as_ref()
                .is_some_and(|last| packet.seq <= last.seq)
        {
            return false;
        }
        for (slot, next) in self.slots.iter_mut().zip(packet.slots).take(self.count) {
            slot.offer(packet.captured, next);
        }
        self.last = Some(packet);
        true
    }

    pub fn read(&mut self, now: u64) -> [PlayerInput; 8] {
        let mut output = [PlayerInput::default(); 8];
        if let Some(last) = &self.last
            && self.clock.fresh(last.captured, now)
        {
            for (index, cell) in output.iter_mut().enumerate().take(self.count) {
                *cell = self.slots[index].read(self.clock, now, last.slots[index]);
            }
        } else {
            self.slots = Default::default();
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TOKEN: [u8; 16] = [0xaa; 16];
    const IDENTITY: Clock = Clock { numer: 1, denom: 1 };

    fn packet(seq: u64, capture: u64, buttons: u32) -> [u8; PACKET_BYTES] {
        let mut bytes = [0; PACKET_BYTES];
        bytes[..8].copy_from_slice(b"SCINPUT2");
        bytes[8..24].copy_from_slice(&TOKEN);
        bytes[24..32].copy_from_slice(&seq.to_le_bytes());
        bytes[32..40].copy_from_slice(&capture.to_le_bytes());
        bytes[40..44].copy_from_slice(&1_u32.to_le_bytes());
        bytes[44..48].copy_from_slice(&buttons.to_le_bytes());
        bytes
    }

    #[test]
    fn invalid_packets_never_advance_sequence() {
        let mut input = Receiver::new(IDENTITY, TOKEN, 1);
        for (index, value) in [(0, 0), (8, 0), (40, 2), (44, 1), (67, 0xbf), (69, 0xff)] {
            let mut bad = packet(99, 50, 2);
            bad[index] = value;
            if index == 69 {
                bad[70..72].copy_from_slice(&[0xff, 0x7f]);
            }
            assert!(!input.offer(&bad, 50));
        }
        assert!(!input.offer(&packet(999, 50, 2)[..295], 50));
        assert!(!input.offer(&packet(2, 55, 2), 54));
        assert!(input.offer(&packet(1, 50, 2), 50));
        assert!(!input.offer(&packet(1, 51, 4), 51));
        assert_eq!(input.read(51)[0].buttons, 2);
    }

    #[test]
    fn fast_taps_survive_a_frame_gap_and_old_buttons_are_released() {
        let mut input = Receiver::new(IDENTITY, TOKEN, 1);
        for (i, buttons) in [0, 2, 0, 4].into_iter().enumerate() {
            assert!(input.offer(&packet(i as u64, 50 + i as u64, buttons), 53));
        }
        for expected in [0, 2, 0, 4, 4] {
            assert_eq!(input.read(53)[0].buttons, expected);
        }
        assert!(input.read(150_000_053)[0].live);
        assert_eq!(input.read(150_000_054), [PlayerInput::default(); 8]);
        assert!(!input.offer(&packet(4, 53, 2), 150_000_054));
    }

    #[test]
    fn clock_uses_raw_ticks_without_overflow() {
        let clock = Clock {
            numer: 125,
            denom: 3,
        };
        assert!(clock.fresh(1, 3_600_001));
        assert!(!clock.fresh(1, 3_600_002));
        assert!(!clock.fresh(0, 0));
        assert!(!clock.fresh(1, u64::MAX));
    }

    #[test]
    fn coalesces_axis_changes_but_keeps_releases_on_overflow() {
        let mut slot = Slot::default();
        let mut state = PlayerInput {
            live: true,
            ..Default::default()
        };
        for i in 0..100 {
            state.left[0] = i as f32 / 200.0;
            slot.offer(1, state);
        }
        assert_eq!(slot.changes.len(), 1);
        assert_eq!(slot.changes.back().unwrap().1, state);
        for i in 0..30 {
            state.buttons = if i % 2 == 0 { 2 } else { 0 };
            slot.offer(1, state);
        }
        assert_eq!(slot.changes.len(), QUEUE_DEPTH);
        assert_eq!(slot.changes.back().unwrap().1.buttons, 0);
    }

    #[test]
    fn channel_clones_close_together_and_never_remove_an_unknown_file() {
        let endpoint = Endpoint::open().unwrap();
        let clone = endpoint.channel.clone();
        let path = clone.path.clone();
        let mut bytes = packet(1, 1, 2);
        bytes[8..24].copy_from_slice(&clone.token());
        assert!(!clone.send(&bytes).unwrap());
        endpoint.suspend();
        let receiver = UnixDatagram::bind(&path).unwrap();
        assert!(!clone.send(&bytes).unwrap());
        drop(receiver);
        drop(endpoint);
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());

        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().canonicalize().unwrap();
        let parent = Dir::open(&private).unwrap();
        let folder = parent.create("owned").unwrap();
        folder.create_file("in", b"keep").unwrap();
        let unknown = Endpoint {
            parent,
            folder,
            name: "owned".into(),
            channel: clone,
        };
        drop(unknown);
        assert_eq!(std::fs::read(private.join("owned/in")).unwrap(), b"keep");
    }
}
