//! SharedMemory.Create and the first four RingLifo fields. The Mac
//! profile disables keyboard and mouse passthrough. Those two devices
//! supply only neutral records. A primary click represents one finger.
use super::{
    ATOMIC_PREFIX, Error, HEADER_SIZE, OTHER_INITIALIZED_RINGS, RING_CAPACITY, push, read64,
    ring_header, write32, write64,
};

pub const PERIPHERAL_SIZE: usize = 0x4000;
const TOUCH_BODY: usize = 0x290;
const TOUCH_STRIDE: usize = TOUCH_BODY + ATOMIC_PREFIX;
const DEBUG: usize = 0;
const TOUCH: usize = 0x400;
const MOUSE: usize = 0x3400;
const KEYBOARD: usize = 0x3800;

const _: () = assert!(TOUCH + HEADER_SIZE + RING_CAPACITY * TOUCH_STRIDE <= MOUSE);
const _: () =
    assert!(KEYBOARD + HEADER_SIZE + RING_CAPACITY * (ATOMIC_PREFIX + 0x30) <= PERIPHERAL_SIZE);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Device {
    DebugPad = 1,
    Touch = 2,
    Mouse = 4,
    Keyboard = 8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TouchEvent {
    Begin([u32; 2]),
    Move([u32; 2]),
    /// Missing coordinates mean that the pointer left the picture, the
    /// window lost focus or the display was hidden.
    End(Option<[u32; 2]>),
}

pub struct Peripherals {
    bytes: Box<[u8]>,
    active: u8,
    position: Option<[u32; 2]>,
}

impl Default for Peripherals {
    fn default() -> Self {
        let mut bytes = vec![0u8; PERIPHERAL_SIZE].into_boxed_slice();
        for base in OTHER_INITIALIZED_RINGS {
            bytes[base + 8..base + 16].copy_from_slice(&(RING_CAPACITY as u64).to_le_bytes());
        }
        Self {
            bytes,
            active: 0,
            position: None,
        }
    }
}

impl Peripherals {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn active(&self, device: Device) -> bool {
        self.active & device as u8 != 0
    }

    /// IHidServer writes seventeen neutral samples on activation. RingLifo
    /// keeps the last sixteen and advances both copies of the sample number.
    pub fn activate(&mut self, device: Device) -> Result<(), Error> {
        for _ in 0..RING_CAPACITY {
            match device {
                Device::DebugPad => push(&mut self.bytes, DEBUG, [0; 0x20], None)?,
                Device::Mouse => push(&mut self.bytes, MOUSE, [0; 0x28], None)?,
                Device::Keyboard => push(&mut self.bytes, KEYBOARD, [0; 0x30], None)?,
                Device::Touch => self.write_touch(None, 0)?,
            }
        }
        if device == Device::Touch {
            self.position = None;
        }
        self.active |= device as u8;
        Ok(())
    }

    pub fn sample(&mut self) -> Result<(), Error> {
        if self.active(Device::DebugPad) {
            push(&mut self.bytes, DEBUG, [0; 0x20], None)?;
        }
        if self.active(Device::Touch) {
            self.write_touch(self.position, 0)?;
        }
        if self.active(Device::Mouse) {
            push(&mut self.bytes, MOUSE, [0; 0x28], None)?;
        }
        if self.active(Device::Keyboard) {
            push(&mut self.bytes, KEYBOARD, [0; 0x30], None)?;
        }
        Ok(())
    }

    /// A drag cannot create a new touch after leaving the active window.
    /// This also preserves a quick down/up pair between guest ticks.
    pub fn touch(&mut self, event: TouchEvent) -> Result<bool, Error> {
        if !self.active(Device::Touch) {
            return Ok(false);
        }
        let inside = |p: &[u32; 2]| p[0] < 1280 && p[1] < 720;
        let (xy, kind) = match (self.position, event) {
            (None, TouchEvent::Begin(p)) if inside(&p) => (p, 1),
            (None, _) => return Ok(false),
            (Some(old), TouchEvent::End(p)) => (p.filter(inside).unwrap_or(old), 2),
            (Some(old), TouchEvent::Begin(p) | TouchEvent::Move(p)) => {
                if !inside(&p) {
                    (old, 2)
                } else if p == old {
                    return Ok(false);
                } else {
                    (p, 0)
                }
            }
        };
        self.write_touch(Some(xy), kind)?;
        self.position = (kind != 2).then_some(xy);
        Ok(true)
    }

    fn write_touch(&mut self, position: Option<[u32; 2]>, attribute: u32) -> Result<(), Error> {
        let mut body = [0; TOUCH_BODY];
        if let Some([x, y]) = position {
            let ring = &self.bytes[TOUCH..];
            let (head, count) = ring_header(ring)?;
            let sample = if count == 0 {
                1
            } else {
                read64(ring, HEADER_SIZE + head * TOUCH_STRIDE + ATOMIC_PREFIX)?.wrapping_add(1)
            };
            write32(&mut body, 8, 1)?;
            // TouchState.DeltaTime follows the sampled entry number. Finger
            // zero has a ten-unit contact area rotated through ninety degrees.
            write64(&mut body, 0x10, sample)?;
            for (at, value) in [
                (0x18, attribute),
                (0x20, x),
                (0x24, y),
                (0x28, 10),
                (0x2c, 10),
                (0x30, 90),
            ] {
                write32(&mut body, at, value)?;
            }
        }
        push(&mut self.bytes, TOUCH, body, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read32;
    fn digest(b: &[u8]) -> u64 {
        b.iter().fold(0xcbf29ce484222325, |h, v| {
            (h ^ u64::from(*v)).wrapping_mul(0x100000001b3)
        })
    }
    fn current(p: &Peripherals) -> &[u8] {
        let ring = &p.bytes()[TOUCH..];
        let (index, _) = ring_header(ring).unwrap();
        let start = HEADER_SIZE + TOUCH_STRIDE * index;
        &ring[start + 8..start + TOUCH_STRIDE]
    }
    #[test]
    fn four_devices_match_ryubing_ring_lifo_images() {
        // Original 59.0.0 RingLifo.Write records, including padding and
        // untouched entries, folded with FNV-1a. No host input is sampled.
        let mut p = Peripherals::default();
        for (d, base, len, want) in [
            (Device::DebugPad, DEBUG, 0x2c8, 0xfb2774bee62a5ee4),
            (Device::Mouse, MOUSE, 0x350, 0x40d955b95da10b64),
            (Device::Keyboard, KEYBOARD, 0x3d8, 0xe455662afb3747e4),
            (Device::Touch, TOUCH, 0x2c38, 0x336b6bbdf5691de4),
        ] {
            p.activate(d).unwrap();
            assert_eq!(digest(&p.bytes()[base..base + len]), want, "{d:?}");
        }
        for (event, want) in [
            (TouchEvent::Begin([640, 360]), 0xd54233bc6052fca0),
            (TouchEvent::Move([1279, 719]), 0x98857937b94d0b61),
            (TouchEvent::End(None), 0x22e05677386c131f),
        ] {
            assert!(p.touch(event).unwrap());
            assert_eq!(digest(&p.bytes()[TOUCH..0x3038]), want);
        }
        p.sample().unwrap();
        assert_eq!(digest(&p.bytes()[TOUCH..0x3038]), 0xf189d51f1632582c);
    }

    #[test]
    fn losing_focus_releases_once_and_a_drag_never_restarts_it() {
        let mut p = Peripherals::default();
        assert!(!p.touch(TouchEvent::Begin([0, 0])).unwrap());
        p.activate(Device::Touch).unwrap();
        assert!(!p.touch(TouchEvent::Move([5, 6])).unwrap());
        assert!(!p.touch(TouchEvent::Begin([1280, 719])).unwrap());
        assert!(p.touch(TouchEvent::Begin([0, 0])).unwrap());
        assert_eq!(read32(current(&p), 24).unwrap(), 1);
        p.sample().unwrap();
        assert_eq!(read32(current(&p), 24).unwrap(), 0);
        assert_eq!(read32(current(&p), 8).unwrap(), 1);
        assert!(p.touch(TouchEvent::Move([10, 20])).unwrap());
        assert!(p.touch(TouchEvent::End(None)).unwrap());
        assert_eq!(read32(current(&p), 24).unwrap(), 2);
        assert_eq!(read32(current(&p), 32).unwrap(), 10);
        assert_eq!(read32(current(&p), 36).unwrap(), 20);
        assert!(!p.touch(TouchEvent::End(None)).unwrap());
        assert!(!p.touch(TouchEvent::Move([10, 20])).unwrap());
        p.sample().unwrap();
        assert_eq!(read32(current(&p), 8).unwrap(), 0);
        assert_eq!(read64(current(&p), 0).unwrap(), 22);
    }

    #[test]
    fn dragging_outside_ends_at_the_last_valid_point_and_activation_resets_contact() {
        let mut p = Peripherals::default();
        p.activate(Device::Touch).unwrap();
        p.touch(TouchEvent::Begin([1260, 512])).unwrap();
        p.touch(TouchEvent::Move([1280, 512])).unwrap();
        assert_eq!(read32(current(&p), 24).unwrap(), 2);
        assert_eq!(read32(current(&p), 32).unwrap(), 1260);
        p.touch(TouchEvent::Begin([42, 0])).unwrap();
        p.activate(Device::Touch).unwrap();
        p.sample().unwrap();
        assert_eq!(read32(current(&p), 8).unwrap(), 0);
        assert!(!p.touch(TouchEvent::Move([1, 2])).unwrap());
    }
}
