// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors

#![forbid(unsafe_code)]

//! Pure configuration and work-buffer sizing for the Ryubing audio renderer.
//!
//! All guest integers are little-endian. No Rust structure is transmuted into
//! a guest record. Work-buffer arithmetic follows GetWorkBufferSize, including
//! alignment of zero-count allocations.
//!
//! Record strides were checked against the 59.0 audio library on arm64.
//! This code only computes a size. It never allocates the requested buffer.

use std::fmt;

pub const CONFIG_SIZE: usize = 0x34;
pub const BASE_REVISION_MAGIC: u32 = u32::from_le_bytes(*b"REV0");
pub const LAST_REVISION: u32 = 13;
pub const PROCESS_REVISION: u32 = BASE_REVISION_MAGIC + (LAST_REVISION << 24);

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_SAMPLE_COUNT: u32 = 240;
pub const VOICE_CHANNEL_COUNT_MAX: u32 = 6;
pub const VOICE_WAVE_BUFFER_COUNT: u32 = 4;
pub const MIX_BUFFER_COUNT_MAX: u32 = 24;

pub const BUFFER_ALIGNMENT: u64 = 0x40;
pub const WORK_BUFFER_ALIGNMENT: u64 = 0x1000;
pub const PERFORMANCE_ALIGNMENT: u64 = 0x100;

/// Explicit StructLayout sizes, in bytes, from the C# records.
pub mod record {
    pub const VOICE_CHANNEL_RESOURCE: u64 = 0xd0;
    pub const MIX_STATE: u64 = 0x940;
    pub const MEMORY_POOL_STATE: u64 = 0x20;
    pub const SPLITTER_STATE: u64 = 0x20;
    pub const SPLITTER_DESTINATION_V1: u64 = 0xe0;
    pub const SPLITTER_DESTINATION_V2: u64 = 0x110;
    pub const BIQUAD_FILTER_STATE: u64 = 0x20;

    pub const PERFORMANCE_HEADER_V1: u64 = 0x18;
    pub const PERFORMANCE_ENTRY_V1: u64 = 0x10;
    pub const PERFORMANCE_DETAIL_V1: u64 = 0x10;
    pub const PERFORMANCE_HEADER_V2: u64 = 0x30;
    pub const PERFORMANCE_ENTRY_V2: u64 = 0x18;
    pub const PERFORMANCE_DETAIL_V2: u64 = 0x18;

    // Unsafe.SizeOf in the .NET 9 arm64 build, including trailing alignment.
    pub const VOICE_STATE: u64 = 0x200;
    pub const VOICE_UPDATE_STATE: u64 = 0xd8;
}

/// Configuration decoded from AudioRendererConfiguration, Pack = 1.
///
/// The revision field contains the raw four-byte magic. Use revision_number()
/// to obtain the numeric revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub sample_rate: u32,
    pub sample_count: u32,
    pub mix_buffer_count: u32,
    pub sub_mix_buffer_count: u32,
    pub voice_count: u32,
    pub sink_count: u32,
    pub effect_count: u32,
    pub performance_metric_frames_count: u32,
    pub voice_drop_enabled: bool,
    pub reserved: u8,
    pub rendering_device: u8,
    pub execution_mode: u8,
    pub splitter_count: u32,
    pub splitter_destination_count: u32,
    pub external_context_size: u32,
    pub revision: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidLength(usize),
    InvalidVoiceDropFlag(u8),
    InvalidRenderingDevice(u8),
    InvalidExecutionMode(u8),
    InvalidRevisionMagic(u32),
    UnsupportedRevision(i32),
    UnsupportedSampleRate(u32),
    UnsupportedExecution { device: u8, mode: u8 },
    Overflow(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength(n) => {
                write!(f, "expected a 0x34-byte configuration, got {n} bytes")
            }
            Self::InvalidVoiceDropFlag(v) => write!(f, "invalid voice-drop flag {v}"),
            Self::InvalidRenderingDevice(v) => write!(f, "invalid rendering device {v}"),
            Self::InvalidExecutionMode(v) => write!(f, "invalid execution mode {v}"),
            Self::InvalidRevisionMagic(v) => write!(f, "invalid revision magic {v:#010x}"),
            Self::UnsupportedRevision(v) => write!(f, "unsupported audio revision {v}"),
            Self::UnsupportedSampleRate(v) => write!(f, "unsupported sample rate {v}"),
            Self::UnsupportedExecution { device, mode } => {
                write!(
                    f,
                    "unsupported rendering device {device} and execution mode {mode}"
                )
            }
            Self::Overflow(stage) => write!(f, "arithmetic overflow in {stage}"),
        }
    }
}

impl std::error::Error for Error {}

/// BehaviourContext.GetRevisionNumber, including signed arithmetic shift.
/// For example, the four bytes b"REV:" encode numeric revision 10.
pub const fn revision_number(magic: u32) -> i32 {
    (magic.wrapping_sub(BASE_REVISION_MAGIC) as i32) >> 24
}

/// Construct canonical revision magic for numeric revisions 1 through 13.
pub const fn revision_magic(number: u32) -> Option<u32> {
    if number >= 1 && number <= LAST_REVISION {
        Some(BASE_REVISION_MAGIC + (number << 24))
    } else {
        None
    }
}

/// Exact BehaviourContext.CheckValidRevision predicate.
///
/// The original checks only the upper bound. It can accept malformed magic
/// and nonpositive revision numbers. Config::parse additionally checks the
/// canonical encoding to reject malformed guest input.
pub const fn manager_accepts_revision(magic: u32) -> bool {
    revision_number(magic) <= LAST_REVISION as i32
}

/// BehaviourContext.CheckFeatureSupported for two raw revision magics.
///
/// Its C# fallback compares decoded numbers against 13 << 24, which exceeds
/// every possible signed high-byte result. The fallback is unreachable.
pub const fn feature_supported(magic: u32, required_magic: u32) -> bool {
    revision_number(magic) >= revision_number(required_magic)
}

impl Config {
    /// Decode either AudioRendererConfiguration or AudioRendererParameterInternal.
    ///
    /// The internal wrapper contains one packed record.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let b: &[u8; CONFIG_SIZE] = bytes
            .try_into()
            .map_err(|_| Error::InvalidLength(bytes.len()))?;

        let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);

        let voice_drop_enabled = match b[0x20] {
            0 => false,
            1 => true,
            v => return Err(Error::InvalidVoiceDropFlag(v)),
        };

        let config = Self {
            sample_rate: word(0x00),
            sample_count: word(0x04),
            mix_buffer_count: word(0x08),
            sub_mix_buffer_count: word(0x0c),
            voice_count: word(0x10),
            sink_count: word(0x14),
            effect_count: word(0x18),
            performance_metric_frames_count: word(0x1c),
            voice_drop_enabled,
            reserved: b[0x21],
            rendering_device: b[0x22],
            execution_mode: b[0x23],
            splitter_count: word(0x24),
            splitter_destination_count: word(0x28),
            external_context_size: word(0x2c),
            revision: word(0x30),
        };

        config.validate_encoding()?;
        Ok(config)
    }

    /// Decode a configuration prefix in an externally framed buffer.
    ///
    /// Returns the unconsumed bytes so the caller can enforce the actual
    /// transport's padding length and contents without guessing its ABI.
    pub fn parse_prefix(bytes: &[u8]) -> Result<(Self, &[u8]), Error> {
        let (head, tail) = bytes
            .split_at_checked(CONFIG_SIZE)
            .ok_or(Error::InvalidLength(bytes.len()))?;
        Ok((Self::parse(head)?, tail))
    }

    fn validate_encoding(&self) -> Result<(), Error> {
        if self.rendering_device > 1 {
            return Err(Error::InvalidRenderingDevice(self.rendering_device));
        }
        if self.execution_mode > 1 {
            return Err(Error::InvalidExecutionMode(self.execution_mode));
        }
        if self.revision & 0x00ff_ffff != BASE_REVISION_MAGIC & 0x00ff_ffff {
            return Err(Error::InvalidRevisionMagic(self.revision));
        }
        let rev = self.revision_number();
        if !(1..=LAST_REVISION as i32).contains(&rev) {
            return Err(Error::UnsupportedRevision(rev));
        }
        Ok(())
    }

    /// Optional validation of the documented rendering conditions.
    ///
    /// GetWorkBufferSize itself does not inspect sample rate, device or mode.
    /// Keep these checks separate from the arithmetic query.
    pub fn validate_automatic(&self) -> Result<(), Error> {
        self.validate_encoding()?;
        if !matches!(self.sample_rate, 32_000 | 48_000) {
            return Err(Error::UnsupportedSampleRate(self.sample_rate));
        }
        if self.rendering_device != 0 || self.execution_mode != 0 {
            return Err(Error::UnsupportedExecution {
                device: self.rendering_device,
                mode: self.execution_mode,
            });
        }
        Ok(())
    }

    /// Numeric user revision, obtained from the raw little-endian magic.
    pub const fn revision_number(&self) -> i32 {
        revision_number(self.revision)
    }

    /// Numeric feature threshold, e.g. supports(12) for splitter biquads.
    pub const fn supports(&self, revision: u32) -> bool {
        revision >= 1 && revision <= LAST_REVISION && self.revision_number() >= revision as i32
    }

    pub const fn splitter_supported(&self) -> bool {
        self.supports(2)
    }

    pub const fn splitter_bug_fixed(&self) -> bool {
        self.supports(5)
    }

    pub const fn performance_format(&self) -> u32 {
        if self.supports(5) { 2 } else { 1 }
    }

    pub const fn splitter_biquads_enabled(&self) -> bool {
        self.supports(12)
    }

    pub const fn splitter_previous_volume_reset_supported(&self) -> bool {
        self.supports(13)
    }

    pub const fn command_estimator_version(&self) -> u32 {
        match self.revision_number() {
            11.. => 5,
            10 => 4,
            8..=9 => 3,
            5..=7 => 2,
            _ => 1,
        }
    }

    /// EffectCount + VoiceCount * 4, evaluated at the original uint width.
    pub fn memory_pool_count(&self) -> Result<u32, Error> {
        self.voice_count
            .checked_mul(VOICE_WAVE_BUFFER_COUNT)
            .and_then(|v| v.checked_add(self.effect_count))
            .ok_or(Error::Overflow("memory pool count"))
    }

    /// SubMixBufferCount plus the final mix.
    pub fn mix_count(&self) -> Result<u32, Error> {
        self.sub_mix_buffer_count
            .checked_add(1)
            .ok_or(Error::Overflow("mix count"))
    }

    /// Exact automatic session allocation from AudioRenderSystem.GetWorkBufferSize.
    pub fn work_buffer_size(&self) -> Result<u64, Error> {
        self.validate_encoding()?;
        use record::*;

        let mixes = self.mix_count()?;
        let pools = self.memory_pool_count()?;
        let voices = self.voice_count;
        let destinations = self.splitter_destination_count;

        let channels = VOICE_CHANNEL_COUNT_MAX
            .checked_add(self.mix_buffer_count)
            .ok_or(Error::Overflow("voice channels plus mix buffers"))?;

        // These expressions are uint in the C# call site, before conversion
        // to the allocator's ulong count argument.
        let mix_samples = self
            .sample_count
            .checked_mul(channels)
            .ok_or(Error::Overflow("mix samples"))?;

        let upsamplers = self
            .sink_count
            .checked_add(self.sub_mix_buffer_count)
            .ok_or(Error::Overflow("upsampler count"))?;

        let upsample_samples = TARGET_SAMPLE_COUNT
            .checked_mul(channels)
            .and_then(|n| n.checked_mul(upsamplers))
            .ok_or(Error::Overflow("upsampler samples"))?;

        let effect_orders = self
            .effect_count
            .checked_mul(mixes)
            .ok_or(Error::Overflow("effect processing order count"))?;

        let mut size = Size(0);

        // Mix, upsampler and depop float buffers.
        size.records(mix_samples, 4)?;
        size.records(upsample_samples, 4)?;

        // The count is aligned in float elements, then multiplied by four.
        let depop = align_up(u64::from(self.mix_buffer_count), BUFFER_ALIGNMENT)?;
        size.allocate(depop, 4, BUFFER_ALIGNMENT)?;

        // Server voice records and sorted voice indices.
        size.records(voices, VOICE_STATE)?;
        size.records(voices, 4)?;
        size.records(voices, VOICE_CHANNEL_RESOURCE)?;
        size.records(voices, VOICE_UPDATE_STATE)?;

        // Mix records, effect ordering and sorted mix indices.
        size.records(mixes, MIX_STATE)?;
        size.records(effect_orders, 4)?;
        size.records(mixes, 4)?;

        // The graph is present from REV2 even with zero splitters.
        if self.splitter_supported() {
            size.add(graph_size(mixes)?)?;
        }

        size.records(pools, MEMORY_POOL_STATE)?;

        // SplitterContext.GetWorkBufferSize. Unlike Initialize, this sizes
        // each count independently, including asymmetric zero counts.
        if self.splitter_supported() {
            size.records(self.splitter_count, SPLITTER_STATE)?;
            let destination_size = if self.splitter_biquads_enabled() {
                SPLITTER_DESTINATION_V2
            } else {
                SPLITTER_DESTINATION_V1
            };
            size.records(destinations, destination_size)?;

            if self.splitter_bug_fixed() {
                size.records(destinations, 4)?;
            }
        }

        if self.splitter_biquads_enabled() && self.splitter_count > 0 && destinations > 0 {
            let states = destinations
                .checked_mul(4)
                .ok_or(Error::Overflow("splitter biquad state count"))?;
            size.records(states, BIQUAD_FILTER_STATE)?;
        }

        // Second copy, shared with the DSP.
        size.records(voices, VOICE_UPDATE_STATE)?;

        if self.performance_metric_frames_count > 0 {
            let frames = self
                .performance_metric_frames_count
                .checked_add(1)
                .ok_or(Error::Overflow("performance history count"))?;

            // PerformanceManagerGeneric.GetEntryCount includes one final mix.
            // Each frame reserves 100 detailed timing entries.
            let (header, entry, detail) = if self.performance_format() == 2 {
                (
                    PERFORMANCE_HEADER_V2,
                    PERFORMANCE_ENTRY_V2,
                    PERFORMANCE_DETAIL_V2,
                )
            } else {
                (
                    PERFORMANCE_HEADER_V1,
                    PERFORMANCE_ENTRY_V1,
                    PERFORMANCE_DETAIL_V1,
                )
            };
            let entries = u64::from(voices)
                + u64::from(self.effect_count)
                + u64::from(mixes)
                + u64::from(self.sink_count);
            let frame = header + entry * entries + detail * 100;
            if frame > i32::MAX as u64 {
                return Err(Error::Overflow("performance frame"));
            }
            let history = frame
                .checked_mul(u64::from(frames))
                .and_then(|n| n.checked_add(0x0c))
                .ok_or(Error::Overflow("performance history bytes"))?;

            // The original rounds the history itself before adding it.
            size.add(align_up(history, PERFORMANCE_ALIGNMENT)?)?;
        }

        align_up(size.0, WORK_BUFFER_ALIGNMENT)
    }
}

/// Equivalent to GetTargetSize<T> with explicit C# record strides.
struct Size(u64);

impl Size {
    fn add(&mut self, bytes: u64) -> Result<(), Error> {
        self.0 = self
            .0
            .checked_add(bytes)
            .ok_or(Error::Overflow("work buffer accumulation"))?;
        Ok(())
    }

    fn allocate(&mut self, count: u64, stride: u64, alignment: u64) -> Result<(), Error> {
        let bytes = count
            .checked_mul(stride)
            .ok_or(Error::Overflow("record byte count"))?;
        self.0 = align_up(self.0, alignment)?;
        self.add(bytes)
    }

    fn records(&mut self, count: u32, stride: u64) -> Result<(), Error> {
        self.allocate(u64::from(count), stride, 0x10)
    }
}

fn align_up(value: u64, alignment: u64) -> Result<u64, Error> {
    // All callers use fixed, nonzero powers of two.
    let mask = alignment - 1;
    value
        .checked_add(mask)
        .map(|v| v & !mask)
        .ok_or(Error::Overflow("alignment"))
}

/// NodeStates.GetWorkBufferSize plus EdgeMatrix.GetWorkBufferSize.
///
/// All intermediate graph operations in the original use signed int.
/// EdgeMatrix rounds n*n bytes to 64, with no division by eight.
fn graph_size(mixes: u32) -> Result<u64, Error> {
    let overflow = Error::Overflow("signed graph sizing");
    let n = i32::try_from(mixes).map_err(|_| overflow)?;
    let square = n.checked_mul(n).ok_or(overflow)?;
    let edge = square.checked_add(0x3f).ok_or(overflow)? & !0x3f;

    let stack = square.checked_mul(4).ok_or(overflow)?;
    let linear = n.checked_mul(0x0c).ok_or(overflow)?;
    let matrices = edge.checked_mul(2).ok_or(overflow)?;

    let nodes = stack
        .checked_add(linear)
        .and_then(|v| v.checked_add(matrices))
        .ok_or(overflow)?;

    let combined = nodes.checked_add(edge).ok_or(overflow)?;
    let rounded = combined.checked_add(0x0f).ok_or(overflow)? & !0x0f;
    Ok(rounded as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            sample_rate: 48_000,
            sample_count: 240,
            mix_buffer_count: 2,
            sub_mix_buffer_count: 0,
            voice_count: 1,
            sink_count: 1,
            effect_count: 0,
            performance_metric_frames_count: 0,
            voice_drop_enabled: false,
            reserved: 0,
            rendering_device: 0,
            execution_mode: 0,
            splitter_count: 0,
            splitter_destination_count: 0,
            external_context_size: 0,
            revision: u32::from_le_bytes(*b"REV="),
        }
    }

    fn encoded() -> [u8; CONFIG_SIZE] {
        let mut bytes = [0u8; CONFIG_SIZE];
        let words: [u32; 8] = [48_000, 240, 2, 3, 4, 5, 6, 7];
        for (i, value) in words.into_iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[0x20] = 1;
        bytes[0x21] = 0xa5;
        bytes[0x22] = 1;
        bytes[0x23] = 1;
        bytes[0x24..0x28].copy_from_slice(&8u32.to_le_bytes());
        bytes[0x28..0x2c].copy_from_slice(&9u32.to_le_bytes());
        bytes[0x2c..0x30].copy_from_slice(&0x12345678u32.to_le_bytes());
        bytes[0x30..0x34].copy_from_slice(b"REV:");
        bytes
    }

    #[test]
    fn packed_offsets_and_wrapper() {
        let bytes = encoded();
        assert_eq!(bytes.len(), 52);
        let c = Config::parse(&bytes).unwrap();
        assert_eq!(c.sample_rate, 48_000);
        assert_eq!(c.sample_count, 240);
        assert_eq!(c.mix_buffer_count, 2);
        assert_eq!(c.sub_mix_buffer_count, 3);
        assert_eq!(c.voice_count, 4);
        assert_eq!(c.sink_count, 5);
        assert_eq!(c.effect_count, 6);
        assert_eq!(c.performance_metric_frames_count, 7);
        assert!(c.voice_drop_enabled);
        assert_eq!(c.reserved, 0xa5);
        assert_eq!((c.rendering_device, c.execution_mode), (1, 1));
        assert_eq!(c.splitter_count, 8);
        assert_eq!(c.splitter_destination_count, 9);
        assert_eq!(c.external_context_size, 0x12345678);
        assert_eq!(c.revision, 0x3a564552);
        assert_eq!(c.revision_number(), 10);
        assert_eq!(c.memory_pool_count(), Ok(22));
        assert_eq!(c.mix_count(), Ok(4));
        assert!(c.validate_automatic().is_err());

        let mut padded = [0u8; 0x38];
        padded[..CONFIG_SIZE].copy_from_slice(&bytes);
        assert_eq!(Config::parse(&padded), Err(Error::InvalidLength(0x38)));
        let (prefix, tail) = Config::parse_prefix(&padded).unwrap();
        assert_eq!(prefix, c);
        assert_eq!(tail, &[0; 4]);
    }

    #[test]
    fn malformed_input() {
        let bytes = encoded();
        for len in 0..CONFIG_SIZE {
            assert_eq!(Config::parse(&bytes[..len]), Err(Error::InvalidLength(len)));
        }

        for offset in [0x20, 0x22, 0x23] {
            let mut b = bytes;
            b[offset] = 2;
            assert!(Config::parse(&b).is_err());
        }

        for magic in [*b"REV0", *b"REV>", *b"BAD1", [0; 4]] {
            let mut b = bytes;
            b[0x30..].copy_from_slice(&magic);
            assert!(Config::parse(&b).is_err());
        }

        let mut c = config();
        c.sample_rate = 44_100;
        assert_eq!(
            c.validate_automatic(),
            Err(Error::UnsupportedSampleRate(44_100))
        );
        c.sample_rate = 32_000;
        assert_eq!(c.validate_automatic(), Ok(()));
    }

    #[test]
    fn numeric_revisions() {
        assert_eq!(BASE_REVISION_MAGIC, 0x30564552);
        assert_eq!(PROCESS_REVISION, 0x3d564552);
        assert_eq!(revision_magic(0), None);
        assert_eq!(revision_magic(14), None);
        assert_eq!(revision_magic(10), Some(u32::from_le_bytes(*b"REV:")));
        assert_eq!(revision_magic(13), Some(u32::from_le_bytes(*b"REV=")));

        // Preserve the original weak predicate separately from strict parsing.
        assert!(manager_accepts_revision(0));
        assert!(manager_accepts_revision(BASE_REVISION_MAGIC));
        assert!(!manager_accepts_revision(u32::from_le_bytes(*b"REV>")));

        for n in 1..=13 {
            let mut c = config();
            c.revision = revision_magic(n).unwrap();
            assert_eq!(c.revision_number(), n as i32);
            assert_eq!(c.splitter_supported(), n >= 2);
            assert_eq!(c.splitter_bug_fixed(), n >= 5);
            assert_eq!(c.performance_format(), if n >= 5 { 2 } else { 1 });
            assert_eq!(c.splitter_biquads_enabled(), n >= 12);
            assert_eq!(c.splitter_previous_volume_reset_supported(), n >= 13);
        }
    }

    #[test]
    fn fixed_record_sizes() {
        use record::*;
        assert_eq!(VOICE_CHANNEL_RESOURCE, 208);
        assert_eq!(MIX_STATE, 2368);
        assert_eq!(MEMORY_POOL_STATE, 32);
        assert_eq!(SPLITTER_STATE, 32);
        assert_eq!(SPLITTER_DESTINATION_V1, 224);
        assert_eq!(SPLITTER_DESTINATION_V2, 272);
        assert_eq!(BIQUAD_FILTER_STATE, 32);
    }

    #[test]
    fn graph_and_zero_count_alignment() {
        assert_eq!(graph_size(1), Ok(208));
        assert_eq!(graph_size(2), Ok(240));
        assert_eq!(graph_size(8), Ok(544));
        assert_eq!(graph_size(9), Ok(816));

        let mut size = Size(17);
        size.records(0, 4).unwrap();
        assert_eq!(size.0, 32);
        size.allocate(1, 4, 64).unwrap();
        assert_eq!(size.0, 68);
    }

    #[test]
    fn ordinary_session_has_provable_page_count() {
        let c = config();
        // Mix and upsampler each take 240 * 8 * 4 = 7680 bytes.
        // Depop takes 64 * 4 = 256. The initial subtotal is 15616.
        assert_eq!(c.work_buffer_size(), Ok(0x5000));
    }

    #[test]
    fn voice_storage_and_two_copies_of_update_state() {
        let mut c = config();
        c.voice_count = 4;
        assert_eq!(c.work_buffer_size(), Ok(0x6000));
        c.voice_count = 64;
        assert_eq!(c.work_buffer_size(), Ok(102_400));
        c.voice_count = 256;
        assert_eq!(c.work_buffer_size(), Ok(348_160));
    }

    #[test]
    fn revision_dependent_splitters() {
        let mut c = config();
        c.voice_count = 4;
        c.splitter_count = 1;
        c.splitter_destination_count = 4;

        // REV1 ignores splitter storage and graph storage.
        c.revision = revision_magic(1).unwrap();
        assert_eq!(c.work_buffer_size(), Ok(0x6000));

        c.revision = revision_magic(5).unwrap();
        assert_eq!(c.work_buffer_size(), Ok(0x6000));

        c.revision = revision_magic(12).unwrap();
        assert_eq!(c.work_buffer_size(), Ok(0x7000));
    }

    #[test]
    fn performance_history_rounding() {
        let mut c = config();
        c.voice_count = 64;
        c.performance_metric_frames_count = 3;
        assert_eq!(c.work_buffer_size(), Ok(118_784));
        c.sub_mix_buffer_count = 2;
        c.sink_count = 1;
        c.effect_count = 2;
        c.mix_buffer_count = 6;
        c.splitter_count = 2;
        c.splitter_destination_count = 4;
        c.revision = revision_magic(13).unwrap();
        assert_eq!(c.work_buffer_size(), Ok(155_648));
        c.voice_count = 256;
        assert_eq!(c.work_buffer_size(), Ok(421_888));
        c.revision = revision_magic(1).unwrap();
        c.voice_count = 0;
        assert_eq!(c.work_buffer_size(), Ok(61_440));
    }

    #[test]
    fn sizing_matrix_matches_the_arm64_reference() {
        // FNV-1a of little-endian u64 results from Ryubing 59.0 on .NET 9.
        // These loops preserve the order of the 468 independent reference calls.
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        for revision in 1..=13 {
            for voices in [0, 1, 2, 8, 16, 32, 64, 128, 256] {
                for history in [0, 3] {
                    for split in [0, 2] {
                        let c = Config {
                            revision: revision_magic(revision).unwrap(),
                            voice_count: voices,
                            performance_metric_frames_count: history,
                            mix_buffer_count: if split == 0 { 2 } else { 6 },
                            sub_mix_buffer_count: split,
                            effect_count: split,
                            splitter_count: split,
                            splitter_destination_count: 2 * split,
                            ..config()
                        };
                        for byte in c.work_buffer_size().unwrap().to_le_bytes() {
                            digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                        }
                    }
                }
            }
        }
        assert_eq!(digest, 0x8279_52b9_73cd_663e);
    }

    #[test]
    fn overflow_gates() {
        let c = config();
        for bad in [
            Config {
                voice_count: u32::MAX,
                ..c
            },
            Config {
                sub_mix_buffer_count: u32::MAX,
                ..c
            },
            Config {
                mix_buffer_count: u32::MAX,
                ..c
            },
            Config {
                sample_count: u32::MAX,
                ..c
            },
            Config {
                sink_count: u32::MAX,
                ..c
            },
            Config {
                sub_mix_buffer_count: 20_000,
                ..c
            },
            Config {
                splitter_count: 1,
                splitter_destination_count: u32::MAX,
                ..c
            },
            Config {
                performance_metric_frames_count: u32::MAX,
                ..c
            },
        ] {
            assert!(matches!(bad.work_buffer_size(), Err(Error::Overflow(_))));
        }

        assert!(matches!(align_up(u64::MAX, 16), Err(Error::Overflow(_))));
        assert!(matches!(graph_size(46_341), Err(Error::Overflow(_))));
    }
}
