#![forbid(unsafe_code)]

//! CPU-only translation of a restricted Maxwell graphics instruction stream.
//!
//! Input consists of decoded instructions in execution order, without schedule
//! words. Addresses are aligned byte addresses and may contain gaps.
//!
//! The ABI used by this translator assumes R255 is RZ and P7 is PT.
//!
//! Vertex input:
//! - ALD 0x080..=0x08c -> float4 position [[attribute(0)]]
//! - ALD 0x090..=0x09c -> float4 color    [[attribute(1)]]
//!
//! Vertex output:
//! - AST 0x070..=0x07c -> float4 position [[position]]
//! - AST 0x080..=0x08c -> float4 color    [[user(locn0)]]
//!
//! Fragment input:
//! - IPA 0x080..=0x08c -> float4 color [[user(locn0)]]
//! - Center sampling with no perspective correction.
//! - TEX and TEXS share one bound 2D texture and sampler at index 0.
//!   The handle offset is measured in words within the selected buffer.
//!
//! Fragment output:
//! - R0, R1, R2, R3 -> float4 color0 [[color(0)]]
//!
//! Attribute offsets are byte offsets. Each lane occupies four bytes.
//! Vertex buffer 1 carries the two float4 values used to convert Maxwell
//! coordinates, depth and orientation to the Metal viewport.
//! Buffer 2 of each stage contains its own dense list of constant words.
//! Decoded instructions retain the binding location, never a live value.
//!
//! A vertex stage must write its entire position. Color is optional, but
//! writing any color component requires writing all four. A fragment stage
//! using IPA requires a vertex stage supplying color.
//!
//! Translation builds source without accessing the host graphics device.

mod float;
mod sample;
use ryubing_shader_graph::{ShaderStage, parse_graphics};
use ryubing_shader_isa::{Decoded, decode};
use std::fmt;

/// Maximum instruction count, including the terminal EXIT.
pub const MAX_INSTRUCTIONS: usize = 1024;

/// Maximum length of a successfully translated MSL source in bytes.
pub const MAX_SOURCE_BYTES: usize = 128 * 1024;
/// Leave stage uploads below the small constant data limit of Metal.
pub const MAX_STAGE_WORDS: usize = 960;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Constant {
    pub slot: u8,
    pub word: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

/// A translation failure. The index is zero-based in the slice.
///
/// MissingExit uses the index immediately following the body.
/// Output completeness errors refer to the terminal EXIT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    pub index: usize,
    pub kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    InstructionLimit,
    SourceLimit,
    UnalignedAddress,
    DecodeMismatch,
    Predicated,
    MissingExit,
    EarlyExit,
    UnsupportedEncoding,
    WrongStage,
    InvalidAttribute,
    InvalidRegisterRange,
    UninitializedRegister(usize),
    IncompletePosition,
    IncompleteColor,
    IncompleteRenderTarget,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} at instruction {}", self.kind, self.index)
    }
}

impl std::error::Error for Error {}

use ErrorKind::*;

const PROLOGUE: &str = "#include <metal_stdlib>\nusing namespace metal;\n\n";
const RZ: usize = 255;
const PT: u64 = 7 << 16;
const PREDICATE: u64 = 0xf << 16;

const RD: u64 = 0xff;
const RA: u64 = 0xff << 8;
const RB: u64 = 0xff << 20;
const RC: u64 = 0xff << 39;
const CBUF: u64 = 0x7ffff << 20;

const IMM20: u64 = (0x7ffff << 20) | (1 << 56);
const IMM32: u64 = 0xffff_ffff << 20;

const ATTRIBUTE_FIELDS: u64 = RD | (0x7ff << 20) | (3 << 47);
const IPA_FIELDS: u64 = RD | (0x3ff << 28);

const EXIT: u64 = 0xe300_0000_0007_000f;
const NOP: u64 = 0x50b0_0000_0007_0f00;

const LANES: [char; 4] = ['x', 'y', 'z', 'w'];

const POSITION_OUTPUT: usize = 0x70;
const POSITION_INPUT: usize = 0x80;
const COLOR_INPUT: usize = 0x90;
const COLOR_VARYING: usize = 0x80;

/// A value is always a bounded leaf expression.
///
/// Arithmetic produces fresh, immutable temporaries. MOV copies a reference
/// to the current value, and AST snapshots it. Subsequent register writes
/// therefore cannot change an earlier store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Value {
    Bits(u32),
    Position(char),
    Color(char),
    Temp(usize),
    Sample(usize, char),
    Constant(usize),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Bits(bits) => write!(f, "as_type<float>(0x{bits:08x}u)"),
            Self::Position(lane) => write!(f, "in.position.{lane}"),
            Self::Color(lane) => write!(f, "in.color.{lane}"),
            Self::Temp(index) => write!(f, "t{index}"),
            Self::Constant(index) => write!(f, "as_type<float>(uniforms[{index}])"),
            Self::Sample(index, lane) => write!(f, "s{index}.{lane}"),
        }
    }
}

struct Translator {
    registers: [Option<Value>; RZ],
    position: [Option<Value>; 4],
    color: [Option<Value>; 4],
    reads_position: bool,
    reads_color: bool,
    texture_word: Option<u16>,
    constants: Vec<Constant>,
    body: String,
}

impl Translator {
    fn new() -> Self {
        Self {
            registers: [None; RZ],
            position: [None; 4],
            color: [None; 4],
            reads_position: false,
            reads_color: false,
            texture_word: None,
            constants: Vec::new(),
            body: String::new(),
        }
    }

    fn word(&mut self, slot: u32, word: u32) -> Result<Value, ErrorKind> {
        if slot >= 18 || word >= 0x4000 {
            return Err(UnsupportedEncoding);
        }
        let key = Constant {
            slot: slot as u8,
            word: word as u16,
        };
        if let Some(index) = self.constants.iter().position(|entry| *entry == key) {
            return Ok(Value::Constant(index));
        }
        if self.constants.len() == MAX_STAGE_WORDS {
            return Err(SourceLimit);
        }
        let n = self.constants.len();
        self.constants.push(key);
        Ok(Value::Constant(n))
    }
    fn operand(&mut self, raw: u64) -> Result<Value, ErrorKind> {
        self.word(((raw >> 34) & 31) as u32, ((raw >> 20) & 0x3fff) as u32)
    }
    fn read(&self, register: usize) -> Result<Value, ErrorKind> {
        if register == RZ {
            return Ok(Value::Bits(0));
        }

        self.registers
            .get(register)
            .copied()
            .ok_or(InvalidRegisterRange)?
            .ok_or(UninitializedRegister(register))
    }

    fn write(&mut self, register: usize, value: Value) -> Result<(), ErrorKind> {
        // Discard destinations and ranges reaching RZ are outside this subset.
        let slot = self
            .registers
            .get_mut(register)
            .ok_or(InvalidRegisterRange)?;

        *slot = Some(value);
        Ok(())
    }

    fn attribute(&mut self, raw: u64, load: bool) -> Result<(), ErrorKind> {
        let first_register = (raw & RD) as usize;
        let offset = ((raw >> 20) & 0x7ff) as usize;
        let count = (((raw >> 47) & 3) as usize) + 1;

        if offset & 3 != 0 {
            return Err(InvalidAttribute);
        }

        let base = offset & !0xf;
        let first_lane = (offset & 0xf) / 4;

        // Reject transfers crossing an attribute boundary.
        let lane_end = first_lane.checked_add(count).ok_or(InvalidAttribute)?;
        let lanes = LANES.get(first_lane..lane_end).ok_or(InvalidAttribute)?;

        // AST may explicitly read RZ. ALD must only write real registers.
        let register_limit = if load { RZ } else { RZ + 1 };
        let register_end = first_register
            .checked_add(count)
            .ok_or(InvalidRegisterRange)?;

        if register_end > register_limit {
            return Err(InvalidRegisterRange);
        }

        for (index, &lane) in lanes.iter().enumerate() {
            let register = first_register + index;
            let component = first_lane + index;

            match (load, base) {
                (true, POSITION_INPUT) => {
                    self.reads_position = true;
                    self.write(register, Value::Position(lane))?;
                }
                (true, COLOR_INPUT) => {
                    self.reads_color = true;
                    self.write(register, Value::Color(lane))?;
                }
                (false, POSITION_OUTPUT) => {
                    let value = self.read(register)?;
                    self.position[component] = Some(value);
                }
                (false, COLOR_VARYING) => {
                    let value = self.read(register)?;
                    self.color[component] = Some(value);
                }
                _ => return Err(InvalidAttribute),
            }
        }

        Ok(())
    }

    fn instruction(&mut self, stage: Stage, index: usize, op: &Decoded) -> Result<(), ErrorKind> {
        let raw = op.raw;

        // Every bit outside the listed operand fields must match exactly.
        // This rejects modifiers and reserved bits without silently ignoring
        // fields that the backend does not implement.
        let form = |fixed: u64, fields: u64| (raw & !fields) == (fixed | PT);

        let d = (raw & RD) as usize;
        let a = ((raw >> 8) & 0xff) as usize;
        let b = ((raw >> 20) & 0xff) as usize;

        let imm32 = Value::Bits(((raw & IMM32) >> 20) as u32);

        let expression = match op.emitter {
            "Nop" if raw == NOP => return Ok(()),

            "Ald" | "Ast" => {
                if stage != Stage::Vertex {
                    return Err(WrongStage);
                }

                let load = op.emitter == "Ald";
                let opcode = if load {
                    0xefd8_0000_0000_0000
                } else {
                    0xeff0_0000_0000_0000
                };

                // SrcA and the register at bit 39 must both be RZ.
                // P, O, indirect addressing and all other extra bits are off.
                if !form(opcode | RA | RC, ATTRIBUTE_FIELDS) {
                    return Err(UnsupportedEncoding);
                }

                return self.attribute(raw, load);
            }

            "MovC" if form(0x4c98_0000_0000_0000 | (0xf << 39), RD | CBUF) => {
                let value = self.operand(raw)?;
                return self.write(d, value);
            }
            "Ldc"
                if form(
                    0xef90_0000_0000_0000,
                    RD | RA | (0x1f_ffff << 20) | (3 << 44) | (7 << 48),
                ) =>
            {
                // InstEmitMemory.Ldc uses a signed byte displacement and
                // selects either one or two consecutive 32-bit words.
                let Value::Bits(mut base) = self.read(a)? else {
                    return Err(UnsupportedEncoding);
                };
                let mut slot = ((raw >> 36) & 31) as u32;
                if raw & (1 << 45) != 0 {
                    slot += base >> 16;
                    base &= 0xffff;
                }
                let addr = base.wrapping_add_signed(i32::from((raw >> 20) as i16));
                let count = match (raw >> 48) & 7 {
                    4 => 1,
                    5 => 2,
                    _ => return Err(UnsupportedEncoding),
                };
                if addr & 3 != 0 {
                    return Err(UnsupportedEncoding);
                }
                for n in 0..count {
                    let val = self.word(slot, (addr >> 2) + n)?;
                    self.write(d + n as usize, val)?;
                }
                return Ok(());
            }
            "MovR" if form(0x5c98_0000_0000_0000 | (0xf << 39), RD | RB) => {
                // InstMovR.SrcA is encoded at bit 20.
                let value = self.read(b)?;
                return self.write(d, value);
            }

            "MovI" if form(0x3898_0000_0000_0000 | (0xf << 39), RD | IMM20) => {
                // InstEmit.MovI copies Imm20 directly, without converting
                // it to a floating-point or sign-extended immediate.
                let low = ((raw >> 20) & 0x7ffff) as u32;
                let high = ((raw >> 37) & 0x80000) as u32;
                return self.write(d, Value::Bits(low | high));
            }

            "Mov32i" if form(0x0100_0000_0000_0000 | (0xf << 12), RD | IMM32) => {
                return self.write(d, imm32);
            }

            "Tex" | "Texs" => {
                if stage != Stage::Fragment {
                    return Err(WrongStage);
                }
                let tex = sample::decode(raw).map_err(|_| UnsupportedEncoding)?;
                if self
                    .texture_word
                    .is_some_and(|old| old != tex.handle_word_offset)
                {
                    return Err(UnsupportedEncoding);
                }
                self.texture_word = Some(tex.handle_word_offset);
                // Both sources precede all four writes. Coordinates and
                // results can share registers without changing the sample.
                let x = self.read(usize::from(tex.coords[0]))?;
                let y = self.read(usize::from(tex.coords[1]))?;
                let lod = match tex.mode {
                    sample::Mode::Auto => "",
                    sample::Mode::LevelZero => ", level(0.0f)",
                };
                let line = format!(
                    "    const float4 s{index} = image0.sample(sampler0, float2({x}, {y}){lod});\n"
                );
                if line.len() > MAX_SOURCE_BYTES.saturating_sub(self.body.len()) {
                    return Err(SourceLimit);
                }
                self.body.push_str(&line);
                for (lane, dest) in LANES.into_iter().zip(tex.rgba) {
                    if let Some(reg) = dest {
                        self.write(usize::from(reg), Value::Sample(index, lane))?;
                    }
                }
                return Ok(());
            }

            "Ipa" => {
                if stage != Stage::Fragment {
                    return Err(WrongStage);
                }

                // Direct, center-sampled IPA with SrcPred = PT,
                // SrcPredInv = false, SrcA = SrcC = RZ.
                const IPA: u64 = 0xe000_0000_0000_0000 | RA | RC | (7 << 47);

                let pass = form(IPA | RB, IPA_FIELDS);
                let multiply = form(IPA | (1 << 54), IPA_FIELDS | RB);

                if !pass && !multiply {
                    return Err(UnsupportedEncoding);
                }

                let offset = ((raw >> 28) & 0x3ff) as usize;

                if offset & 3 != 0 {
                    return Err(InvalidAttribute);
                }

                let relative = offset.checked_sub(COLOR_VARYING).ok_or(InvalidAttribute)?;
                let lane = *LANES.get(relative / 4).ok_or(InvalidAttribute)?;

                self.reads_color = true;
                let value = Value::Color(lane);

                if pass {
                    return self.write(d, value);
                }

                format!("{value} * {}", self.read(b)?)
            }

            _ => self.float(op)?,
        };

        // Each arithmetic instruction produces at most one short statement.
        // Values never contain recursively expanded expression strings.
        let line = format!("    const float t{index} = {expression};\n");

        if line.len() > MAX_SOURCE_BYTES.saturating_sub(self.body.len()) {
            return Err(SourceLimit);
        }

        self.write(d, Value::Temp(index))?;
        self.body.push_str(&line);
        Ok(())
    }

    fn finish(&self, stage: Stage) -> Result<String, ErrorKind> {
        let mut source = String::from(PROLOGUE);

        match stage {
            Stage::Vertex => {
                let position = vector(&self.position, IncompletePosition)?;

                let color = if self.color.iter().any(Option::is_some) {
                    Some(vector(&self.color, IncompleteColor)?)
                } else {
                    None
                };

                let arguments = if self.reads_position || self.reads_color {
                    source.push_str("struct VertexIn {\n");

                    if self.reads_position {
                        source.push_str("    float4 position [[attribute(0)]];\n");
                    }

                    if self.reads_color {
                        source.push_str("    float4 color [[attribute(1)]];\n");
                    }

                    source.push_str("};\n\n");
                    "VertexIn in [[stage_in]]"
                } else {
                    ""
                };

                source.push_str("struct VertexOut {\n    float4 position [[position]];\n");

                if color.is_some() {
                    source.push_str("    float4 color [[user(locn0)]];\n");
                }

                source.push_str("};\n\n");
                let separator = if arguments.is_empty() { "" } else { ", " };
                let extra = if self.constants.is_empty() {
                    ""
                } else {
                    ", constant uint* uniforms [[buffer(2)]]"
                };
                source.push_str(&format!("vertex VertexOut vertexMain({arguments}{separator}constant float4* vp [[buffer(1)]]{extra}) {{\n"));
                source.push_str(&self.body);
                source.push_str("    VertexOut out;\n");
                source.push_str(&format!("    out.position = {position};\n"));
                source
                    .push_str("    out.position.xy = fma(out.position.xy, vp[0].xy, vp[1].xy);\n");
                source.push_str("    out.position.z = fma(out.position.z, vp[0].z, out.position.w * vp[0].w);\n");

                if let Some(color) = color {
                    source.push_str(&format!("    out.color = {color};\n"));
                }
            }

            Stage::Fragment => {
                let rgba = vector(&self.registers[..4], IncompleteRenderTarget)?;

                let arguments = if self.reads_color {
                    source.push_str("struct FragmentIn {\n");
                    source.push_str("    float4 color [[user(locn0), center_no_perspective]];\n");
                    source.push_str("};\n\n");
                    "FragmentIn in [[stage_in]]"
                } else {
                    ""
                };

                let mut arguments = arguments.to_owned();
                if !self.constants.is_empty() {
                    if !arguments.is_empty() {
                        arguments.push_str(", ");
                    }
                    arguments.push_str("constant uint* uniforms [[buffer(2)]]");
                }
                if self.texture_word.is_some() {
                    if !arguments.is_empty() {
                        arguments.push_str(", ");
                    }
                    arguments.push_str(
                        "texture2d<float> image0 [[texture(0)]], sampler sampler0 [[sampler(0)]]",
                    );
                }
                source.push_str("struct FragmentOut {\n    float4 color0 [[color(0)]];\n};\n\n");
                source.push_str(&format!(
                    "fragment FragmentOut fragmentMain({arguments}) {{\n"
                ));
                source.push_str(&self.body);
                source.push_str("    FragmentOut out;\n");
                source.push_str(&format!("    out.color0 = {rgba};\n"));
            }
        }

        source.push_str("    return out;\n}\n");

        if source.len() > MAX_SOURCE_BYTES {
            return Err(SourceLimit);
        }

        Ok(source)
    }
}

fn vector(values: &[Option<Value>], incomplete: ErrorKind) -> Result<String, ErrorKind> {
    let [Some(x), Some(y), Some(z), Some(w)] = values else {
        return Err(incomplete);
    };

    Ok(format!("float4({x}, {y}, {z}, {w})"))
}

/// Translates one straight-line graphics stage into self-contained MSL.
///
/// The result uses `vertexMain` or `fragmentMain`. Sources for one compatible
/// vertex/fragment pair can also be concatenated into one translation unit.
///
/// All supplied decoder metadata is checked against a fresh ISA decode.
/// Unsupported instructions, encodings and reads of undefined values fail
/// translation. No fallback source is returned.
///
/// The caller is responsible for ensuring that a fragment stage using IPA
/// is paired with a vertex stage writing the corresponding color varying.
pub fn translate(stage: Stage, ops: &[Decoded]) -> Result<String, Error> {
    compile(stage, ops).map(|stage| stage.source)
}

struct Compiled {
    source: String,
    position: bool,
    color: bool,
    writes_color: bool,
    constants: Vec<Constant>,
    texture_word: Option<u16>,
}

fn compile(stage: Stage, ops: &[Decoded]) -> Result<Compiled, Error> {
    if ops.len() > MAX_INSTRUCTIONS {
        return Err(Error {
            index: MAX_INSTRUCTIONS,
            kind: InstructionLimit,
        });
    }

    let mut translator = Translator::new();

    for (index, op) in ops.iter().enumerate() {
        let error = |kind| Error { index, kind };

        if op.address & 7 != 0 {
            return Err(error(UnalignedAddress));
        }

        // Check raw, address, name, emitter and props using the dependency.
        if decode(op.address, op.raw) != Some(*op) {
            return Err(error(DecodeMismatch));
        }

        if op.raw & PREDICATE != PT {
            return Err(error(Predicated));
        }

        if op.emitter == "Exit" {
            if index + 1 != ops.len() {
                return Err(error(EarlyExit));
            }

            // Ccc.T, KeepRefCnt = false, all reserved bits clear.
            if op.raw != EXIT {
                return Err(error(UnsupportedEncoding));
            }

            let position = translator.reads_position;
            let color = translator.reads_color;
            let writes_color = translator.color.iter().all(Option::is_some);
            let texture_word = translator.texture_word;
            let source = translator.finish(stage).map_err(error)?;
            return Ok(Compiled {
                source,
                position,
                color,
                writes_color,
                constants: translator.constants,
                texture_word,
            });
        }

        translator.instruction(stage, index, op).map_err(error)?;
    }

    Err(Error {
        index: ops.len(),
        kind: MissingExit,
    })
}

/// The renderer only accepts output built from validated guest instructions.
/// There is deliberately no constructor that accepts arbitrary Metal source.
pub struct Program {
    source: String,
    position: bool,
    color: bool,
    lengths: [usize; 2],
    constants: [Vec<Constant>; 2],
    texture_word: Option<u16>,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LinkError {
    Layout(Stage),
    UnsupportedStage(Stage),
    Flow(Stage),
    Translation(Stage, Error),
    MissingColor,
    TooLarge,
}
/// Bound discovery before allocating a graph for either stage. A complete
/// script of 1,024 instructions includes at most 342 scheduling words.
pub const MAX_PROGRAM_BYTES: usize =
    ryubing_shader_graph::HEADER_SIZE + (MAX_INSTRUCTIONS + MAX_INSTRUCTIONS.div_ceil(3)) * 8;

fn checked(stage: Stage, input: &[u8]) -> Result<(Compiled, usize), LinkError> {
    if input.len() > MAX_PROGRAM_BYTES {
        return Err(LinkError::TooLarge);
    }
    let graph = parse_graphics(input).map_err(|_| LinkError::Layout(stage))?;
    let h = &graph.header;
    let correct = match stage {
        Stage::Vertex => h.stage == ShaderStage::Vertex && h.raw_stage == 1,
        Stage::Fragment => {
            h.stage == ShaderStage::Fragment
                && h.omap_targets == 0x0f
                && !h.omap_sample_mask
                && !h.omap_depth
        }
    };
    if !correct
        || h.does_global_store
        || h.does_load_or_store
        || h.does_fp64
        || h.kills_pixels
        || h.gp_passthrough
        || h.stream_out_mask != 0
    {
        return Err(LinkError::UnsupportedStage(stage));
    }
    let ops = graph.straight_line().ok_or(LinkError::Flow(stage))?;
    let output = compile(stage, &ops).map_err(|e| LinkError::Translation(stage, e))?;
    Ok((output, graph.bytes_consumed()))
}
impl Program {
    /// Link the two stages using the graphic header's actual stage fields.
    /// The only interface supported here is a full RGBA target with a
    /// matching vertex-to-fragment color, or an independent fragment color.
    pub fn link(vertex: &[u8], fragment: &[u8]) -> Result<Self, LinkError> {
        let (mut v, vs) = checked(Stage::Vertex, vertex)?;
        let (f, fs) = checked(Stage::Fragment, fragment)?;
        if f.color && !v.writes_color {
            return Err(LinkError::MissingColor);
        }
        let body = f
            .source
            .strip_prefix(PROLOGUE)
            .ok_or(LinkError::Layout(Stage::Fragment))?;
        if v.source.len() + body.len() > MAX_SOURCE_BYTES {
            return Err(LinkError::TooLarge);
        }
        v.source.push_str(body);
        Ok(Self {
            source: v.source,
            position: v.position,
            color: v.color,
            lengths: [vs, fs],
            constants: [v.constants, f.constants],
            texture_word: f.texture_word,
        })
    }
    pub fn constants(&self, stage: Stage) -> &[Constant] {
        &self.constants[match stage {
            Stage::Vertex => 0,
            Stage::Fragment => 1,
        }]
    }
    pub fn source(&self) -> &str {
        &self.source
    }
    /// The handle is read again at draw time, independent of cached shader text.
    pub fn texture_word(&self) -> Option<u16> {
        self.texture_word
    }
    pub fn needs_position(&self) -> bool {
        self.position
    }
    pub fn needs_color(&self) -> bool {
        self.color
    }
    /// Exact checked program ranges, excluding bytes after each exit.
    pub fn lengths(&self) -> [usize; 2] {
        self.lengths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic instruction words assembled from the field layouts.
    // Every word passes through the real dependency decoder.
    const END: u64 = 0xe300_0000_0007_000f;

    const CONSTANT: [u64; 5] = [
        0x0103_e800_0007_f000, // MOV32I R0, 0.25
        0x0103_f000_0007_f001, // MOV32I R1, 0.50
        0x0103_f400_0007_f002, // MOV32I R2, 0.75
        0x0103_f800_0007_f003, // MOV32I R3, 1.00
        END,
    ];

    const VERTEX: [u64; 5] = [
        0xefd9_ff80_0807_ff04, // ALD.128 R4..R7, input position
        0xeff1_ff80_0707_ff04, // AST.128 output position, R4..R7
        0xefd9_ff80_0907_ff04, // ALD.128 R4..R7, input color
        0xeff1_ff80_0807_ff04, // AST.128 output color, R4..R7
        END,
    ];

    const FRAGMENT: [u64; 5] = [
        0xe003_ff88_0ff7_ff00, // IPA.PASS R0, color.x
        0xe003_ff88_4ff7_ff01, // IPA.PASS R1, color.y
        0xe003_ff88_8ff7_ff02, // IPA.PASS R2, color.z
        0xe003_ff88_cff7_ff03, // IPA.PASS R3, color.w
        END,
    ];

    fn graphics(kind: u32, ops: &[u64]) -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b[0..4].copy_from_slice(&(kind << 10).to_le_bytes());
        if kind == 5 {
            b[72] = 15;
        }
        for group in ops.chunks(3) {
            b.extend_from_slice(&0u64.to_le_bytes());
            for word in group {
                b.extend_from_slice(&word.to_le_bytes());
            }
        }
        b
    }
    #[test]
    fn shader_uniforms_preserve_each_stage_and_the_order_of_fused_operands() {
        let key = (2 << 34) | (11 << 20);
        let mov = 0x4c98_0780_0007_0000 | key;
        let v = [VERTEX[0], mov | 4, VERTEX[1], END];
        let f = [
            mov,
            0x4c58_0000_0007_0001 | key,
            0x4c68_0000_0007_0102 | key,
            0x4980_0100_0007_0103 | key,
            0x5180_0100_0007_0103 | key,
            END,
        ];
        let p = Program::link(&graphics(1, &v), &graphics(5, &f)).unwrap();
        for stage in [Stage::Vertex, Stage::Fragment] {
            assert_eq!(p.constants(stage), [Constant { slot: 2, word: 11 }]);
        }
        let u = "as_type<float>(uniforms[0])";
        assert_eq!(
            p.source()
                .matches("constant uint* uniforms [[buffer(2)]]")
                .count(),
            2
        );
        assert!(p.source().contains(&format!("t1 = {u} + {u};")));
        assert!(p.source().contains(&format!("t2 = t1 * {u};")));
        assert!(p.source().contains(&format!("t3 = fma(t1, {u}, t2);")));
        assert!(p.source().contains(&format!("t4 = fma(t1, t2, {u});")));
    }
    #[test]
    fn ldc_uses_byte_displacements_and_rejects_invalid_locations() {
        let pair = 0xef95_0000_0087_ff00;
        let f = [pair, pair | 2, END];
        let p = Program::link(&graphics(1, &VERTEX), &graphics(5, &f)).unwrap();
        assert_eq!(
            p.constants(Stage::Fragment),
            [Constant { slot: 0, word: 2 }, Constant { slot: 0, word: 3 }]
        );
        assert!(p.constants(Stage::Vertex).is_empty());
        let single = 0xef94_0000_0007_ff00;
        for bad in [
            single | (18 << 36),
            single | (3 << 20),
            single | (0x8000 << 20),
            single | (1 << 43),
            0x4c98_0780_0007_0000 | (18 << 34),
        ] {
            assert_eq!(
                failure(Stage::Fragment, &[bad, END]).kind,
                UnsupportedEncoding
            );
        }
        assert_eq!(
            failure(Stage::Fragment, &[pair | 254, END]).kind,
            InvalidRegisterRange
        );
    }

    #[test]
    fn a_constant_move_reads_slot_zero_and_requires_the_complete_quad() {
        let mut f = CONSTANT;
        f[0] = 0x4c98_0780_0007_0000;
        let p = Program::link(&graphics(1, &VERTEX), &graphics(5, &f)).unwrap();
        assert_eq!(
            p.constants(Stage::Fragment),
            [Constant { slot: 0, word: 0 }]
        );
        assert!(p.source().contains("float4(as_type<float>(uniforms[0]),"));
        f[0] ^= 1 << 39;
        assert_eq!(failure(Stage::Fragment, &f).kind, UnsupportedEncoding);
    }
    #[test]
    fn a_stage_cannot_request_more_than_the_inline_uniform_limit() {
        let mut t = Translator::new();
        for n in 0..MAX_STAGE_WORDS {
            assert_eq!(t.word(0, n as u32), Ok(Value::Constant(n)));
        }
        assert_eq!(t.word(0, 0), Ok(Value::Constant(0)));
        assert_eq!(t.word(1, 0), Err(SourceLimit));
        assert!(std::mem::size_of_val(t.constants.as_slice()) <= 4096);
    }
    #[test]
    fn two_dimensional_samples_link_and_capture_inputs_before_destinations() {
        for (word, level_zero) in [
            (0xc038_0037_aff7_0000, false), // TEX, R0/R1 to R0..R3
            (0xd850_0030_2017_0000, true),  // TEXS.LZ, R0/R1 to R0,R1 and R2,R3
        ] {
            let fragment = [FRAGMENT[0], FRAGMENT[1], word, END];
            let p = Program::link(&graphics(1, &VERTEX), &graphics(5, &fragment)).unwrap();
            assert_eq!(p.texture_word(), Some(3));
            let source = p.source();
            assert!(source.contains("texture2d<float> image0 [[texture(0)]]"));
            assert!(source.contains("image0.sample(sampler0, float2(in.color.x, in.color.y)"));
            assert_eq!(source.contains("level(0.0f)"), level_zero);
            assert!(source.contains("float4(s2.x, s2.y, s2.z, s2.w)"));
        }
        let word = 0xc038_0037_aff7_0000;
        let bad = [FRAGMENT[0], FRAGMENT[1], word, word ^ (1 << 36), END];
        assert_eq!(failure(Stage::Fragment, &bad).kind, UnsupportedEncoding);
        assert_eq!(failure(Stage::Vertex, &[word, END]).kind, WrongStage);
    }

    #[test]
    fn two_real_headers_link_without_external_source_text() {
        let v = graphics(1, &VERTEX);
        let f = graphics(5, &FRAGMENT);
        let p = Program::link(&v, &f).unwrap();
        assert!(p.needs_position() && p.needs_color());
        assert_eq!(p.lengths(), [v.len(), f.len()]);
        assert_eq!(p.source().matches("#include").count(), 1);
        assert!(p.source().contains("vertex VertexOut vertexMain"));
        assert_eq!(p.source().matches("[[buffer(1)]]").count(), 1);
        assert!(
            p.source()
                .contains("fma(out.position.xy, vp[0].xy, vp[1].xy)")
        );
        assert!(p.source().contains("out.position.w * vp[0].w"));
        assert!(p.source().contains("fragment FragmentOut fragmentMain"));
        for n in 0..v.len() {
            assert!(Program::link(&v[..n], &f).is_err());
        }
        for n in 0..f.len() {
            assert!(Program::link(&v, &f[..n]).is_err());
        }
    }
    #[test]
    fn varying_target_and_stage_mismatches_stop_before_compilation() {
        let v = graphics(1, &[VERTEX[0], VERTEX[1], END]);
        let mut f = graphics(5, &FRAGMENT);
        assert!(matches!(
            Program::link(&v, &f),
            Err(LinkError::MissingColor)
        ));
        assert!(Program::link(&f, &v).is_err());
        f = graphics(5, &CONSTANT);
        let p = Program::link(&v, &f).unwrap();
        assert!(p.needs_position() && !p.needs_color());
        f[72] = 0xf0;
        assert!(Program::link(&v, &f).is_err());
        f[72] = 0xf;
        f[76] = 2;
        assert!(Program::link(&v, &f).is_err());
        f.resize(MAX_PROGRAM_BYTES + 1, 0);
        assert!(matches!(Program::link(&v, &f), Err(LinkError::TooLarge)));
    }
    fn decoded(words: &[u64]) -> Vec<Decoded> {
        words
            .iter()
            .enumerate()
            .map(|(index, &word)| {
                let address = (index as u64) * 8;
                decode(address, word).expect("synthetic word must decode")
            })
            .collect()
    }

    fn source(stage: Stage, words: &[u64]) -> String {
        translate(stage, &decoded(words)).expect("supported synthetic shader")
    }

    fn failure(stage: Stage, words: &[u64]) -> Error {
        translate(stage, &decoded(words)).expect_err("must reject shader")
    }

    #[test]
    fn dependency_recognizes_hand_encoded_forms() {
        let vertex = decoded(&VERTEX);
        let fragment = decoded(&FRAGMENT);
        let constant = decoded(&CONSTANT);

        assert_eq!(vertex[0].name, "Ald");
        assert_eq!(vertex[0].emitter, "Ald");
        assert_eq!(vertex[0].props, 1 | (1 << 2));

        assert_eq!(vertex[1].name, "Ast");
        assert_eq!(vertex[1].props, (1 << 2) | (1 << 4) | (1 << 6));

        assert_eq!(fragment[0].emitter, "Ipa");
        assert_eq!(constant[0].emitter, "Mov32i");
        assert_eq!(constant[4].emitter, "Exit");
        assert_eq!(constant[4].props, 1 << 14);
    }

    #[test]
    fn constant_color_has_exact_float_bits_and_no_inputs() {
        let msl = source(Stage::Fragment, &CONSTANT);

        assert!(msl.contains("fragment FragmentOut fragmentMain()"));
        assert!(msl.contains("float4 color0 [[color(0)]];"));
        assert!(!msl.contains("[[stage_in]]"));
        assert!(msl.contains(concat!(
            "out.color0 = float4(",
            "as_type<float>(0x3e800000u), ",
            "as_type<float>(0x3f000000u), ",
            "as_type<float>(0x3f400000u), ",
            "as_type<float>(0x3f800000u));"
        )));
    }

    #[test]
    fn passthrough_pair_preserves_position_before_register_reuse() {
        let vertex = source(Stage::Vertex, &VERTEX);
        let fragment = source(Stage::Fragment, &FRAGMENT);

        assert!(vertex.contains("vertex VertexOut vertexMain("));
        assert!(fragment.contains("fragment FragmentOut fragmentMain("));

        assert!(vertex.contains("position [[attribute(0)]]"));
        assert!(vertex.contains("color [[attribute(1)]]"));
        assert!(vertex.contains("position [[position]]"));
        assert!(vertex.contains("color [[user(locn0)]]"));
        assert!(fragment.contains("color [[user(locn0), center_no_perspective]]"));

        assert!(vertex.contains(concat!(
            "out.position = float4(",
            "in.position.x, in.position.y, in.position.z, in.position.w);"
        )));

        assert!(
            vertex.contains("out.color = float4(in.color.x, in.color.y, in.color.z, in.color.w);")
        );

        assert!(
            fragment
                .contains("out.color0 = float4(in.color.x, in.color.y, in.color.z, in.color.w);")
        );
    }

    #[test]
    fn position_only_vertex_can_pair_with_constant_fragment() {
        let vertex = source(Stage::Vertex, &[VERTEX[0], VERTEX[1], END]);
        let fragment = source(Stage::Fragment, &CONSTANT);

        assert!(vertex.contains("out.position ="));
        assert!(!vertex.contains("user(locn0)"));
        assert!(!vertex.contains("attribute(1)"));
        assert!(!fragment.contains("user(locn0)"));
    }

    #[test]
    fn scalar_and_three_lane_attribute_transfers() {
        let words = [
            0xefd9_7f80_0807_ff04, // ALD.96 R4..R6, position.xyz
            0xefd8_7f80_08c7_ff07, // ALD.32 R7, position.w
            0xeff1_7f80_0707_ff04, // AST.96 position.xyz, R4..R6
            0xeff0_7f80_07c7_ff07, // AST.32 position.w, R7
            END,
        ];

        let msl = source(Stage::Vertex, &words);

        assert!(msl.contains(concat!(
            "out.position = float4(",
            "in.position.x, in.position.y, in.position.z, in.position.w);"
        )));
    }

    #[test]
    fn register_arithmetic_and_implicit_ffma_addend() {
        let words = [
            0x0103_f000_0007_f004, // R4 = 0.5
            0x5c98_0780_0047_0005, // R5 = R4
            0x5c58_0000_0057_0400, // R0 = R4 + R5 = 1.0
            0x5c68_0000_0047_0001, // R1 = R0 * R4 = 0.5
            0x5980_0080_0057_0402, // R2 = fma(R4, R5, R1) = 0.75
            0x5c98_0780_0ff7_0003, // R3 = RZ = 0
            0x0c03_f800_0007_0003, // R3 = fma(R0, 1.0, R3) = 1.0
            END,
        ];

        let ops = decoded(&words);

        assert_eq!(ops[1].emitter, "MovR");
        assert_eq!(ops[2].emitter, "FaddR");
        assert_eq!(ops[3].emitter, "FmulR");
        assert_eq!(ops[4].emitter, "FfmaR");
        assert_eq!(ops[6].emitter, "Ffma32i");

        let msl = translate(Stage::Fragment, &ops).unwrap();

        assert!(msl.contains(concat!(
            "const float t2 = ",
            "as_type<float>(0x3f000000u) + as_type<float>(0x3f000000u);"
        )));
        assert!(msl.contains("const float t3 = t2 * as_type<float>(0x3f000000u);"));
        assert!(msl.contains(concat!(
            "const float t4 = fma(",
            "as_type<float>(0x3f000000u), ",
            "as_type<float>(0x3f000000u), t3);"
        )));
        assert!(msl.contains(concat!(
            "const float t6 = fma(t2, ",
            "as_type<float>(0x3f800000u), ",
            "as_type<float>(0x00000000u));"
        )));
        assert!(msl.contains("out.color0 = float4(t2, t3, t4, t6);"));
    }

    #[test]
    fn split_move_immediate_full_immediate_arithmetic_and_ipa_multiply() {
        let words = [
            0x3998_0780_0017_0000, // R0 bits = 0x00080001
            0x0803_f000_0007_ff01, // R1 = RZ + 0.5
            0x1e04_0000_0007_0102, // R2 = R1 * 2.0
            0xe043_ff88_c027_ff03, // R3 = color.w * R2
            END,
        ];

        let msl = source(Stage::Fragment, &words);

        assert!(msl.contains("as_type<float>(0x00080001u)"));
        assert!(msl.contains(concat!(
            "const float t1 = ",
            "as_type<float>(0x00000000u) + as_type<float>(0x3f000000u);"
        )));
        assert!(msl.contains("const float t2 = t1 * as_type<float>(0x40000000u);"));
        assert!(msl.contains("const float t3 = in.color.w * t2;"));
    }

    #[test]
    fn immediate_bit_patterns_are_emitted_without_float_text_conversion() {
        let words = [
            0x0108_0000_0007_f000, // negative zero
            0x0107_f800_0007_f001, // positive infinity
            0x0107_fc01_2347_f002, // NaN payload
            0x0100_0000_0017_f003, // smallest positive subnormal
            END,
        ];

        let msl = source(Stage::Fragment, &words);

        for bits in ["80000000", "7f800000", "7fc01234", "00000001"] {
            assert!(msl.contains(&format!("as_type<float>(0x{bits}u)")));
        }
    }

    #[test]
    fn rejects_missing_early_and_conditional_exit() {
        assert_eq!(failure(Stage::Fragment, &[]).kind, MissingExit);
        assert_eq!(failure(Stage::Fragment, &CONSTANT[..4]).kind, MissingExit);
        assert_eq!(failure(Stage::Fragment, &[END, END]).kind, EarlyExit);
        assert_eq!(
            failure(Stage::Fragment, &[END ^ 1]).kind,
            UnsupportedEncoding
        );
        assert_eq!(
            failure(Stage::Fragment, &[END | (1 << 5)]).kind,
            UnsupportedEncoding
        );
        assert_eq!(
            failure(Stage::Fragment, &[END | (1 << 19)]).kind,
            Predicated
        );
    }

    #[test]
    fn rejects_forged_decoder_metadata_and_unaligned_addresses() {
        let original = decoded(&CONSTANT);

        for forged in [
            Decoded {
                name: "Mov32I",
                ..original[0]
            },
            Decoded {
                emitter: "MovR",
                ..original[0]
            },
            Decoded {
                props: original[0].props ^ 1,
                ..original[0]
            },
        ] {
            let mut ops = original.clone();
            ops[0] = forged;

            assert_eq!(
                translate(Stage::Fragment, &ops).unwrap_err(),
                Error {
                    index: 0,
                    kind: DecodeMismatch,
                }
            );
        }

        let mut ops = original;
        ops[1].address = 9;

        assert_eq!(
            translate(Stage::Fragment, &ops).unwrap_err().kind,
            UnalignedAddress
        );
    }

    #[test]
    fn rejects_undefined_values_and_incomplete_outputs() {
        assert_eq!(failure(Stage::Vertex, &[END]).kind, IncompletePosition);
        assert_eq!(
            failure(Stage::Fragment, &[END]).kind,
            IncompleteRenderTarget
        );
        assert_eq!(
            failure(
                Stage::Fragment,
                &[CONSTANT[0], CONSTANT[1], CONSTANT[2], END]
            )
            .kind,
            IncompleteRenderTarget
        );

        assert_eq!(
            failure(Stage::Vertex, &[VERTEX[1], END]).kind,
            UninitializedRegister(4)
        );

        let partial_color = [
            VERTEX[0],
            VERTEX[1],
            0xeff0_7f80_0807_ff04, // AST.32 color.x only
            END,
        ];

        assert_eq!(failure(Stage::Vertex, &partial_color).kind, IncompleteColor);

        // Reading the old destination is mandatory for FFMA32I.
        assert_eq!(
            failure(Stage::Fragment, &[0x0c03_f800_0007_ff03, END]).kind,
            UninitializedRegister(3)
        );
    }

    #[test]
    fn rejects_bad_attribute_offsets_and_register_ranges() {
        for word in [
            VERTEX[0] | (1 << 20), // unaligned byte offset
            VERTEX[0] | (4 << 20), // vector crosses attribute boundary
            0xefd9_ff80_0a07_ff04, // unsupported input attribute
        ] {
            assert_eq!(failure(Stage::Vertex, &[word, END]).kind, InvalidAttribute);
        }

        for word in [
            0xefd9_ff80_0807_fffc, // ALD.128 reaches RZ
            0xeff1_ff80_0707_fffd, // AST.128 exceeds RZ
        ] {
            assert_eq!(
                failure(Stage::Vertex, &[word, END]).kind,
                InvalidRegisterRange
            );
        }

        assert_eq!(
            failure(Stage::Fragment, &[CONSTANT[0] | 0xff, END]).kind,
            InvalidRegisterRange
        );

        assert_eq!(
            failure(Stage::Fragment, &[FRAGMENT[0] | (1 << 28), END]).kind,
            InvalidAttribute
        );
    }

    #[test]
    fn rejects_predication_and_unsupported_attribute_modes() {
        for word in [CONSTANT[0] ^ (1 << 16), CONSTANT[0] | (1 << 19)] {
            assert_eq!(failure(Stage::Fragment, &[word, END]).kind, Predicated);
        }

        for word in [
            VERTEX[0] | (1 << 31), // patch
            VERTEX[0] | (1 << 32), // output load
            VERTEX[0] ^ (1 << 8),  // non-RZ address register
            VERTEX[0] ^ (1 << 39), // non-RZ primitive register
            VERTEX[1] | (1 << 31), // patch store
        ] {
            assert_eq!(
                failure(Stage::Vertex, &[word, END]).kind,
                UnsupportedEncoding
            );
        }

        for word in [
            FRAGMENT[0] | (1 << 38), // indexed IPA
            FRAGMENT[0] | (1 << 51), // saturation
            FRAGMENT[0] | (1 << 52), // alternate sampling
            FRAGMENT[0] | (2 << 54), // IPA.Constant
            FRAGMENT[0] ^ (1 << 47), // non-PT source predicate
            FRAGMENT[0] | (1 << 50), // inverted source predicate
        ] {
            assert_eq!(
                failure(Stage::Fragment, &[word, END]).kind,
                UnsupportedEncoding
            );
        }

        assert_eq!(failure(Stage::Fragment, &VERTEX).kind, WrongStage);
        assert_eq!(failure(Stage::Vertex, &FRAGMENT).kind, WrongStage);
    }

    #[test]
    fn signed_scaled_and_saturated_float_inputs_keep_the_original_order() {
        let mut words = FRAGMENT[..4].to_vec();
        words.extend([
            0x5c58_0000_0017_0000 | (1 << 48) | (1 << 46) | (1 << 49) | (1 << 45) | (1 << 50),
            0x5c68_0000_0027_0001 | (1 << 41) | (1 << 48),
            0x5980_0080_0037_0002 | (1 << 50) | (1 << 49) | (1 << 48),
            END,
        ]);
        let text = source(Stage::Fragment, &words);
        for expected in [
            "t4 = clamp(-abs(in.color.x) + -abs(in.color.y), 0.0f, 1.0f)",
            "t5 = (t4 * 0.5f) * -in.color.z",
            "t6 = clamp(fma(t4, -in.color.w, -t5), 0.0f, 1.0f)",
        ] {
            assert!(text.contains(expected), "{expected} missing in {text}");
        }
        for (scale, k) in ["0.5f", "0.25f", "0.125f", "8.0f", "4.0f", "2.0f"]
            .iter()
            .enumerate()
        {
            let word = 0x5c68_0000_0017_0001 | ((scale as u64 + 1) << 41);
            let mut input = FRAGMENT[..4].to_vec();
            input.extend([word, END]);
            assert!(
                source(Stage::Fragment, &input)
                    .contains(&format!("(in.color.x * {k}) * in.color.y"))
            );
        }
    }

    #[test]
    fn split_immediates_move_and_arithmetic_have_different_bit_patterns() {
        let mut words = FRAGMENT[..4].to_vec();
        let negative = (1u64 << 56) | (0x3f800 << 20);
        words.extend([
            0x3858_0000_0007_0000 | negative,
            0x3868_0000_0007_0101 | (0x40000u64 << 20),
            0x3280_0000_0007_0202 | negative | (1 << 39),
            0x3860_0000_0007_0303 | (7 << 39) | negative | (1 << 42),
            0x5c60_0000_0027_0100 | (7 << 39),
            END,
        ]);
        let text = source(Stage::Fragment, &words);
        for expected in [
            "in.color.x + as_type<float>(0xbf800000u)",
            "in.color.y * as_type<float>(0x40000000u)",
            "fma(in.color.z, as_type<float>(0xbf800000u), t5)",
            "max(in.color.w, as_type<float>(0xbf800000u))",
            "min(t5, t6)",
        ] {
            assert!(text.contains(expected), "{expected} missing in {text}");
        }
    }

    #[test]
    fn single_precision_functions_and_range_reduction_link_with_real_program_headers() {
        for (op, func) in [
            (0, "cos"),
            (1, "sin"),
            (2, "exp2"),
            (3, "log2"),
            (4, "1.0f / "),
            (5, "rsqrt"),
            (8, "sqrt"),
        ] {
            let mut words = FRAGMENT[..4].to_vec();
            words.extend([
                0x5c90_0000_0017_0004 | (1 << 45) | (1 << 49) | (1 << 39),
                0x5080_0000_0007_0400 | (op << 20) | (1 << 50),
                END,
            ]);
            let linked = Program::link(&graphics(1, &VERTEX), &graphics(5, &words)).unwrap();
            assert!(linked.source().contains("t4 = -abs(in.color.y)"));
            assert!(
                linked
                    .source()
                    .contains(&format!("t5 = clamp({func}(t4), 0.0f, 1.0f)"))
            );
        }
    }

    #[test]
    fn dynamic_min_max_unsupported_math_and_scale_never_guess() {
        for word in [
            0x5c60_0000_0017_0000,
            0x5c68_0000_0017_0000 | (7 << 41),
            0x5080_0000_0067_0000,
            0x5080_0000_0077_0000,
            0x5080_0000_0097_0000,
            0x5080_0000_0007_0000 | (1 << 47),
        ] {
            let mut words = FRAGMENT[..4].to_vec();
            words.extend([word, END]);
            assert_eq!(failure(Stage::Fragment, &words).kind, UnsupportedEncoding);
        }
    }

    #[test]
    fn rejects_arithmetic_modifiers_memory_and_control_flow() {
        for word in [
            CONSTANT[0] ^ (1 << 12),                       // partial MOV32I quad mask
            0x5c98_0780_0047_0005 ^ (1 << 39),             // partial MOV quad mask
            0x5c58_0000_0057_0400 | (1 << 39),             // rounding
            0x5c58_0000_0057_0400 | (1 << 44),             // FTZ
            0x5c58_0000_0057_0400 | (1 << 47),             // write CC
            0x5c58_0000_0057_0400 | (1 << 48) | (1 << 44), // negate with FTZ
            0x5c68_0000_0047_0001 | (1 << 41) | (1 << 44), // scaled FMZ
            0x5980_0080_0057_0402 | (1 << 50) | (1 << 51), // rounded saturation
            0x5980_0080_0057_0402 | (1 << 53),             // FMZ mode
            0x4c98_0780_0007_0000 ^ (1 << 39),             // partial MOV constant buffer quad mask
            0xeed0_0000_0007_0000,                         // LDG
            0xe240_0000_0007_0000,                         // BRA
            0xe330_0000_0007_000f,                         // KIL
        ] {
            let error = failure(Stage::Fragment, &[word, END]);

            assert_eq!(error.index, 0, "word {word:#018x}");
            assert_eq!(error.kind, UnsupportedEncoding, "word {word:#018x}");
        }
    }

    #[test]
    fn bounds_instruction_count_and_expression_growth() {
        let oversized = vec![END; MAX_INSTRUCTIONS + 1];

        assert_eq!(failure(Stage::Fragment, &oversized).kind, InstructionLimit);

        let mut words = CONSTANT[..4].to_vec();

        // R0 = fma(R0, R0, R0), repeatedly. Recursive string substitution
        // would expand exponentially. Immutable temporaries stay linear.
        words.resize(MAX_INSTRUCTIONS - 1, 0x5980_0000_0007_0000);
        words.push(END);

        let msl = source(Stage::Fragment, &words);

        assert!(msl.len() <= MAX_SOURCE_BYTES);
        assert_eq!(msl.matches("const float t").count(), MAX_INSTRUCTIONS - 5);
        assert!(msl.contains("fma(t4, t4, t4)"));
    }

    #[test]
    fn accepts_canonical_nop_and_schedule_address_gaps() {
        let mut words = vec![NOP];
        words.extend_from_slice(&CONSTANT);

        let mut ops = decoded(&words);

        for op in &mut ops[3..] {
            op.address += 8;
        }

        let msl = translate(Stage::Fragment, &ops).unwrap();
        assert_eq!(msl, source(Stage::Fragment, &CONSTANT));
    }
}
