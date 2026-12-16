//! Ryubing IHidServer, HidUtils and NpadDevices. Player IDs are protocol
//! values. The two extra destinations do not share a slot with players 1–8.
use super::*;
use crate::memory::{Fault, PAGE};
use ryubing_hid::{HANDHELD_SLOT, NPAD_COUNT, NPAD_OFFSET, NPAD_SIZE, UNKNOWN_SLOT};

const INVALID_ID: u32 = (123 << 9) | 202;
const INVALID_TYPE: u32 = (122 << 9) | 202;
const LEDS: [u64; NPAD_COUNT] = [1, 3, 7, 15, 9, 5, 13, 6, 0, 0];
const BLOCK: usize = PAGE as usize;
const HEADER: usize = NPAD_OFFSET % BLOCK;
const _: () = assert!(
    NPAD_SIZE.is_multiple_of(BLOCK)
        && HEADER + 8 <= BLOCK
        && NPAD_OFFSET + NPAD_SIZE * NPAD_COUNT <= HID_SIZE
);

#[derive(Default)]
pub(super) struct Npads {
    // Each readable handle is a copy of this player's event. Clearing
    // through one handle clears its peers, never another player's event.
    changes: [Rc<Cell<bool>>; NPAD_COUNT],
    single: [Option<bool>; NPAD_COUNT],
    joy_hold: u64,
    handheld: u64,
    home_protection: bool,
}

fn player(id: u32) -> Option<usize> {
    match id {
        0..=7 => Some(id as usize),
        0x10 => Some(UNKNOWN_SLOT),
        0x20 => Some(HANDHELD_SLOT),
        _ => None,
    }
}

fn failure(code: u32) -> Answer {
    Answer {
        code,
        ..Answer::default()
    }
}

impl Services {
    pub fn has_controller_listener(&self) -> bool {
        self.npads
            .changes
            .iter()
            .any(|flag| Rc::strong_count(flag) > 1)
    }

    pub(super) fn controller(&mut self, call: &mut Call<'_>) -> Result<Answer> {
        let cmd = call.cmd;
        Ok(match cmd {
            0 => Answer::child(Service::HidResource),
            100 => {
                let style = call.scalar()?;
                if style & !ryubing_hid::IMPLEMENTED_STYLE_MASK != 0 {
                    // Services/Hid/ResultCode.cs, InvalidNpadDeviceType.
                    Answer {
                        code: (122 << 9) | 202,
                        ..Answer::default()
                    }
                } else {
                    self.style = style;
                    Answer::default()
                }
            }
            101 => Answer::value(self.style.to_le_bytes()),
            102 => {
                let data = call.input(0, 40)?.ok_or(Error::Ipc)?;
                if !data.len().is_multiple_of(4) {
                    return Err(Error::Ipc);
                }
                let mut ids = Vec::new();
                for item in data.as_chunks::<4>().0 {
                    let v = u32::from_le_bytes(*item);
                    if !matches!(v, 0..=7 | 0x10 | 0x20) {
                        return Err(Error::Ipc);
                    }
                    ids.push(v);
                }
                self.ids = ids;
                Answer::default()
            }
            103 | 109 => {
                self.active = true;
                Answer::default()
            }
            104 => {
                self.active = false;
                Answer::default()
            }
            106 | 108 | 122..=124 => {
                let Some(index) = player(call.scalar()?) else {
                    return Ok(failure(INVALID_ID));
                };
                match cmd {
                    106 => {
                        let flag = &self.npads.changes[index];
                        // Ryubing signals the initial state even for an empty slot.
                        flag.set(true);
                        Answer::signal(Signal::Local(Rc::clone(flag)))
                    }
                    108 => Answer::value(LEDS[index].to_le_bytes()),
                    _ => {
                        // Single and Dual describe guest assignment. They do
                        // not change the user's saved pairing or host devices.
                        self.assign(index, cmd != 124, call.memory)?;
                        Answer::default()
                    }
                }
            }
            120 | 128 => {
                let n = u64::from_le_bytes(call.fixed()?);
                match cmd {
                    120 if n <= 1 => self.npads.joy_hold = n,
                    128 if n <= 2 => self.npads.handheld = n,
                    _ => return Ok(failure(INVALID_TYPE)),
                }
                Answer::default()
            }
            121 => Answer::value(self.npads.joy_hold.to_le_bytes()),
            129 => Answer::value(self.npads.handheld.to_le_bytes()),
            131 => Answer::value([u8::from(self.npads.home_protection)]),
            132 => {
                self.npads.home_protection = call.fixed::<1>()?[0] != 0;
                Answer::default()
            }
            _ => return Err(Error::Service("controller", cmd)),
        })
    }

    fn assign(&mut self, slot: usize, single: bool, memory: &mut AddressSpace) -> Result<()> {
        let pos = NPAD_OFFSET + slot * NPAD_SIZE;
        let offset = pos - HEADER;
        let mut block = [0; BLOCK];
        block.copy_from_slice(&self.hid[offset..offset + BLOCK]);
        block[HEADER + 4..HEADER + 8].copy_from_slice(&u32::from(single).to_le_bytes());
        for &addr in &self.mappings {
            memory.update_shared_page(addr, offset, &block)?;
        }
        self.hid[offset..offset + BLOCK].copy_from_slice(&block);
        self.npads.single[slot] = Some(single);
        Ok(())
    }

    /// Copy only changed pages, keeping guest assignment across button
    /// samples. A newly connected controller supplies its own assignment.
    /// Notify waiters only once the new bytes are visible in every mapping.
    pub fn update_hid(&mut self, bytes: &[u8], memory: &mut AddressSpace) -> Result<bool> {
        if bytes.len() != HID_SIZE {
            return Err(Fault::Range.into());
        }
        let mut changed = false;
        let origin = NPAD_OFFSET - HEADER;
        for (index, (fresh, old)) in bytes
            .as_chunks::<BLOCK>()
            .0
            .iter()
            .zip(self.hid.as_chunks_mut::<BLOCK>().0)
            .enumerate()
        {
            if fresh == old {
                continue;
            }
            let offset = index * BLOCK;
            let mut overridden;
            let mut copy = fresh;
            let mut notify = None;
            if let Some(at) = offset.checked_sub(origin)
                && at.is_multiple_of(NPAD_SIZE)
                && at / NPAD_SIZE < NPAD_COUNT
            {
                let slot = at / NPAD_SIZE;
                if old[HEADER..HEADER + 4] != fresh[HEADER..HEADER + 4] {
                    notify = Some(slot);
                } else if let Some(single) = self.npads.single[slot] {
                    overridden = *fresh;
                    overridden[HEADER + 4..HEADER + 8]
                        .copy_from_slice(&u32::from(single).to_le_bytes());
                    copy = &overridden;
                    if old == copy {
                        continue;
                    }
                }
            }
            for &addr in &self.mappings {
                memory.update_shared_page(addr, offset, copy)?;
            }
            old.copy_from_slice(copy);
            if let Some(slot) = notify {
                self.npads.single[slot] = None;
                self.npads.changes[slot].set(true);
                changed = true;
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests;
