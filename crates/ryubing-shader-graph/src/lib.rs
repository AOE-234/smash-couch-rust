#![forbid(unsafe_code)]

//! Bounded CPU-side discovery of Maxwell graphics shader control flow.
//!
//! Ported from the Ryujinx.Graphics.Shader decoder (MIT).
//! Copyright (c) Ryujinx Team and Contributors.
//!
//! All code addresses are byte offsets relative to the end of the header.
//! Source offsets are byte offsets into the complete input buffer.
//! Schedule words occupy address space but are never decoded as instructions.
//!
//! This crate performs structural decoding only. It does not execute shaders,
//! generate code, access GPU memory, or resolve external constant buffers.

use ryubing_shader_isa::{Decoded, decode};
use std::collections::{HashMap, HashSet};
use std::fmt;

pub const HEADER_SIZE: usize = 0x50;
pub const WORD_SIZE: usize = 8;
pub const BUNDLE_SIZE: usize = 32;

const WORD: u64 = 8;
const BUNDLE_MASK: u64 = 0x1f;
const PROP_BRA: u16 = 1 << 14;
const PROP_NO_PRED: u16 = 1 << 15;
const PREDICATE_TRUE: u8 = 7;
const CCC_TRUE: u8 = 15;

/// Local defensive limits, independent of guest header fields.
pub const MAX_CODE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_INSTRUCTIONS: usize = 131_072;
pub const MAX_BLOCKS: usize = 16_384;
pub const MAX_FUNCTIONS: usize = 256;
pub const MAX_EDGES: usize = 65_536;
pub const MAX_PUSH_OPS: usize = 4_096;
pub const MAX_MERGE_DEPTH: usize = 256;
pub const MAX_PROPAGATION_STEPS: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    CodeBytes,
    Instructions,
    Blocks,
    Functions,
    Edges,
    PushOperations,
    MergeDepth,
    PropagationSteps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    TruncatedHeader { available: usize },
    InvalidStage { value: u8 },
    TruncatedWord { address: u64, source_offset: usize },
    InvalidInstruction { address: u64, raw: u64 },
    MisalignedTarget { from: u64, target: u64 },
    TargetOutOfBounds { from: u64, target: u64 },
    AddressOverflow { address: u64 },
    UnsupportedIndirect { address: u64, name: &'static str },
    UnsupportedFlow { address: u64, name: &'static str },
    UnresolvedPop { address: u64, name: &'static str },
    LimitExceeded(Limit),
    AllocationFailed,
    InconsistentGraph { address: u64 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader { available } => {
                write!(f, "shader header needs 80 bytes, found {available}")
            }
            Self::InvalidStage { value } => {
                write!(f, "invalid graphics shader stage {value}")
            }
            Self::TruncatedWord {
                address,
                source_offset,
            } => write!(
                f,
                "incomplete word at code address {address:#x}, source offset {source_offset:#x}"
            ),
            Self::InvalidInstruction { address, raw } => {
                write!(f, "unknown instruction {raw:#018x} at {address:#x}")
            }
            Self::MisalignedTarget { from, target } => {
                write!(f, "unaligned target {target:#x} from {from:#x}")
            }
            Self::TargetOutOfBounds { from, target } => {
                write!(f, "target {target:#x} from {from:#x} is outside the code")
            }
            Self::AddressOverflow { address } => {
                write!(f, "address arithmetic overflow at {address:#x}")
            }
            Self::UnsupportedIndirect { address, name } => {
                write!(f, "unsupported indirect {name} at {address:#x}")
            }
            Self::UnsupportedFlow { address, name } => {
                write!(f, "unsupported control flow {name} at {address:#x}")
            }
            Self::UnresolvedPop { address, name } => {
                write!(f, "no matching push for {name} at {address:#x}")
            }
            Self::LimitExceeded(limit) => {
                write!(f, "shader discovery exceeded the {limit:?} limit")
            }
            Self::AllocationFailed => f.write_str("shader graph allocation failed"),
            Self::InconsistentGraph { address } => {
                write!(f, "inconsistent shader graph at {address:#x}")
            }
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ShaderStage {
    Compute = 0,
    Vertex = 1,
    TessellationControl = 2,
    TessellationEvaluation = 3,
    Geometry = 4,
    Fragment = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelImap {
    Unused = 0,
    Constant = 1,
    Perspective = 2,
    ScreenLinear = 3,
}

impl PixelImap {
    fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            0 => Self::Unused,
            1 => Self::Constant,
            2 => Self::Perspective,
            _ => Self::ScreenLinear,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImapPixelType {
    pub x: PixelImap,
    pub y: PixelImap,
    pub z: PixelImap,
    pub w: PixelImap,
}

impl ImapPixelType {
    fn from_byte(byte: u8) -> Self {
        Self {
            x: PixelImap::from_bits(byte),
            y: PixelImap::from_bits(byte >> 2),
            z: PixelImap::from_bits(byte >> 4),
            w: PixelImap::from_bits(byte >> 6),
        }
    }

    pub fn first_used_type(self) -> PixelImap {
        for component in [self.x, self.y, self.z] {
            if component != PixelImap::Unused {
                return component;
            }
        }
        self.w
    }
}

/// The complete 20-word graphics header, including uninterpreted words.
///
/// `output_topology` is the original four-bit value. OutputTopology.cs
/// assigns 1 to points, 6 to line strips and 7 to triangle strips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub words: [u32; 20],
    pub sph_type: u8,
    pub version: u8,
    pub raw_stage: u8,
    pub stage: ShaderStage,
    pub mrt_enable: bool,
    pub kills_pixels: bool,
    pub does_global_store: bool,
    pub sass_version: u8,
    pub gp_passthrough: bool,
    pub does_load_or_store: bool,
    pub does_fp64: bool,
    pub stream_out_mask: u8,
    pub shader_local_memory_low_size: u32,
    pub per_patch_attribute_count: u8,
    pub shader_local_memory_high_size: u32,
    pub threads_per_input_primitive: u8,
    pub shader_local_memory_crs_size: u32,
    pub output_topology: u8,
    pub max_output_vertex_count: u16,
    pub store_req_start: u8,
    pub store_req_end: u8,
    pub imap_types: [ImapPixelType; 32],
    pub omap_targets: u32,
    pub omap_sample_mask: bool,
    pub omap_depth: bool,
}

impl Header {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let header = bytes.get(..HEADER_SIZE).ok_or(Error::TruncatedHeader {
            available: bytes.len(),
        })?;

        let mut words = [0_u32; 20];
        for (word, chunk) in words.iter_mut().zip(header.chunks_exact(4)) {
            let mut data = [0_u8; 4];
            data.copy_from_slice(chunk);
            *word = u32::from_le_bytes(data);
        }

        let w0 = words[0];
        let w1 = words[1];
        let w2 = words[2];
        let w3 = words[3];
        let w4 = words[4];

        let raw_stage = ((w0 >> 10) & 0xf) as u8;

        // ShaderHeader maps Compute to Vertex for graphics headers.
        let stage = match raw_stage {
            0 | 1 => ShaderStage::Vertex,
            2 => ShaderStage::TessellationControl,
            3 => ShaderStage::TessellationEvaluation,
            4 => ShaderStage::Geometry,
            5 => ShaderStage::Fragment,
            value => return Err(Error::InvalidStage { value }),
        };

        // Header words 6 through 13 contain 32 packed IMAP bytes.
        let imap_types = std::array::from_fn(|i| ImapPixelType::from_byte(header[24 + i]));

        Ok(Self {
            words,
            sph_type: (w0 & 0x1f) as u8,
            version: ((w0 >> 5) & 0x1f) as u8,
            raw_stage,
            stage,
            mrt_enable: w0 & (1 << 14) != 0,
            kills_pixels: w0 & (1 << 15) != 0,
            does_global_store: w0 & (1 << 16) != 0,
            sass_version: ((w0 >> 17) & 0xf) as u8,
            gp_passthrough: w0 & (1 << 24) != 0,
            does_load_or_store: w0 & (1 << 26) != 0,
            does_fp64: w0 & (1 << 27) != 0,
            stream_out_mask: ((w0 >> 28) & 0xf) as u8,
            shader_local_memory_low_size: w1 & 0x00ff_ffff,
            per_patch_attribute_count: (w1 >> 24) as u8,
            shader_local_memory_high_size: w2 & 0x00ff_ffff,
            threads_per_input_primitive: (w2 >> 24) as u8,
            shader_local_memory_crs_size: w3 & 0x00ff_ffff,
            output_topology: ((w3 >> 24) & 0xf) as u8,
            max_output_vertex_count: (w4 & 0xfff) as u16,
            store_req_start: ((w4 >> 12) & 0xff) as u8,
            store_req_end: (w4 >> 24) as u8,
            imap_types,
            omap_targets: words[18],
            omap_sample_mask: words[19] & 1 != 0,
            omap_depth: words[19] & 2 != 0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Predicate {
    pub index: u8,
    pub inverted: bool,
}

impl Predicate {
    pub fn from_raw(raw: u64) -> Self {
        Self {
            index: ((raw >> 16) & 7) as u8,
            inverted: raw & 0x80000 != 0,
        }
    }

    pub fn is_true(self) -> bool {
        self.index == PREDICATE_TRUE && !self.inverted
    }
}

/// The execution predicate, absent for instructions marked NoPred.
pub fn predicate(op: &Decoded) -> Option<Predicate> {
    (op.props & PROP_NO_PRED == 0).then(|| Predicate::from_raw(op.raw))
}

/// Mirrors Decoder.IsUnconditionalBranch, including its raw predicate
/// inspection for branch-class instructions carrying NoPred.
pub fn is_unconditional_branch(op: &Decoded) -> bool {
    if op.props & PROP_BRA == 0 {
        return false;
    }

    if matches!(op.name, "Bra" | "Exit") && (op.raw & 0x1f) != u64::from(CCC_TRUE) {
        return false;
    }

    Predicate::from_raw(op.raw).is_true()
}

/// InstOp.GetAbsoluteAddress with checked arithmetic.
///
/// Bits 20 through 43 form a signed 24-bit byte displacement relative
/// to the instruction immediately following the current word.
pub fn relative_target(op: &Decoded) -> Result<u64, Error> {
    let immediate = (op.raw >> 20) & 0x00ff_ffff;
    let unsigned = i64::try_from(immediate).map_err(|_| Error::AddressOverflow {
        address: op.address,
    })?;

    let displacement = if immediate & 0x0080_0000 != 0 {
        unsigned - 0x0100_0000
    } else {
        unsigned
    };

    op.address
        .checked_add(WORD)
        .and_then(|next| next.checked_add_signed(displacement))
        .ok_or(Error::AddressOverflow {
            address: op.address,
        })
}

/// Convert a code-relative address to the original complete-buffer offset.
pub fn source_offset(address: u64) -> Result<usize, Error> {
    usize::try_from(address)
        .ok()
        .and_then(|offset| HEADER_SIZE.checked_add(offset))
        .ok_or(Error::AddressOverflow { address })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleWord {
    pub address: u64,
    pub source_offset: usize,
    pub raw: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    Break,
    Continue,
    Sync,
}

fn push_kind(name: &str) -> Option<MergeKind> {
    match name {
        "Pbk" => Some(MergeKind::Break),
        "Pcnt" => Some(MergeKind::Continue),
        "Ssy" => Some(MergeKind::Sync),
        _ => None,
    }
}

fn pop_kind(name: &str) -> Option<MergeKind> {
    match name {
        "Brk" => Some(MergeKind::Break),
        "Cont" => Some(MergeKind::Continue),
        "Sync" => Some(MergeKind::Sync),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushOp {
    pub address: u64,
    pub target: u64,
    pub kind: MergeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncTarget {
    pub push_address: u64,
    pub target: u64,
    pub kind: MergeKind,
    pub push_op_id: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    pub address: u64,
    pub target: u64,
    /// The source decoder's local continuation, when present.
    pub continuation: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Fallthrough,
    Branch,
    Merge { push_address: u64, kind: MergeKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub target: u64,
    pub kind: EdgeKind,
}

/// A half-open code-address interval within one function.
///
/// Successors are local block addresses. Fallthrough comes first when
/// present. Calls are represented separately from local graph edges.
/// A schedule-only interval can occur when two leaders straddle a
/// scheduling word.
#[derive(Debug, PartialEq, Eq)]
pub struct Block {
    pub address: u64,
    pub end_address: u64,
    pub instructions: Vec<Decoded>,
    pub predecessors: Vec<u64>,
    pub successors: Vec<Edge>,
    pub pushes: Vec<PushOp>,
    pub sync_targets: Vec<SyncTarget>,
    pub call: Option<Call>,
}

impl Block {
    pub fn last_op(&self) -> Option<&Decoded> {
        self.instructions.last()
    }

    pub fn next(&self) -> Option<u64> {
        self.successors
            .first()
            .filter(|edge| edge.kind == EdgeKind::Fallthrough)
            .map(|edge| edge.target)
    }

    pub fn has_next(&self) -> bool {
        self.next().is_some()
    }

    pub fn branch(&self) -> Option<u64> {
        self.successors
            .iter()
            .find(|edge| edge.kind == EdgeKind::Branch)
            .map(|edge| edge.target)
    }

    pub fn ends_in_return(&self) -> bool {
        self.last_op().is_some_and(|op| op.name == "Ret")
    }

    pub fn source_range(&self) -> Result<std::ops::Range<usize>, Error> {
        Ok(source_offset(self.address)?..source_offset(self.end_address)?)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Function {
    pub address: u64,
    /// Unique calling function addresses, in discovery order.
    pub callers: Vec<u64>,
    /// Sorted by the exact block entry address.
    pub blocks: Vec<Block>,
}

impl Function {
    pub fn block(&self, address: u64) -> Option<&Block> {
        self.blocks
            .binary_search_by_key(&address, |block| block.address)
            .ok()
            .and_then(|index| self.blocks.get(index))
    }

    pub fn entry(&self) -> Option<&Block> {
        self.block(self.address)
    }

    pub fn instruction(&self, address: u64) -> Option<&Decoded> {
        let index = self
            .blocks
            .partition_point(|block| block.address <= address)
            .checked_sub(1)?;

        let block = self.blocks.get(index)?;
        if address >= block.end_address {
            return None;
        }

        block
            .instructions
            .binary_search_by_key(&address, |op| op.address)
            .ok()
            .and_then(|index| block.instructions.get(index))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Program {
    pub header: Header,
    /// Entry function first, followed by functions in discovery order.
    pub functions: Vec<Function>,
    /// Unique scheduling words actually encountered during discovery.
    pub schedules: Vec<ScheduleWord>,
    /// Complete-buffer high-water mark, including the 80-byte header.
    /// Unreachable gaps below the highest accessed word are included.
    pub bytes_consumed: usize,
}

impl Program {
    pub fn bytes_consumed(&self) -> usize {
        self.bytes_consumed
    }

    pub fn function(&self, address: u64) -> Option<&Function> {
        self.functions.iter().find(|f| f.address == address)
    }

    pub fn main_function(&self) -> Option<&Function> {
        self.function(0)
    }

    pub fn schedule(&self, address: u64) -> Option<&ScheduleWord> {
        self.schedules
            .binary_search_by_key(&address, |word| word.address)
            .ok()
            .and_then(|index| self.schedules.get(index))
    }

    /// Return a structurally verified, single-block entry script.
    ///
    /// Predicated data instructions remain intact. Conditional termination,
    /// calls, returns, merge operations and all other branches disqualify
    /// the script. The final unconditional Exit is included.
    ///
    /// This verifies control flow and source continuity, not arithmetic
    /// instruction semantics or whether an external evaluator supports them.
    pub fn straight_line(&self) -> Option<Vec<ryubing_shader_isa::Decoded>> {
        let [function] = self.functions.as_slice() else {
            return None;
        };
        let [block] = function.blocks.as_slice() else {
            return None;
        };

        if function.address != 0
            || !function.callers.is_empty()
            || block.address != 0
            || !block.predecessors.is_empty()
            || !block.successors.is_empty()
            || !block.pushes.is_empty()
            || !block.sync_targets.is_empty()
            || block.call.is_some()
            || block.instructions.len() > MAX_INSTRUCTIONS
        {
            return None;
        }

        let (last, prefix) = block.instructions.split_last()?;

        if last.name != "Exit" || !is_unconditional_branch(last) {
            return None;
        }

        if prefix.iter().any(|op| {
            op.props & PROP_BRA != 0
                || push_kind(op.name).is_some()
                || unsupported_nonbranch(op.name)
        }) {
            return None;
        }

        let mut expected = 0_u64;
        let mut schedule_index = 0_usize;

        for op in &block.instructions {
            if expected & BUNDLE_MASK == 0 {
                let schedule = self.schedules.get(schedule_index)?;
                if schedule.address != expected
                    || schedule.source_offset != source_offset(expected).ok()?
                {
                    return None;
                }

                schedule_index = schedule_index.checked_add(1)?;
                expected = expected.checked_add(WORD)?;
            }

            if op.address != expected || decode(expected, op.raw)? != *op {
                return None;
            }

            expected = expected.checked_add(WORD)?;
        }

        if expected != block.end_address
            || schedule_index != self.schedules.len()
            || source_offset(expected).ok()? != self.bytes_consumed
        {
            return None;
        }

        let mut result = Vec::new();
        result.try_reserve_exact(block.instructions.len()).ok()?;
        result.extend_from_slice(&block.instructions);
        Some(result)
    }
}

#[derive(Default)]
struct Budget {
    instructions: usize,
    blocks: usize,
    functions: usize,
    edges: usize,
    pushes: usize,
    propagation_steps: usize,
}

fn charge(counter: &mut usize, maximum: usize, limit: Limit) -> Result<(), Error> {
    if *counter >= maximum {
        return Err(Error::LimitExceeded(limit));
    }
    *counter += 1;
    Ok(())
}

impl Budget {
    fn instruction(&mut self) -> Result<(), Error> {
        charge(
            &mut self.instructions,
            MAX_INSTRUCTIONS,
            Limit::Instructions,
        )
    }

    fn block(&mut self) -> Result<(), Error> {
        charge(&mut self.blocks, MAX_BLOCKS, Limit::Blocks)
    }

    fn function(&mut self) -> Result<(), Error> {
        charge(&mut self.functions, MAX_FUNCTIONS, Limit::Functions)
    }

    fn edge(&mut self) -> Result<(), Error> {
        charge(&mut self.edges, MAX_EDGES, Limit::Edges)
    }

    fn push_op(&mut self) -> Result<(), Error> {
        charge(&mut self.pushes, MAX_PUSH_OPS, Limit::PushOperations)
    }

    fn step(&mut self) -> Result<(), Error> {
        charge(
            &mut self.propagation_steps,
            MAX_PROPAGATION_STEPS,
            Limit::PropagationSteps,
        )
    }
}

fn append<T>(items: &mut Vec<T>, item: T) -> Result<(), Error> {
    items.try_reserve(1).map_err(|_| Error::AllocationFailed)?;
    items.push(item);
    Ok(())
}

fn next_address(address: u64) -> Result<u64, Error> {
    address
        .checked_add(WORD)
        .ok_or(Error::AddressOverflow { address })
}

fn inconsistent(address: u64) -> Error {
    Error::InconsistentGraph { address }
}

struct Input<'a> {
    bytes: &'a [u8],
    consumed: usize,
    schedules: HashMap<u64, ScheduleWord>,
}

impl<'a> Input<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            consumed: HEADER_SIZE,
            schedules: HashMap::new(),
        }
    }

    fn word_range(&self, address: u64) -> Result<std::ops::Range<usize>, Error> {
        let start = source_offset(address)?;
        let end = start
            .checked_add(WORD_SIZE)
            .ok_or(Error::AddressOverflow { address })?;

        if end > self.bytes.len() {
            return Err(Error::TruncatedWord {
                address,
                source_offset: start,
            });
        }

        if end - HEADER_SIZE > MAX_CODE_BYTES {
            return Err(Error::LimitExceeded(Limit::CodeBytes));
        }

        Ok(start..end)
    }

    fn validate_target(&self, from: u64, target: u64) -> Result<(), Error> {
        if target & (WORD - 1) != 0 {
            return Err(Error::MisalignedTarget { from, target });
        }

        // A target can point to a scheduling word. Its following
        // instruction must also be present before any queue grows.
        let instruction = if target & BUNDLE_MASK == 0 {
            next_address(target)?
        } else {
            target
        };

        match self.word_range(instruction) {
            Ok(_) => Ok(()),
            Err(Error::TruncatedWord { .. }) => Err(Error::TargetOutOfBounds { from, target }),
            Err(error) => Err(error),
        }
    }

    fn read(&mut self, address: u64) -> Result<u64, Error> {
        let range = self.word_range(address)?;
        let end = range.end;
        let source = self.bytes.get(range).ok_or(inconsistent(address))?;

        let mut word = [0_u8; WORD_SIZE];
        word.copy_from_slice(source);
        self.consumed = self.consumed.max(end);
        Ok(u64::from_le_bytes(word))
    }

    fn read_schedule(&mut self, address: u64) -> Result<(), Error> {
        if self.schedules.contains_key(&address) {
            return Ok(());
        }

        let raw = self.read(address)?;
        let offset = source_offset(address)?;

        // The validated address range bounds the number of unique
        // schedule words independently of the instruction budget.
        if self.schedules.len() >= MAX_CODE_BYTES / BUNDLE_SIZE {
            return Err(Error::LimitExceeded(Limit::CodeBytes));
        }

        self.schedules
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;
        self.schedules.insert(
            address,
            ScheduleWord {
                address,
                source_offset: offset,
                raw,
            },
        );
        Ok(())
    }

    fn target(&self, op: &Decoded) -> Result<u64, Error> {
        let target = relative_target(op)?;
        self.validate_target(op.address, target)?;
        Ok(target)
    }
}

fn unsupported_nonbranch(name: &str) -> bool {
    matches!(name, "Pret" | "Pexit" | "Rtt")
}

/// Direct targets have a relative immediate. The Ca form requires
/// information outside this buffer and must not be followed as an immediate.
fn validate_flow(op: &Decoded) -> Result<(), Error> {
    let indirect = || Error::UnsupportedIndirect {
        address: op.address,
        name: op.name,
    };
    let unsupported = || Error::UnsupportedFlow {
        address: op.address,
        name: op.name,
    };

    match op.name {
        "Brx" | "Jmx" | "Jmp" | "Jcal" => return Err(indirect()),
        "Bra" | "Cal" | "Pbk" | "Pcnt" | "Ssy" if op.raw & 0x20 != 0 => {
            return Err(indirect());
        }
        "Longjmp" | "Plongjmp" => return Err(unsupported()),
        name if unsupported_nonbranch(name) => return Err(unsupported()),
        _ => {}
    }

    if op.props & PROP_BRA != 0
        && !matches!(
            op.name,
            "Bra" | "Cal" | "Ret" | "Exit" | "Kil" | "Brk" | "Cont" | "Sync"
        )
    {
        return Err(unsupported());
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct WordRecord {
    address: u64,
    instruction: Option<Decoded>,
    leader: bool,
}

#[derive(Default)]
struct Discovery {
    // Each address is scanned once per function. New leaders can be
    // discovered inside ranges that were already scanned.
    words: HashMap<u64, WordRecord>,
    leaders: HashSet<u64>,
    pending: Vec<u64>,
    calls: Vec<u64>,
}

impl Discovery {
    fn enqueue(
        &mut self,
        input: &Input<'_>,
        budget: &mut Budget,
        from: u64,
        target: u64,
    ) -> Result<(), Error> {
        input.validate_target(from, target)?;

        if self.leaders.contains(&target) {
            return Ok(());
        }

        budget.block()?;

        self.leaders
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;
        self.pending
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;

        self.leaders.insert(target);
        self.pending.push(target);

        if let Some(word) = self.words.get_mut(&target) {
            word.leader = true;
        }

        Ok(())
    }

    fn record(&mut self, address: u64, instruction: Option<Decoded>) -> Result<(), Error> {
        if self.words.len() >= MAX_CODE_BYTES / WORD_SIZE {
            return Err(Error::LimitExceeded(Limit::CodeBytes));
        }

        self.words
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;

        let previous = self.words.insert(
            address,
            WordRecord {
                address,
                instruction,
                leader: self.leaders.contains(&address),
            },
        );

        if previous.is_some() {
            return Err(inconsistent(address));
        }
        Ok(())
    }

    fn scan(
        &mut self,
        input: &mut Input<'_>,
        budget: &mut Budget,
        entry: u64,
    ) -> Result<(), Error> {
        self.enqueue(input, budget, entry, entry)?;

        let mut cursor = 0_usize;
        while let Some(&start) = self.pending.get(cursor) {
            cursor += 1;
            let mut address = start;

            loop {
                if self.words.contains_key(&address) {
                    // A range reached from another starting point can
                    // become a new split point without rescanning it.
                    if !self.leaders.contains(&address) {
                        self.enqueue(input, budget, start, address)?;
                    }
                    break;
                }

                if address & BUNDLE_MASK == 0 {
                    // Validate the following executable word first.
                    input.word_range(next_address(address)?)?;
                    input.read_schedule(address)?;
                    self.record(address, None)?;
                    address = next_address(address)?;
                    continue;
                }

                let raw = input.read(address)?;
                let op = decode(address, raw).ok_or(Error::InvalidInstruction { address, raw })?;

                validate_flow(&op)?;

                let next = next_address(address)?;
                let is_branch = op.props & PROP_BRA != 0;

                let target = if matches!(op.name, "Bra" | "Cal") || push_kind(op.name).is_some() {
                    Some(input.target(&op)?)
                } else {
                    None
                };

                if is_branch && !is_unconditional_branch(&op) {
                    input.validate_target(address, next)?;
                }

                budget.instruction()?;

                if push_kind(op.name).is_some() {
                    budget.push_op()?;
                }

                self.record(address, Some(op))?;

                if let Some(target) = target {
                    if op.name == "Cal" {
                        // One call record per decoded call site.
                        append(&mut self.calls, target)?;
                    } else {
                        self.enqueue(input, budget, address, target)?;
                    }
                }

                if is_branch {
                    if !is_unconditional_branch(&op) {
                        self.enqueue(input, budget, address, next)?;
                    }
                    break;
                }

                address = next;
            }
        }

        Ok(())
    }

    /// Partition after discovery. This has the effect of Block.Split
    /// without moving previously decoded instructions between live blocks.
    fn into_blocks(self, input: &Input<'_>) -> Result<(Vec<Block>, Vec<u64>), Error> {
        let mut records = Vec::new();
        records
            .try_reserve_exact(self.words.len())
            .map_err(|_| Error::AllocationFailed)?;
        records.extend(self.words.into_values());
        records.sort_unstable_by_key(|record| record.address);

        let mut blocks: Vec<Block> = Vec::new();
        blocks
            .try_reserve_exact(self.leaders.len())
            .map_err(|_| Error::AllocationFailed)?;

        for record in records {
            if record.leader {
                blocks.push(Block {
                    address: record.address,
                    end_address: record.address,
                    instructions: Vec::new(),
                    predecessors: Vec::new(),
                    successors: Vec::new(),
                    pushes: Vec::new(),
                    sync_targets: Vec::new(),
                    call: None,
                });
            }

            let block = blocks.last_mut().ok_or(inconsistent(record.address))?;

            if block.end_address != record.address {
                return Err(inconsistent(record.address));
            }

            if let Some(op) = record.instruction {
                if let Some(kind) = push_kind(op.name) {
                    append(
                        &mut block.pushes,
                        PushOp {
                            address: op.address,
                            target: input.target(&op)?,
                            kind,
                        },
                    )?;
                }

                append(&mut block.instructions, op)?;
            }

            block.end_address = next_address(record.address)?;
        }

        if blocks.len() != self.leaders.len() {
            return Err(inconsistent(0));
        }

        Ok((blocks, self.calls))
    }
}

fn block_index(blocks: &[Block], address: u64) -> Result<usize, Error> {
    blocks
        .binary_search_by_key(&address, |block| block.address)
        .map_err(|_| inconsistent(address))
}

fn connect(
    blocks: &mut [Block],
    budget: &mut Budget,
    from: usize,
    target: u64,
    kind: EdgeKind,
) -> Result<(), Error> {
    let to = block_index(blocks, target)?;
    let origin = blocks.get(from).ok_or(inconsistent(target))?.address;

    budget.edge()?;

    blocks[from]
        .successors
        .try_reserve(1)
        .map_err(|_| Error::AllocationFailed)?;
    blocks[to]
        .predecessors
        .try_reserve(1)
        .map_err(|_| Error::AllocationFailed)?;

    blocks[from].successors.push(Edge { target, kind });
    blocks[to].predecessors.push(origin);
    Ok(())
}

fn connect_direct(
    blocks: &mut [Block],
    input: &Input<'_>,
    budget: &mut Budget,
) -> Result<(), Error> {
    for index in 0..blocks.len() {
        let end = blocks[index].end_address;
        let last = blocks[index].last_op().copied();

        // A schedule-only split still has a sequential successor.
        let falls_through = last.as_ref().is_none_or(|op| !is_unconditional_branch(op));

        if falls_through {
            connect(blocks, budget, index, end, EdgeKind::Fallthrough)?;
        }

        if let Some(op) = last {
            match op.name {
                "Bra" => {
                    let target = input.target(&op)?;
                    connect(blocks, budget, index, target, EdgeKind::Branch)?;
                }
                "Cal" => {
                    let target = input.target(&op)?;
                    budget.edge()?;
                    blocks[index].call = Some(Call {
                        address: op.address,
                        target,
                        continuation: falls_through.then_some(end),
                    });
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Persistent merge-stack node. A work item holds the stack top that
/// existed when the successor was queued. This replaces the explicit
/// restore operations in Decoder.PathBlockState.
#[derive(Debug, Clone, Copy)]
struct StackNode {
    push: PushOp,
    parent: Option<usize>,
    depth: usize,
}

#[derive(Debug, Clone, Copy)]
struct Visit {
    block: usize,
    top: Option<usize>,
    first_push: usize,
}

fn queue_visit(
    work: &mut Vec<Visit>,
    visited: &HashSet<usize>,
    budget: &mut Budget,
    visit: Visit,
) -> Result<(), Error> {
    if !visited.contains(&visit.block) {
        budget.step()?;
        append(work, visit)?;
    }
    Ok(())
}

fn propagate_push(
    blocks: &mut [Block],
    budget: &mut Budget,
    start: usize,
    push_index: usize,
) -> Result<(), Error> {
    let source = blocks
        .get(start)
        .and_then(|block| block.pushes.get(push_index))
        .copied()
        .ok_or(inconsistent(0))?;

    let mut visited = HashSet::<usize>::new();
    let mut stack = Vec::<StackNode>::new();
    let mut work = Vec::<Visit>::new();

    queue_visit(
        &mut work,
        &visited,
        budget,
        Visit {
            block: start,
            top: None,
            first_push: push_index,
        },
    )?;

    while let Some(visit) = work.pop() {
        let index = visit.block;

        if visited.contains(&index) {
            continue;
        }

        visited
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;
        visited.insert(index);

        let block = blocks.get(index).ok_or(inconsistent(source.address))?;

        let mut top = visit.top;

        for &push in block
            .pushes
            .get(visit.first_push..)
            .ok_or(inconsistent(block.address))?
        {
            budget.step()?;

            let depth = match top {
                Some(parent) => stack
                    .get(parent)
                    .ok_or(inconsistent(push.address))?
                    .depth
                    .checked_add(1)
                    .ok_or(Error::LimitExceeded(Limit::MergeDepth))?,
                None => 1,
            };

            if depth > MAX_MERGE_DEPTH {
                return Err(Error::LimitExceeded(Limit::MergeDepth));
            }

            let node_index = stack.len();
            append(
                &mut stack,
                StackNode {
                    push,
                    parent: top,
                    depth,
                },
            )?;
            top = Some(node_index);
        }

        let next = block.next();
        let pop = block.last_op().and_then(|op| pop_kind(op.name));

        // The untaken path retains the stack before the pop.
        if let Some(address) = next {
            let child = block_index(blocks, address)?;
            queue_visit(
                &mut work,
                &visited,
                budget,
                Visit {
                    block: child,
                    top,
                    first_push: 0,
                },
            )?;
        }

        if let Some(kind) = pop {
            let mut matched = None;

            while let Some(node_index) = top {
                budget.step()?;
                let node = *stack.get(node_index).ok_or(inconsistent(source.address))?;
                top = node.parent;

                if node.push.kind == kind {
                    matched = Some(node.push);
                    break;
                }
            }

            if let Some(consumed) = matched {
                if top.is_none() {
                    // Consuming the bottom node consumes the push whose
                    // propagation started this traversal.
                    if consumed.address != source.address {
                        return Err(inconsistent(consumed.address));
                    }

                    let already_present = blocks[index]
                        .sync_targets
                        .iter()
                        .any(|target| target.push_address == source.address);

                    if !already_present {
                        let id = blocks[index].sync_targets.len();

                        // Validate and charge the reverse/forward edge
                        // before growing the associated target list.
                        connect(
                            blocks,
                            budget,
                            index,
                            source.target,
                            EdgeKind::Merge {
                                push_address: source.address,
                                kind,
                            },
                        )?;

                        append(
                            &mut blocks[index].sync_targets,
                            SyncTarget {
                                push_address: source.address,
                                target: source.target,
                                kind,
                                push_op_id: id,
                            },
                        )?;
                    }
                } else {
                    // A nested push was consumed. Follow its destination
                    // while retaining the older branch-stack entries.
                    let child = block_index(blocks, consumed.target)?;
                    queue_visit(
                        &mut work,
                        &visited,
                        budget,
                        Visit {
                            block: child,
                            top,
                            first_push: 0,
                        },
                    )?;
                }
            }
        } else {
            // Direct non-pop blocks have at most a fallthrough and one
            // branch. Push the branch after fallthrough for LIFO traversal.
            for edge in &blocks[index].successors {
                budget.step()?;

                if edge.kind == EdgeKind::Fallthrough || Some(edge.target) == next {
                    continue;
                }

                let child = block_index(blocks, edge.target)?;
                queue_visit(
                    &mut work,
                    &visited,
                    budget,
                    Visit {
                        block: child,
                        top,
                        first_push: 0,
                    },
                )?;
            }
        }
    }

    Ok(())
}

fn propagate_merges(blocks: &mut [Block], budget: &mut Budget) -> Result<(), Error> {
    for index in 0..blocks.len() {
        let count = blocks[index].pushes.len();

        for push_index in 0..count {
            propagate_push(blocks, budget, index, push_index)?;
        }
    }

    // Refuse an unresolved pop instead of reporting an incomplete graph.
    for block in blocks {
        if let Some(op) = block.last_op() {
            if pop_kind(op.name).is_some() && block.sync_targets.is_empty() {
                return Err(Error::UnresolvedPop {
                    address: op.address,
                    name: op.name,
                });
            }
        }
    }

    Ok(())
}

fn enqueue_function(
    functions: &mut Vec<Function>,
    indices: &mut HashMap<u64, usize>,
    budget: &mut Budget,
    address: u64,
    caller: Option<u64>,
) -> Result<(), Error> {
    let index = if let Some(&index) = indices.get(&address) {
        index
    } else {
        budget.function()?;

        indices
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;
        functions
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;

        let index = functions.len();
        functions.push(Function {
            address,
            callers: Vec::new(),
            blocks: Vec::new(),
        });
        indices.insert(address, index);
        index
    };

    if let Some(caller) = caller {
        let function = functions.get_mut(index).ok_or(inconsistent(address))?;

        if !function.callers.contains(&caller) {
            append(&mut function.callers, caller)?;
        }
    }

    Ok(())
}

/// Parse a complete graphics shader buffer beginning with its 80-byte header.
///
/// The first code-relative word, at address zero, is a schedule word.
/// The first executable instruction is at code address eight, corresponding
/// to complete-buffer byte offset 88.
///
/// Only discovered code is decoded. Unreachable bytes need not contain
/// valid opcodes. No padding is required after a terminating instruction.
///
/// Recursion in the guest call graph does not recurse on the host stack.
pub fn parse_graphics(bytes: &[u8]) -> Result<Program, Error> {
    let header = Header::parse(bytes)?;

    let code_len = bytes
        .len()
        .checked_sub(HEADER_SIZE)
        .ok_or(Error::TruncatedHeader {
            available: bytes.len(),
        })?;

    if code_len > MAX_CODE_BYTES {
        return Err(Error::LimitExceeded(Limit::CodeBytes));
    }

    let mut input = Input::new(bytes);

    // Reject a partial entry bundle before allocating any graph storage.
    input.word_range(0)?;
    input.word_range(WORD)?;

    let mut budget = Budget::default();
    let mut functions = Vec::<Function>::new();
    let mut indices = HashMap::<u64, usize>::new();

    enqueue_function(&mut functions, &mut indices, &mut budget, 0, None)?;

    let mut cursor = 0_usize;

    while cursor < functions.len() {
        let entry = functions[cursor].address;
        let mut discovery = Discovery::default();

        discovery.scan(&mut input, &mut budget, entry)?;

        let (mut blocks, calls) = discovery.into_blocks(&input)?;
        connect_direct(&mut blocks, &input, &mut budget)?;
        propagate_merges(&mut blocks, &mut budget)?;

        functions[cursor].blocks = blocks;

        for target in calls {
            // Every target was checked before the call record was stored.
            enqueue_function(
                &mut functions,
                &mut indices,
                &mut budget,
                target,
                Some(entry),
            )?;
        }

        cursor += 1;
    }

    let mut schedules = Vec::new();
    schedules
        .try_reserve_exact(input.schedules.len())
        .map_err(|_| Error::AllocationFailed)?;
    schedules.extend(input.schedules.into_values());
    schedules.sort_unstable_by_key(|word| word.address);

    Ok(Program {
        header,
        functions,
        schedules,
        bytes_consumed: input.consumed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed words derived from the InstTable prefixes,
    // predicate fields and Ccc.T = 15.
    const EXIT: u64 = 0xe300_0000_0007_000f;
    const NOP: u64 = 0x50b0_0000_0007_0f00;
    const RET: u64 = 0xe320_0000_0007_000f;
    const SYNC: u64 = 0xf0f8_0000_0007_000f;
    const BRK: u64 = 0xe340_0000_0007_000f;
    const CONT: u64 = 0xe350_0000_0007_000f;
    const SCHEDULE: u64 = 0x0123_4567_89ab_cdef;

    fn shader(words: &[u64]) -> Vec<u8> {
        let mut bytes = vec![0_u8; HEADER_SIZE];
        for word in words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    fn put_header_word(bytes: &mut [u8], index: usize, word: u32) {
        let start = index * 4;
        bytes[start..start + 4].copy_from_slice(&word.to_le_bytes());
    }

    #[test]
    fn header_fields_and_packed_imap() {
        let mut bytes = shader(&[SCHEDULE, EXIT]);

        // SPH=3, version=2, stage=5, MRT, kills, global store,
        // SASS=9, passthrough, load/store, FP64, stream mask=10.
        put_header_word(&mut bytes, 0, 0xad13_d443);
        put_header_word(&mut bytes, 1, 0x1201_2345);
        put_header_word(&mut bytes, 2, 0x3406_789a);
        put_header_word(&mut bytes, 3, 0x0500_00fe);
        put_header_word(&mut bytes, 4, 0xab03_4123);
        put_header_word(&mut bytes, 6, 0x0000_00e4);
        put_header_word(&mut bytes, 13, 0x8000_0000);
        put_header_word(&mut bytes, 18, 0x8000_0001);
        put_header_word(&mut bytes, 19, 3);

        let h = Header::parse(&bytes).unwrap();

        assert_eq!(h.sph_type, 3);
        assert_eq!(h.version, 2);
        assert_eq!(h.raw_stage, 5);
        assert_eq!(h.stage, ShaderStage::Fragment);
        assert!(h.mrt_enable);
        assert!(h.kills_pixels);
        assert!(h.does_global_store);
        assert_eq!(h.sass_version, 9);
        assert!(h.gp_passthrough);
        assert!(h.does_load_or_store);
        assert!(h.does_fp64);
        assert_eq!(h.stream_out_mask, 10);
        assert_eq!(h.shader_local_memory_low_size, 0x012345);
        assert_eq!(h.per_patch_attribute_count, 0x12);
        assert_eq!(h.shader_local_memory_high_size, 0x06789a);
        assert_eq!(h.threads_per_input_primitive, 0x34);
        assert_eq!(h.shader_local_memory_crs_size, 0xfe);
        assert_eq!(h.output_topology, 5);
        assert_eq!(h.max_output_vertex_count, 0x123);
        assert_eq!(h.store_req_start, 0x34);
        assert_eq!(h.store_req_end, 0xab);
        assert_eq!(
            h.imap_types[0],
            ImapPixelType {
                x: PixelImap::Unused,
                y: PixelImap::Constant,
                z: PixelImap::Perspective,
                w: PixelImap::ScreenLinear,
            }
        );
        assert_eq!(h.imap_types[0].first_used_type(), PixelImap::Constant);
        assert_eq!(h.imap_types[31].w, PixelImap::Perspective);
        assert_eq!(h.imap_types[31].first_used_type(), PixelImap::Perspective);
        assert_eq!(h.omap_targets, 0x8000_0001);
        assert!(h.omap_sample_mask);
        assert!(h.omap_depth);
    }

    #[test]
    fn compute_header_maps_to_vertex_and_reserved_stage_fails() {
        let mut bytes = shader(&[0, EXIT]);
        let h = Header::parse(&bytes).unwrap();

        assert_eq!(h.raw_stage, 0);
        assert_eq!(h.stage, ShaderStage::Vertex);

        put_header_word(&mut bytes, 0, 6 << 10);
        assert_eq!(Header::parse(&bytes), Err(Error::InvalidStage { value: 6 }));
    }

    #[test]
    fn minimum_program_needs_no_trailing_bundle_padding() {
        let bytes = shader(&[SCHEDULE, EXIT]);
        let program = parse_graphics(&bytes).unwrap();

        assert_eq!(bytes.len(), 96);
        assert_eq!(program.bytes_consumed(), 96);
        assert_eq!(program.schedules.len(), 1);
        assert_eq!(program.schedules[0].raw, SCHEDULE);
        assert_eq!(program.schedules[0].source_offset, 80);

        let block = program.main_function().unwrap().entry().unwrap();
        assert_eq!(block.address, 0);
        assert_eq!(block.end_address, 16);
        assert_eq!(block.source_range().unwrap(), 80..96);

        let script = program.straight_line().unwrap();
        assert_eq!(script.len(), 1);
        assert_eq!(script[0].address, 8);
        assert_eq!(script[0].raw, EXIT);
        assert_eq!(script[0].name, "Exit");
        assert_eq!(source_offset(script[0].address).unwrap(), 88);
    }

    #[test]
    fn schedules_are_skipped_and_addresses_preserved() {
        let bytes = shader(&[SCHEDULE, NOP, NOP, NOP, EXIT, EXIT]);
        let program = parse_graphics(&bytes).unwrap();

        let script = program.straight_line().unwrap();
        let addresses: Vec<_> = script.iter().map(|op| op.address).collect();

        assert_eq!(addresses, vec![8, 16, 24, 40]);
        assert_eq!(program.schedules.len(), 2);
        assert_eq!(program.schedule(32).unwrap().raw, EXIT);
        assert_eq!(program.schedule(32).unwrap().source_offset, 112);
        assert_eq!(program.bytes_consumed(), 128);
        assert!(program.main_function().unwrap().instruction(32).is_none());
    }

    #[test]
    fn unreachable_trailing_bytes_are_ignored() {
        let mut bytes = shader(&[SCHEDULE, EXIT, 0, 0]);
        bytes.extend_from_slice(&[0xff, 0xaa, 0xbb]);

        let program = parse_graphics(&bytes).unwrap();
        assert_eq!(program.bytes_consumed(), 96);
        assert_eq!(program.straight_line().unwrap().len(), 1);
    }

    #[test]
    fn unconditional_forward_branch_skips_invalid_word() {
        // PC=8, next=16, displacement=8, target=24.
        let bra = 0xe240_0000_0087_000f;
        let bytes = shader(&[SCHEDULE, bra, 0, EXIT]);

        let program = parse_graphics(&bytes).unwrap();
        let function = program.main_function().unwrap();
        let entry = function.entry().unwrap();

        assert_eq!(entry.branch(), Some(24));
        assert_eq!(entry.next(), None);
        assert_eq!(function.blocks.len(), 2);
        assert_eq!(function.block(24).unwrap().predecessors, vec![0]);
        assert!(function.instruction(16).is_none());
        assert_eq!(program.bytes_consumed(), 112);
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn branch_can_target_schedule_word() {
        // PC=8, next=16, displacement=16, target=32.
        let bra = 0xe240_0000_0107_000f;
        let bytes = shader(&[0, bra, 0, 0, SCHEDULE, EXIT]);

        let program = parse_graphics(&bytes).unwrap();
        let function = program.main_function().unwrap();

        assert_eq!(function.entry().unwrap().branch(), Some(32));
        let target = function.block(32).unwrap();
        assert_eq!(target.instructions[0].address, 40);
        assert_eq!(target.end_address, 48);
        assert_eq!(program.schedule(32).unwrap().raw, SCHEDULE);
    }

    #[test]
    fn conditional_branch_orders_fallthrough_first() {
        // P0, Ccc.T, PC=8, target=24.
        let bra = 0xe240_0000_0080_000f;
        let bytes = shader(&[0, bra, EXIT, EXIT]);

        let program = parse_graphics(&bytes).unwrap();
        let entry = program.main_function().unwrap().entry().unwrap();

        assert_eq!(entry.successors.len(), 2);
        assert_eq!(entry.next(), Some(16));
        assert_eq!(entry.branch(), Some(24));
        assert_eq!(
            predicate(entry.last_op().unwrap()),
            Some(Predicate {
                index: 0,
                inverted: false,
            })
        );
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn inverted_pt_and_nontrue_ccc_require_fallthrough() {
        let inverted_exit = 0xe300_0000_000f_000f;
        let conditional_exit = 0xe300_0000_0007_0002;

        for first in [inverted_exit, conditional_exit] {
            let bytes = shader(&[0, first, EXIT]);
            let program = parse_graphics(&bytes).unwrap();
            let entry = program.main_function().unwrap().entry().unwrap();

            assert_eq!(entry.next(), Some(16));
            assert!(program.straight_line().is_none());

            let truncated = shader(&[0, first]);
            assert!(matches!(
                parse_graphics(&truncated),
                Err(Error::TargetOutOfBounds {
                    from: 8,
                    target: 16
                })
            ));
        }
    }

    #[test]
    fn backward_branch_splits_previously_scanned_range() {
        // PC=24, next=32, displacement=-16, target=16.
        let bra = 0xe240_0fff_ff07_000f;
        let bytes = shader(&[0, NOP, NOP, bra]);

        let program = parse_graphics(&bytes).unwrap();
        let function = program.main_function().unwrap();

        assert_eq!(function.blocks.len(), 2);
        let left = function.block(0).unwrap();
        let right = function.block(16).unwrap();

        assert_eq!(left.end_address, 16);
        assert_eq!(left.instructions.len(), 1);
        assert_eq!(left.next(), Some(16));
        assert_eq!(right.instructions.len(), 2);
        assert_eq!(right.branch(), Some(16));
        assert_eq!(right.predecessors, vec![0, 16]);
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn negative_relative_offset_can_return_to_schedule_zero() {
        // PC=8, next=16, displacement=-16.
        let bra = 0xe240_0fff_ff07_000f;
        let bytes = shader(&[0, bra]);

        let program = parse_graphics(&bytes).unwrap();
        let entry = program.main_function().unwrap().entry().unwrap();

        assert_eq!(entry.branch(), Some(0));
        assert_eq!(entry.predecessors, vec![0]);
        assert_eq!(program.bytes_consumed(), 96);
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn call_discovers_function_and_preserves_return() {
        // CAL at 8 uses displacement 8 and has raw predicate bits zero.
        // The source decoder therefore retains a continuation at 16.
        let cal = 0xe260_0000_0080_0000;
        let bytes = shader(&[0, cal, EXIT, RET]);

        let program = parse_graphics(&bytes).unwrap();
        assert_eq!(program.functions.len(), 2);

        let entry = program.main_function().unwrap().entry().unwrap();
        assert_eq!(predicate(entry.last_op().unwrap()), None);
        assert_eq!(
            entry.call,
            Some(Call {
                address: 8,
                target: 24,
                continuation: Some(16),
            })
        );
        assert_eq!(entry.next(), Some(16));

        let callee = program.function(24).unwrap();
        assert_eq!(callee.callers, vec![0]);
        assert!(callee.entry().unwrap().ends_in_return());
        assert!(!callee.entry().unwrap().has_next());
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn cal_raw_pt_suppresses_source_decoder_fallthrough() {
        let cal = 0xe260_0000_0087_0000;
        let bytes = shader(&[0, cal, 0, RET]);

        let program = parse_graphics(&bytes).unwrap();
        let entry = program.main_function().unwrap().entry().unwrap();

        assert_eq!(entry.next(), None);
        assert_eq!(entry.call.unwrap().continuation, None);
        assert!(program.function(24).is_some());
    }

    #[test]
    fn recursive_call_is_discovered_once() {
        // PC=8, next=16, displacement=-16, callee=0.
        let cal = 0xe260_0fff_ff00_0000;
        let bytes = shader(&[0, cal, EXIT]);

        let program = parse_graphics(&bytes).unwrap();
        assert_eq!(program.functions.len(), 1);
        assert_eq!(program.functions[0].callers, vec![0]);
        assert!(program.straight_line().is_none());
    }

    #[test]
    fn predicate_controls_return_but_ccc_does_not() {
        // Decoder.IsUnconditional only tests Ccc for Bra and Exit.
        let ret_with_nontrue_ccc = 0xe320_0000_0007_0002;
        let program = parse_graphics(&shader(&[0, ret_with_nontrue_ccc])).unwrap();

        assert!(!program.main_function().unwrap().entry().unwrap().has_next());
        assert!(program.straight_line().is_none());

        let predicated_ret = 0xe320_0000_0000_000f;
        let program = parse_graphics(&shader(&[0, predicated_ret, EXIT])).unwrap();
        assert_eq!(
            program.main_function().unwrap().entry().unwrap().next(),
            Some(16)
        );
    }

    #[test]
    fn matching_push_and_pop_pairs() {
        // Push at 8, displacement 8, target 24. Pop at 16.
        for (push, pop, kind) in [
            (0xe290_0000_0080_0000, SYNC, MergeKind::Sync),
            (0xe2a0_0000_0080_0000, BRK, MergeKind::Break),
            (0xe2b0_0000_0080_0000, CONT, MergeKind::Continue),
        ] {
            let bytes = shader(&[0, push, pop, EXIT]);
            let program = parse_graphics(&bytes).unwrap();
            let function = program.main_function().unwrap();
            let entry = function.entry().unwrap();

            assert_eq!(entry.pushes.len(), 1);
            assert_eq!(entry.pushes[0].target, 24);
            assert_eq!(entry.pushes[0].kind, kind);
            assert_eq!(
                entry.sync_targets,
                vec![SyncTarget {
                    push_address: 8,
                    target: 24,
                    kind,
                    push_op_id: 0,
                }]
            );
            assert_eq!(entry.successors[0].target, 24);
            assert_eq!(function.block(24).unwrap().predecessors, vec![0]);
            assert!(program.straight_line().is_none());
        }
    }

    #[test]
    fn nested_merge_stack_follows_inner_target() {
        // SSY at 8 -> 48, PBK at 16 -> 40.
        // BRK at 24 consumes PBK, then SYNC at 40 consumes SSY.
        let ssy = 0xe290_0000_0200_0000;
        let pbk = 0xe2a0_0000_0100_0000;
        let bytes = shader(&[0, ssy, pbk, BRK, SCHEDULE, SYNC, EXIT]);

        let program = parse_graphics(&bytes).unwrap();
        let function = program.main_function().unwrap();

        assert_eq!(function.entry().unwrap().sync_targets[0].target, 40);
        let sync = function.block(40).unwrap();
        assert_eq!(sync.sync_targets[0].push_address, 8);
        assert_eq!(sync.sync_targets[0].target, 48);
        assert_eq!(function.block(48).unwrap().last_op().unwrap().name, "Exit");
    }

    #[test]
    fn unmatched_merge_is_rejected() {
        assert!(matches!(
            parse_graphics(&shader(&[0, SYNC])),
            Err(Error::UnresolvedPop {
                address: 8,
                name: "Sync"
            })
        ));

        let pbk = 0xe2a0_0000_0080_0000;
        assert!(matches!(
            parse_graphics(&shader(&[0, pbk, SYNC, EXIT])),
            Err(Error::UnresolvedPop {
                address: 16,
                name: "Sync"
            })
        ));
    }

    #[test]
    fn indirect_and_external_flow_is_rejected() {
        for word in [
            0xe250_0000_0007_000f, // Brx
            0xe200_0000_0007_000f, // Jmx
            0xe210_0000_0007_000f, // Jmp
            0xe220_0000_0007_000f, // Jcal
            0xe240_0000_0007_002f, // Bra.Ca
            0xe260_0000_0000_0020, // Cal.Ca
            0xe290_0000_0000_0020, // Ssy.Ca
        ] {
            assert!(matches!(
                parse_graphics(&shader(&[0, word])),
                Err(Error::UnsupportedIndirect { address: 8, .. })
            ));
        }
    }

    #[test]
    fn invalid_and_truncated_inputs() {
        for len in [0, 1, 79] {
            assert_eq!(
                parse_graphics(&vec![0; len]),
                Err(Error::TruncatedHeader { available: len })
            );
        }

        for len in [80, 81, 87, 88, 89, 95] {
            assert!(matches!(
                parse_graphics(&vec![0; len]),
                Err(Error::TruncatedWord { .. })
            ));
        }

        assert!(matches!(
            parse_graphics(&shader(&[0, 0])),
            Err(Error::InvalidInstruction { address: 8, raw: 0 })
        ));

        assert!(matches!(
            parse_graphics(&shader(&[0, NOP])),
            Err(Error::TruncatedWord { address: 16, .. })
        ));

        // A complete schedule word cannot replace a missing instruction.
        assert!(matches!(
            parse_graphics(&shader(&[0, NOP, NOP, NOP, SCHEDULE])),
            Err(Error::TruncatedWord { address: 40, .. })
        ));
    }

    #[test]
    fn malformed_relative_targets() {
        // PC=8, next=16, displacement=1.
        let unaligned = 0xe240_0000_0017_000f;
        assert_eq!(
            parse_graphics(&shader(&[0, unaligned, EXIT])),
            Err(Error::MisalignedTarget {
                from: 8,
                target: 17,
            })
        );

        // PC=8, next=16, displacement=8, missing target=24.
        let outside = 0xe240_0000_0087_000f;
        assert_eq!(
            parse_graphics(&shader(&[0, outside, EXIT])),
            Err(Error::TargetOutOfBounds {
                from: 8,
                target: 24,
            })
        );

        // PC=8, next=16, displacement=-24 would produce -8.
        let negative = 0xe240_0fff_fe87_000f;
        assert_eq!(
            parse_graphics(&shader(&[0, negative])),
            Err(Error::AddressOverflow { address: 8 })
        );

        // PC=8, target=32, with only the target schedule present.
        let schedule_only = 0xe240_0000_0107_000f;
        assert_eq!(
            parse_graphics(&shader(&[0, schedule_only, 0, 0, SCHEDULE])),
            Err(Error::TargetOutOfBounds {
                from: 8,
                target: 32,
            })
        );
    }

    #[test]
    fn checked_address_helpers_reject_overflow() {
        assert!(matches!(
            source_offset(u64::MAX),
            Err(Error::AddressOverflow { .. })
        ));

        let mut op = decode(8, 0xe240_0000_0007_000f).unwrap();
        op.address = u64::MAX - 7;

        assert!(matches!(
            relative_target(&op),
            Err(Error::AddressOverflow { .. })
        ));
    }

    #[test]
    fn resource_limits_fail_before_counter_growth() {
        let mut budget = Budget {
            instructions: MAX_INSTRUCTIONS,
            blocks: MAX_BLOCKS,
            functions: MAX_FUNCTIONS,
            edges: MAX_EDGES,
            pushes: MAX_PUSH_OPS,
            propagation_steps: MAX_PROPAGATION_STEPS,
        };

        assert_eq!(
            budget.instruction(),
            Err(Error::LimitExceeded(Limit::Instructions))
        );
        assert_eq!(budget.block(), Err(Error::LimitExceeded(Limit::Blocks)));
        assert_eq!(
            budget.function(),
            Err(Error::LimitExceeded(Limit::Functions))
        );
        assert_eq!(budget.edge(), Err(Error::LimitExceeded(Limit::Edges)));
        assert_eq!(
            budget.push_op(),
            Err(Error::LimitExceeded(Limit::PushOperations))
        );
        assert_eq!(
            budget.step(),
            Err(Error::LimitExceeded(Limit::PropagationSteps))
        );

        assert_eq!(budget.instructions, MAX_INSTRUCTIONS);
        assert_eq!(budget.blocks, MAX_BLOCKS);
        assert_eq!(budget.functions, MAX_FUNCTIONS);
        assert_eq!(budget.edges, MAX_EDGES);
        assert_eq!(budget.pushes, MAX_PUSH_OPS);
        assert_eq!(budget.propagation_steps, MAX_PROPAGATION_STEPS);
    }

    #[test]
    fn excessive_input_is_rejected_before_discovery() {
        let bytes = vec![0; HEADER_SIZE + MAX_CODE_BYTES + 1];

        assert_eq!(
            parse_graphics(&bytes),
            Err(Error::LimitExceeded(Limit::CodeBytes))
        );
    }
}
