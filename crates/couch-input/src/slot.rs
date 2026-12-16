use crate::{Lobby, PadSample};

pub const SLOT_COUNT: usize = 8;
pub const PACKET_HEADER_BYTES: usize = 40;
pub const SLOT_BYTES: usize = 32;
pub const PACKET_BYTES: usize = PACKET_HEADER_BYTES + SLOT_COUNT * SLOT_BYTES;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Slot {
    pub connection: Option<u64>,
    pub reserved: bool,
    pub ready: bool,
    pub sample: PadSample,
    withheld: u32,
}

impl Slot {
    pub(crate) fn joined(id: u64) -> Self {
        Self {
            connection: Some(id),
            reserved: true,
            ..Self::default()
        }
    }

    pub(crate) fn disconnect(&mut self) {
        *self = Self {
            reserved: true,
            ..Self::default()
        };
    }

    pub(crate) fn update(&mut self, sample: PadSample, stopping: bool) {
        if !self.ready || stopping {
            self.ready = !stopping && sample.is_neutral();
            self.withheld = 0;
            self.sample = PadSample::NEUTRAL;
        } else {
            self.withheld &= sample.buttons;
            self.sample = PadSample {
                buttons: sample.buttons & !self.withheld,
                ..sample
            };
        }
    }

    pub(crate) fn withhold_held_buttons(&mut self) {
        if self.ready {
            self.withheld |= self.sample.buttons;
            self.sample.buttons = 0;
        }
    }
}

impl Lobby {
    /// Encode one SCINPUT2 datagram. The capture timestamp is the raw,
    /// nonzero mach_continuous_time value sampled just before reading input.
    /// The caller assigns increasing sequence numbers starting at 1.
    pub fn packet(&self, token: [u8; 16], sequence: u64, capture_time: u64) -> [u8; PACKET_BYTES] {
        assert_ne!(capture_time, 0, "SCINPUT2 requires a capture timestamp");
        let mut packet = [0u8; PACKET_BYTES];
        packet[..8].copy_from_slice(b"SCINPUT2");
        packet[8..24].copy_from_slice(&token);
        packet[24..32].copy_from_slice(&sequence.to_le_bytes());
        packet[32..PACKET_HEADER_BYTES].copy_from_slice(&capture_time.to_le_bytes());
        if !self.running() || self.stopping {
            return packet;
        }

        let payload = &mut packet[PACKET_HEADER_BYTES..];
        for (out, slot) in payload
            .as_chunks_mut::<SLOT_BYTES>()
            .0
            .iter_mut()
            .zip(&self.slots[..self.capacity])
        {
            if slot.connection.is_none() || !slot.ready {
                continue;
            }
            out[..4].copy_from_slice(&1u32.to_le_bytes());
            out[4..8].copy_from_slice(&slot.sample.buttons.to_le_bytes());
            for (bytes, axis) in out[8..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(slot.sample.axes)
            {
                bytes.copy_from_slice(&axis.to_le_bytes());
            }
        }
        packet
    }
}
