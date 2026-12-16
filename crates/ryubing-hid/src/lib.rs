#![forbid(unsafe_code)]
// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors
//
// Derived from the AOE-234/metal-backend, Smash Couch 59.0.0
// Ryujinx.HLE/HOS/Services/Hid reference source.

//! In-memory Switch HID shared memory image.
//!
//! All guest integers are serialized explicitly in little-endian order.
//! There is no host input, kernel mapping, timing or synchronization backend.
//!
//! Layouts match NpadInternalState, HidVector, AppletFooterUiType and the packed
//! SixAxisSensorState in Ryubing. Motion samples are not populated yet.

mod peripherals;
pub use peripherals::{Device, PERIPHERAL_SIZE, Peripherals, TouchEvent};

use std::fmt;
use std::mem::{offset_of, size_of};

pub const HID_SIZE: usize = 0x40000;
pub const NPAD_OFFSET: usize = 0x9a00;
pub const NPAD_SIZE: usize = 0x5000;
pub const PLAYER_COUNT: usize = 8;
pub const NPAD_COUNT: usize = 10;
pub const HANDHELD_SLOT: usize = 8;
pub const UNKNOWN_SLOT: usize = 9;

pub const RING_CAPACITY: usize = 17;
pub const MAX_SAMPLES: usize = 16;
pub const COMMON_RING_SIZE: usize = 0x350;
pub const COMMON_ENTRY_SIZE: usize = 0x30;
pub const COMMON_BODY_SIZE: usize = 0x28;

/// NpadButton defines every bit from A through HandheldLeftB, inclusive.
pub const BUTTON_MASK: u64 = 0x7fff_ffff;

/// The five styles enabled by the NpadDevices constructor.
pub const DEFAULT_STYLE_MASK: u32 = 0x1f;

/// Also allow explicit support for Palma through the configuration mask.
pub const IMPLEMENTED_STYLE_MASK: u32 = 0x5f;

const NPAD_END: usize = NPAD_OFFSET + NPAD_COUNT * NPAD_SIZE;
const HEADER_SIZE: usize = 0x20;
const ATOMIC_PREFIX: usize = 8;

const OTHER_INITIALIZED_RINGS: [usize; 4] = [
    0x0000, // DebugPad
    0x0400, // TouchScreen
    0x3400, // Mouse
    0x3800, // Keyboard
];

/// Individual NpadStyleTag values accepted as controller configurations.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    None = 0,
    FullKey = 1 << 0,
    Handheld = 1 << 1,
    JoyDual = 1 << 2,
    JoyLeft = 1 << 3,
    JoyRight = 1 << 4,
    Palma = 1 << 6,
}

impl TryFrom<u32> for Style {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::FullKey),
            2 => Ok(Self::Handheld),
            4 => Ok(Self::JoyDual),
            8 => Ok(Self::JoyLeft),
            16 => Ok(Self::JoyRight),
            64 => Ok(Self::Palma),
            _ => Err(Error::InvalidStyle(value)),
        }
    }
}

/// Byte offsets relative to the beginning of an NpadState.
///
/// These are ring locations, distinct from guest style tags and style indices.
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommonRing {
    FullKey = 0x0028,
    Handheld = 0x0378,
    JoyDual = 0x06c8,
    JoyLeft = 0x0a18,
    JoyRight = 0x0d68,
    Palma = 0x10b8,
    SystemExt = 0x1408,
}

const COMMON_RINGS: [CommonRing; 7] = [
    CommonRing::FullKey,
    CommonRing::Handheld,
    CommonRing::JoyDual,
    CommonRing::JoyLeft,
    CommonRing::JoyRight,
    CommonRing::Palma,
    CommonRing::SystemExt,
];

/// Explicit NpadGcTriggerState payload.
///
/// The supplied NpadDevices.Update never generates this payload. A caller
/// supplying one requests an additional RingLifo.Write with its own sample
/// number. No trigger calibration or sampling policy is inferred.
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Triggers {
    pub sampling_number: u64,
    pub left: u32,
    pub right: u32,
}

/// Logical input for one controller.
///
/// `style` selects the configured controller. `connected` indicates that
/// an input state was supplied for this update.
///
/// A configured controller with connected=false receives the source's
/// disconnected-input update. Set style=None and connected=false to remove
/// the configuration and reset an existing controller.
///
/// Stick coordinates are copied as signed guest values without scaling,
/// clamping, inversion or automatic button generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pad {
    pub style: Style,
    pub connected: bool,
    pub buttons: u64,
    pub left: [i32; 2],
    pub right: [i32; 2],

    /// Optional explicit GC trigger ring write.
    pub triggers: Option<Triggers>,

    /// Optional raw battery overrides in dual, left, right order.
    ///
    /// Valid values are 0 through 4, representing 0%, 25%, 50%, 75%, 100%.
    /// None preserves the existing levels. Controller setup initializes
    /// all three levels to 4.
    pub battery: Option<[u32; 3]>,
}

impl Pad {
    /// Construct a connected controller with neutral controls.
    pub fn connected(style: Style) -> Result<Self, Error> {
        if style == Style::None {
            return Err(Error::MissingStyle);
        }

        Ok(Self {
            style,
            connected: true,
            ..Self::default()
        })
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.connected && self.style == Style::None {
            return Err(Error::MissingStyle);
        }

        let undefined = self.buttons & !BUTTON_MASK;
        if undefined != 0 {
            return Err(Error::InvalidButtons(undefined));
        }

        if let Some(levels) = self.battery {
            for level in levels {
                if level > 4 {
                    return Err(Error::InvalidBattery(level));
                }
            }
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    WrongPlayerCount(usize),
    InvalidSlot(usize),
    InvalidStyle(u32),
    InvalidStyleMask(u32),
    MissingStyle,
    InvalidHandheldStyle,
    DuplicateHandheld,
    InvalidButtons(u64),
    InvalidBattery(u32),
    InvalidRing,
    Bounds,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPlayerCount(n) => {
                write!(f, "expected eight standard players, received {n}")
            }
            Self::InvalidSlot(n) => write!(f, "invalid Npad slot {n}"),
            Self::InvalidStyle(v) => write!(f, "unsupported Npad style {v:#x}"),
            Self::InvalidStyleMask(v) => {
                write!(f, "unsupported style mask bits {v:#x}")
            }
            Self::MissingStyle => write!(f, "connected input requires a style"),
            Self::InvalidHandheldStyle => {
                write!(f, "the handheld slot requires Handheld or None")
            }
            Self::DuplicateHandheld => {
                write!(f, "multiple inputs target the handheld slot")
            }
            Self::InvalidButtons(v) => {
                write!(f, "undefined NpadButton bits {v:#x}")
            }
            Self::InvalidBattery(v) => write!(f, "invalid battery level {v}"),
            Self::InvalidRing => write!(f, "invalid ring header"),
            Self::Bounds => write!(f, "guest byte range is out of bounds"),
        }
    }
}

impl std::error::Error for Error {}

// These definitions describe the guest representation for compile-time
// layout checks. No Rust object is cast to a guest byte slice.

#[repr(C)]
struct AtomicStorage<T> {
    sampling_number: u64,
    object: T,
}

#[repr(C)]
struct RingLifo<T> {
    unused: u64,
    buffer_count: u64,
    index: u64,
    count: u64,
    storage: [AtomicStorage<T>; RING_CAPACITY],
}

#[repr(C, packed)]
struct CommonState {
    sampling_number: u64,
    buttons: u64,
    left: [i32; 2],
    right: [i32; 2],
    attributes: u32,
    reserved: u32,
}

const SIX_AXIS_START: usize = 0x1758;

// HidVector.cs contains three floats. SixAxisSensorState.cs packs
// three vectors and nine direction components without additional padding.
#[repr(C, packed)]
struct Motion {
    delta_time: u64,
    sampling_number: u64,
    vectors: [[f32; 3]; 3],
    direction: [f32; 9],
    attributes: u32,
    reserved: u32,
}
const SIX_AXIS_RING_SIZE: usize = size_of::<RingLifo<Motion>>();
pub const DEVICE_TYPE_OFFSET: usize = SIX_AXIS_START + 6 * SIX_AXIS_RING_SIZE;
pub const SYSTEM_PROPERTIES_OFFSET: usize = DEVICE_TYPE_OFFSET + 8;
pub const BATTERY_OFFSET: usize = DEVICE_TYPE_OFFSET + 0x14;
pub const FOOTER_OFFSET: usize = BATTERY_OFFSET + 16;
pub const GC_TRIGGER_OFFSET: usize = FOOTER_OFFSET + 124;
const GC_RING_SIZE: usize = size_of::<RingLifo<Triggers>>();
const LAST_FIELD: usize = GC_TRIGGER_OFFSET + GC_RING_SIZE + 12;
const INTERNAL_SIZE: usize = LAST_FIELD + 4;

#[repr(C)]
struct InternalLayout {
    style: u32,
    assignment: u32,
    full_key_color: [u32; 3],
    joy_color: [u32; 5],
    common: [RingLifo<CommonState>; 7],
    motion: [RingLifo<Motion>; 6],
    device_type: u32,
    reserved1: u32,
    system_properties: u64,
    system_button_properties: u32,
    battery: [i32; 3],
    footer_attributes: u32,
    footer_type: u8,
    reserved2: [u8; 123],
    gc_trigger: RingLifo<Triggers>,
    lark: [u32; 2],
    lucia: i32,
    unknown43ec: u32,
}

#[repr(C)]
struct NpadLayout {
    internal: InternalLayout,
    padding: [u8; NPAD_SIZE - INTERNAL_SIZE],
}

const _: () = {
    assert!(HID_SIZE == 0x40000);
    assert!(NPAD_OFFSET == 0x9a00);
    assert!(NPAD_SIZE == 0x5000);
    assert!(NPAD_END == 0x3ba00);
    assert!(NPAD_END <= 0x3dc00);
    assert!(0x3dc00 + 0x350 <= HID_SIZE);

    assert!(size_of::<Style>() == 4);
    assert!(size_of::<CommonState>() == 0x28);
    assert!(offset_of!(CommonState, sampling_number) == 0);
    assert!(offset_of!(CommonState, buttons) == 8);
    assert!(offset_of!(CommonState, left) == 0x10);
    assert!(offset_of!(CommonState, right) == 0x18);
    assert!(offset_of!(CommonState, attributes) == 0x20);
    assert!(offset_of!(CommonState, reserved) == 0x24);

    assert!(size_of::<AtomicStorage<CommonState>>() == 0x30);
    assert!(offset_of!(AtomicStorage<CommonState>, object) == 8);

    assert!(size_of::<RingLifo<CommonState>>() == COMMON_RING_SIZE);
    assert!(offset_of!(RingLifo<CommonState>, unused) == 0);
    assert!(offset_of!(RingLifo<CommonState>, buffer_count) == 8);
    assert!(offset_of!(RingLifo<CommonState>, index) == 0x10);
    assert!(offset_of!(RingLifo<CommonState>, count) == 0x18);
    assert!(offset_of!(RingLifo<CommonState>, storage) == 0x20);

    assert!(size_of::<Triggers>() == 0x10);
    assert!(offset_of!(Triggers, sampling_number) == 0);
    assert!(offset_of!(Triggers, left) == 8);
    assert!(offset_of!(Triggers, right) == 12);
    assert!(size_of::<AtomicStorage<Triggers>>() == 0x18);
    assert!(GC_RING_SIZE == 0x1b8);

    assert!(offset_of!(InternalLayout, style) == 0);
    assert!(offset_of!(InternalLayout, assignment) == 4);
    assert!(offset_of!(InternalLayout, full_key_color) == 8);
    assert!(offset_of!(InternalLayout, joy_color) == 0x14);
    assert!(offset_of!(InternalLayout, common) == 0x28);

    let mut i = 0;
    while i < COMMON_RINGS.len() {
        assert!(COMMON_RINGS[i] as usize == 0x28 + i * COMMON_RING_SIZE);
        i += 1;
    }

    assert!(0x28 + 7 * COMMON_RING_SIZE == SIX_AXIS_START);
    assert!(offset_of!(InternalLayout, motion) == SIX_AXIS_START);
    assert!(SIX_AXIS_RING_SIZE == 0x708);
    assert!(size_of::<Motion>() == 0x60);
    assert!(size_of::<RingLifo<Motion>>() == 0x708);
    assert!(DEVICE_TYPE_OFFSET == 0x4188);
    assert!(offset_of!(InternalLayout, device_type) == 0x4188);
    assert!(offset_of!(InternalLayout, reserved1) == 0x418c);
    assert!(offset_of!(InternalLayout, system_properties) == 0x4190);
    assert!(offset_of!(InternalLayout, system_button_properties) == 0x4198);
    assert!(offset_of!(InternalLayout, battery) == 0x419c);
    assert!(offset_of!(InternalLayout, footer_attributes) == 0x41a8);
    assert!(offset_of!(InternalLayout, footer_type) == FOOTER_OFFSET);
    assert!(offset_of!(InternalLayout, gc_trigger) == 0x4228);
    assert!(GC_TRIGGER_OFFSET == 0x4228);
    assert!(offset_of!(InternalLayout, lark) == 0x43e0);
    assert!(offset_of!(InternalLayout, lucia) == 0x43e8);
    assert!(LAST_FIELD == 0x43ec);
    assert!(offset_of!(InternalLayout, unknown43ec) == LAST_FIELD);
    assert!(size_of::<InternalLayout>() == INTERNAL_SIZE);
    assert!(size_of::<NpadLayout>() == NPAD_SIZE);

    // Other initialized HID rings, using the packed payloads.
    assert!(size_of::<RingLifo<[u8; 0x20]>>() == 0x2c8);
    assert!(size_of::<RingLifo<[u8; 0x20]>>() <= 0x400);
    assert!(0x400 + size_of::<RingLifo<[u8; 0x290]>>() <= 0x3400);
    assert!(0x3400 + size_of::<RingLifo<[u8; 0x28]>>() <= 0x3800);
    assert!(0x3800 + size_of::<RingLifo<[u8; 0x30]>>() <= NPAD_OFFSET);
};

// NpadInternalState.Create initializes every ring's buffer count to 17.
// All other fields, including storage, begin at zero.
//
// Only the low byte is nonzero in the little-endian encoding of 17.
// Array indexing here is evaluated and bounds-checked at compile time.
static RESET_NPAD: [u8; INTERNAL_SIZE] = {
    let mut bytes = [0u8; INTERNAL_SIZE];

    let mut i = 0;
    while i < COMMON_RINGS.len() {
        bytes[COMMON_RINGS[i] as usize + 8] = 17;
        i += 1;
    }

    i = 0;
    while i < 6 {
        bytes[SIX_AXIS_START + i * SIX_AXIS_RING_SIZE + 8] = 17;
        i += 1;
    }

    bytes[GC_TRIGGER_OFFSET + 8] = 17;
    bytes
};

fn window(bytes: &mut [u8], offset: usize, length: usize) -> Result<&mut [u8], Error> {
    bytes
        .get_mut(offset..)
        .and_then(|tail| tail.get_mut(..length))
        .ok_or(Error::Bounds)
}

fn read<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Error> {
    bytes
        .get(offset..)
        .and_then(|tail| tail.first_chunk::<N>())
        .copied()
        .ok_or(Error::Bounds)
}

fn put<const N: usize>(bytes: &mut [u8], offset: usize, value: [u8; N]) -> Result<(), Error> {
    window(bytes, offset, N)?.copy_from_slice(&value);
    Ok(())
}

fn read32(bytes: &[u8], offset: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(read(bytes, offset)?))
}

fn read64(bytes: &[u8], offset: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(read(bytes, offset)?))
}

fn write32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), Error> {
    put(bytes, offset, value.to_le_bytes())
}

fn write64(bytes: &mut [u8], offset: usize, value: u64) -> Result<(), Error> {
    put(bytes, offset, value.to_le_bytes())
}

fn ring_header(ring: &[u8]) -> Result<(usize, usize), Error> {
    let capacity = read64(ring, 8)?;
    let index = read64(ring, 0x10)?;
    let count = read64(ring, 0x18)?;

    if read64(ring, 0)? != 0
        || capacity != RING_CAPACITY as u64
        || index >= RING_CAPACITY as u64
        || count > MAX_SAMPLES as u64
    {
        return Err(Error::InvalidRing);
    }

    Ok((index as usize, count as usize))
}

/// Write a packed sampled object whose SamplingNumber is at byte zero.
///
/// None implements WriteNewInputEntry, using the previous object's sample.
/// Some implements an explicit RingLifo.Write for a caller-numbered object.
fn push<const N: usize>(
    slot: &mut [u8],
    offset: usize,
    mut body: [u8; N],
    supplied_number: Option<u64>,
) -> Result<(), Error> {
    if N != COMMON_BODY_SIZE && N != size_of::<Triggers>() && !matches!(N, 0x20 | 0x30 | 0x290) {
        return Err(Error::InvalidRing);
    }

    let stride = ATOMIC_PREFIX + N;
    let length = HEADER_SIZE + RING_CAPACITY * stride;
    let ring = window(slot, offset, length)?;
    let (index, count) = ring_header(ring)?;

    let number = match supplied_number {
        Some(number) => number,
        None if count == 0 => {
            // GetCurrentAtomicEntryRef clears storage[0] when empty.
            window(ring, HEADER_SIZE, stride)?.fill(0);
            1
        }
        None => {
            let previous = HEADER_SIZE + index * stride + ATOMIC_PREFIX;
            read64(ring, previous)?.wrapping_add(1)
        }
    };

    write64(&mut body, 0, number)?;

    let next = (index + 1) % RING_CAPACITY;
    let entry = window(ring, HEADER_SIZE + next * stride, stride)?;

    // AtomicStorage.SetObject publishes its outer sampling number first.
    // This private image has exclusive Rust access during the update.
    write64(entry, 0, number)?;
    put(entry, ATOMIC_PREFIX, body)?;

    write64(ring, 0x10, next as u64)?;

    if count < MAX_SAMPLES {
        write64(ring, 0x18, (count + 1) as u64)?;
    }

    Ok(())
}

fn push_common(
    slot: &mut [u8],
    ring: CommonRing,
    body: [u8; COMMON_BODY_SIZE],
) -> Result<(), Error> {
    push(slot, ring as usize, body, None)
}

fn push_triggers(slot: &mut [u8], triggers: Triggers) -> Result<(), Error> {
    let mut body = [0u8; 0x10];
    write32(&mut body, 8, triggers.left)?;
    write32(&mut body, 12, triggers.right)?;

    push(
        slot,
        GC_TRIGGER_OFFSET,
        body,
        Some(triggers.sampling_number),
    )
}

fn set_battery(slot: &mut [u8], levels: [u32; 3]) -> Result<(), Error> {
    for (i, level) in levels.into_iter().enumerate() {
        write32(slot, BATTERY_OFFSET + i * 4, level)?;
    }

    Ok(())
}

const CONNECTED: u32 = 1 << 0;
const WIRED: u32 = 1 << 1;
const LEFT_CONNECTED: u32 = 1 << 2;
const RIGHT_CONNECTED: u32 = 1 << 4;

const POWERED: u64 = (1 << 3) | (1 << 4) | (1 << 5);
const ABXY: u64 = 1 << 11;
const SL_SR: u64 = 1 << 12;
const PLUS: u64 = 1 << 13;
const MINUS: u64 = 1 << 14;

#[derive(Clone, Copy)]
struct Profile {
    ring: CommonRing,
    device: u32,
    properties: u64,
    attributes: u32,
}

impl Style {
    fn profile(self) -> Option<Profile> {
        let (ring, device, properties, attributes) = match self {
            Self::None => return None,
            Self::FullKey => (
                CommonRing::FullKey,
                1 << 0,
                ABXY | PLUS | MINUS,
                CONNECTED | WIRED,
            ),
            Self::Handheld => (
                CommonRing::Handheld,
                (1 << 2) | (1 << 3),
                ABXY | PLUS | MINUS,
                CONNECTED | WIRED,
            ),
            Self::JoyDual => (
                CommonRing::JoyDual,
                (1 << 4) | (1 << 5),
                ABXY | PLUS | MINUS,
                CONNECTED | LEFT_CONNECTED | RIGHT_CONNECTED,
            ),
            Self::JoyLeft => (
                CommonRing::JoyLeft,
                1 << 4,
                SL_SR | MINUS,
                CONNECTED | LEFT_CONNECTED,
            ),
            Self::JoyRight => (
                CommonRing::JoyRight,
                1 << 5,
                SL_SR | PLUS,
                CONNECTED | RIGHT_CONNECTED,
            ),
            Self::Palma => (CommonRing::Palma, 1 << 6, 0, CONNECTED),
        };

        Some(Profile {
            ring,
            device,
            properties: POWERED | properties,
            attributes,
        })
    }
}

fn setup_npad(slot: &mut [u8], style: Style, profile: Option<Profile>) -> Result<(), Error> {
    let old_style = Style::try_from(read32(slot, 0)?)?;

    if old_style == style {
        return Ok(());
    }

    // SetupNpad replaces InternalState, preserving outer NpadState padding.
    window(slot, 0, INTERNAL_SIZE)?.copy_from_slice(&RESET_NPAD);

    let Some(profile) = profile else {
        return Ok(());
    };

    write32(slot, 0, style as u32)?;

    let assignment = match style {
        Style::JoyLeft | Style::JoyRight => 1, // Single
        _ => 0,                                // Dual
    };
    write32(slot, 4, assignment)?;

    // NpadColorAttribute.Ok is zero in both color structures.
    write32(slot, 0x0c, 0x828282)?; // FullKeyBody
    write32(slot, 0x10, 0x0f0f0f)?; // FullKeyButtons
    write32(slot, 0x18, 0x0ab9e6)?; // LeftBody
    write32(slot, 0x1c, 0x0f0f0f)?; // LeftButtons
    write32(slot, 0x20, 0xff3c28)?; // RightBody
    write32(slot, 0x24, 0x0f0f0f)?; // RightButtons

    write32(slot, DEVICE_TYPE_OFFSET, profile.device)?;
    write64(slot, SYSTEM_PROPERTIES_OFFSET, profile.properties)?;
    set_battery(slot, [4; 3])?;

    Ok(())
}

fn common_body(pad: &Pad, attributes: u32) -> Result<[u8; COMMON_BODY_SIZE], Error> {
    let mut body = [0u8; COMMON_BODY_SIZE];

    write64(&mut body, 8, pad.buttons)?;
    put(&mut body, 0x10, pad.left[0].to_le_bytes())?;
    put(&mut body, 0x14, pad.left[1].to_le_bytes())?;
    put(&mut body, 0x18, pad.right[0].to_le_bytes())?;
    put(&mut body, 0x1c, pad.right[1].to_le_bytes())?;
    write32(&mut body, 0x20, attributes)?;

    Ok(body)
}

fn update_slot(slot: &mut [u8], pad: Pad, docked: bool) -> Result<(), Error> {
    let profile = pad.style.profile();
    setup_npad(slot, pad.style, profile)?;
    // Numeric layout of AppletFooterUiType.cs (byte enum).
    slot[FOOTER_OFFSET] = match pad.style {
        Style::FullKey => 12,
        Style::Handheld => 4,
        Style::JoyDual => {
            if docked {
                5
            } else {
                4
            }
        }
        Style::JoyLeft => {
            if docked {
                6
            } else {
                2
            }
        }
        Style::JoyRight => {
            if docked {
                7
            } else {
                3
            }
        }
        Style::None | Style::Palma => 0,
    };

    let mut used = None;

    if pad.connected {
        // UpdateInput returns immediately when remapping suppressed the
        // configuration. The source already marked this player updated.
        let Some(profile) = profile else {
            return Ok(());
        };

        let body = common_body(&pad, profile.attributes)?;

        // Both rings advance from their own previous object.
        push_common(slot, profile.ring, body)?;
        push_common(slot, CommonRing::SystemExt, body)?;
        used = Some(profile.ring);

        // Explicit caller overrides. Neither operation is generated by
        // the original ordinary input update.
        if let Some(triggers) = pad.triggers {
            push_triggers(slot, triggers)?;
        }

        if let Some(levels) = pad.battery {
            set_battery(slot, levels)?;
        }
    }

    // UpdateUnusedInputIfNotEqual and UpdateDisconnectedInput both use
    // these six rings. A disconnected update leaves SystemExt untouched.
    for &ring in &COMMON_RINGS[..6] {
        if Some(ring) != used {
            push_common(slot, ring, [0; COMMON_BODY_SIZE])?;
        }
    }

    Ok(())
}

/// An owned guest HID image and the configuration used by Remap.
///
/// Its bytes are immutable to callers. All input comes from explicit
/// method arguments and configuration fields.
pub struct Hid {
    bytes: Box<[u8]>,

    /// Equivalent to the docked-mode check in Remap.
    pub docked: bool,

    /// Bitwise combination of supported Style values.
    pub supported_styles: u32,

    /// Player slots 0 through 7 and the handheld slot at index 8.
    pub supported_players: [bool; 9],
}

impl Default for Hid {
    fn default() -> Self {
        Self::new()
    }
}

impl Hid {
    /// Construct the initial SharedMemory.Create image.
    ///
    /// The allocation is on the heap. The initial configuration accepts
    /// all nine configurable player slots and the five default styles.
    /// Docked mode defaults to false and can be changed before an update.
    pub fn new() -> Self {
        let mut bytes = vec![0u8; HID_SIZE].into_boxed_slice();

        // Fixed offsets are covered by the compile-time layout checks.
        for base in OTHER_INITIALIZED_RINGS {
            bytes[base + 8..base + 16].copy_from_slice(&(RING_CAPACITY as u64).to_le_bytes());
        }

        for slot in bytes[NPAD_OFFSET..NPAD_END].as_chunks_mut::<NPAD_SIZE>().0 {
            slot[..INTERNAL_SIZE].copy_from_slice(&RESET_NPAD);
        }

        // SharedMemory.Create doesn't initialize DebugMouse.
        Self {
            bytes,
            docked: false,
            supported_styles: DEFAULT_STYLE_MASK,
            supported_players: [true; 9],
        }
    }

    /// Complete 0x40000-byte guest shared memory image.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Return one complete 0x5000-byte NpadState.
    pub fn npad(&self, slot: usize) -> Result<&[u8], Error> {
        if slot >= NPAD_COUNT {
            return Err(Error::InvalidSlot(slot));
        }

        let base = NPAD_OFFSET + slot * NPAD_SIZE;

        self.bytes.get(base..base + NPAD_SIZE).ok_or(Error::Bounds)
    }

    /// Read complete AtomicStorage<CommonState> entries newest first.
    ///
    /// Each returned entry is 0x30 bytes. Bytes 0 through 7 contain the
    /// outer sampling number and the packed object starts at byte 8.
    pub fn entries(
        &self,
        slot: usize,
        kind: CommonRing,
        limit: usize,
    ) -> Result<impl ExactSizeIterator<Item = &[u8]> + '_, Error> {
        let base = kind as usize;
        let ring = self
            .npad(slot)?
            .get(base..base + COMMON_RING_SIZE)
            .ok_or(Error::Bounds)?;

        let (index, count) = ring_header(ring)?;

        Ok((0..count.min(limit)).map(move |age| {
            // The validated count is at most 16. There are 17 physical
            // entries, so the subtraction cannot underflow.
            let physical = (index + RING_CAPACITY - age) % RING_CAPACITY;
            let start = HEADER_SIZE + physical * COMMON_ENTRY_SIZE;
            &ring[start..start + COMMON_ENTRY_SIZE]
        }))
    }

    fn remap(&self, player: usize, mut style: Style) -> Style {
        let supports = |candidate: Style| self.supported_styles & candidate as u32 != 0;

        if style == Style::Handheld && self.docked {
            style = Style::None;
        }

        if style == Style::JoyDual && !supports(Style::JoyDual) && supports(Style::FullKey) {
            style = Style::FullKey;
        } else if style == Style::FullKey && !supports(Style::FullKey) && supports(Style::JoyDual) {
            style = Style::JoyDual;
        }

        if !supports(style) || !self.supported_players[player] {
            Style::None
        } else {
            style
        }
    }

    /// Update exactly eight standard player inputs.
    ///
    /// A Handheld configuration among these inputs is routed to slot 8,
    /// matching Configure. Its original standard slot remains unconfigured.
    ///
    /// All caller-controlled inputs are validated before guest writes.
    pub fn update(&mut self, players: &[Pad]) -> Result<(), Error> {
        self.update_with_handheld(players, Pad::default())
    }

    /// Update eight standard players and a separate handheld input.
    ///
    /// This also permits eight simultaneous standard configurations while
    /// retaining the distinct handheld slot. Slot 9 receives the source's
    /// disconnected update on every frame.
    pub fn update_with_handheld(&mut self, players: &[Pad], handheld: Pad) -> Result<(), Error> {
        if players.len() != PLAYER_COUNT {
            return Err(Error::WrongPlayerCount(players.len()));
        }

        let unsupported = self.supported_styles & !IMPLEMENTED_STYLE_MASK;
        if unsupported != 0 {
            return Err(Error::InvalidStyleMask(unsupported));
        }

        handheld.validate()?;

        if !matches!(handheld.style, Style::None | Style::Handheld) {
            return Err(Error::InvalidHandheldStyle);
        }

        let mut slots = [Pad::default(); NPAD_COUNT];
        slots[HANDHELD_SLOT] = handheld;

        for (i, pad) in players.iter().copied().enumerate() {
            pad.validate()?;

            if pad.style == Style::Handheld {
                if slots[HANDHELD_SLOT].style != Style::None {
                    return Err(Error::DuplicateHandheld);
                }

                slots[HANDHELD_SLOT] = pad;
            } else {
                slots[i] = pad;
            }
        }

        for (i, pad) in slots[..=HANDHELD_SLOT].iter_mut().enumerate() {
            pad.style = self.remap(i, pad.style);
        }

        // Preflight all existing styles and ring headers before modifying
        // the image. The backing buffer is private and fixed in length.
        for i in 0..NPAD_COUNT {
            let slot = self.npad(i)?;
            Style::try_from(read32(slot, 0)?)?;

            for kind in COMMON_RINGS {
                let base = kind as usize;
                let ring = slot
                    .get(base..base + COMMON_RING_SIZE)
                    .ok_or(Error::Bounds)?;

                ring_header(ring)?;
            }

            let gc = slot
                .get(GC_TRIGGER_OFFSET..GC_TRIGGER_OFFSET + GC_RING_SIZE)
                .ok_or(Error::Bounds)?;

            ring_header(gc)?;
        }

        let region = window(&mut self.bytes, NPAD_OFFSET, NPAD_COUNT * NPAD_SIZE)?;

        for (slot, pad) in region.as_chunks_mut::<NPAD_SIZE>().0.iter_mut().zip(slots) {
            update_slot(slot, pad, self.docked)?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    fn active(style: Style) -> Pad {
        Pad::connected(style).unwrap()
    }

    #[test]
    fn initial_image_and_all_ten_slot_boundaries() {
        let hid = Hid::new();
        let b = hid.bytes();

        assert_eq!(b.len(), 0x40000);

        for at in [0x0008, 0x0408, 0x3408, 0x3808] {
            assert_eq!(u64_at(b, at), 17);
        }

        assert_eq!(u64_at(b, 0x3dc08), 0);

        let bases = [
            0x09a00, 0x0ea00, 0x13a00, 0x18a00, 0x1da00, 0x22a00, 0x27a00, 0x2ca00, 0x31a00,
            0x36a00,
        ];

        for (i, base) in bases.into_iter().enumerate() {
            let slot = hid.npad(i).unwrap();

            assert_eq!(slot.len(), 0x5000);
            assert_eq!(u32_at(b, base), 0);

            for ring in [
                0x0028, 0x0378, 0x06c8, 0x0a18, 0x0d68, 0x10b8, 0x1408, 0x1758, 0x1e60, 0x2568,
                0x2c70, 0x3378, 0x3a80, 0x4228,
            ] {
                assert_eq!(u64_at(b, base + ring + 8), 17);
                assert_eq!(u64_at(b, base + ring + 16), 0);
                assert_eq!(u64_at(b, base + ring + 24), 0);
            }

            assert!(slot[0x43f0..].iter().all(|&v| v == 0));
        }

        assert_eq!(u64_at(b, 0x3ac30), 17);
        assert!(b[0x3ba00..].iter().all(|&v| v == 0));
        assert_eq!(hid.npad(10), Err(Error::InvalidSlot(10)));
    }

    #[test]
    fn first_frame_exact_bytes_and_eighth_player() {
        let mut hid = Hid::new();
        let mut pads = [active(Style::FullKey); 8];

        for (i, pad) in pads.iter_mut().enumerate() {
            pad.buttons = 1u64 << i;
        }

        pads[0].buttons = 0x6000_0201;
        pads[0].left = [-2, 0x1234_5678];
        pads[0].right = [i32::MIN, i32::MAX];

        hid.update(&pads).unwrap();

        let b = hid.bytes();

        assert_eq!(u32_at(b, 0x9a00), 1);
        assert_eq!(u32_at(b, 0x9a04), 0);
        assert_eq!(u32_at(b, 0x9a0c), 0x828282);
        assert_eq!(u32_at(b, 0x9a10), 0x0f0f0f);
        assert_eq!(u32_at(b, 0x9a18), 0x0ab9e6);
        assert_eq!(u32_at(b, 0x9a20), 0xff3c28);

        assert_eq!(u64_at(b, 0x9a30), 17);
        assert_eq!(u64_at(b, 0x9a38), 1);
        assert_eq!(u64_at(b, 0x9a40), 1);

        // Physical entry zero is still empty after the first write.
        assert!(b[0x9a48..0x9a78].iter().all(|&v| v == 0));

        let expected: [u8; 48] = [
            // AtomicStorage.SamplingNumber
            1, 0, 0, 0, 0, 0, 0, 0, // NpadCommonState.SamplingNumber
            1, 0, 0, 0, 0, 0, 0, 0, // Buttons
            0x01, 0x02, 0x00, 0x60, 0, 0, 0, 0, // Left X and Y
            0xfe, 0xff, 0xff, 0xff, 0x78, 0x56, 0x34, 0x12, // Right X and Y
            0x00, 0x00, 0x00, 0x80, 0xff, 0xff, 0xff, 0x7f, // Connected, wired, reserved
            3, 0, 0, 0, 0, 0, 0, 0,
        ];

        assert_eq!(&b[0x9a78..0x9aa8], &expected);
        assert_eq!(&b[0xae58..0xae88], &expected);

        assert_eq!(u32_at(b, 0xdb88), 1);
        assert_eq!(u64_at(b, 0xdb90), 0x6838);
        assert_eq!(u32_at(b, 0xdb9c), 4);
        assert_eq!(u32_at(b, 0xdba0), 4);
        assert_eq!(u32_at(b, 0xdba4), 4);

        assert_eq!(u32_at(b, 0x2ca00), 1);
        assert_eq!(u64_at(b, 0x2ca88), 0x80);

        // Handheld and Unknown are both absent from this input frame.
        assert_eq!(u64_at(b, 0x31a40), 1);
        assert_eq!(u64_at(b, 0x36a40), 1);
        assert_eq!(u32_at(b, 0x31aa0), 0);
        assert_eq!(u32_at(b, 0x36aa0), 0);
    }

    #[test]
    fn style_specific_attributes_and_metadata() {
        let cases = [
            // style, physical slot, ring, device, properties, attributes, assignment
            (Style::FullKey, 0, 0x0028, 0x01, 0x6838, 0x03, 0),
            (Style::Handheld, 8, 0x0378, 0x0c, 0x6838, 0x03, 0),
            (Style::JoyDual, 0, 0x06c8, 0x30, 0x6838, 0x15, 0),
            (Style::JoyLeft, 0, 0x0a18, 0x10, 0x5038, 0x05, 1),
            (Style::JoyRight, 0, 0x0d68, 0x20, 0x3038, 0x11, 1),
            (Style::Palma, 0, 0x10b8, 0x40, 0x0038, 0x01, 0),
        ];

        for (style, slot, ring, device, props, attr, assignment) in cases {
            let mut hid = Hid::new();
            hid.supported_styles = 0x5f;

            let mut pads = [Pad::default(); 8];
            pads[0] = active(style);
            pads[0].buttons = 0x81;

            hid.update(&pads).unwrap();

            let b = hid.npad(slot).unwrap();

            assert_eq!(u32_at(b, 0), style as u32);
            assert_eq!(u32_at(b, 4), assignment);
            assert_eq!(u32_at(b, 0x4188), device);
            assert_eq!(u64_at(b, 0x4190), props);
            assert_eq!(u64_at(b, ring + 0x60), 0x81);
            assert_eq!(u32_at(b, ring + 0x78), attr);
            assert_eq!(u32_at(b, 0x1480), attr);

            for unused in [0x28, 0x378, 0x6c8, 0xa18, 0xd68, 0x10b8] {
                assert_eq!(u64_at(b, unused + 0x18), 1);

                if unused != ring {
                    assert_eq!(u64_at(b, unused + 0x58), 1);
                    assert_eq!(u64_at(b, unused + 0x60), 0);
                    assert_eq!(u32_at(b, unused + 0x78), 0);
                }
            }
        }
    }

    #[test]
    fn configured_missing_input_and_actual_disconnect_differ() {
        let mut hid = Hid::new();
        let mut pads = [Pad::default(); 8];

        pads[0] = active(Style::FullKey);
        pads[0].buttons = 1;

        hid.update(&pads).unwrap();

        pads[0].connected = false;
        hid.update(&pads).unwrap();

        let b = hid.npad(0).unwrap();

        assert_eq!(u32_at(b, 0), 1);
        assert_eq!(u64_at(b, 0x38), 2);
        assert_eq!(u64_at(b, 0x40), 2);
        assert_eq!(u64_at(b, 0xa8), 2);
        assert_eq!(u64_at(b, 0xb0), 2);
        assert_eq!(u64_at(b, 0xb8), 0);
        assert_eq!(u32_at(b, 0xd0), 0);

        // SystemExt retains its previous connected sample.
        assert_eq!(u64_at(b, 0x1418), 1);
        assert_eq!(u64_at(b, 0x1420), 1);
        assert_eq!(u64_at(b, 0x1468), 1);

        pads[0].connected = true;
        hid.update(&pads).unwrap();

        let b = hid.npad(0).unwrap();

        // Primary and mirror have independent sampling numbers.
        assert_eq!(u64_at(b, 0xd8), 3);
        assert_eq!(u64_at(b, 0xe0), 3);
        assert_eq!(u64_at(b, 0x1488), 2);
        assert_eq!(u64_at(b, 0x1490), 2);

        pads[0] = active(Style::JoyRight);
        hid.update(&pads).unwrap();

        let b = hid.npad(0).unwrap();

        assert_eq!(u32_at(b, 0), 16);
        assert_eq!(u64_at(b, 0x40), 1);
        assert_eq!(u64_at(b, 0x1420), 1);
        assert_eq!(u32_at(b, 0xde0), 0x11);

        pads[0] = Pad::default();
        hid.update(&pads).unwrap();

        let b = hid.npad(0).unwrap();

        assert_eq!(u32_at(b, 0), 0);
        assert_eq!(u32_at(b, 0x4188), 0);
        assert_eq!(u64_at(b, 0x4190), 0);
        assert_eq!(u32_at(b, 0x419c), 0);
        assert_eq!(u64_at(b, 0x40), 1);
        assert_eq!(u64_at(b, 0x1420), 0);
        assert_eq!(u64_at(b, 0x80), 1);
        assert_eq!(u32_at(b, 0xa0), 0);
    }

    #[test]
    fn seventeen_physical_entries_sixteen_visible_samples() {
        let mut hid = Hid::new();
        let mut pads = [Pad::default(); 8];

        pads[0] = active(Style::FullKey);

        for number in 1..=18u64 {
            pads[0].buttons = number;
            hid.update(&pads).unwrap();

            let b = hid.npad(0).unwrap();

            assert_eq!(u64_at(b, 0x38), number % 17);
            assert_eq!(u64_at(b, 0x40), number.min(16));
        }

        let b = hid.npad(0).unwrap();

        // After write 18, physical entries 0 and 1 contain 17 and 18.
        assert_eq!(u64_at(b, 0x48), 17);
        assert_eq!(u64_at(b, 0x78), 18);

        // Physical entry 2 still contains the now-invisible sample 2.
        assert_eq!(u64_at(b, 0xa8), 2);

        let entries: Vec<_> = hid
            .entries(0, CommonRing::FullKey, usize::MAX)
            .unwrap()
            .collect();

        assert_eq!(entries.len(), 16);

        for (age, entry) in entries.iter().enumerate() {
            let expected = 18 - age as u64;
            assert_eq!(u64_at(entry, 0), expected);
            assert_eq!(u64_at(entry, 8), expected);
            assert_eq!(u64_at(entry, 16), expected);
        }

        assert_eq!(
            hid.entries(0, CommonRing::FullKey, 3)
                .unwrap()
                .map(|entry| u64_at(entry, 8))
                .collect::<Vec<_>>(),
            vec![18, 17, 16]
        );

        assert_eq!(hid.entries(0, CommonRing::FullKey, 0).unwrap().len(), 0);
    }

    #[test]
    fn remapping_and_independent_handheld_configuration() {
        let mut hid = Hid::new();
        let mut pads = [active(Style::FullKey); 8];

        pads[0] = active(Style::JoyDual);

        hid.supported_styles = 0x1b; // No JoyDual, FullKey available.
        hid.update_with_handheld(&pads, active(Style::Handheld))
            .unwrap();

        assert_eq!(u32_at(hid.npad(0).unwrap(), 0), 1);
        assert_eq!(u32_at(hid.npad(7).unwrap(), 0), 1);
        assert_eq!(u32_at(hid.npad(8).unwrap(), 0), 2);

        hid.supported_styles = 0x1e; // No FullKey, JoyDual available.
        hid.docked = true;

        hid.update_with_handheld(&pads, active(Style::Handheld))
            .unwrap();

        assert_eq!(u32_at(hid.npad(7).unwrap(), 0), 4);

        // Docked mode removes the handheld configuration. Its submitted
        // state was marked updated, so no disconnected sample is added.
        let handheld = hid.npad(8).unwrap();
        assert_eq!(u32_at(handheld, 0), 0);
        assert_eq!(u64_at(handheld, 0x390), 0);

        hid.supported_players[0] = false;
        hid.update(&pads).unwrap();

        let first = hid.npad(0).unwrap();
        assert_eq!(u32_at(first, 0), 0);
        assert_eq!(u64_at(first, 0x40), 0);
    }

    #[test]
    fn explicit_trigger_and_battery_overrides() {
        let mut hid = Hid::new();
        let mut pads = [Pad::default(); 8];

        pads[0] = active(Style::FullKey);
        hid.update(&pads).unwrap();

        assert_eq!(u64_at(hid.bytes(), 0xdc40), 0);

        pads[0].triggers = Some(Triggers {
            sampling_number: 37,
            left: 0x1234_5678,
            right: u32::MAX,
        });
        pads[0].battery = Some([3, 2, 0]);

        hid.update(&pads).unwrap();

        let b = hid.bytes();

        assert_eq!(u64_at(b, 0xdc38), 1);
        assert_eq!(u64_at(b, 0xdc40), 1);
        assert_eq!(u64_at(b, 0xdc60), 37);
        assert_eq!(u64_at(b, 0xdc68), 37);
        assert_eq!(u32_at(b, 0xdc70), 0x1234_5678);
        assert_eq!(u32_at(b, 0xdc74), u32::MAX);

        assert_eq!(u32_at(b, 0xdb9c), 3);
        assert_eq!(u32_at(b, 0xdba0), 2);
        assert_eq!(u32_at(b, 0xdba4), 0);

        pads[0].triggers = None;
        pads[0].battery = None;

        hid.update(&pads).unwrap();

        assert_eq!(u64_at(hid.bytes(), 0xdc40), 1);
        assert_eq!(u32_at(hid.bytes(), 0xdb9c), 3);

        pads[0] = Pad::default();
        hid.update(&pads).unwrap();

        assert_eq!(u64_at(hid.bytes(), 0xdc40), 0);
        assert_eq!(u32_at(hid.bytes(), 0xdb9c), 0);
    }

    #[test]
    fn sampling_number_wraps_at_u64_max() {
        let mut slot = RESET_NPAD.to_vec();

        push_common(&mut slot, CommonRing::FullKey, [0; 0x28]).unwrap();

        write64(&mut slot, 0x78, u64::MAX).unwrap();
        write64(&mut slot, 0x80, u64::MAX).unwrap();

        push_common(&mut slot, CommonRing::FullKey, [0; 0x28]).unwrap();

        assert_eq!(u64_at(&slot, 0xa8), 0);
        assert_eq!(u64_at(&slot, 0xb0), 0);
        assert_eq!(u64_at(&slot, 0x38), 2);
        assert_eq!(u64_at(&slot, 0x40), 2);
    }

    #[test]
    fn malformed_public_inputs_do_not_change_image() {
        let mut hid = Hid::new();
        let original = hid.bytes().to_vec();
        let mut pads = [active(Style::FullKey); 8];

        assert_eq!(hid.update(&pads[..7]), Err(Error::WrongPlayerCount(7)));

        assert_eq!(
            hid.update(&[Pad::default(); 9]),
            Err(Error::WrongPlayerCount(9))
        );

        assert_eq!(Style::try_from(3), Err(Error::InvalidStyle(3)));
        assert_eq!(Style::try_from(32), Err(Error::InvalidStyle(32)));
        assert_eq!(Pad::connected(Style::None), Err(Error::MissingStyle));

        pads[7].buttons = 1u64 << 63;
        assert_eq!(hid.update(&pads), Err(Error::InvalidButtons(1u64 << 63)));

        pads[7].buttons = 0;
        pads[7].battery = Some([4, 5, 4]);
        assert_eq!(hid.update(&pads), Err(Error::InvalidBattery(5)));

        pads[7] = Pad {
            connected: true,
            ..Pad::default()
        };

        assert_eq!(hid.update(&pads), Err(Error::MissingStyle));

        pads[7] = active(Style::Handheld);
        pads[6] = active(Style::Handheld);

        assert_eq!(hid.update(&pads), Err(Error::DuplicateHandheld));

        assert_eq!(
            hid.update_with_handheld(&pads, active(Style::JoyLeft)),
            Err(Error::InvalidHandheldStyle)
        );

        hid.supported_styles = 0x8000_001f;

        assert_eq!(hid.update(&pads), Err(Error::InvalidStyleMask(0x8000_0000)));

        assert_eq!(hid.bytes(), original.as_slice());
    }

    #[test]
    fn malformed_ring_headers_and_short_buffers_are_rejected() {
        let mut short = [0u8; 7];

        assert_eq!(write64(&mut short, 0, 1), Err(Error::Bounds));
        assert_eq!(read64(&short, usize::MAX), Err(Error::Bounds));
        assert_eq!(write32(&mut short, usize::MAX, 1), Err(Error::Bounds));
        assert_eq!(short, [0; 7]);

        for (field, invalid) in [
            (0x28, 1u64),
            (0x30, 16),
            (0x38, 17),
            (0x40, 17),
            (0x38, u64::MAX),
        ] {
            let mut slot = RESET_NPAD.to_vec();
            write64(&mut slot, field, invalid).unwrap();
            let original = slot.clone();

            assert_eq!(
                push_common(&mut slot, CommonRing::FullKey, [0; 0x28]),
                Err(Error::InvalidRing)
            );

            assert_eq!(slot, original);
        }

        let mut hid = Hid::new();

        // Corrupt the eighth slot internally to exercise frame preflight.
        write64(&mut hid.bytes, 0x2ca38, 17).unwrap();

        let original = hid.bytes().to_vec();

        assert_eq!(
            hid.update(&[active(Style::FullKey); 8]),
            Err(Error::InvalidRing)
        );

        assert_eq!(hid.bytes(), original.as_slice());
    }
}
