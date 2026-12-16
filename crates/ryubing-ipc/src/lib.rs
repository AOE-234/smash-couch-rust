#![forbid(unsafe_code)]

//! Checked, little-endian HIPC and CMIF message codecs.
//!
//! Ported from the Ryubing / Ryujinx MIT reference source.
//! Copyright (c) Ryujinx Team and Contributors.
//!
//! All addresses are guest addresses. This crate only reads and writes byte
//! slices supplied by its caller. It never maps or dereferences guest memory.
//!
//! `Message` represents the transport, including the complete raw-word area.
//! `Request` interprets that area for service dispatch. `Reply` constructs
//! responses and `Response` decodes them using the expected service data size.
//!
//! Source calculations are identified by their original C# file names.

use std::fmt;

pub const SFCI: u32 = 0x4943_4653;
pub const SFCO: u32 = 0x4f43_4653;
pub const MAX_RAW_WORDS: usize = 0x3ff;
pub const MAX_DESCRIPTORS: usize = 15;
pub const MAX_RECEIVE_LIST: usize = 13;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Overflow,
    DestinationTooSmall,
    InvalidCount,
    InvalidAddress,
    InvalidSize,
    InvalidIndex,
    InvalidFlags,
    InvalidMode,
    InvalidPadding,
    InvalidMagic,
    InvalidDomain,
    InvalidMessageType,
    UnsupportedReceiveListOffset,
    UnsupportedProtocol,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Truncated => "truncated IPC message",
            Self::Overflow => "IPC offset or size overflow",
            Self::DestinationTooSmall => "IPC destination is too small",
            Self::InvalidCount => "IPC descriptor or object count is out of range",
            Self::InvalidAddress => "guest address does not fit its descriptor",
            Self::InvalidSize => "IPC size is out of range",
            Self::InvalidIndex => "static descriptor index is out of range",
            Self::InvalidFlags => "invalid or reserved IPC flags",
            Self::InvalidMode => "invalid HIPC buffer mode",
            Self::InvalidPadding => "invalid IPC alignment or padding",
            Self::InvalidMagic => "invalid CMIF magic",
            Self::InvalidDomain => "invalid CMIF domain message",
            Self::InvalidMessageType => "unexpected IPC message type",
            Self::UnsupportedReceiveListOffset => {
                "explicit HIPC receive-list offsets are unsupported"
            }
            Self::UnsupportedProtocol => "unsupported IPC protocol",
        };
        f.write_str(message)
    }
}

impl std::error::Error for Error {}

fn add(a: usize, b: usize) -> Result<usize> {
    a.checked_add(b).ok_or(Error::Overflow)
}

fn mul(a: usize, b: usize) -> Result<usize> {
    a.checked_mul(b).ok_or(Error::Overflow)
}

fn align4(n: usize) -> Result<usize> {
    Ok(add(n, 3)? & !3)
}

fn align2(n: usize) -> Result<usize> {
    Ok(add(n, 1)? & !1)
}

fn guest_end(address: u64, length: usize) -> Result<u64> {
    let length = u64::try_from(length).map_err(|_| Error::Overflow)?;
    address.checked_add(length).ok_or(Error::Overflow)
}

/// IpcMessage.cs, GetPadSize16. Alignment includes the guest TLS address.
fn pad16(tls: u64, offset: usize) -> Result<usize> {
    let position = guest_end(tls, offset)?;
    let padding = ((16 - (position & 15)) & 15) as usize;
    guest_end(position, padding)?;
    Ok(padding)
}

fn range(data: &[u8], offset: usize, length: usize) -> Result<&[u8]> {
    data.get(offset..add(offset, length)?)
        .ok_or(Error::Truncated)
}

fn check_count(count: usize, max: usize) -> Result<()> {
    if count > max {
        Err(Error::InvalidCount)
    } else {
        Ok(())
    }
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn zeros(out: &mut Vec<u8>, count: usize) -> Result<()> {
    out.resize(add(out.len(), count)?, 0);
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let bytes = range(self.bytes, self.pos, length)?;
        self.pos = add(self.pos, length)?;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| Error::Truncated)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn words(&mut self, count: usize) -> Result<Vec<u32>> {
        let bytes = self.take(mul(count, 4)?)?;
        let mut reader = Reader::new(bytes);
        (0..count).map(|_| reader.u32()).collect()
    }

    fn remaining(&self) -> &'a [u8] {
        // take() maintains pos <= bytes.len().
        &self.bytes[self.pos..]
    }
}

/// IpcMessageType.cs and CommandType.cs.
///
/// Unknown types remain representable at the transport layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MessageType(pub u16);

impl MessageType {
    pub const RESPONSE: Self = Self(0);
    pub const LEGACY_REQUEST: Self = Self(1);
    pub const CLOSE: Self = Self(2);
    pub const LEGACY_CONTROL: Self = Self(3);
    pub const REQUEST: Self = Self(4);
    pub const CONTROL: Self = Self(5);
    pub const REQUEST_WITH_CONTEXT: Self = Self(6);
    pub const CONTROL_WITH_CONTEXT: Self = Self(7);
    pub const TIPC_CLOSE: Self = Self(0x0f);

    pub const fn is_tipc(self) -> bool {
        self.0 >= Self::TIPC_CLOSE.0
    }

    pub const fn is_control(self) -> bool {
        matches!(self.0, 3 | 5 | 7)
    }

    pub const fn is_request(self) -> bool {
        matches!(self.0, 1 | 4 | 6)
    }
}

/// IpcHandleDesc.cs and SpecialHeader.cs.
///
/// Handles are represented by their exact unsigned 32-bit wire values.
/// Some(0) preserves the distinction between a zero PID and an absent PID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Handles {
    pub pid: Option<u64>,
    pub copy: Vec<u32>,
    pub moved: Vec<u32>,
}

impl Handles {
    fn read(reader: &mut Reader<'_>) -> Result<Self> {
        let word = reader.u32()?;
        if word & !0x1ff != 0 {
            return Err(Error::InvalidFlags);
        }

        let pid = if word & 1 != 0 {
            Some(reader.u64()?)
        } else {
            None
        };

        let copy = reader.words(((word >> 1) & 15) as usize)?;
        let moved = reader.words(((word >> 5) & 15) as usize)?;
        Ok(Self { pid, copy, moved })
    }

    fn write(&self, out: &mut Vec<u8>) -> Result<()> {
        check_count(self.copy.len(), 15)?;
        check_count(self.moved.len(), 15)?;

        let word = u32::from(self.pid.is_some())
            | ((self.copy.len() as u32) << 1)
            | ((self.moved.len() as u32) << 5);

        put32(out, word);
        if let Some(pid) = self.pid {
            put64(out, pid);
        }
        for &handle in self.copy.iter().chain(&self.moved) {
            put32(out, handle);
        }
        Ok(())
    }
}

/// IpcPtrBuffDesc.cs. The HLE layout preserves the full split 9-bit index.
/// HipcStaticDescriptor.cs exposes only its low four bits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaticDescriptor {
    pub address: u64,
    pub size: u64,
    pub index: u16,
}

impl StaticDescriptor {
    pub fn from_words(word0: u32, word1: u32) -> Self {
        let w = u64::from(word0);
        Self {
            address: u64::from(word1) | ((w << 20) & 0x0f_0000_0000) | ((w << 30) & 0x70_0000_0000),
            index: ((word0 & 0x3f) | ((word0 >> 3) & 0x1c0)) as u16,
            size: w >> 16,
        }
    }

    pub fn words(self) -> Result<[u32; 2]> {
        if self.address >= 1u64 << 39 {
            return Err(Error::InvalidAddress);
        }
        if self.size > u64::from(u16::MAX) {
            return Err(Error::InvalidSize);
        }
        if self.index > 0x1ff {
            return Err(Error::InvalidIndex);
        }

        let index = u32::from(self.index);
        let word0 = ((self.address >> 20) as u32 & 0xf000)
            | ((self.address >> 30) as u32 & 0x1c0)
            | (index & 0x3f)
            | ((index & 0x1c0) << 3)
            | ((self.size as u32) << 16);

        Ok([word0, self.address as u32])
    }

    pub const fn receive_index(self) -> u8 {
        (self.index & 15) as u8
    }
}

/// HipcBufferMode.cs. Wire mode 2 is explicitly invalid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum BufferMode {
    #[default]
    Normal = 0,
    NonSecure = 1,
    NonDevice = 3,
}

impl TryFrom<u32> for BufferMode {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        match value {
            0 => Ok(Self::Normal),
            1 => Ok(Self::NonSecure),
            3 => Ok(Self::NonDevice),
            _ => Err(Error::InvalidMode),
        }
    }
}

/// IpcBuffDesc.cs and HipcBufferDescriptor.cs.
///
/// Word 2 contains mode bits 0..1, address bits 36..38 in bits 2..4,
/// size bits 32..35 in bits 24..27 and address bits 32..35 in bits 28..31.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferDescriptor {
    pub address: u64,
    pub size: u64,
    pub mode: BufferMode,
}

impl BufferDescriptor {
    pub fn from_words(word0: u32, word1: u32, word2: u32) -> Result<Self> {
        if word2 & 0x00ff_ffe0 != 0 {
            return Err(Error::InvalidFlags);
        }

        let w = u64::from(word2);
        Ok(Self {
            address: u64::from(word1) | ((w << 4) & 0x0f_0000_0000) | ((w << 34) & 0x70_0000_0000),
            size: u64::from(word0) | ((w << 8) & 0x0f_0000_0000),
            mode: BufferMode::try_from(word2 & 3)?,
        })
    }

    pub fn words(self) -> Result<[u32; 3]> {
        if self.address >= 1u64 << 39 {
            return Err(Error::InvalidAddress);
        }
        if self.size >= 1u64 << 36 {
            return Err(Error::InvalidSize);
        }

        let word2 = self.mode as u32
            | ((self.address >> 34) as u32 & 0x1c)
            | (((self.size >> 32) as u32) << 24)
            | ((self.address >> 4) as u32 & 0xf000_0000);

        Ok([self.size as u32, self.address as u32, word2])
    }
}

/// IpcRecvListBuffDesc.cs and HipcReceiveListEntry.cs.
/// The low 48 bits hold the guest address and the high 16 hold the size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiveEntry {
    pub address: u64,
    pub size: u64,
}

impl ReceiveEntry {
    pub const fn unpack(value: u64) -> Self {
        Self {
            address: value & 0x0000_ffff_ffff_ffff,
            size: value >> 48,
        }
    }

    pub fn pack(self) -> Result<u64> {
        if self.address >= 1u64 << 48 {
            return Err(Error::InvalidAddress);
        }
        if self.size > u64::from(u16::MAX) {
            return Err(Error::InvalidSize);
        }
        Ok(self.address | (self.size << 48))
    }
}

/// HipcMessage.cs and IpcMessage.cs.
/// Modes 0 and 1 consume no entries. Mode 2 consumes one automatic entry.
/// Modes 3 through 15 consume mode - 2 explicit entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReceiveList {
    #[default]
    None,
    ModeOne,
    Auto(ReceiveEntry),
    Explicit(Vec<ReceiveEntry>),
}

impl ReceiveList {
    pub fn entries(&self) -> &[ReceiveEntry] {
        match self {
            Self::None | Self::ModeOne => &[],
            Self::Auto(entry) => std::slice::from_ref(entry),
            Self::Explicit(entries) => entries,
        }
    }

    pub fn mode(&self) -> Result<u32> {
        match self {
            Self::None => Ok(0),
            Self::ModeOne => Ok(1),
            Self::Auto(_) => Ok(2),
            Self::Explicit(entries) => {
                if entries.is_empty() {
                    return Err(Error::InvalidCount);
                }
                check_count(entries.len(), MAX_RECEIVE_LIST)?;
                Ok(entries.len() as u32 + 2)
            }
        }
    }

    fn read(reader: &mut Reader<'_>, mode: u32) -> Result<Self> {
        match mode {
            0 => Ok(Self::None),
            1 => Ok(Self::ModeOne),
            2 => Ok(Self::Auto(ReceiveEntry::unpack(reader.u64()?))),
            3..=15 => {
                let entries = (0..mode - 2)
                    .map(|_| reader.u64().map(ReceiveEntry::unpack))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Self::Explicit(entries))
            }
            _ => Err(Error::InvalidFlags),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Descriptors {
    /// None means that the special header is absent.
    pub handles: Option<Handles>,
    pub statics: Vec<StaticDescriptor>,
    pub send: Vec<BufferDescriptor>,
    pub receive: Vec<BufferDescriptor>,
    pub exchange: Vec<BufferDescriptor>,
    pub receive_list: ReceiveList,
}

impl Descriptors {
    /// IpcMessage.cs, GetBufferType0x21.
    pub fn input_buffer(&self, index: usize) -> Option<(u64, u64)> {
        self.statics
            .get(index)
            .filter(|d| d.address != 0)
            .map(|d| (d.address, d.size))
            .or_else(|| self.send.get(index).map(|d| (d.address, d.size)))
    }

    /// IpcMessage.cs, GetBufferType0x22.
    pub fn output_buffer(&self, index: usize) -> Option<(u64, u64)> {
        self.receive_list
            .entries()
            .get(index)
            .filter(|d| d.address != 0)
            .map(|d| (d.address, d.size))
            .or_else(|| self.receive.get(index).map(|d| (d.address, d.size)))
    }

    fn prefix(&self, kind: MessageType, words: usize) -> Result<Vec<u8>> {
        for count in [
            self.statics.len(),
            self.send.len(),
            self.receive.len(),
            self.exchange.len(),
        ] {
            check_count(count, MAX_DESCRIPTORS)?;
        }
        if words > MAX_RAW_WORDS {
            return Err(Error::InvalidSize);
        }

        // Header.cs. Each descriptor count occupies one nibble.
        let word0 = u32::from(kind.0)
            | ((self.statics.len() as u32) << 16)
            | ((self.send.len() as u32) << 20)
            | ((self.receive.len() as u32) << 24)
            | ((self.exchange.len() as u32) << 28);

        let word1 = words as u32
            | (self.receive_list.mode()? << 10)
            | (u32::from(self.handles.is_some()) << 31);

        let mut out = Vec::new();
        put32(&mut out, word0);
        put32(&mut out, word1);

        if let Some(handles) = &self.handles {
            handles.write(&mut out)?;
        }

        // HipcMessage.cs, CreateMessageData.
        for descriptor in &self.statics {
            for word in descriptor.words()? {
                put32(&mut out, word);
            }
        }
        for descriptor in self.send.iter().chain(&self.receive).chain(&self.exchange) {
            for word in descriptor.words()? {
                put32(&mut out, word);
            }
        }
        Ok(out)
    }
}

/// An owned transport message. `raw_words` includes leading alignment,
/// service data, trailing padding and any pointer-size table.
///
/// Use `Message::decode` for TLS buffers that may have unused bytes after
/// the message. The returned length identifies the consumed wire bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub kind: MessageType,
    pub descriptors: Descriptors,
    pub raw_words: Vec<u8>,
}

impl Message {
    pub fn decode(input: &[u8], tls: u64) -> Result<(Self, usize)> {
        let mut reader = Reader::new(input);
        let word0 = reader.u32()?;
        let word1 = reader.u32()?;

        // Header.cs defines bits 20..30, but neither supplied message
        // implementation gives an explicit-offset placement algorithm.
        if word1 & 0x000f_c000 != 0 {
            return Err(Error::InvalidFlags);
        }
        if word1 & 0x7ff0_0000 != 0 {
            return Err(Error::UnsupportedReceiveListOffset);
        }

        let kind = MessageType(word0 as u16);
        let count = |shift: u32| ((word0 >> shift) & 15) as usize;
        let handles = if word1 >> 31 != 0 {
            Some(Handles::read(&mut reader)?)
        } else {
            None
        };

        let mut statics = Vec::with_capacity(count(16));
        for _ in 0..count(16) {
            statics.push(StaticDescriptor::from_words(reader.u32()?, reader.u32()?));
        }

        fn buffers(reader: &mut Reader<'_>, count: usize) -> Result<Vec<BufferDescriptor>> {
            let mut result = Vec::with_capacity(count);
            for _ in 0..count {
                result.push(BufferDescriptor::from_words(
                    reader.u32()?,
                    reader.u32()?,
                    reader.u32()?,
                )?);
            }
            Ok(result)
        }

        let send = buffers(&mut reader, count(20))?;
        let receive = buffers(&mut reader, count(24))?;
        let exchange = buffers(&mut reader, count(28))?;

        // IpcMessage.cs computes the receive-list position before
        // removing the leading CMIF alignment from the raw data.
        let raw_len = mul((word1 & 0x3ff) as usize, 4)?;
        if raw_len != 0 && !kind.is_tipc() && pad16(tls, reader.pos)? > raw_len {
            return Err(Error::InvalidPadding);
        }
        let raw_words = reader.take(raw_len)?.to_vec();
        let receive_list = ReceiveList::read(&mut reader, (word1 >> 10) & 15)?;
        let consumed = reader.pos;
        guest_end(tls, consumed)?;

        Ok((
            Self {
                kind,
                descriptors: Descriptors {
                    handles,
                    statics,
                    send,
                    receive,
                    exchange,
                    receive_list,
                },
                raw_words,
            },
            consumed,
        ))
    }

    /// The raw payload after leading CMIF alignment. As in IpcMessage.cs,
    /// trailing padding remains visible because HIPC does not encode a
    /// separate byte length for the service payload.
    pub fn payload(&self, tls: u64) -> Result<&[u8]> {
        self.validate_words()?;
        if self.raw_words.is_empty() || self.kind.is_tipc() {
            return Ok(&self.raw_words);
        }

        let prefix = self
            .descriptors
            .prefix(self.kind, self.raw_words.len() / 4)?;
        let padding = pad16(tls, prefix.len())?;
        self.raw_words.get(padding..).ok_or(Error::InvalidPadding)
    }

    fn validate_words(&self) -> Result<()> {
        if self.raw_words.len() % 4 != 0 || self.raw_words.len() / 4 > MAX_RAW_WORDS {
            return Err(Error::InvalidSize);
        }
        Ok(())
    }

    /// Encode an existing raw-word area without adding another layer of
    /// padding. Use `from_payload` to construct a new aligned message.
    pub fn encode(&self, tls: u64) -> Result<Vec<u8>> {
        self.validate_words()?;
        let mut out = self
            .descriptors
            .prefix(self.kind, self.raw_words.len() / 4)?;

        if !self.kind.is_tipc()
            && !self.raw_words.is_empty()
            && pad16(tls, out.len())? > self.raw_words.len()
        {
            return Err(Error::InvalidPadding);
        }

        out.extend_from_slice(&self.raw_words);
        for entry in self.descriptors.receive_list.entries() {
            put64(&mut out, entry.pack()?);
        }
        guest_end(tls, out.len())?;
        Ok(out)
    }

    /// IpcMessage.cs, GetStream and GetStreamTipc.
    ///
    /// CMIF reserves 16 bytes of combined leading and trailing padding.
    /// TIPC has no such reservation. Its last partial word is zero-filled
    /// so the emitted slice contains every advertised raw word.
    pub fn from_payload(
        kind: MessageType,
        descriptors: Descriptors,
        payload: &[u8],
        tls: u64,
    ) -> Result<Self> {
        let rounded = align4(payload.len())?;
        let length = add(rounded, if kind.is_tipc() { 0 } else { 16 })?;
        if length / 4 > MAX_RAW_WORDS {
            return Err(Error::InvalidSize);
        }

        let prefix = descriptors.prefix(kind, length / 4)?;
        let leading = if kind.is_tipc() {
            0
        } else {
            pad16(tls, prefix.len())?
        };

        let mut raw_words = Vec::with_capacity(length);
        zeros(&mut raw_words, leading)?;
        raw_words.extend_from_slice(payload);
        raw_words.resize(length, 0);

        let message = Self {
            kind,
            descriptors,
            raw_words,
        };
        let list_size = mul(message.descriptors.receive_list.entries().len(), 8)?;
        guest_end(tls, add(add(prefix.len(), length)?, list_size)?)?;
        for entry in message.descriptors.receive_list.entries() {
            entry.pack()?;
        }
        Ok(message)
    }

    /// Atomic with respect to validation and destination capacity.
    pub fn write(&self, output: &mut [u8], tls: u64) -> Result<usize> {
        copy_message(output, &self.encode(tls)?)
    }
}

fn copy_message(output: &mut [u8], bytes: &[u8]) -> Result<usize> {
    let destination = output
        .get_mut(..bytes.len())
        .ok_or(Error::DestinationTooSmall)?;
    destination.copy_from_slice(bytes);
    Ok(bytes.len())
}

/// CmifInHeader.cs and CmifOutHeader.cs.
/// The third word is a command ID on input and a result on output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CmifHeader {
    pub version: u32,
    pub value: u32,
    pub token: u32,
}

impl CmifHeader {
    fn read(reader: &mut Reader<'_>, magic: u32) -> Result<Self> {
        if reader.u32()? != magic {
            return Err(Error::InvalidMagic);
        }
        Ok(Self {
            version: reader.u32()?,
            value: reader.u32()?,
            token: reader.u32()?,
        })
    }

    fn write(self, out: &mut Vec<u8>, magic: u32) {
        put32(out, magic);
        put32(out, self.version);
        put32(out, self.value);
        put32(out, self.token);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Command,
    Control,
    CloseSession,
    CloseDomain,
    Tipc,
    TipcClose,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Domain {
    pub object_id: u32,
    pub token: u32,
    pub objects: Vec<u32>,
}

/// Information supplied by the service's command schema.
///
/// Ordinary CMIF requests do not advertise their exact service byte count.
/// Domain requests do advertise it. Pointer-size entries are separate from
/// fixed-size output pointers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestLayout {
    pub domain: bool,
    pub data_size: Option<usize>,
    pub out_pointer_sizes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub message_type: MessageType,
    pub kind: RequestKind,
    pub command_id: Option<u32>,
    pub version: u32,
    pub token: u32,
    pub domain: Option<Domain>,
    pub descriptors: Descriptors,
    /// Exact for domain requests or when RequestLayout::data_size is given.
    /// Otherwise includes any unidentifiable transport tail.
    pub data: Vec<u8>,
    pub out_pointer_sizes: Vec<u16>,
    pub consumed: usize,
}

impl Request {
    pub fn decode(input: &[u8], tls: u64, domain: bool) -> Result<Self> {
        Self::decode_with_layout(
            input,
            tls,
            RequestLayout {
                domain,
                ..RequestLayout::default()
            },
        )
    }

    pub fn decode_with_layout(input: &[u8], tls: u64, layout: RequestLayout) -> Result<Self> {
        let (message, consumed) = Message::decode(input, tls)?;
        let kind = message.kind;
        let payload = message.payload(tls)?;

        let mut request = Self {
            message_type: kind,
            kind: RequestKind::Command,
            command_id: None,
            version: 0,
            token: 0,
            domain: None,
            descriptors: Descriptors::default(),
            data: Vec::new(),
            out_pointer_sizes: Vec::new(),
            consumed,
        };

        if kind == MessageType::CLOSE || kind == MessageType::TIPC_CLOSE {
            request.kind = if kind == MessageType::CLOSE {
                RequestKind::CloseSession
            } else {
                RequestKind::TipcClose
            };
            request.data = payload.to_vec();
        } else if kind.is_tipc() {
            // IpcMessage.cs supplies framing, but no TIPC command mapping.
            request.kind = RequestKind::Tipc;
            let size = layout.data_size.unwrap_or(payload.len());
            request.data = range(payload, 0, size)?.to_vec();
        } else {
            if !kind.is_request() && !kind.is_control() {
                return Err(Error::InvalidMessageType);
            }

            request.kind = if kind.is_control() {
                RequestKind::Control
            } else {
                RequestKind::Command
            };

            let is_domain = layout.domain && !kind.is_control();
            let mut reader = Reader::new(payload);
            let mut exact_size = layout.data_size;
            let mut object_count = 0usize;
            let mut domain_payload_size = None;

            if is_domain {
                // CmifDomainInHeader.cs. DataSize includes the SFCI header,
                // but excludes the domain header and input object IDs.
                let operation = reader.u8()?;
                object_count = usize::from(reader.u8()?);
                let size = usize::from(reader.u16()?);
                let object_id = reader.u32()?;
                if reader.u32()? != 0 {
                    return Err(Error::InvalidPadding);
                }
                let token = reader.u32()?;

                request.domain = Some(Domain {
                    object_id,
                    token,
                    objects: Vec::new(),
                });

                match operation {
                    1 => {
                        let data_size = size.checked_sub(16).ok_or(Error::InvalidDomain)?;
                        if let Some(expected) = exact_size {
                            if expected != data_size {
                                return Err(Error::InvalidSize);
                            }
                        }
                        exact_size = Some(data_size);
                        domain_payload_size = Some(size);
                    }
                    2 => {
                        if size != 0 || object_count != 0 {
                            return Err(Error::InvalidDomain);
                        }
                        request.kind = RequestKind::CloseDomain;
                    }
                    _ => return Err(Error::InvalidDomain),
                }
            }

            if request.kind != RequestKind::CloseDomain {
                let header = CmifHeader::read(&mut reader, SFCI)?;
                request.command_id = Some(header.value);
                request.version = header.version;
                request.token = header.token;

                let size = exact_size.unwrap_or(reader.remaining().len());
                request.data = reader.take(size)?.to_vec();

                if let Some(domain_size) = domain_payload_size {
                    // CmifMessage.cs, CreateRequest. Input objects begin
                    // after the payload rounded upward to a whole word.
                    let alignment = align4(domain_size)? - domain_size;
                    reader.take(alignment)?;
                    let objects = reader.words(object_count)?;
                    request.domain.as_mut().ok_or(Error::InvalidDomain)?.objects = objects;
                }

                if layout.out_pointer_sizes != 0 {
                    let size = exact_size.ok_or(Error::InvalidSize)?;
                    check_count(
                        layout.out_pointer_sizes,
                        message.descriptors.receive_list.entries().len(),
                    )?;

                    // CmifMessage.cs computes this offset from the start
                    // of DataWordsPadded, before removing leading padding.
                    let domain_bytes = if is_domain {
                        add(16, mul(object_count, 4)?)?
                    } else {
                        0
                    };
                    let offset = align2(add(add(32, domain_bytes)?, size)?)?;
                    let leading = message.raw_words.len() - payload.len();
                    if offset < add(leading, reader.pos)? {
                        return Err(Error::InvalidSize);
                    }
                    let table = range(
                        &message.raw_words,
                        offset,
                        mul(layout.out_pointer_sizes, 2)?,
                    )?;
                    let mut table_reader = Reader::new(table);
                    for _ in 0..layout.out_pointer_sizes {
                        request.out_pointer_sizes.push(table_reader.u16()?);
                    }
                }
            }
        }

        request.descriptors = message.descriptors;
        Ok(request)
    }

    /// Construct a CMIF reply with the appropriate domain envelope.
    /// Version and token are explicit reply fields and default to zero.
    pub fn reply(&self, result: u32) -> Result<Reply> {
        match self.kind {
            RequestKind::Command | RequestKind::Control | RequestKind::CloseDomain => Ok(Reply {
                result,
                domain: self.domain.is_some(),
                ..Reply::default()
            }),
            _ => Err(Error::UnsupportedProtocol),
        }
    }
}

/// CmifMessage.cs, CreateRequest. This builder accepts already-selected
/// descriptors so address selection remains the kernel caller's responsibility.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Command {
    pub command_id: u32,
    pub context: u32,
    pub control: bool,
    pub domain: Option<Domain>,
    pub data: Vec<u8>,
    pub descriptors: Descriptors,
    pub out_pointer_sizes: Vec<u16>,
}

impl Command {
    pub fn message(&self, tls: u64) -> Result<Message> {
        if self.control && self.domain.is_some() {
            return Err(Error::InvalidDomain);
        }

        let kind = match (self.control, self.context != 0) {
            (false, false) => MessageType::REQUEST,
            (false, true) => MessageType::REQUEST_WITH_CONTEXT,
            (true, false) => MessageType::CONTROL,
            (true, true) => MessageType::CONTROL_WITH_CONTEXT,
        };

        let object_count = self.domain.as_ref().map_or(0, |d| d.objects.len());
        check_count(object_count, u8::MAX as usize)?;
        check_count(self.out_pointer_sizes.len(), MAX_RECEIVE_LIST)?;
        check_count(
            self.out_pointer_sizes.len(),
            self.descriptors.receive_list.entries().len(),
        )?;

        let payload_size = add(16, self.data.len())?;
        let domain_size = if self.domain.is_some() {
            add(16, mul(object_count, 4)?)?
        } else {
            0
        };

        // Initial 16-byte alignment allowance, optional domain header and
        // IDs, SFCI header and service bytes, then the u16 size table.
        let table_offset = align2(add(add(16, domain_size)?, payload_size)?)?;
        let total = align4(add(table_offset, mul(self.out_pointer_sizes.len(), 2)?)?)?;
        if total / 4 > MAX_RAW_WORDS {
            return Err(Error::InvalidSize);
        }

        let prefix = self.descriptors.prefix(kind, total / 4)?;
        let leading = pad16(tls, prefix.len())?;
        let mut raw = Vec::with_capacity(total);
        zeros(&mut raw, leading)?;

        if let Some(domain) = &self.domain {
            if domain.object_id == 0 || domain.token != self.context {
                return Err(Error::InvalidDomain);
            }
            let size = u16::try_from(payload_size).map_err(|_| Error::InvalidSize)?;
            raw.push(1);
            raw.push(object_count as u8);
            raw.extend_from_slice(&size.to_le_bytes());
            put32(&mut raw, domain.object_id);
            put32(&mut raw, 0);
            put32(&mut raw, self.context);
        }

        CmifHeader {
            version: u32::from(self.context != 0),
            value: self.command_id,
            token: if self.domain.is_some() {
                0
            } else {
                self.context
            },
        }
        .write(&mut raw, SFCI);

        raw.extend_from_slice(&self.data);
        if let Some(domain) = &self.domain {
            zeros(&mut raw, align4(payload_size)? - payload_size)?;
            for &object in &domain.objects {
                put32(&mut raw, object);
            }
        }

        if raw.len() > total || (!self.out_pointer_sizes.is_empty() && raw.len() > table_offset) {
            return Err(Error::InvalidSize);
        }
        if !self.out_pointer_sizes.is_empty() {
            raw.resize(table_offset, 0);
            for &size in &self.out_pointer_sizes {
                raw.extend_from_slice(&size.to_le_bytes());
            }
        }
        raw.resize(total, 0);

        let message = Message {
            kind,
            descriptors: self.descriptors.clone(),
            raw_words: raw,
        };
        // Validate receive entries and the complete guest address range.
        message.encode(tls)?;
        Ok(message)
    }

    pub fn write(&self, output: &mut [u8], tls: u64) -> Result<usize> {
        self.message(tls)?.write(output, tls)
    }
}

/// CMIF reply builder. The default uses HipcMessage.cs, WriteResponse,
/// with no receive list. Set receive_list to Auto for IpcMessage.cs,
/// GetStream's single packed receive-list entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    pub result: u32,
    pub version: u32,
    pub token: u32,
    pub domain: bool,
    pub objects: Vec<u32>,
    pub data: Vec<u8>,
    pub handles: Option<Handles>,
    pub statics: Vec<StaticDescriptor>,
    pub receive_list: ReceiveList,
}

impl Reply {
    pub fn message(&self, tls: u64) -> Result<Message> {
        if !self.domain && !self.objects.is_empty() {
            return Err(Error::InvalidDomain);
        }

        let object_bytes = mul(self.objects.len(), 4)?;
        let header_bytes = if self.domain { 32 } else { 16 };
        let payload_size = add(add(header_bytes, self.data.len())?, object_bytes)?;
        if add(align4(payload_size)?, 16)? / 4 > MAX_RAW_WORDS {
            return Err(Error::InvalidSize);
        }

        check_count(self.statics.len(), MAX_DESCRIPTORS)?;
        self.receive_list.mode()?;
        if let Some(handles) = &self.handles {
            check_count(handles.copy.len(), 15)?;
            check_count(handles.moved.len(), 15)?;
        }

        let mut payload = Vec::with_capacity(payload_size);
        if self.domain {
            // CmifDomainOutHeader.cs. Count followed by three zero words.
            let count = u32::try_from(self.objects.len()).map_err(|_| Error::InvalidCount)?;
            put32(&mut payload, count);
            zeros(&mut payload, 12)?;
        }

        CmifHeader {
            version: self.version,
            value: self.result,
            token: self.token,
        }
        .write(&mut payload, SFCO);

        payload.extend_from_slice(&self.data);
        // CmifMessage.cs, ParseResponse locates IDs immediately after the
        // expected service data size, without rounding that size upward.
        for &object in &self.objects {
            put32(&mut payload, object);
        }

        let descriptors = Descriptors {
            handles: self.handles.clone(),
            statics: self.statics.clone(),
            receive_list: self.receive_list.clone(),
            ..Descriptors::default()
        };

        Message::from_payload(MessageType::RESPONSE, descriptors, &payload, tls)
    }

    /// Write only the message bytes and leave the unused TLS tail intact.
    /// A failed write leaves the destination unchanged.
    pub fn write(&self, output: &mut [u8], tls: u64) -> Result<usize> {
        self.message(tls)?.write(output, tls)
    }

    pub fn encode(&self, tls: u64) -> Result<Vec<u8>> {
        self.message(tls)?.encode(tls)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub result: u32,
    pub version: u32,
    pub token: u32,
    pub domain: bool,
    pub objects: Vec<u32>,
    pub data: Vec<u8>,
    pub descriptors: Descriptors,
    pub consumed: usize,
}

impl Response {
    /// CmifMessage.cs, ParseResponse.
    ///
    /// The caller supplies the expected successful service data length.
    /// A nonzero result is returned directly without requiring success-only
    /// data or objects. The transport descriptors remain inspectable.
    pub fn decode(input: &[u8], tls: u64, domain: bool, data_size: usize) -> Result<Self> {
        let (message, consumed) = Message::decode(input, tls)?;
        if message.kind != MessageType::RESPONSE {
            return Err(Error::InvalidMessageType);
        }

        let mut reader = Reader::new(message.payload(tls)?);
        let count = if domain {
            let count = usize::try_from(reader.u32()?).map_err(|_| Error::Overflow)?;
            if reader.take(12)?.iter().any(|&byte| byte != 0) {
                return Err(Error::InvalidPadding);
            }
            count
        } else {
            0
        };

        let header = CmifHeader::read(&mut reader, SFCO)?;
        let (data, objects) = if header.value == 0 {
            let data = reader.take(data_size)?.to_vec();
            let objects = reader.words(count)?;
            (data, objects)
        } else {
            // ParseResponse returns the error before consuming service data.
            // Still reject an impossible advertised object count.
            if mul(count, 4)? > reader.remaining().len() {
                return Err(Error::Truncated);
            }
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            result: header.value,
            version: header.version,
            token: header.token,
            domain,
            objects,
            data,
            descriptors: message.descriptors,
            consumed,
        })
    }

    pub fn handles(&self) -> Option<&Handles> {
        self.descriptors.handles.as_ref()
    }
}

/// TIPC transport writer based on IpcMessage.cs, GetStreamTipc.
///
/// The caller supplies the actual type and raw protocol bytes. The extract
/// does not define TIPC command numbering or a TIPC service result header.
pub fn write_tipc(
    output: &mut [u8],
    tls: u64,
    kind: MessageType,
    handles: Option<Handles>,
    data: &[u8],
) -> Result<usize> {
    if !kind.is_tipc() {
        return Err(Error::InvalidMessageType);
    }

    Message::from_payload(
        kind,
        Descriptors {
            handles,
            ..Descriptors::default()
        },
        data,
        tls,
    )?
    .write(output, tls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn static_descriptor_known_bits() {
        let descriptor = StaticDescriptor {
            address: 0x5a_1234_5678,
            size: 0xbeef,
            index: 0x1ab,
        };

        // Address nibble A, upper address bits 5, split index 0x1ab.
        // A000 | 0140 | 0C00 | 002B = AD6B.
        assert_eq!(descriptor.words().unwrap(), [0xbeef_ad6b, 0x1234_5678]);
        assert_eq!(
            StaticDescriptor::from_words(0xbeef_ad6b, 0x1234_5678),
            descriptor
        );
        assert_eq!(descriptor.receive_index(), 11);
    }

    #[test]
    fn buffer_descriptor_known_bits() {
        let descriptor = BufferDescriptor {
            address: 0x5a_1234_5678,
            size: 0x0b_8765_4321,
            mode: BufferMode::NonDevice,
        };

        // Address A and size B form the high byte. 5 << 2 | 3 = 0x17.
        assert_eq!(
            descriptor.words().unwrap(),
            [0x8765_4321, 0x1234_5678, 0xab00_0017]
        );
        assert_eq!(
            BufferDescriptor::from_words(0x8765_4321, 0x1234_5678, 0xab00_0017).unwrap(),
            descriptor
        );
    }

    #[test]
    fn receive_entry_known_bits() {
        let entry = ReceiveEntry {
            address: 0xabcd_1234_5678,
            size: 0x9876,
        };
        assert_eq!(entry.pack().unwrap(), 0x9876_abcd_1234_5678);
        assert_eq!(ReceiveEntry::unpack(0x9876_abcd_1234_5678), entry);
    }

    #[test]
    fn hand_computed_cmif_request() {
        // TLS 0x1000. Header ends at +8. SFCI begins at +16.
        // Nine raw words = 8 leading + 16 SFCI + 4 data + 8 trailing.
        let bytes = words(&[4, 9, 0, 0, 0x4943_4653, 0, 0x123, 0, 0xdead_beef, 0, 0]);

        let request = Request::decode_with_layout(
            &bytes,
            0x1000,
            RequestLayout {
                data_size: Some(4),
                ..RequestLayout::default()
            },
        )
        .unwrap();

        assert_eq!(request.command_id, Some(0x123));
        assert_eq!(request.data, 0xdead_beefu32.to_le_bytes());
        assert_eq!(request.consumed, 44);

        let command = Command {
            command_id: 0x123,
            data: 0xdead_beefu32.to_le_bytes().to_vec(),
            ..Command::default()
        };
        assert_eq!(
            command.message(0x1000).unwrap().encode(0x1000).unwrap(),
            bytes
        );
    }

    #[test]
    fn special_header_pid_handles_and_all_descriptor_classes() {
        // Header counts X=1, A=1, B=1, W=1.
        // Special word 0x23 means PID, one copy, one move.
        // Auto receive-list mode and no raw words.
        let bytes = words(&[
            0x1111_0004,
            0x8000_0800,
            0x23,
            0x5566_7788,
            0x1122_3344,
            7,
            9,
            0x0020_0003,
            0x1000,
            0x40,
            0x2000,
            0,
            0x50,
            0x3000,
            1,
            0x60,
            0x4000,
            3,
            0x5000,
            0x0070_0000,
        ]);

        let (message, consumed) = Message::decode(&bytes, 0).unwrap();
        assert_eq!(consumed, 80);

        let d = &message.descriptors;
        let handles = d.handles.as_ref().unwrap();
        assert_eq!(handles.pid, Some(0x1122_3344_5566_7788));
        assert_eq!(handles.copy, [7]);
        assert_eq!(handles.moved, [9]);
        assert_eq!(d.input_buffer(0), Some((0x1000, 0x20)));
        assert_eq!(d.output_buffer(0), Some((0x5000, 0x70)));
        assert_eq!(d.receive[0].mode, BufferMode::NonSecure);
        assert_eq!(d.exchange[0].mode, BufferMode::NonDevice);
        assert_eq!(message.encode(0).unwrap(), bytes);

        for end in 0..bytes.len() {
            assert!(Message::decode(&bytes[..end], 0).is_err());
        }
    }

    #[test]
    fn null_static_falls_back_to_mapped_buffer() {
        let mapped = BufferDescriptor {
            address: 0x1234,
            size: 32,
            ..BufferDescriptor::default()
        };
        let d = Descriptors {
            statics: vec![StaticDescriptor::default()],
            send: vec![mapped],
            receive: vec![mapped],
            receive_list: ReceiveList::Auto(ReceiveEntry::default()),
            ..Descriptors::default()
        };
        assert_eq!(d.input_buffer(0), Some((0x1234, 32)));
        assert_eq!(d.output_buffer(0), Some((0x1234, 32)));
        assert_eq!(d.input_buffer(1), None);
    }

    #[test]
    fn tls_relative_alignment_and_explicit_list() {
        let d = Descriptors {
            receive_list: ReceiveList::Explicit(vec![
                ReceiveEntry {
                    address: 0x100,
                    size: 5,
                },
                ReceiveEntry {
                    address: 0x200,
                    size: 6,
                },
            ]),
            ..Descriptors::default()
        };

        // TLS + 8 = 0x100c, so the leading prefix is four bytes.
        let message = Message::from_payload(MessageType::REQUEST, d, &[1, 2, 3], 0x1004).unwrap();

        let bytes = message.encode(0x1004).unwrap();
        assert_eq!(&bytes[..8], &words(&[4, 0x1005]));
        assert_eq!(&bytes[12..15], &[1, 2, 3]);
        assert_eq!(&bytes[28..36], &0x0005_0000_0000_0100u64.to_le_bytes());
        assert_eq!(bytes.len(), 44);
        assert_eq!(Message::decode(&bytes, 0x1004).unwrap().0, message);
    }

    #[test]
    fn domain_request_context_objects_and_pointer_table() {
        let command = Command {
            command_id: 0x44,
            context: 0x1122_3344,
            domain: Some(Domain {
                object_id: 7,
                token: 0x1122_3344,
                objects: vec![8, 9],
            }),
            data: vec![0xaa, 0xbb, 0xcc],
            descriptors: Descriptors {
                receive_list: ReceiveList::Explicit(vec![ReceiveEntry {
                    address: 0x4000,
                    size: 0x80,
                }]),
                ..Descriptors::default()
            },
            out_pointer_sizes: vec![0x80],
            ..Command::default()
        };

        let bytes = command.message(0).unwrap().encode(0).unwrap();

        // 16 allowance + 16 domain + 8 IDs + 16 SFCI + 3 data = 59.
        // Table starts at raw offset 60. Total rounds to 64 bytes.
        assert_eq!(&bytes[..8], &words(&[6, 0x0c10]));
        assert_eq!(&bytes[16..20], &[1, 2, 19, 0]);
        assert_eq!(&bytes[20..24], &7u32.to_le_bytes());
        assert_eq!(&bytes[32..36], b"SFCI");
        assert_eq!(&bytes[48..51], &[0xaa, 0xbb, 0xcc]);
        assert_eq!(&bytes[52..60], &words(&[8, 9]));
        assert_eq!(&bytes[68..70], &[0x80, 0]);

        let request = Request::decode_with_layout(
            &bytes,
            0,
            RequestLayout {
                domain: true,
                data_size: None,
                out_pointer_sizes: 1,
            },
        )
        .unwrap();

        assert_eq!(request.command_id, Some(0x44));
        assert_eq!(request.version, 1);
        assert_eq!(request.token, 0);
        assert_eq!(request.domain, command.domain);
        assert_eq!(request.data, command.data);
        assert_eq!(request.out_pointer_sizes, [0x80]);
    }

    #[test]
    fn domain_close_has_no_sfci() {
        let bytes = words(&[4, 8, 0, 0, 2, 0x1234, 0, 0, 0, 0]);
        let request = Request::decode(&bytes, 0, true).unwrap();
        assert_eq!(request.kind, RequestKind::CloseDomain);
        assert_eq!(request.command_id, None);
        assert_eq!(request.domain.unwrap().object_id, 0x1234);
    }

    #[test]
    fn control_stays_outside_domain_envelope() {
        let command = Command {
            control: true,
            command_id: 3,
            context: 7,
            ..Command::default()
        };
        let bytes = command.message(0).unwrap().encode(0).unwrap();
        let request = Request::decode(&bytes, 0, true).unwrap();
        assert_eq!(request.kind, RequestKind::Control);
        assert_eq!(request.message_type, MessageType::CONTROL_WITH_CONTEXT);
        assert_eq!(request.command_id, Some(3));
        assert_eq!(request.token, 7);
        assert!(request.domain.is_none());
    }

    #[test]
    fn domain_reply_known_offsets_and_round_trip() {
        let reply = Reply {
            domain: true,
            objects: vec![0x1234, 0x5678],
            data: vec![0xab, 0xcd],
            handles: Some(Handles {
                copy: vec![11],
                moved: vec![12],
                ..Handles::default()
            }),
            ..Reply::default()
        };
        let bytes = reply.encode(0).unwrap();

        // Prefix 20, leading pad 12, domain header at 32, SFCO at 48.
        // Payload 42 rounds to 44. With 16 padding bytes this is 15 words.
        assert_eq!(&bytes[..20], &words(&[0, 0x8000_000f, 0x22, 11, 12]));
        assert_eq!(&bytes[32..48], &words(&[2, 0, 0, 0]));
        assert_eq!(&bytes[48..52], b"SFCO");
        assert_eq!(&bytes[64..66], &[0xab, 0xcd]);
        assert_eq!(&bytes[66..74], &words(&[0x1234, 0x5678]));
        assert_eq!(bytes.len(), 80);

        let response = Response::decode(&bytes, 0, true, 2).unwrap();
        assert_eq!(response.result, 0);
        assert_eq!(response.data, reply.data);
        assert_eq!(response.objects, reply.objects);
        assert_eq!(response.handles(), reply.handles.as_ref());
    }

    #[test]
    fn error_reply_does_not_require_success_payload() {
        let reply = Reply {
            result: 0xdead,
            ..Reply::default()
        };
        let bytes = reply.encode(0).unwrap();
        let response = Response::decode(&bytes, 0, false, 1024).unwrap();
        assert_eq!(response.result, 0xdead);
        assert!(response.data.is_empty());
    }

    #[test]
    fn tipc_has_no_cmif_alignment() {
        let mut output = [0xff; 32];
        let size = write_tipc(&mut output, 0x1004, MessageType(0x12), None, &[1, 2, 3]).unwrap();
        assert_eq!(size, 12);
        assert_eq!(&output[..12], &words(&[0x12, 1, 0x0003_0201]));
        assert_eq!(output[12], 0xff);

        let request = Request::decode(&output, 0x1004, false).unwrap();
        assert_eq!(request.kind, RequestKind::Tipc);
        assert_eq!(request.command_id, None);
        assert_eq!(request.data, [1, 2, 3, 0]);

        let close = Request::decode(&words(&[15, 0]), 0, false).unwrap();
        assert_eq!(close.kind, RequestKind::TipcClose);
    }

    #[test]
    fn malformed_transport_headers_and_descriptors() {
        assert_eq!(
            Message::decode(&words(&[4, 1, 0]), 0),
            Err(Error::InvalidPadding)
        );
        assert_eq!(
            Message::decode(&words(&[4, 0x4000]), 0),
            Err(Error::InvalidFlags)
        );
        assert_eq!(
            Message::decode(&words(&[4, 1 << 20]), 0),
            Err(Error::UnsupportedReceiveListOffset)
        );
        assert_eq!(
            Message::decode(&words(&[4, 0x8000_0000, 0x200]), 0),
            Err(Error::InvalidFlags)
        );
        assert_eq!(
            Message::decode(&words(&[4, 0x8000_0000, 1, 0]), 0),
            Err(Error::Truncated)
        );
        assert_eq!(
            Message::decode(&words(&[4, 0x800]), 0),
            Err(Error::Truncated)
        );
        assert_eq!(
            BufferDescriptor::from_words(0, 0, 2),
            Err(Error::InvalidMode)
        );
        assert_eq!(
            BufferDescriptor::from_words(0, 0, 0x20),
            Err(Error::InvalidFlags)
        );
        assert_eq!(
            Message::decode(&words(&[2, 0]), u64::MAX - 3),
            Err(Error::Overflow)
        );
    }

    #[test]
    fn malformed_cmif_domain_and_magic() {
        let bad_magic = words(&[4, 6, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            Request::decode(&bad_magic, 0, false),
            Err(Error::InvalidMagic)
        );

        // SendMessage declares less than the 16-byte SFCI header.
        let short_domain = words(&[4, 6, 0, 0, 0x000f_0001, 1, 0, 0]);
        assert_eq!(
            Request::decode(&short_domain, 0, true),
            Err(Error::InvalidDomain)
        );

        // One input ID is advertised but there are no bytes after SFCI.
        let missing_object = words(&[4, 10, 0, 0, 0x0010_0101, 1, 0, 0, SFCI, 0, 5, 0]);
        assert_eq!(
            Request::decode(&missing_object, 0, true),
            Err(Error::Truncated)
        );

        let mut bytes = Reply::default().encode(0).unwrap();
        bytes[16] = 0;
        assert_eq!(
            Response::decode(&bytes, 0, false, 0),
            Err(Error::InvalidMagic)
        );
    }

    #[test]
    fn field_widths_counts_and_atomic_writes() {
        let bad_static = StaticDescriptor {
            address: 1 << 39,
            ..StaticDescriptor::default()
        };
        assert_eq!(bad_static.words(), Err(Error::InvalidAddress));

        let bad_index = StaticDescriptor {
            index: 512,
            ..StaticDescriptor::default()
        };
        assert_eq!(bad_index.words(), Err(Error::InvalidIndex));

        let bad_buffer = BufferDescriptor {
            size: 1 << 36,
            ..BufferDescriptor::default()
        };
        assert_eq!(bad_buffer.words(), Err(Error::InvalidSize));

        let bad_entry = ReceiveEntry {
            address: 1 << 48,
            size: 0,
        };
        assert_eq!(bad_entry.pack(), Err(Error::InvalidAddress));

        let bad_handles = Reply {
            handles: Some(Handles {
                copy: vec![0; 16],
                ..Handles::default()
            }),
            ..Reply::default()
        };
        assert_eq!(bad_handles.encode(0), Err(Error::InvalidCount));

        let too_many = ReceiveList::Explicit(vec![ReceiveEntry::default(); 14]);
        assert_eq!(too_many.mode(), Err(Error::InvalidCount));

        let mut small = [0xa5; 8];
        assert_eq!(
            Reply::default().write(&mut small, 0),
            Err(Error::DestinationTooSmall)
        );
        assert_eq!(small, [0xa5; 8]);

        assert_eq!(
            Message::from_payload(MessageType::REQUEST, Descriptors::default(), &[0; 4077], 0,),
            Err(Error::InvalidSize)
        );

        let maximum =
            Message::from_payload(MessageType::REQUEST, Descriptors::default(), &[0; 4076], 0)
                .unwrap();
        assert_eq!(maximum.raw_words.len(), 4092);
    }
}
