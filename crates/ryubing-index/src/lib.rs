#![forbid(unsafe_code)]

//! Direct Maxwell indexed triangle draws from Smash Couch 59.0.0 (MIT).
//! Copyright (c) Ryujinx Team and Contributors.
//!
//! All method offsets are in bytes. Register values are raw u32 words.
//!
//! On DrawBegin, require primitive override disabled and save the topology.
//! A write to INDEX_COUNT selects indexed drawing even for zero. Consume
//! that selection at DrawEnd and snapshot the registers with
//! IndexBuffer::from_registers. Never retry an error as an array draw.
//!
//! Packed first-instance methods snapshot immediately, leaving the ordinary
//! first, count and pending indexed selection untouched.
//!
//! The dispatcher owns sequencing, conditional rendering, shader and vertex
//! buffer guards. Exclude inline, indirect and instanced draws. The array
//! restart flag at 0x0de8 does not control these draws.
//!
//! Check output_upper_bound before staging. Pass each decoded ID directly
//! to the vertex path in order, checking its attribute addresses separately.
//! Neither first nor base vertex should be added again. An empty expansion
//! has no complete triangles to submit.

use std::fmt;

/// ThreedClassState method byte offsets.
pub mod method {
    pub const BASE_VERTEX: u32 = 0x1434;
    pub const FIRST_INSTANCE: u32 = 0x1438;
    pub const DRAW_END: u32 = 0x1614;
    pub const DRAW_BEGIN: u32 = 0x1618;
    pub const RESTART_ENABLE: u32 = 0x1644;
    pub const RESTART_INDEX: u32 = 0x1648;

    pub const ADDRESS_HIGH: u32 = 0x17c8;
    pub const ADDRESS_LOW: u32 = 0x17cc;
    pub const END_HIGH: u32 = 0x17d0;
    pub const END_LOW: u32 = 0x17d4;
    pub const INDEX_TYPE: u32 = 0x17d8;
    pub const INDEX_FIRST: u32 = 0x17dc;
    pub const INDEX_COUNT: u32 = 0x17e0;

    pub const PACKED_FIRST_32: u32 = 0x17e4;
    pub const PACKED_FIRST_16: u32 = 0x17e8;
    pub const PACKED_FIRST_8: u32 = 0x17ec;

    pub const OVERRIDE_ENABLE: u32 = 0x1948;
}

use method::*;

const _: () = {
    assert!(ADDRESS_HIGH == 0x164c + 95 * 4);
    assert!(INDEX_COUNT == ADDRESS_HIGH + 6 * 4);
    assert!(INDEX_COUNT == 0x5f8 * 4);
    assert!(PACKED_FIRST_32 == INDEX_COUNT + 4);
    assert!(PACKED_FIRST_16 == INDEX_COUNT + 8);
    assert!(PACKED_FIRST_8 == INDEX_COUNT + 12);
};

/// Local preview limits matching ryubing-draw.
pub const MAX_SOURCE_INDICES: u32 = 65_536;
pub const MAX_OUTPUT_INDICES: u32 = 196_602;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Missing(u32),
    Unsupported { offset: u32, value: u32 },
    InvalidMethod(u32),
    InvalidTopology(u32),
    InvalidRange { first: u32, count: u32 },
    OutOfBounds { last: u64, end: u64 },
    ListRestart,
    VertexRange { index: u32, base: i32 },
    MemoryRead { address: u64, length: usize },
    Overflow,
    Allocation,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(o) => write!(f, "missing register {o:#x}"),
            Self::Unsupported { offset, value } => {
                write!(f, "unsupported value {value:#x} at {offset:#x}")
            }
            Self::InvalidMethod(o) => {
                write!(f, "invalid packed index method {o:#x}")
            }
            Self::InvalidTopology(t) => {
                write!(f, "unsupported primitive or flags {t:#x}")
            }
            Self::InvalidRange { first, count } => {
                write!(f, "invalid index range first={first} count={count}")
            }
            Self::OutOfBounds { last, end } => {
                write!(f, "index byte {last:#x} exceeds end {end:#x}")
            }
            Self::ListRestart => f.write_str("restart requires a triangle strip"),
            Self::VertexRange { index, base } => {
                write!(f, "vertex {index} + ({base}) outside u32")
            }
            Self::MemoryRead { address, length } => {
                write!(f, "cannot read {length} bytes at {address:#x}")
            }
            Self::Overflow => f.write_str("index arithmetic overflow"),
            Self::Allocation => f.write_str("index allocation failed"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
    Triangles,
    TriangleStrip,
}

impl Topology {
    /// Decode a non-instanced DrawBegin word.
    ///
    /// PrimitiveType.Triangles = 4 and PrimitiveType.TriangleStrip = 5.
    /// Reject instance bits 26 and 27 and all other unsupported flags.
    pub fn from_begin(word: u32) -> Result<Self, Error> {
        match word {
            4 => Ok(Self::Triangles),
            5 => Ok(Self::TriangleStrip),
            _ => Err(Error::InvalidTopology(word)),
        }
    }
}

/// A validated byte range and immutable fetch parameters for one draw.
///
/// Construction checks the complete source range. Topology-dependent
/// restrictions are checked by output_upper_bound and decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexBuffer {
    start: u64,
    width: u8,
    first: u32,
    count: u32,
    base_vertex: i32,
    restart: Option<u32>,
}

impl IndexBuffer {
    /// Snapshot an ordinary indexed DrawEnd.
    ///
    /// Supply register words by byte offset, including known reset values.
    /// As in ryubing-draw, address pairs retain both full words. The reader
    /// must enforce the guest address space and permissions.
    pub fn from_registers(get: impl Fn(u32) -> Option<u32>) -> Result<Self, Error> {
        let first = get(INDEX_FIRST).ok_or(Error::Missing(INDEX_FIRST))?;
        let count = get(INDEX_COUNT).ok_or(Error::Missing(INDEX_COUNT))?;
        Self::snapshot(get, first, count)
    }

    /// DrawManager.DrawIndexBufferBeginEndInstance with instanced = false.
    ///
    /// All three methods use the bound INDEX_TYPE, following the C# path.
    /// The packed argument supplies primitive bits 31..28, count bits
    /// 27..16 and first bits 15..0. Bits 26 and 27 belong to the count.
    ///
    /// Ordinary INDEX_FIRST and INDEX_COUNT registers are never consulted.
    /// Subsequent-instance methods 0x17f0, 0x17f4 and 0x17f8 are rejected.
    pub fn from_packed_first(
        offset: u32,
        argument: u32,
        get: impl Fn(u32) -> Option<u32>,
    ) -> Result<(Self, Topology), Error> {
        if !matches!(offset, PACKED_FIRST_32 | PACKED_FIRST_16 | PACKED_FIRST_8) {
            return Err(Error::InvalidMethod(offset));
        }

        let topology = Topology::from_begin(argument >> 28)?;
        let first = argument & 0xffff;
        let count = (argument >> 16) & 0xfff;

        let job = Self::snapshot(get, first, count)?;
        job.output_upper_bound(topology)?;
        Ok((job, topology))
    }

    fn snapshot(get: impl Fn(u32) -> Option<u32>, first: u32, count: u32) -> Result<Self, Error> {
        let invalid = Error::InvalidRange { first, count };

        if !(3..=MAX_SOURCE_INDICES).contains(&count) {
            return Err(invalid);
        }

        // IndexBufferState.First and DrawState.IndexCount are signed int.
        let last_index = first.checked_add(count - 1).ok_or(invalid)?;
        if last_index > i32::MAX as u32 {
            return Err(invalid);
        }

        let word = |offset| get(offset).ok_or(Error::Missing(offset));

        for offset in [FIRST_INSTANCE, OVERRIDE_ENABLE] {
            let value = word(offset)?;
            if value != 0 {
                return Err(Error::Unsupported { offset, value });
            }
        }

        // GAL IndexType.UByte, UShort, UInt.
        // Reject unknown encodings instead of masking them.
        let (width, max_index) = match word(INDEX_TYPE)? {
            0 => (1u8, 0xff),
            1 => (2, 0xffff),
            2 => (4, u32::MAX),
            value => {
                return Err(Error::Unsupported {
                    offset: INDEX_TYPE,
                    value,
                });
            }
        };

        let restart = match word(RESTART_ENABLE)? {
            0 => None,
            1 => {
                let value = word(RESTART_INDEX)?;
                if value > max_index {
                    return Err(Error::Unsupported {
                        offset: RESTART_INDEX,
                        value,
                    });
                }
                Some(value)
            }
            value => {
                return Err(Error::Unsupported {
                    offset: RESTART_ENABLE,
                    value,
                });
            }
        };

        let address = |high, low| -> Result<u64, Error> {
            Ok((u64::from(word(high)?) << 32) | u64::from(word(low)?))
        };

        let base = address(ADDRESS_HIGH, ADDRESS_LOW)?;
        let end = address(END_HIGH, END_LOW)?;

        // Each product is a u32 times at most four.
        // Widen before multiplying to avoid a 32-bit byte offset.
        let step = u64::from(width);
        let start = base
            .checked_add(u64::from(first) * step)
            .ok_or(Error::Overflow)?;

        let span = u64::from(count) * step;

        // EndAddress is the actual inclusive last accessible byte.
        // Avoid end + 1, which could overflow for a valid final byte.
        let last = start.checked_add(span - 1).ok_or(Error::Overflow)?;

        if last > end {
            return Err(Error::OutOfBounds { last, end });
        }

        Ok(Self {
            start,
            width,
            first,
            count,
            // DrawManager passes FirstVertex through an int cast.
            base_vertex: word(BASE_VERTEX)? as i32,
            restart,
        })
    }

    /// First source element, measured in indices.
    pub fn first_index(&self) -> u32 {
        self.first
    }

    /// Includes any primitive restart markers.
    pub fn source_index_count(&self) -> u32 {
        self.count
    }

    /// Maximum number of output u32 indices, including degenerates.
    ///
    /// Checks topology-specific restrictions without allocating or reading.
    /// Restart can reduce the actual number of output triangles.
    pub fn output_upper_bound(&self, topology: Topology) -> Result<u32, Error> {
        let count = self.count;

        let bound = match topology {
            Topology::Triangles => {
                if self.restart.is_some() {
                    return Err(Error::ListRestart);
                }
                if !count.is_multiple_of(3) {
                    return Err(Error::InvalidRange {
                        first: self.first,
                        count,
                    });
                }
                count
            }
            Topology::TriangleStrip => (count - 2).checked_mul(3).ok_or(Error::Overflow)?,
        };

        if bound > MAX_OUTPUT_INDICES {
            return Err(Error::Overflow);
        }

        Ok(bound)
    }

    /// Copy a contiguous index range in one guest memory transaction. The
    /// checked snapshot caps this temporary buffer at 256 KiB. Reuse the
    /// scalar decoder so restart and winding rules stay identical.
    pub fn decode_buffered(
        &self,
        topology: Topology,
        mut read: impl FnMut(u64, &mut [u8]) -> bool,
    ) -> Result<Vec<u32>, Error> {
        self.output_upper_bound(topology)?;
        let length = (self.count as usize) * usize::from(self.width);
        let mut raw = Vec::new();
        raw.try_reserve_exact(length)
            .map_err(|_| Error::Allocation)?;
        raw.resize(length, 0);
        if !read(self.start, &mut raw) {
            return Err(Error::MemoryRead {
                address: self.start,
                length,
            });
        }
        self.decode(topology, |address, out| {
            let Some(start) = address
                .checked_sub(self.start)
                .and_then(|n| usize::try_from(n).ok())
            else {
                return false;
            };
            let Some(src) = raw.get(start..).and_then(|bytes| bytes.get(..out.len())) else {
                return false;
            };
            out.copy_from_slice(src);
            true
        })
    }

    /// Expand to absolute vertex indices in independent triangle-list order.
    ///
    /// Read each source element once, in increasing source order. The reader
    /// must check guest mappings and fill the entire slice on success.
    /// Failure discards all output.
    ///
    /// Restart comparison precedes signed vertex adjustment. Duplicates
    /// and degenerate triangles retain their positions and winding parity.
    pub fn decode(
        &self,
        topology: Topology,
        mut read: impl FnMut(u64, &mut [u8]) -> bool,
    ) -> Result<Vec<u32>, Error> {
        let bound = self.output_upper_bound(topology)?;
        let capacity = usize::try_from(bound).map_err(|_| Error::Overflow)?;

        let mut out = Vec::new();
        out.try_reserve_exact(capacity)
            .map_err(|_| Error::Allocation)?;

        let length = usize::from(self.width);
        let mut pair = [0u32; 2];
        let mut run = 0u32;

        for i in 0..self.count {
            // Construction checked the last byte of the entire range.
            let address = self.start + u64::from(i) * u64::from(self.width);

            // Zero-extension gives identical unsigned decoding for all
            // three little-endian widths, including unaligned guest data.
            let mut bytes = [0u8; 4];
            if !read(address, &mut bytes[..length]) {
                return Err(Error::MemoryRead { address, length });
            }

            let index = u32::from_le_bytes(bytes);

            if Some(index) == self.restart {
                run = 0;
                continue;
            }

            let base = self.base_vertex;
            let vertex = index
                .checked_add_signed(base)
                .ok_or(Error::VertexRange { index, base })?;

            if topology == Topology::Triangles {
                out.push(vertex);
                continue;
            }

            // Replace the oldest corner in its original slot.
            // A B C D E emits A B C, C B D, C D E.
            // Restart refills both slots before the next emission.
            if run >= 2 {
                out.extend_from_slice(&[pair[0], pair[1], vertex]);
            }

            pair[(run & 1) as usize] = vertex;
            run += 1;
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Topology::{TriangleStrip, Triangles};
    use std::collections::BTreeMap;

    type Words = BTreeMap<u32, u32>;

    // Literal byte offsets keep the fixture independent of the decoder.
    fn words() -> Words {
        Words::from([
            (0x1434, 0),
            (0x1438, 0),
            (0x1644, 0),
            (0x1948, 0),
            (0x17c8, 0),
            (0x17cc, 0),
            (0x17d0, 0),
            (0x17d4, 2),
            (0x17d8, 0),
            (0x17dc, 0),
            (0x17e0, 3),
        ])
    }

    fn direct(r: &Words) -> Result<IndexBuffer, Error> {
        IndexBuffer::from_registers(|o| r.get(&o).copied())
    }

    fn reader(start: u64, width: usize, data: &[u8]) -> impl FnMut(u64, &mut [u8]) -> bool + '_ {
        let mut pos = 0usize;

        move |addr: u64, dst: &mut [u8]| {
            assert_eq!(addr, start + pos as u64);
            assert_eq!(dst.len(), width);

            let Some(bytes) = data.get(pos..pos + width) else {
                return false;
            };

            dst.copy_from_slice(bytes);
            pos += width;
            true
        }
    }

    #[test]
    fn packed_fields_and_bound_type() {
        assert_eq!(INDEX_COUNT, 0x5f8 * 4);
        assert_eq!(
            [PACKED_FIRST_32, PACKED_FIRST_16, PACKED_FIRST_8],
            [0x17e4, 0x17e8, 0x17ec]
        );

        let mut r = words();
        r.remove(&0x17dc);
        r.remove(&0x17e0);
        r.extend([(0x17d8, 1), (0x17d4, 0x17797)]);
        let get = |o: u32| r.get(&o).copied();

        for m in [0x17e4, 0x17e8, 0x17ec] {
            let (job, t) = IndexBuffer::from_packed_first(m, 0x5fff_abcd, get).unwrap();

            assert_eq!(t, TriangleStrip);
            assert_eq!(job.first_index(), 0xabcd);
            assert_eq!(job.source_index_count(), 4095);
            assert_eq!(job.width, 2);
            assert_eq!(job.start, 0x1579a);
            assert_eq!(job.output_upper_bound(t), Ok(12_279));
        }

        // The method named eight-bit still uses the bound UShort type.
        let (job, t) = IndexBuffer::from_packed_first(0x17ec, 0x4003_0001, get).unwrap();

        assert_eq!(t, Triangles);
        assert_eq!(
            job.decode(t, reader(2, 2, &[1, 2, 3, 4, 5, 6])),
            Ok(vec![513, 1027, 1541])
        );

        for m in [
            0x17e5, 0x17f0, 0x17f4, 0x17f8, 0x1214, 0x1304, 0x15e8, 0x15f0,
        ] {
            assert_eq!(
                IndexBuffer::from_packed_first(m, 0x4003_0000, get),
                Err(Error::InvalidMethod(m))
            );
        }

        assert!(IndexBuffer::from_packed_first(0x17e8, 0x6003_0000, get).is_err());
        assert!(IndexBuffer::from_packed_first(0x17e8, 0x4000_0000, get).is_err());
    }

    #[test]
    fn inclusive_end_across_low_word_carry_and_signed_base() {
        let mut r = words();
        r.extend([
            (0x17c8, 0x12),
            (0x17cc, 0xffff_fffc),
            (0x17d0, 0x13),
            (0x17d4, 3),
            (0x17d8, 1),
            (0x17dc, 1),
            (0x1434, 0xffff_fffe),
        ]);

        let job = direct(&r).unwrap();

        // Shorten the live binding after taking the immutable snapshot.
        r.insert(0x17d4, 2);
        assert_eq!(
            direct(&r),
            Err(Error::OutOfBounds {
                last: 0x13_0000_0003,
                end: 0x13_0000_0002,
            })
        );

        let read = reader(0x12_ffff_fffe, 2, &[0x34, 0x12, 2, 0, 0xff, 0xff]);
        assert_eq!(job.decode(Triangles, read), Ok(vec![0x1232, 0, 65_533]));
    }

    #[test]
    fn maximum_last_byte_and_overflow() {
        let mut r = words();
        r.extend([
            (0x17c8, u32::MAX),
            (0x17cc, 0xffff_fffd),
            (0x17d0, u32::MAX),
            (0x17d4, u32::MAX),
        ]);

        let job = direct(&r).unwrap();
        assert_eq!(
            job.decode(Triangles, reader(u64::MAX - 2, 1, &[7, 255, 7])),
            Ok(vec![7, 255, 7])
        );

        r.insert(0x17dc, 1);
        assert_eq!(direct(&r), Err(Error::Overflow));

        r.insert(0x17dc, 3);
        assert_eq!(direct(&r), Err(Error::Overflow));
    }

    #[test]
    fn unsigned_words_and_signed_vertex_limits() {
        let mut r = words();
        r.extend([(0x17d8, 2), (0x17d4, 11), (0x1434, 0x8000_0000)]);

        let data = [0, 0, 0, 128, 0x67, 0x45, 0x23, 0x81, 255, 255, 255, 255];

        assert_eq!(
            direct(&r).unwrap().decode(Triangles, reader(0, 4, &data)),
            Ok(vec![0, 0x0123_4567, 0x7fff_ffff])
        );

        r.insert(0x1434, 0);
        assert_eq!(
            direct(&r).unwrap().decode(Triangles, reader(0, 4, &data)),
            Ok(vec![0x8000_0000, 0x8123_4567, u32::MAX])
        );

        r.insert(0x1434, 1);
        assert_eq!(
            direct(&r).unwrap().decode(Triangles, reader(0, 4, &data)),
            Err(Error::VertexRange {
                index: u32::MAX,
                base: 1,
            })
        );

        let mut r = words();
        r.insert(0x1434, u32::MAX);

        assert_eq!(
            direct(&r)
                .unwrap()
                .decode(Triangles, reader(0, 1, &[0, 1, 2])),
            Err(Error::VertexRange { index: 0, base: -1 })
        );
    }

    #[test]
    fn restart_precedes_base_and_resets_parity() {
        let mut r = words();
        r.extend([
            (0x1644, 1),
            (0x1648, 0),
            (0x1434, u32::MAX),
            (0x17d4, 12),
            (0x17e0, 13),
        ]);

        let job = direct(&r).unwrap();
        let data = [8, 6, 8, 4, 0, 10, 11, 12, 0, 5, 6, 7, 9];

        assert_eq!(job.output_upper_bound(TriangleStrip), Ok(33));

        // The first triangle is degenerate. It still advances parity.
        // The second restart follows an odd number of triangles.
        assert_eq!(
            job.decode(TriangleStrip, reader(0, 1, &data)),
            Ok(vec![7, 5, 7, 7, 5, 3, 9, 10, 11, 4, 5, 6, 6, 5, 8,])
        );

        assert_eq!(
            job.decode(Triangles, |_, _| panic!()),
            Err(Error::ListRestart)
        );

        let short = [0, 1, 2, 0, 0, 4, 0, 6, 7, 0, 0, 0, 0];
        assert_eq!(job.decode(TriangleStrip, reader(0, 1, &short)), Ok(vec![]));
    }

    #[test]
    fn wide_restart_is_exact_and_positive_base_is_applied_once() {
        let mut r = words();
        r.extend([
            (0x17d8, 1),
            (0x17d4, 11),
            (0x17e0, 6),
            (0x1644, 1),
            (0x1648, 0x0102),
            (0x1434, 2),
        ]);

        // Raw 258 restarts. Raw 256 becomes vertex 258 after adjustment.
        let data = [2, 1, 2, 0, 0, 1, 3, 0, 4, 0, 5, 0];

        assert_eq!(
            direct(&r)
                .unwrap()
                .decode(TriangleStrip, reader(0, 2, &data)),
            Ok(vec![4, 258, 5, 5, 258, 6, 5, 6, 7])
        );
    }

    #[test]
    fn failed_read_discards_complete_prefix() {
        let mut r = words();
        r.extend([(0x17e0, 4), (0x17d4, 3)]);
        let job = direct(&r).unwrap();

        // An incomplete triangle list fails before touching memory.
        assert!(job.decode(Triangles, |_, _| panic!()).is_err());

        assert_eq!(
            job.decode(TriangleStrip, reader(0, 1, &[3, 2, 1])),
            Err(Error::MemoryRead {
                address: 3,
                length: 1,
            })
        );
    }

    #[test]
    fn invalid_words_and_missing_state() {
        assert_eq!(Topology::from_begin(4), Ok(Triangles));
        assert_eq!(Topology::from_begin(5), Ok(TriangleStrip));

        for word in [6, 0x1_0004, 0x0400_0004, 0x0800_0005] {
            assert_eq!(
                Topology::from_begin(word),
                Err(Error::InvalidTopology(word))
            );
        }

        for (offset, value) in [
            (0x17d8, 3),
            (0x17d8, 0x101),
            (0x1644, 2),
            (0x1438, 1),
            (0x1948, 1),
        ] {
            let mut r = words();
            r.insert(offset, value);
            assert_eq!(direct(&r), Err(Error::Unsupported { offset, value }));
        }

        let mut r = words();
        r.insert(0x1644, 1);
        assert_eq!(direct(&r), Err(Error::Missing(0x1648)));

        r.insert(0x1648, 256);
        assert!(direct(&r).is_err());

        r.insert(0x1644, 0);
        r.remove(&0x17d0);
        assert_eq!(direct(&r), Err(Error::Missing(0x17d0)));
    }

    #[test]
    fn bounded_work_and_real_end() {
        let mut r = words();

        r.insert(0x17d4, 0);
        assert!(direct(&r).is_err());

        r.insert(0x17cc, 1);
        assert!(direct(&r).is_err());

        r.insert(0x17d4, u32::MAX);
        for count in [0, 1, 2, 65_537, u32::MAX] {
            r.insert(0x17e0, count);
            assert_eq!(direct(&r), Err(Error::InvalidRange { first: 0, count }));
        }

        r.insert(0x17e0, 65_536);
        assert_eq!(
            direct(&r).unwrap().output_upper_bound(TriangleStrip),
            Ok(196_602)
        );

        r.insert(0x17e0, 3);
        for first in [0x7fff_fffe, 0x8000_0000, u32::MAX] {
            r.insert(0x17dc, first);
            assert_eq!(direct(&r), Err(Error::InvalidRange { first, count: 3 }));
        }
    }
}
