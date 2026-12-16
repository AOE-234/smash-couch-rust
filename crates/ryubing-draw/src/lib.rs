#![forbid(unsafe_code)]

//! Bounded Maxwell 3D array and indexed draw decoder.
//!
//! Derived from the MIT-licensed Smash Couch 59.0.0 GPU code,
//! Copyright (c) Ryujinx Team and Contributors.
//!
//! Register arguments are byte offsets. Register values are raw 32-bit words.
//! The bare decoder requires explicit state. A new guest channel initializes
//! the non-instanced guards and disabled shader slots at device reset.
//!
//! StateUpdater.UpdateShaderState binds A, B, TCS, TES, GS, FS in that order.
//! It adds each stage offset to the shader base and treats Vertex B as enabled.
//!
//! The caller must route all handled methods in order and reject unsupported
//! external effects, including shader use of instance IDs. A write error
//! invalidates the decoder until it is replaced with State::default().
//!
//! Draws snapshot register state. Vertex memory is supplied by the caller.
//! The reader must fill the entire requested slice before returning true.

pub mod bindings;
pub mod render;

use ryubing_index::{IndexBuffer, Topology as IndexTopology, method};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

const FIRST: u32 = 0x0d74;
const COUNT: u32 = 0x0d78;
const RESTART_ARRAYS: u32 = 0x0de8;

const ATTR: u32 = 0x1160;
const ATTR_END: u32 = 0x11e0;
const PACKED: u32 = 0x1214;
const PACKED_NEXT: u32 = 0x1218;
const ELEMENT_U8: u32 = 0x1304;

const BASE_VERTEX: u32 = 0x1434;
const FIRST_INSTANCE: u32 = 0x1438;
const RENDER_CONDITION: u32 = 0x1558;
const ELEMENT_U32: u32 = 0x15e8;
const ELEMENT_U16: u32 = 0x15f0;

const SHADER_BASE: u32 = 0x1608;
const END: u32 = 0x1614;
const BEGIN: u32 = 0x1618;
const RESTART: u32 = 0x1644;
const RESTART_INDEX: u32 = 0x1648;

const INDEX_BUFFER: u32 = 0x17c8;
const INDEX_COUNT: u32 = 0x17e0;
const INDEX_END: u32 = 0x17fc;
const INSTANCED: u32 = 0x1880;
const OVERRIDE_ENABLE: u32 = 0x1948;
const OVERRIDE_TYPE: u32 = 0x1970;

const VB: u32 = 0x1c00;
const VB_STRIDE: u32 = 0x10;
const VB_END: u32 = 0x1f00;
const BUFFER_COUNT: u32 = 16;

const SHADER: u32 = 0x2000;
const SHADER_STRIDE: u32 = 0x40;
const SHADER_COUNT: u32 = 6;
const VERTEX_B: u32 = SHADER + SHADER_STRIDE;
const FRAGMENT: u32 = SHADER + 5 * SHADER_STRIDE;

const _: () = {
    assert!(FIRST == 0x35d * 4);
    assert!(INDEX_COUNT == 0x5f8 * 4);
    assert!(FIRST == 0x0d00 + 29 * 4);
    assert!(ATTR == 0x10fc + 25 * 4);
    assert!(PACKED == 0x11e0 + 13 * 4);
    assert!(SHADER_BASE == 0x15f4 + 4 * 4 + 4);
    assert!(END == SHADER_BASE + 8 + 4);
    assert!(BEGIN == END + 4);
    assert!(INDEX_BUFFER == 0x164c + 95 * 4);
    assert!(INDEX_COUNT == INDEX_BUFFER + 6 * 4);
    assert!(INSTANCED == 0x17fc + 32 * 4 + 4);
    assert!(VB == 0x1b10 + 60 * 4);
    assert!(VB + BUFFER_COUNT * VB_STRIDE == 0x1d00);
    assert!(VB_END == 0x1d00 + 64 * 4 + 8 * 32);
    assert!(VB_END + BUFFER_COUNT * 8 == 0x1f80);
    assert!(SHADER == 0x1f80 + 32 * 4);
    assert!(SHADER_STRIDE == 16 * 4);
    assert!(SHADER + SHADER_COUNT * SHADER_STRIDE == 0x2180);
    assert!(VERTEX_B == 0x2040);
    assert!(FRAGMENT == 0x2140);
};

/// Local resource limits, independent of guest register field widths.
pub const MAX_SOURCE_VERTICES: u32 = 65_536;
pub const MAX_OUTPUT_VERTICES: u32 = 196_602;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Unhandled(u32),
    Missing(u32),
    Unsupported { offset: u32, value: u32 },
    Indexed(u32),
    Index(ryubing_index::Error),
    Instanced(u32),
    InvalidSequence,
    InvalidTopology(u32),
    InvalidRange { first: u32, count: u32 },
    VertexLimit,
    InvalidAttribute(u32),
    InvalidBuffer(u32),
    OutOfBounds { address: u64, end: u64 },
    Overflow,
    MemoryRead { address: u64, length: usize },
    NonFinite { attribute: u32, vertex: u32 },
    Allocation,
    Invalidated,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unhandled(o) => write!(f, "unhandled register {o:#x}"),
            Self::Missing(o) => write!(f, "missing register {o:#x}"),
            Self::Unsupported { offset, value } => {
                write!(f, "unsupported value {value:#x} at {offset:#x}")
            }
            Self::Indexed(o) => write!(f, "unsupported inline index method {o:#x}"),
            Self::Index(e) => e.fmt(f),
            Self::Instanced(o) => write!(f, "instanced method {o:#x}"),
            Self::InvalidSequence => f.write_str("invalid draw sequence"),
            Self::InvalidTopology(t) => write!(f, "unsupported topology {t:#x}"),
            Self::InvalidRange { first, count } => {
                write!(f, "invalid vertex range first={first} count={count}")
            }
            Self::VertexLimit => f.write_str("vertex limit exceeded"),
            Self::InvalidAttribute(a) => write!(f, "invalid attribute {a}"),
            Self::InvalidBuffer(b) => write!(f, "invalid vertex buffer {b}"),
            Self::OutOfBounds { address, end } => {
                write!(f, "vertex byte {address:#x} exceeds end {end:#x}")
            }
            Self::Overflow => f.write_str("guest arithmetic overflow"),
            Self::MemoryRead { address, length } => {
                write!(f, "cannot read {length} bytes at {address:#x}")
            }
            Self::NonFinite { attribute, vertex } => {
                write!(f, "non-finite attribute {attribute} at vertex {vertex}")
            }
            Self::Allocation => f.write_str("vertex allocation failed"),
            Self::Invalidated => f.write_str("decoder invalidated by an earlier error"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Topology {
    Triangles,
    Strip,
    Fan,
}

impl Topology {
    fn decode(value: u32) -> Result<Self, Error> {
        match value {
            4 => Ok(Self::Triangles),
            5 => Ok(Self::Strip),
            6 => Ok(Self::Fan),
            _ => Err(Error::InvalidTopology(value)),
        }
    }

    fn output_count(self, first: u32, count: u32) -> Result<u32, Error> {
        let invalid = Error::InvalidRange { first, count };

        if first > i32::MAX as u32 || count > i32::MAX as u32 || count < 3 {
            return Err(invalid);
        }
        if count > MAX_SOURCE_VERTICES {
            return Err(Error::VertexLimit);
        }

        let last = first.checked_add(count - 1).ok_or(Error::Overflow)?;
        if last > i32::MAX as u32 {
            return Err(invalid);
        }

        let output = match self {
            Self::Triangles if !count.is_multiple_of(3) => return Err(invalid),
            Self::Triangles => count,
            Self::Strip | Self::Fan => (count - 2).checked_mul(3).ok_or(Error::Overflow)?,
        };

        if output > MAX_OUTPUT_VERTICES {
            return Err(Error::VertexLimit);
        }
        Ok(output)
    }
}

#[derive(Clone, Debug, Default)]
struct Registers(BTreeMap<u32, u32>);

impl Registers {
    fn get(&self, offset: u32) -> Result<u32, Error> {
        self.0.get(&offset).copied().ok_or(Error::Missing(offset))
    }

    fn address(&self, offset: u32) -> Result<u64, Error> {
        let high = u64::from(self.get(offset)?);
        let low = u64::from(self.get(offset + 4)?);
        Ok((high << 32) | low)
    }

    fn require(&self, offset: u32, expected: u32) -> Result<(), Error> {
        let value = self.get(offset)?;
        if value != expected {
            return Err(Error::Unsupported { offset, value });
        }
        Ok(())
    }
}

/// A single ordered register stream.
///
/// `Default` represents unknown register state and no pending command.
/// The number of register entries is bounded by the method whitelist.
#[derive(Debug, Default)]
pub struct State {
    regs: Registers,
    pending: Option<Topology>,
    indexed: bool,
    invalidated: bool,
}

impl State {
    /// In ThreedClass the zeroed device state starts with Condition.Always.
    /// Shader code, buffers, vertex counts and attributes still have to be
    /// provided by the guest before a real draw.
    pub fn at_reset() -> Self {
        let mut state = Self::default();
        for key in [
            FIRST,
            method::INDEX_FIRST,
            RESTART_INDEX,
            FIRST_INSTANCE,
            BASE_VERTEX,
            RESTART_ARRAYS,
            RESTART,
            OVERRIDE_ENABLE,
        ] {
            state.regs.0.insert(key, 0);
        }
        for slot in 0..SHADER_COUNT {
            state.regs.0.insert(SHADER + slot * SHADER_STRIDE, 0);
        }
        for slot in 0..BUFFER_COUNT {
            state.regs.0.insert(INSTANCED + 4 * slot, 0);
        }
        state.regs.0.insert(RENDER_CONDITION, 1);
        state
    }
    /// Includes rejected draw methods so dispatch cannot skip them silently.
    pub fn handles(offset: u32) -> bool {
        if offset & 3 != 0 {
            return false;
        }

        matches!(
            offset,
            FIRST
                | COUNT
                | RESTART_ARRAYS
                | PACKED
                | PACKED_NEXT
                | ELEMENT_U8
                | ELEMENT_U16
                | ELEMENT_U32
                | BASE_VERTEX
                | FIRST_INSTANCE
                | RENDER_CONDITION
                | SHADER_BASE
                | 0x160c
                | BEGIN
                | END
                | RESTART
                | RESTART_INDEX
                | OVERRIDE_ENABLE
                | OVERRIDE_TYPE
        ) || (ATTR..ATTR_END).contains(&offset)
            || (INDEX_BUFFER..INDEX_END).contains(&offset)
            || (INSTANCED..INSTANCED + BUFFER_COUNT * 4).contains(&offset)
            || (VB..VB + BUFFER_COUNT * VB_STRIDE).contains(&offset)
            || (VB_END..VB_END + BUFFER_COUNT * 8).contains(&offset)
            || (SHADER..SHADER + SHADER_COUNT * SHADER_STRIDE).contains(&offset)
    }

    /// Returns an explicitly written raw word. Unknown words return `None`.
    pub fn read(&self, offset: u32) -> Option<u32> {
        self.regs.0.get(&offset).copied()
    }

    /// Emits only at DrawEnd or a complete packed first-instance draw.
    ///
    /// Failed writes are terminal for this stream. This prevents a rejected
    /// indexed or instanced operation from becoming an ordinary array draw.
    pub fn write(&mut self, offset: u32, value: u32) -> Result<Option<Draw>, Error> {
        if self.invalidated {
            return Err(Error::Invalidated);
        }

        let result = self.apply(offset, value);
        if result.is_err() {
            self.invalidated = true;
            self.pending = None;
        }
        result
    }

    fn apply(&mut self, offset: u32, value: u32) -> Result<Option<Draw>, Error> {
        if !Self::handles(offset) {
            return Err(Error::Unhandled(offset));
        }

        let unsupported = Error::Unsupported { offset, value };

        if matches!(offset, ELEMENT_U8 | ELEMENT_U16 | ELEMENT_U32) {
            return Err(Error::Indexed(offset));
        }
        if offset == PACKED_NEXT || (0x17f0..INDEX_END).contains(&offset) {
            return Err(Error::Instanced(offset));
        }

        if (INSTANCED..INSTANCED + BUFFER_COUNT * 4).contains(&offset) && value != 0 {
            return Err(Error::Instanced(offset));
        }

        if (SHADER..SHADER + SHADER_COUNT * SHADER_STRIDE).contains(&offset) {
            let field = (offset - SHADER) % SHADER_STRIDE;
            let slot = (offset - SHADER) / SHADER_STRIDE;

            match field {
                // Only bit zero is defined in the control unpacker.
                0 if value & !1 != 0 => return Err(unsupported),
                0 if slot != 1 && slot != 5 && value != 0 => {
                    return Err(unsupported);
                }
                0 => {}
                4 if slot == 1 || slot == 5 => {}
                // ShaderType.Vertex = 0, ShaderType.Fragment = 4.
                0x10 if slot == 1 && value == 0 => {}
                0x10 if slot == 5 && value == 4 => {}
                // Shader-local state outside this subset must fail explicitly.
                _ => return Err(unsupported),
            }
        }

        let draw = match offset {
            BEGIN => {
                if self.pending.is_some() {
                    return Err(Error::InvalidSequence);
                }
                if value & ((1 << 26) | (1 << 27)) != 0 {
                    return Err(Error::Instanced(offset));
                }
                if value & !0xffff != 0 {
                    return Err(unsupported);
                }

                self.regs.require(OVERRIDE_ENABLE, 0)?;
                self.pending = Some(Topology::decode(value)?);
                None
            }
            END => {
                let topology = self.pending.take().ok_or(Error::InvalidSequence)?;
                // DrawManager consumes the indexed selection at DrawEnd.
                if std::mem::take(&mut self.indexed) {
                    let index_topology = match topology {
                        Topology::Triangles => IndexTopology::Triangles,
                        Topology::Strip => IndexTopology::TriangleStrip,
                        Topology::Fan => return Err(Error::InvalidTopology(6)),
                    };
                    let buffer =
                        IndexBuffer::from_registers(|o| self.read(o)).map_err(Error::Index)?;
                    Some(self.index_snapshot(index_topology, buffer)?)
                } else {
                    let first = self.regs.get(FIRST)?;
                    let count = self.regs.get(COUNT)?;
                    Some(self.snapshot(topology, first, count, None)?)
                }
            }
            INDEX_COUNT => {
                // A zero count still selects indexed drawing. It must never
                // make a later DrawEnd reuse the array count.
                self.indexed = true;
                None
            }
            method::PACKED_FIRST_32 | method::PACKED_FIRST_16 | method::PACKED_FIRST_8 => {
                if self.pending.is_some() {
                    return Err(Error::InvalidSequence);
                }
                let (buffer, topology) =
                    IndexBuffer::from_packed_first(offset, value, |o| self.read(o))
                        .map_err(Error::Index)?;
                Some(self.index_snapshot(topology, buffer)?)
            }
            PACKED => {
                if self.pending.is_some() {
                    return Err(Error::InvalidSequence);
                }

                self.regs.require(OVERRIDE_ENABLE, 0)?;
                let topology = Topology::decode(value >> 28)?;
                let first = value & 0xffff;
                let count = (value >> 16) & 0xfff;
                Some(self.snapshot(topology, first, count, None)?)
            }
            FIRST | COUNT if value > i32::MAX as u32 => {
                return Err(unsupported);
            }
            FIRST_INSTANCE if value != 0 => return Err(Error::Instanced(offset)),
            RESTART if value > 1 => return Err(unsupported),
            RESTART_ARRAYS | OVERRIDE_ENABLE if value != 0 => {
                return Err(unsupported);
            }
            RENDER_CONDITION if value != 1 => return Err(unsupported),
            OVERRIDE_TYPE => return Err(unsupported),
            _ => None,
        };

        self.regs.0.insert(offset, value);
        Ok(draw)
    }

    fn index_snapshot(&self, topology: IndexTopology, buffer: IndexBuffer) -> Result<Draw, Error> {
        let primitive = match topology {
            IndexTopology::Triangles => Topology::Triangles,
            IndexTopology::TriangleStrip => Topology::Strip,
        };
        self.snapshot(
            primitive,
            buffer.first_index(),
            buffer.source_index_count(),
            Some((buffer, topology)),
        )
    }
    fn snapshot(
        &self,
        topology: Topology,
        first: u32,
        count: u32,
        indices: Option<(IndexBuffer, IndexTopology)>,
    ) -> Result<Draw, Error> {
        let output_count = match indices {
            None => topology.output_count(first, count)?,
            Some((buffer, topology)) => {
                buffer.output_upper_bound(topology).map_err(Error::Index)?
            }
        };
        self.regs.require(FIRST_INSTANCE, 0)?;
        self.regs.require(RESTART_ARRAYS, 0)?;
        self.regs.require(OVERRIDE_ENABLE, 0)?;
        self.regs.require(RENDER_CONDITION, 1)?;

        // DrawManager considers IsAnyVbInstanced independently of the
        // particular attributes requested from the reader.
        for buffer in 0..BUFFER_COUNT {
            self.regs.require(INSTANCED + 4 * buffer, 0)?;
        }

        for slot in [0, 2, 3, 4] {
            self.regs.require(SHADER + slot * SHADER_STRIDE, 0)?;
        }

        // VertexB enable is ignored by the source for vertex shaders.
        // Its control word must still have been explicitly programmed.
        self.regs.get(VERTEX_B)?;
        self.regs.require(FRAGMENT, 1)?;

        let base = self.regs.address(SHADER_BASE)?;
        let resolve = |stage: u32| -> Result<u64, Error> {
            let offset = u64::from(self.regs.get(stage + 4)?);
            base.checked_add(offset).ok_or(Error::Overflow)
        };

        Ok(Draw {
            vertex_shader: resolve(VERTEX_B)?,
            fragment_shader: resolve(FRAGMENT)?,
            topology,
            first,
            count,
            output_count,
            indices,
            regs: self.regs.clone(),
        })
    }
}

/// Immutable draw parameters and vertex-input register snapshot.
#[derive(Clone, Debug)]
pub struct Draw {
    pub vertex_shader: u64,
    pub fragment_shader: u64,
    topology: Topology,
    first: u32,
    count: u32,
    output_count: u32,
    indices: Option<(IndexBuffer, IndexTopology)>,
    regs: Registers,
}

/// Missing components use the conventional floating-point (0, 0, 0, 1)
/// completion. Unrequested attributes have the same deterministic value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    pub position: [f32; 4],
    pub color: [f32; 4],
}

const DEFAULT_ATTRIBUTE: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

#[derive(Clone, Copy, Debug)]
struct Stream {
    attribute: u32,
    start: u64,
    stride: u64,
    bytes: usize,
}

impl Stream {
    fn decode(draw: &Draw, attribute: u32, first: u32, last: u32) -> Result<Self, Error> {
        let regs = &draw.regs;
        let word = regs.get(ATTR + 4 * attribute)?;

        // Bits 5, 30 and 31 are outside the unpackers.
        // Bit 6 selects constant attributes, which are unsupported.
        if word & 0xc000_0060 != 0 || (word >> 27) & 7 != 7 {
            return Err(Error::InvalidAttribute(attribute));
        }

        let buffer = word & 0x1f;
        if buffer >= BUFFER_COUNT {
            return Err(Error::InvalidBuffer(buffer));
        }

        let bytes: u32 = match (word >> 21) & 0x3f {
            0x12 => 4,
            4 => 8,
            2 => 12,
            1 => 16,
            _ => return Err(Error::InvalidAttribute(attribute)),
        };

        let relative = (word >> 7) & 0x3fff;
        let vb = VB + buffer * VB_STRIDE;
        let control = regs.get(vb)?;
        let stride = control & 0xfff;

        if control & !0x1fff != 0 || control & 0x1000 == 0 || stride == 0 {
            return Err(Error::InvalidBuffer(buffer));
        }

        // Restrict the first path to non-overlapping, in-record attributes.
        let field_end = relative.checked_add(bytes).ok_or(Error::Overflow)?;
        if field_end > stride {
            return Err(Error::InvalidBuffer(buffer));
        }

        // A divisor has no instancing role when the corresponding enable is
        // false. Reject nonzero values in this deliberately narrow subset.
        regs.require(vb + 12, 0)?;
        regs.require(INSTANCED + buffer * 4, 0)?;

        let base = regs.address(vb + 4)?;
        let end = regs.address(VB_END + buffer * 8)?;

        if end < base {
            return Err(Error::InvalidBuffer(buffer));
        }

        let stride = u64::from(stride);
        let first_offset = u64::from(first)
            .checked_mul(stride)
            .ok_or(Error::Overflow)?;

        let start = base
            .checked_add(first_offset)
            .and_then(|v| v.checked_add(u64::from(relative)))
            .ok_or(Error::Overflow)?;

        let span = u64::from(last - first)
            .checked_mul(stride)
            .ok_or(Error::Overflow)?;

        // The end register names the last accessible byte. Avoid end + 1,
        // which would reject a valid range ending at u64::MAX.
        let last = start
            .checked_add(span)
            .and_then(|v| v.checked_add(u64::from(bytes - 1)))
            .ok_or(Error::Overflow)?;

        if last > end {
            return Err(Error::OutOfBounds { address: last, end });
        }

        Ok(Self {
            attribute,
            start,
            stride,
            bytes: usize::try_from(bytes).map_err(|_| Error::Overflow)?,
        })
    }

    fn fetch(
        self,
        relative_index: u32,
        vertex: u32,
        read: &mut impl FnMut(u64, &mut [u8]) -> bool,
    ) -> Result<[f32; 4], Error> {
        let offset = u64::from(relative_index)
            .checked_mul(self.stride)
            .ok_or(Error::Overflow)?;
        let address = self.start.checked_add(offset).ok_or(Error::Overflow)?;

        let mut raw = [0u8; 16];
        let data = &mut raw[..self.bytes];

        if !read(address, data) {
            return Err(Error::MemoryRead {
                address,
                length: self.bytes,
            });
        }

        let mut result = DEFAULT_ATTRIBUTE;
        for (component, chunk) in result.iter_mut().zip(data.as_chunks::<4>().0) {
            let value = f32::from_le_bytes(*chunk);
            if !value.is_finite() {
                return Err(Error::NonFinite {
                    attribute: self.attribute,
                    vertex,
                });
            }
            *component = value;
        }

        Ok(result)
    }
}

impl Draw {
    pub fn index_buffer(&self) -> Option<IndexBuffer> {
        self.indices.map(|(i, _)| i)
    }
    /// First source vertex for array draws, first index for indexed draws.
    pub fn first_vertex(&self) -> u32 {
        self.first
    }

    pub fn source_vertex_count(&self) -> u32 {
        self.count
    }

    /// Maximum output count. Restart separators can shorten an indexed strip.
    pub fn vertex_count(&self) -> u32 {
        self.output_count
    }

    /// Original absolute vertex indices in independent triangle-list order.
    /// The snapshot constructor has checked all ranges and output sizes.
    /// Indexed draws fetch their indices from the guest in read_vertices.
    pub fn array_indices(&self) -> Option<impl Iterator<Item = u32> + '_> {
        if self.indices.is_some() {
            return None;
        }
        Some(self.array_order())
    }
    fn array_order(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.output_count).map(move |i| {
            let triangle = i / 3;
            let corner = i % 3;

            let relative = match self.topology {
                Topology::Triangles => i,
                Topology::Strip => {
                    let corner = if triangle & 1 != 0 && corner < 2 {
                        1 - corner
                    } else {
                        corner
                    };
                    triangle + corner
                }
                Topology::Fan if corner == 0 => 0,
                Topology::Fan => triangle + corner,
            };

            self.first + relative
        })
    }

    /// All referenced buffer ranges are checked before the first vertex
    /// fetch. The index range is read separately, including for shaders
    /// with no inputs, since restart markers can change the output count.
    pub fn read_vertices(
        &self,
        needs_position: bool,
        needs_color: bool,
        mut read: impl FnMut(u64, &mut [u8]) -> bool,
    ) -> Result<Vec<Vertex>, Error> {
        let indexed = match self.indices {
            Some((indices, mode)) => Some(
                indices
                    .decode_buffered(mode, &mut read)
                    .map_err(Error::Index)?,
            ),
            None => None,
        };
        let (first, last, output_len) = if let Some(ids) = &indexed {
            let (Some(first), Some(last)) = (ids.iter().min(), ids.iter().max()) else {
                return Ok(Vec::new());
            };
            (*first, *last, ids.len())
        } else {
            (
                self.first,
                self.first
                    .checked_add(self.count - 1)
                    .ok_or(Error::Overflow)?,
                self.output_count as usize,
            )
        };
        let position = needs_position
            .then(|| Stream::decode(self, 0, first, last))
            .transpose()?;
        let color = needs_color
            .then(|| Stream::decode(self, 1, first, last))
            .transpose()?;
        let mut output = Vec::new();
        output
            .try_reserve_exact(output_len)
            .map_err(|_| Error::Allocation)?;

        let empty = Vertex {
            position: DEFAULT_ATTRIBUTE,
            color: DEFAULT_ATTRIBUTE,
        };

        if position.is_none() && color.is_none() {
            output.resize(output_len, empty);
            return Ok(output);
        }

        if let Some(ids) = indexed {
            // Cache only vertices referenced by this immutable draw. A sparse
            // high vertex number must never size an allocation on its own.
            let mut cache = HashMap::<u32, Vertex>::new();
            cache
                .try_reserve(ids.len().min(self.count as usize))
                .map_err(|_| Error::Allocation)?;
            for id in ids {
                if let Some(v) = cache.get(&id) {
                    output.push(*v);
                    continue;
                }
                let mut vertex = empty;
                if let Some(stream) = position {
                    vertex.position = stream.fetch(id - first, id, &mut read)?;
                }
                if let Some(stream) = color {
                    vertex.color = stream.fetch(id - first, id, &mut read)?;
                }
                output.push(vertex);
                cache.insert(id, vertex);
            }
            return Ok(output);
        }
        let mut first = empty;
        let mut previous_two = empty;
        let mut previous = empty;

        for i in 0..self.count {
            let index = self.first.checked_add(i).ok_or(Error::Overflow)?;
            let mut vertex = empty;

            if let Some(stream) = position {
                vertex.position = stream.fetch(i, index, &mut read)?;
            }
            if let Some(stream) = color {
                vertex.color = stream.fetch(i, index, &mut read)?;
            }

            match self.topology {
                Topology::Triangles => output.push(vertex),
                Topology::Strip if i >= 2 => {
                    if i & 1 == 0 {
                        output.extend_from_slice(&[previous_two, previous, vertex]);
                    } else {
                        output.extend_from_slice(&[previous, previous_two, vertex]);
                    }
                }
                Topology::Fan if i >= 2 => {
                    output.extend_from_slice(&[first, previous, vertex]);
                }
                _ => {}
            }

            if i == 0 {
                first = vertex;
            }
            previous_two = previous;
            previous = vertex;
        }

        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(state: &mut State, offset: u32, value: u32) {
        assert!(state.write(offset, value).unwrap().is_none());
    }

    fn ready() -> State {
        let mut state = State::default();

        for (offset, value) in [
            (0x1438, 0),
            (0x0de8, 0),
            (0x1644, 0),
            (0x1948, 0),
            (0x1558, 1),
            (0x1608, 1),
            (0x160c, 0xffff_ff00),
            (0x2000, 0),
            (0x2040, 0),
            (0x2044, 0x120),
            (0x2080, 0),
            (0x20c0, 0),
            (0x2100, 0),
            (0x2140, 1),
            (0x2144, 0x340),
        ] {
            put(&mut state, offset, value);
        }

        for i in 0..16 {
            put(&mut state, 0x1880 + i * 4, 0);
        }

        state
    }

    fn packed(state: &mut State, word: u32) -> Draw {
        state.write(0x1214, word).unwrap().unwrap()
    }

    fn buffer(state: &mut State, stride: u32, base: u64, end: u64) {
        for (offset, value) in [
            (0x1c00, 0x1000 | stride),
            (0x1c04, (base >> 32) as u32),
            (0x1c08, base as u32),
            (0x1c0c, 0),
            (0x1f00, (end >> 32) as u32),
            (0x1f04, end as u32),
        ] {
            put(state, offset, value);
        }
    }

    #[test]
    fn layout_and_dispatch_boundaries() {
        for offset in [
            0x0d74, 0x0d78, 0x1160, 0x11dc, 0x1214, 0x1218, 0x1608, 0x160c, 0x1614, 0x1618, 0x17e0,
            0x17f8, 0x1880, 0x18bc, 0x1c00, 0x1cfc, 0x1f00, 0x1f7c, 0x2000, 0x2040, 0x2080, 0x20c0,
            0x2100, 0x2140, 0x217c,
        ] {
            assert!(State::handles(offset), "{offset:#x}");
        }

        for offset in [
            0x0180,
            0x01b4,
            0x0800,
            0x0a00,
            0x0c00,
            0x0e00,
            0x11e0,
            0x121c,
            0x1609,
            0x1610,
            0x17fc,
            0x18c0,
            0x19d0,
            0x1d00,
            0x1e00,
            0x1f80,
            0x2180,
            u32::MAX,
        ] {
            assert!(!State::handles(offset), "{offset:#x}");
        }
    }

    #[test]
    fn explicit_draw_and_shader_address_carry() {
        let mut state = ready();
        assert_eq!(state.read(0x0d74), None);

        put(&mut state, 0x1618, 4);
        put(&mut state, 0x0d74, 7);
        put(&mut state, 0x0d78, 3);
        let draw = state.write(0x1614, 0).unwrap().unwrap();

        assert_eq!(draw.vertex_shader, 0x2_0000_0020);
        assert_eq!(draw.fragment_shader, 0x2_0000_0240);
        assert_eq!(draw.array_indices().unwrap().collect::<Vec<_>>(), [7, 8, 9]);
        assert_eq!(state.read(0x0d74), Some(7));
        assert_eq!(state.read(0x1618), Some(4));

        put(&mut state, 0x2044, 0x500);
        assert_eq!(draw.vertex_shader, 0x2_0000_0020);
    }

    #[test]
    fn packed_draw_does_not_replace_explicit_range() {
        let mut state = ready();
        put(&mut state, 0x0d74, 9);
        put(&mut state, 0x0d78, 6);

        let draw = packed(&mut state, 0x4003_0002);
        assert_eq!(draw.first_vertex(), 2);
        assert_eq!(draw.vertex_count(), 3);
        assert_eq!(state.read(0x0d74), Some(9));
        assert_eq!(state.read(0x0d78), Some(6));

        put(&mut state, 0x1618, 4);
        let draw = state.write(0x1614, 0).unwrap().unwrap();
        assert_eq!(
            draw.array_indices().unwrap().collect::<Vec<_>>(),
            [9, 10, 11, 12, 13, 14]
        );
    }

    #[test]
    fn no_inputs_and_expansion_order() {
        let mut state = ready();
        let strip = packed(&mut state, 0x5005_000a);
        let fan = packed(&mut state, 0x6005_000a);

        assert_eq!(
            strip.array_indices().unwrap().collect::<Vec<_>>(),
            [10, 11, 12, 12, 11, 13, 12, 13, 14]
        );
        assert_eq!(
            fan.array_indices().unwrap().collect::<Vec<_>>(),
            [10, 11, 12, 10, 12, 13, 10, 13, 14]
        );

        let vertices = strip
            .read_vertices(false, false, |_, _| panic!("unexpected read"))
            .unwrap();
        assert_eq!(vertices.len(), 9);
        assert_eq!(vertices[0].position, [0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn interleaved_float2_float4_tight_inclusive_end() {
        let mut state = ready();
        // Float2 at +0 and Float4 at +8, stride 24, first 1, count 3.
        put(&mut state, 0x1160, 0x3880_0000);
        put(&mut state, 0x1164, 0x3820_0400);
        buffer(&mut state, 24, 0x1000, 0x105f);
        let draw = packed(&mut state, 0x4003_0001);

        let expected = [
            (0x1018, 8),
            (0x1020, 16),
            (0x1030, 8),
            (0x1038, 16),
            (0x1048, 8),
            (0x1050, 16),
        ];

        let mut calls = 0;
        let vertices = draw
            .read_vertices(true, true, |address, data| {
                assert_eq!((address, data.len()), expected[calls]);
                calls += 1;
                for (i, bytes) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let value = (10 * calls + i) as f32;
                    bytes.copy_from_slice(&value.to_le_bytes());
                }
                true
            })
            .unwrap();

        assert_eq!(calls, 6);
        assert_eq!(vertices[0].position, [10.0, 11.0, 0.0, 1.0]);
        assert_eq!(vertices[1].color, [40.0, 41.0, 42.0, 43.0]);
        assert_eq!(vertices[2].color, [60.0, 61.0, 62.0, 63.0]);

        put(&mut state, 0x1f04, 0x105e);
        let short = packed(&mut state, 0x4003_0001);
        assert_eq!(
            short.read_vertices(true, true, |_, _| panic!("premature read")),
            Err(Error::OutOfBounds {
                address: 0x105f,
                end: 0x105e,
            })
        );

        // The earlier draw retains its original buffer bounds.
        assert!(draw.read_vertices(true, true, |_, _| true).is_ok());
    }

    #[test]
    fn scalar_strip_and_float3_fan() {
        let mut state = ready();
        put(&mut state, 0x1160, 0x3a40_0000);
        buffer(&mut state, 4, 0x2000, 0x200f);
        let draw = packed(&mut state, 0x5004_0000);

        let mut calls = 0;
        let vertices = draw
            .read_vertices(true, false, |address, data| {
                assert_eq!(address, 0x2000 + calls * 4);
                calls += 1;
                data.copy_from_slice(&(calls as f32).to_le_bytes());
                true
            })
            .unwrap();

        assert_eq!(calls, 4);
        assert_eq!(
            vertices.iter().map(|v| v.position[0]).collect::<Vec<_>>(),
            [1.0, 2.0, 3.0, 3.0, 2.0, 4.0]
        );
        assert_eq!(vertices[0].position, [1.0, 0.0, 0.0, 1.0]);

        put(&mut state, 0x1164, 0x3840_0000);
        buffer(&mut state, 12, 0x3000, 0x302f);
        let draw = packed(&mut state, 0x6004_0000);
        let vertices = draw
            .read_vertices(false, true, |address, data| {
                let value = ((address - 0x3000) / 12) as f32;
                for bytes in data.as_chunks_mut::<4>().0 {
                    bytes.copy_from_slice(&value.to_le_bytes());
                }
                true
            })
            .unwrap();

        assert_eq!(vertices[3].color, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(vertices[4].color, [2.0, 2.0, 2.0, 1.0]);
        assert_eq!(vertices[5].color, [3.0, 3.0, 3.0, 1.0]);
    }

    #[test]
    fn malformed_attributes_and_buffers() {
        for word in [
            0,
            0x3880_0040, // constant
            0x3880_0020, // undefined flag
            0xb880_0000, // undefined high bit
            0x3880_0010, // buffer 16
            0x3860_0000, // 16-bit components
            0x1080_0000, // normalized integer
            0x3880_0080, // offset 1 plus 8 exceeds stride 8
        ] {
            let mut state = ready();
            put(&mut state, 0x1160, word);
            buffer(&mut state, 8, 0, 23);
            let draw = packed(&mut state, 0x4003_0000);
            assert!(draw.read_vertices(true, false, |_, _| panic!()).is_err());
        }

        for control in [0, 8, 0x1000, 0x1004, 0x3008] {
            let mut state = ready();
            put(&mut state, 0x1160, 0x3880_0000);
            buffer(&mut state, 8, 0, 23);
            put(&mut state, 0x1c00, control);
            let draw = packed(&mut state, 0x4003_0000);
            assert!(draw.read_vertices(true, false, |_, _| panic!()).is_err());
        }
    }

    #[test]
    fn missing_state_and_read_failures() {
        let mut state = State::default();
        assert!(matches!(
            state.write(0x1214, 0x4003_0000),
            Err(Error::Missing(_))
        ));

        let mut state = ready();
        let draw = packed(&mut state, 0x4003_0000);
        assert_eq!(
            draw.read_vertices(true, false, |_, _| panic!()),
            Err(Error::Missing(0x1160))
        );

        put(&mut state, 0x1160, 0x3a40_0000);
        buffer(&mut state, 4, 0x100, 0x10b);
        let draw = packed(&mut state, 0x4003_0000);

        assert_eq!(
            draw.read_vertices(true, false, |_, _| false),
            Err(Error::MemoryRead {
                address: 0x100,
                length: 4
            })
        );

        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(
                draw.read_vertices(true, false, |_, data| {
                    data.copy_from_slice(&value.to_le_bytes());
                    true
                }),
                Err(Error::NonFinite {
                    attribute: 0,
                    vertex: 0
                })
            );
        }
    }

    #[test]
    fn rejected_methods_cannot_fall_through() {
        for (offset, value) in [
            (0x1304, 0),
            (0x15e8, 0),
            (0x15f0, 0),
            (0x17f0, 0),
            (0x17f4, 0),
            (0x17e4, 0x4003_0000),
            (0x17f8, 0),
            (0x1218, 0x4003_0000),
            (0x1618, 4 | (1 << 26)),
            (0x1618, 4 | (1 << 27)),
            (0x1618, 4 | (1 << 16)),
            (0x1618, 7),
            (0x1438, 1),
            (0x18bc, 1),
            (0x1948, 1),
            (0x1558, 0),
            (0x0de8, 1),
            (0x1644, 2),
            (0x2000, 1),
            (0x2080, 1),
            (0x2100, 1),
            (0x2140, 3),
            (0x2048, 0),
            (0x1614, 0),
        ] {
            let mut state = ready();
            assert!(state.write(offset, value).is_err(), "{offset:#x}");
            assert!(matches!(
                state.write(0x1214, 0x4003_0000),
                Err(Error::Invalidated)
            ));
        }
    }

    fn indexed(end: u32) -> State {
        let mut s = ready();
        for (k, v) in [
            (BASE_VERTEX, 0),
            (method::ADDRESS_HIGH, 0),
            (method::ADDRESS_LOW, 0x3000),
            (method::END_HIGH, 0),
            (method::END_LOW, end),
            (method::INDEX_TYPE, 0),
            (method::INDEX_FIRST, 0),
            (ATTR, 0x3a40_0000),
        ] {
            put(&mut s, k, v);
        }
        buffer(&mut s, 4, 0x5000, 0x500f);
        s
    }
    #[test]
    fn sparse_and_repeated_indices_fetch_only_referenced_vertices() {
        let mut s = indexed(0x3006);
        put(&mut s, BASE_VERTEX, (-5i32) as u32);
        put(&mut s, method::INDEX_FIRST, 1);
        put(&mut s, BEGIN, 4);
        put(&mut s, INDEX_COUNT, 6);
        let job = s.write(END, 0).unwrap().unwrap();
        put(&mut s, BASE_VERTEX, 500);
        assert!(job.array_indices().is_none());
        assert_eq!(job.index_buffer().unwrap().first_index(), 1);
        let mut reads = vec![];
        let vs = job
            .read_vertices(true, false, |at, b| {
                reads.push((at, b.len()));
                match at {
                    0x3001 => b.copy_from_slice(&[8, 5, 7, 7, 5, 8]),
                    0x5000 | 0x5008 | 0x500c => {
                        b.copy_from_slice(&(((at - 0x5000) / 4) as f32).to_le_bytes())
                    }
                    _ => panic!("unexpected read at {at:#x}"),
                }
                true
            })
            .unwrap();
        assert_eq!(reads, [(0x3001, 6), (0x500c, 4), (0x5000, 4), (0x5008, 4)]);
        assert_eq!(
            vs.iter().map(|v| v.position[0]).collect::<Vec<_>>(),
            [3., 0., 2., 2., 0., 3.]
        );
    }

    #[test]
    fn strip_restart_keeps_winding_and_suppresses_incomplete_draws() {
        let mut s = indexed(0x3008);
        put(&mut s, RESTART, 1);
        put(&mut s, RESTART_INDEX, 255);
        put(&mut s, INDEX_COUNT, 9);
        put(&mut s, BEGIN, 5);
        let draw = s.write(END, 0).unwrap().unwrap();
        let mut reads = 0;
        let vs = draw
            .read_vertices(true, false, |at, b| {
                if at == 0x3000 {
                    b.copy_from_slice(&[0, 1, 2, 3, 255, 3, 1, 0, 255]);
                } else {
                    reads += 1;
                    b.copy_from_slice(&(((at - 0x5000) / 4) as f32).to_le_bytes());
                }
                true
            })
            .unwrap();
        assert_eq!(reads, 4);
        assert_eq!(
            vs.iter().map(|v| v.position[0]).collect::<Vec<_>>(),
            [0., 1., 2., 2., 1., 3., 3., 1., 0.]
        );
        let empty = draw
            .read_vertices(false, false, |addr, b| {
                assert_eq!(addr, 0x3000);
                b.fill(255);
                true
            })
            .unwrap();
        assert!(empty.is_empty());
        assert!(draw.read_vertices(false, false, |_, _| false).is_err());
    }

    #[test]
    fn packed_draw_does_not_consume_an_ordinary_index_selection() {
        let mut s = indexed(0x3009);
        put(&mut s, INDEX_COUNT, 6);
        put(&mut s, method::INDEX_FIRST, 2);
        let packed = s
            .write(method::PACKED_FIRST_8, 0x4003_0001)
            .unwrap()
            .unwrap();
        assert_eq!(packed.vertex_count(), 3);
        assert_eq!(packed.index_buffer().unwrap().first_index(), 1);
        put(&mut s, BEGIN, 4);
        let normal = s.write(END, 0).unwrap().unwrap();
        assert_eq!(normal.vertex_count(), 6);
        assert_eq!(normal.index_buffer().unwrap().first_index(), 2);
        put(&mut s, FIRST, 7);
        put(&mut s, COUNT, 3);
        put(&mut s, BEGIN, 4);
        let array = s.write(END, 0).unwrap().unwrap();
        assert!(array.index_buffer().is_none());
        assert_eq!(
            array.array_indices().unwrap().collect::<Vec<_>>(),
            [7, 8, 9]
        );
    }

    #[test]
    fn invalid_index_ranges_are_never_reinterpreted_as_array_draws() {
        for n in [0, 2, 6] {
            let mut s = indexed(0x3002);
            put(&mut s, FIRST, 0);
            put(&mut s, COUNT, 3);
            put(&mut s, INDEX_COUNT, n);
            put(&mut s, BEGIN, 4);
            assert!(matches!(s.write(END, 0), Err(Error::Index(_))));
            assert_eq!(
                s.write(PACKED, 0x4003_0000).unwrap_err(),
                Error::Invalidated
            );
        }
        let mut s = indexed(0x3002);
        let job = s
            .write(method::PACKED_FIRST_8, 0x4003_0000)
            .unwrap()
            .unwrap();
        let mut calls = 0;
        assert!(matches!(
            job.read_vertices(true, false, |addr, out| {
                assert_eq!(addr, 0x3000);
                calls += 1;
                out.copy_from_slice(&[0, 1, 255]);
                true
            }),
            Err(Error::OutOfBounds { .. })
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn malformed_ranges_and_overflow() {
        for word in [0x4000_0000, 0x4004_0000, 0x5002_0000, 0xf003_0000] {
            assert!(ready().write(0x1214, word).is_err());
        }

        let mut state = ready();
        put(&mut state, 0x1618, 4);
        put(&mut state, 0x0d74, 0);
        put(&mut state, 0x0d78, 65_538);
        assert!(matches!(state.write(0x1614, 0), Err(Error::VertexLimit)));

        let mut state = ready();
        put(&mut state, 0x1618, 4);
        put(&mut state, 0x0d74, 0x7fff_ffff);
        put(&mut state, 0x0d78, 3);
        assert!(matches!(
            state.write(0x1614, 0),
            Err(Error::InvalidRange { .. })
        ));

        let mut state = ready();
        put(&mut state, 0x1608, u32::MAX);
        assert!(matches!(
            state.write(0x1214, 0x4003_0000),
            Err(Error::Overflow)
        ));

        let mut state = ready();
        put(&mut state, 0x1160, 0x3a40_0000);
        buffer(&mut state, 4, u64::MAX - 11, u64::MAX);
        let draw = packed(&mut state, 0x4003_0000);
        assert!(draw.read_vertices(true, false, |_, _| true).is_ok());

        let draw = packed(&mut state, 0x4003_0001);
        assert_eq!(
            draw.read_vertices(true, false, |_, _| panic!()),
            Err(Error::Overflow)
        );
    }
}
