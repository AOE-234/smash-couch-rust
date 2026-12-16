// SPDX-License-Identifier: MIT
// Derived from ARMeilleure, Copyright (c) Ryujinx Team and Contributors.

#![forbid(unsafe_code)]

//! A64 exclusive, ordered and SIMD memory transfers.
//!
//! Guest memory is little-endian. The caller serializes guest execution and
//! clears the exclusive monitor on context switches.
//!
//! Address calculations use 64-bit wrapping arithmetic. A contiguous guest
//! transfer whose byte range crosses the address-space boundary is rejected.
//! Memory implementations must check mappings, bounds and permissions.

/// Checked guest memory, accessed by a single serialized execution thread.
///
/// Each successful read fills the entire destination. Each individual write
/// must either complete in full or return a fault without modifying memory.
/// Exclusive pairs use one contiguous access of 8 or 16 bytes.
///
/// The caller must prevent other execution contexts from modifying guest
/// memory between the comparison and write of an exclusive store.
pub trait Memory {
    type Fault;

    fn read(&mut self, address: u64, destination: &mut [u8]) -> Result<(), Self::Fault>;

    fn write(&mut self, address: u64, source: &[u8]) -> Result<(), Self::Fault>;

    /// Read the current bytes for a conditional store.
    ///
    /// Override this to check write permissions before comparison when
    /// readable and writable mappings differ.
    fn read_for_update(&mut self, address: u64, destination: &mut [u8]) -> Result<(), Self::Fault> {
        self.read(address, destination)
    }

    /// Ordering point corresponding to the source emitter's MemoryBarrier.
    /// Ordinary serialized RAM needs no additional host synchronization.
    fn barrier(&mut self) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error<F> {
    InvalidEncoding(u32),

    /// An atomic encoding outside the A64 instruction table.
    UnsupportedAtomic(u32),

    Misaligned {
        address: u64,
        bytes: usize,
    },

    AddressOverflow {
        address: u64,
        bytes: usize,
    },

    Memory(F),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reservation {
    region: u64,
    observed: [u8; 16],
}

/// Per-guest-thread vector registers and software exclusive monitor.
///
/// Lane zero occupies the least significant bits of each vector.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VecState {
    pub v: [u128; 32],
    reservation: Option<Reservation>,
}

impl VecState {
    /// Used by CLREX and by the scheduler on a guest context switch.
    pub fn clear_exclusive(&mut self) {
        self.reservation = None;
    }

    pub fn has_exclusive(&self) -> bool {
        self.reservation.is_some()
    }
}

// InstEmitMemoryExHelper.GetExclusiveAddressMask:
// ~((4L << ErgSizeLog2) - 1), with ErgSizeLog2 = 4.
const EXCLUSIVE_MASK: u64 = !63u64;

#[inline]
fn reg(op: u32, shift: u32) -> usize {
    ((op >> shift) & 31) as usize
}

#[inline]
fn read_zr(x: &[u64; 31], index: usize) -> u64 {
    if index == 31 { 0 } else { x[index] }
}

#[inline]
fn write_zr(x: &mut [u64; 31], index: usize, value: u64) {
    if index != 31 {
        x[index] = value;
    }
}

#[inline]
fn read_base(x: &[u64; 31], sp: u64, index: usize) -> u64 {
    if index == 31 { sp } else { x[index] }
}

#[inline]
fn write_base(x: &mut [u64; 31], sp: &mut u64, index: usize, value: u64) {
    if index == 31 {
        *sp = value;
    } else {
        x[index] = value;
    }
}

// All callers use a statically bounded field width of 7, 9 or 19 bits.
#[inline]
fn signed_field(value: u32, bits: u32) -> i64 {
    let shift = 32 - bits;
    ((value << shift) as i32 >> shift) as i64
}

fn check_span<F>(address: u64, bytes: usize) -> Result<(), Error<F>> {
    if !(1..=64).contains(&bytes) || address.checked_add(bytes as u64 - 1).is_none() {
        return Err(Error::AddressOverflow { address, bytes });
    }

    Ok(())
}

// Exclusive and ordered accesses have power-of-two transfer widths.
fn check_aligned<F>(address: u64, bytes: usize) -> Result<(), Error<F>> {
    if address & (bytes as u64 - 1) != 0 {
        return Err(Error::Misaligned { address, bytes });
    }

    check_span(address, bytes)
}

/// Execute one instruction without changing the program counter.
///
/// `Ok(true)` means the instruction was handled. A failed store-exclusive
/// still returns `Ok(true)` and writes its failure status to Rs.
///
/// `Ok(false)` leaves all state untouched and delegates other instruction
/// families to the caller.
///
/// Scalar integer transfers, standalone barriers, prefetch, LSE arithmetic
/// operations, A32 and T32 are outside this dispatcher.
pub fn execute<M: Memory>(
    op: u32,
    pc: u64,
    x: &mut [u64; 31],
    sp: &mut u64,
    state: &mut VecState,
    memory: &mut M,
) -> Result<bool, Error<M::Fault>> {
    // CLREX accepts every four-bit immediate.
    if op & 0xffff_f0ff == 0xd503_305f {
        state.clear_exclusive();
        return Ok(true);
    }

    let rn = reg(op, 5);
    let base = read_base(x, *sp, rn);

    let writeback = match (op >> 24) & 0x3f {
        0x08 => {
            execute_atomic(op, base, x, state, memory)?;
            None
        }

        // The structure classes require bit 31 to be clear.
        0x0c | 0x0d if op >> 31 == 0 => execute_structure(op, base, x, state, memory)?,

        // SIMD literal, pair, immediate and register-offset classes.
        0x1c | 0x2c | 0x2d | 0x3c | 0x3d => execute_vector(op, pc, base, x, state, memory)?,

        _ => return Ok(false),
    };

    if let Some(value) = writeback {
        write_base(x, sp, rn, value);
    }

    Ok(true)
}

fn execute_atomic<M: Memory>(
    op: u32,
    address: u64,
    x: &mut [u64; 31],
    state: &mut VecState,
    memory: &mut M,
) -> Result<(), Error<M::Fault>> {
    let size = op >> 30;
    let exclusive = op & (1 << 23) == 0;
    let load = op & (1 << 22) != 0;
    let pair = op & (1 << 21) != 0;
    let ordered = op & (1 << 15) != 0;

    // The table admits LDAR/STLR only with bit 15 set, and admits
    // exclusive pairs only at word and doubleword element widths.
    // Other atomic subgroups have no supplied implementation.
    if (!exclusive && (pair || !ordered)) || (pair && size < 2) {
        return Err(Error::UnsupportedAtomic(op));
    }

    let rt = reg(op, 0);
    let rt2 = reg(op, 10);
    let rs = reg(op, 16);
    let element = 1usize << size;
    let bytes = if pair { element * 2 } else { element };
    let region = address & EXCLUSIVE_MASK;

    // Rs and Rt2 are wildcards in the source table when unused.
    // Their values have no effect in those forms.
    if load {
        if ordered {
            memory.barrier();
        }

        check_aligned(address, bytes)?;

        // A single read also models the atomic 128-bit load on the
        // serialized host. Unused reservation bytes remain zero.
        let mut data = [0u8; 16];
        memory
            .read(address, &mut data[..bytes])
            .map_err(Error::Memory)?;

        if exclusive {
            state.reservation = Some(Reservation {
                region,
                observed: data,
            });
        }

        let value = u128::from_le_bytes(data);

        if pair {
            let low = if element == 4 {
                value as u32 as u64
            } else {
                value as u64
            };
            let high = (value >> (element * 8)) as u64;

            write_zr(x, rt, low);
            write_zr(x, rt2, high);
        } else {
            write_zr(x, rt, value as u64);
        }

        return Ok(());
    }

    // Snapshot every source before writing the status register.
    let first = read_zr(x, rt);
    let second = if pair { read_zr(x, rt2) } else { 0 };

    let value = if !pair {
        u128::from(first)
    } else if element == 4 {
        // STXP Wt, Wt2 takes two 32-bit sources. Neither upper X half
        // contributes, even when the status register aliases the base.
        u128::from(first as u32) | (u128::from(second as u32) << 32)
    } else {
        u128::from(first) | (u128::from(second) << 64)
    };

    let data = value.to_le_bytes();

    if exclusive {
        // The source writes failure before testing the reservation
        // or attempting the memory operation.
        write_zr(x, rs, 1);

        if let Some(reservation) = state
            .reservation
            .as_ref()
            .filter(|reservation| reservation.region == region)
        {
            check_aligned(address, bytes)?;

            let mut current = [0u8; 16];
            memory
                .read_for_update(address, &mut current[..bytes])
                .map_err(Error::Memory)?;

            // Compare the saved low bytes at the store's width.
            // The original helper compares the region and the value.
            // It does not require identical load/store addresses or sizes.
            if current[..bytes] == reservation.observed[..bytes] {
                memory
                    .write(address, &data[..bytes])
                    .map_err(Error::Memory)?;

                write_zr(x, rs, 0);
            }
        }

        // EmitStoreExclusive leaves the reservation installed on
        // both success and failure.
    } else {
        check_aligned(address, bytes)?;
        memory
            .write(address, &data[..bytes])
            .map_err(Error::Memory)?;
    }

    if ordered {
        memory.barrier();
    }

    Ok(())
}

// Modes shared by SIMD pairs and signed immediate transfers.
// Pair mode 2 is offset addressing. Single mode 2 is rejected at decode.
fn indexed_address(base: u64, displacement: i64, mode: u32) -> (u64, Option<u64>) {
    let adjusted = base.wrapping_add_signed(displacement);

    match mode {
        1 => (base, Some(adjusted)),
        3 => (adjusted, Some(adjusted)),
        _ => (adjusted, None),
    }
}

fn register_offset(op: u32, scale: u32, x: &[u64; 31]) -> Option<u64> {
    // OpCodeTable requires bit 14 and the register-offset mode 10.
    if (op >> 10) & 3 != 2 {
        return None;
    }

    let raw = read_zr(x, reg(op, 16));

    let extended = match (op >> 13) & 7 {
        2 => raw as u32 as u64,               // UXTW
        3 => raw,                             // LSL
        6 => raw as u32 as i32 as i64 as u64, // SXTW
        7 => raw,                             // SXTX
        _ => return None,
    };

    let shift = if op & (1 << 12) != 0 { scale } else { 0 };
    Some(extended.wrapping_shl(shift))
}

fn transfer<M: Memory>(
    memory: &mut M,
    address: u64,
    load: bool,
    data: &mut [u8],
) -> Result<(), Error<M::Fault>> {
    if load {
        memory.read(address, data).map_err(Error::Memory)
    } else {
        memory.write(address, data).map_err(Error::Memory)
    }
}

fn execute_vector<M: Memory>(
    op: u32,
    pc: u64,
    base: u64,
    x: &[u64; 31],
    state: &mut VecState,
    memory: &mut M,
) -> Result<Option<u64>, Error<M::Fault>> {
    let class = (op >> 24) & 0x3f;
    let literal = class == 0x1c;
    let pair = matches!(class, 0x2c | 0x2d);
    let load = literal || op & (1 << 22) != 0;

    let scale = if literal || pair {
        (op >> 30) + 2
    } else {
        (op >> 30) | ((op >> 21) & 4)
    };

    if scale > 4 {
        return Err(Error::InvalidEncoding(op));
    }

    let bytes = 1usize << scale;

    let (address, writeback) = match class {
        0x1c => {
            // DecoderHelper.DecodeImmS19_2.
            let displacement = signed_field(op >> 5, 19) << 2;
            (pc.wrapping_add_signed(displacement), None)
        }

        0x2c | 0x2d => {
            let mode = (op >> 23) & 3;
            let displacement = signed_field(op >> 15, 7) << scale;
            indexed_address(base, displacement, mode)
        }

        0x3d => {
            // Unsigned 12-bit immediate, scaled by the final SIMD size.
            let offset = u64::from((op >> 10) & 0xfff) << scale;
            (base.wrapping_add(offset), None)
        }

        0x3c if op & (1 << 21) != 0 => {
            let offset = register_offset(op, scale, x).ok_or(Error::InvalidEncoding(op))?;

            (base.wrapping_add(offset), None)
        }

        0x3c => {
            let mode = (op >> 10) & 3;

            // SIMD unprivileged immediate forms are absent from the table.
            if mode == 2 {
                return Err(Error::InvalidEncoding(op));
            }

            let displacement = signed_field(op >> 12, 9);
            indexed_address(base, displacement, mode)
        }

        _ => return Err(Error::InvalidEncoding(op)),
    };

    let count = if pair { 2usize } else { 1usize };
    check_span(address, count * bytes)?;

    let registers = [reg(op, 0), reg(op, 10)];
    let mut data = [[0u8; 16]; 2];

    if !load {
        for i in 0..count {
            data[i] = state.v[registers[i]].to_le_bytes();
        }
    }

    // Preserve individual memory operations and their order.
    for (i, value) in data[..count].iter_mut().enumerate() {
        let current = address + (i * bytes) as u64;
        transfer(memory, current, load, &mut value[..bytes])?;
    }

    if load {
        // Zero-initialized staging clears unused upper vector bits.
        for i in 0..count {
            state.v[registers[i]] = u128::from_le_bytes(data[i]);
        }
    }

    Ok(writeback)
}

#[derive(Clone, Copy)]
enum Layout {
    Multiple,
    Lane(usize),
    Replicate,
}

struct Structure {
    repetitions: usize,
    fields: usize,
    element: usize,
    width: usize,
    layout: Layout,
}

fn decode_structure(op: u32) -> Option<Structure> {
    let single = op & (1 << 24) != 0;
    let writeback = op & (1 << 23) != 0;
    let load = op & (1 << 22) != 0;
    let rm = reg(op, 16);
    let q = ((op >> 30) & 1) as usize;
    let width = 8usize << q;
    let size = ((op >> 10) & 3) as usize;

    // Base-only structure encodings fix Rm to zero.
    if !writeback && rm != 0 {
        return None;
    }

    if !single {
        // Bit 21 is fixed for all multiple-structure forms.
        if op & (1 << 21) != 0 {
            return None;
        }

        let (repetitions, fields) = match (op >> 12) & 15 {
            0b0000 => (1, 4),
            0b0010 => (4, 1),
            0b0100 => (1, 3),
            0b0110 => (3, 1),
            0b0111 => (1, 1),
            0b1000 => (1, 2),
            0b1010 => (2, 1),
            _ => return None,
        };

        if q == 0 && size == 3 && fields != 1 {
            return None;
        }

        return Some(Structure {
            repetitions,
            fields,
            element: 1usize << size,
            width,
            layout: Layout::Multiple,
        });
    }

    // OpCodeSimdMemSs.
    let s = ((op >> 12) & 1) as usize;
    let fields = 1 + (((op >> 12) & 2) | ((op >> 21) & 1)) as usize;
    let encoded_index = (q << 3) | (s << 2) | size;

    let (scale, layout) = match (op >> 14) & 3 {
        0 => (0, Layout::Lane(encoded_index)),

        1 if size & 1 == 0 => (1, Layout::Lane(encoded_index >> 1)),

        2 if size == 0 => (2, Layout::Lane(encoded_index >> 2)),

        2 if size == 1 && s == 0 => (3, Layout::Lane(encoded_index >> 3)),

        3 if load && s == 0 => (size, Layout::Replicate),

        _ => return None,
    };

    let element = 1usize << scale;

    if let Layout::Lane(index) = layout
        && index >= 16 / element
    {
        return None;
    }

    Some(Structure {
        repetitions: 1,
        fields,
        element,
        width,
        layout,
    })
}

fn execute_structure<M: Memory>(
    op: u32,
    base: u64,
    x: &[u64; 31],
    state: &mut VecState,
    memory: &mut M,
) -> Result<Option<u64>, Error<M::Fault>> {
    let format = decode_structure(op).ok_or(Error::InvalidEncoding(op))?;

    let rt = reg(op, 0);
    let rm = reg(op, 16);
    let load = op & (1 << 22) != 0;
    let writeback = op & (1 << 23) != 0;

    let count = format.repetitions * format.fields;
    let steps = match format.layout {
        Layout::Multiple => format.width / format.element,
        Layout::Lane(_) | Layout::Replicate => 1,
    };

    // The decoder admits at most four registers and sixteen bytes each.
    let total = count * steps * format.element;
    check_span(base, total)?;

    // Capture Rm before any destination or base register changes.
    let next = if writeback {
        let delta = if rm == 31 {
            total as u64
        } else {
            read_zr(x, rm)
        };

        Some(base.wrapping_add(delta))
    } else {
        None
    };

    let mut data = [[0u8; 16]; 4];

    // Single-lane loads preserve every other vector bit. Full and
    // replicate loads start at zero, including unused upper halves.
    if !load || matches!(format.layout, Layout::Lane(_)) {
        for (i, value) in data[..count].iter_mut().enumerate() {
            *value = state.v[(rt + i) & 31].to_le_bytes();
        }
    }

    let mut offset = 0usize;

    // Match EmitSimdMemMs ordering: repetition, element, structure field.
    for rep in 0..format.repetitions {
        for elem in 0..steps {
            for field in 0..format.fields {
                // The table permits multiple repetitions only with
                // a single field. This is the source's rep + sElem.
                let value = &mut data[rep + field];
                let address = base + offset as u64;

                match format.layout {
                    Layout::Replicate => {
                        // The original emitter repeats the read at the
                        // same address for every destination lane.
                        for lane in value[..format.width].chunks_exact_mut(format.element) {
                            memory.read(address, lane).map_err(Error::Memory)?;
                        }
                    }

                    Layout::Multiple | Layout::Lane(_) => {
                        let index = match format.layout {
                            Layout::Lane(index) => index,
                            _ => elem,
                        };

                        let start = index * format.element;
                        let end = start + format.element;

                        transfer(memory, address, load, &mut value[start..end])?;
                    }
                }

                offset += format.element;
            }
        }
    }

    if load {
        for (i, value) in data[..count].iter().enumerate() {
            state.v[(rt + i) & 31] = u128::from_le_bytes(*value);
        }
    }

    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Trace digits: 1 = read, 2 = write, 3 = barrier.
    struct Ram {
        bytes: [u8; 128],
        trace: u64,
        reads: usize,
        writes: usize,
        reject_writes: bool,
    }

    impl Ram {
        fn new() -> Self {
            Self {
                bytes: [0; 128],
                trace: 0,
                reads: 0,
                writes: 0,
                reject_writes: false,
            }
        }

        fn range(&self, address: u64, bytes: usize) -> Result<std::ops::Range<usize>, u64> {
            let start = usize::try_from(address).map_err(|_| address)?;
            let end = start.checked_add(bytes).ok_or(address)?;

            if end > self.bytes.len() {
                return Err(address);
            }

            Ok(start..end)
        }
    }

    impl Memory for Ram {
        type Fault = u64;

        fn read(&mut self, address: u64, dst: &mut [u8]) -> Result<(), u64> {
            let range = self.range(address, dst.len())?;
            dst.copy_from_slice(&self.bytes[range]);
            self.trace = (self.trace << 4) | 1;
            self.reads += 1;
            Ok(())
        }

        fn write(&mut self, address: u64, src: &[u8]) -> Result<(), u64> {
            if self.reject_writes {
                return Err(address);
            }

            let range = self.range(address, src.len())?;
            self.bytes[range].copy_from_slice(src);
            self.trace = (self.trace << 4) | 2;
            self.writes += 1;
            Ok(())
        }

        fn barrier(&mut self) {
            self.trace = (self.trace << 4) | 3;
        }
    }

    struct Cpu {
        x: [u64; 31],
        sp: u64,
        state: VecState,
        ram: Ram,
    }

    impl Cpu {
        fn new() -> Self {
            Self {
                x: [0; 31],
                sp: 0,
                state: VecState::default(),
                ram: Ram::new(),
            }
        }

        fn step(&mut self, op: u32) -> Result<bool, Error<u64>> {
            execute(
                op,
                32,
                &mut self.x,
                &mut self.sp,
                &mut self.state,
                &mut self.ram,
            )
        }

        fn run(&mut self, op: u32) {
            assert_eq!(self.step(op), Ok(true), "opcode {op:08x}");
        }
    }

    #[test]
    fn exclusive_byte_alias_order_and_retry() {
        let mut c = Cpu::new();
        c.x[1] = 5;
        c.x[0] = u64::MAX;
        c.x[2] = 0x1234_56aa;
        c.ram.bytes[5] = 0x80;

        c.run(0x085f_fc20); // LDAXRB W0, [X1]
        assert_eq!(c.x[0], 0x80);
        assert!(c.state.has_exclusive());

        c.run(0x0802_fc22); // STLXRB W2, W2, [X1]
        assert_eq!(c.x[2], 0);
        assert_eq!(c.ram.bytes[5], 0xaa);
        assert_eq!(c.ram.trace, 0x31123);

        // The reservation still contains the original observed byte.
        c.x[2] = 0x33;
        c.run(0x0802_7c22);
        assert_eq!(c.x[2], 1);
        assert_eq!(c.ram.bytes[5], 0xaa);

        c.ram.bytes[5] = 0x80;
        c.x[2] = 0x34;
        c.run(0x0802_7c22);
        assert_eq!(c.x[2], 0);
        assert_eq!(c.ram.bytes[5], 0x34);
    }

    #[test]
    fn granule_and_zero_extended_observation() {
        let mut c = Cpu::new();
        c.ram.bytes[0] = 7;
        c.ram.bytes[60] = 7;
        c.ram.bytes[64] = 7;

        c.run(0x085f_7c20); // LDXRB W0, [X1]
        c.x[3] = 0x4433_2211;

        c.x[1] = 64;
        c.run(0x8802_7c23); // STXR W2, W3, [X1]
        assert_eq!(c.x[2], 1);
        assert_eq!(c.ram.reads, 1);

        // Same 64-byte granule and matching saved low four bytes.
        c.x[1] = 60;
        c.run(0x8802_7c23);
        assert_eq!(c.x[2], 0);
        assert_eq!(&c.ram.bytes[60..64], &[0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn clrex_and_scheduler_clear_skip_memory() {
        let mut c = Cpu::new();
        c.run(0x885f_7c20); // LDXR W0, [X1]
        c.run(0xd503_375f); // CLREX #7
        assert!(!c.state.has_exclusive());

        c.x[1] = 128;
        c.run(0x8802_7c23);
        assert_eq!(c.x[2], 1);
        assert_eq!(c.ram.reads, 1);
        assert_eq!(c.ram.writes, 0);

        c.x[1] = 0;
        c.run(0x885f_7c20);
        c.state.clear_exclusive();
        c.run(0x8802_7c23);
        assert_eq!(c.x[2], 1);
        assert_eq!(c.ram.reads, 2);
    }

    #[test]
    fn exclusive_pair_128_compares_both_halves() {
        let mut c = Cpu::new();
        c.sp = 16;
        c.ram.bytes[16] = 1;
        c.ram.bytes[31] = 0x80;

        c.run(0xc87f_8be0); // LDAXP X0, X2, [SP]
        assert_eq!(c.x[0], 1);
        assert_eq!(c.x[2], 0x8000_0000_0000_0000);
        assert_eq!(c.ram.reads, 1);

        c.x[0] = 2;
        c.x[2] = 3;
        c.ram.bytes[31] = 0;

        c.run(0xc823_8be0); // STLXP W3, X0, X2, [SP]
        assert_eq!(c.x[3], 1);
        assert_eq!(c.ram.writes, 0);
        assert_eq!(c.ram.bytes[16], 1);

        c.ram.bytes[31] = 0x80;
        c.run(0xc823_8be0);
        assert_eq!(c.x[3], 0);
        assert_eq!(c.ram.writes, 1);
        assert_eq!(&c.ram.bytes[16..24], &2u64.to_le_bytes());
        assert_eq!(&c.ram.bytes[24..32], &3u64.to_le_bytes());
        assert_eq!(c.ram.trace, 0x3113123);
    }

    #[test]
    fn exclusive_word_pair_and_status_base_alias() {
        let mut c = Cpu::new();
        c.x[1] = 8;
        c.ram.bytes[8..16].copy_from_slice(&[1, 2, 3, 0x80, 5, 6, 7, 0xff]);

        c.run(0x887f_0820); // LDXP W0, W2, [X1]
        assert_eq!(c.x[0], 0x8003_0201);
        assert_eq!(c.x[2], 0xff07_0605);

        c.x[0] = 0x0000_0010_0000_000b;
        c.x[2] = 0x20;
        c.run(0x8821_0820); // STXP W1, W0, W2, [X1]

        assert_eq!(c.x[1], 0);
        assert_eq!(&c.ram.bytes[8..16], &[11, 0, 0, 0, 32, 0, 0, 0]);
    }

    #[test]
    fn exclusive_word_pair_uses_only_the_two_low_halves() {
        let mut c = Cpu::new();
        c.x[1] = 8;
        c.run(0x887f_0820);
        c.x[0] = 0xffff_ffff_0102_0304;
        c.x[2] = 0xeeee_eeee_5566_7788;
        c.x[3] = 7;
        c.run(0x8823_0820); // STXP W3, W0, W2, [X1]
        assert_eq!(c.x[1], 8);
        assert_eq!(c.x[3], 0);
        assert_eq!(&c.ram.bytes[8..16], &0x5566_7788_0102_0304u64.to_le_bytes());
    }
    #[test]
    fn ordered_halfword_and_alignment() {
        let mut c = Cpu::new();
        c.x[1] = 2;
        c.x[3] = 0x1234_cafe;

        c.run(0x489f_fc23); // STLRH W3, [X1]
        c.run(0x48df_fc20); // LDARH W0, [X1]
        assert_eq!(c.x[0], 0xcafe);
        assert_eq!(&c.ram.bytes[2..4], &[0xfe, 0xca]);
        assert_eq!(c.ram.trace, 0x2331);
        assert!(!c.state.has_exclusive());

        c.run(0x4802_7c23); // STXRH without reservation
        assert_eq!(c.x[2], 1);

        c.x[1] = 3;
        assert_eq!(
            c.step(0x48df_fc20),
            Err(Error::Misaligned {
                address: 3,
                bytes: 2
            })
        );

        c.sp = 8;
        assert_eq!(
            c.step(0xc87f_8be0),
            Err(Error::Misaligned {
                address: 8,
                bytes: 16
            })
        );
    }

    #[test]
    fn exclusive_fault_preserves_observation_and_failure_status() {
        let mut c = Cpu::new();
        c.x[1] = 8;
        c.x[3] = 99;
        c.run(0xc85f_7c20); // LDXR X0, [X1]

        c.ram.reject_writes = true;
        assert_eq!(c.step(0xc802_7c23), Err(Error::Memory(8)));
        assert_eq!(c.x[2], 1);
        assert!(c.state.has_exclusive());
        assert_eq!(c.ram.writes, 0);

        c.ram.reject_writes = false;
        c.run(0xc802_7c23);
        assert_eq!(c.x[2], 0);
        assert_eq!(c.ram.bytes[8], 99);
    }

    #[test]
    fn literal_unsigned_q_and_signed_register_offset() {
        let mut c = Cpu::new();
        c.ram.bytes[24..28].copy_from_slice(&[0x11, 0x22, 0x33, 0xff]);
        c.state.v[31] = u128::MAX;

        c.run(0x1cff_ffdf); // LDR S31, PC - 8
        assert_eq!(c.state.v[31], 0xff33_2211);

        let pattern = *b"0123456789abcdef";
        c.state.v[31] = u128::from_le_bytes(pattern);
        c.sp = 16;

        c.run(0x3d80_07ff); // STR Q31, [SP, #16]
        assert_eq!(&c.ram.bytes[32..48], &pattern);
        assert_eq!(c.sp, 16);

        c.sp = 48;
        c.x[2] = 0x0000_0000_ffff_ffff;
        c.run(0x3ce2_dbe1); // LDR Q1, [SP, W2, SXTW #4]
        assert_eq!(c.state.v[1], u128::from_le_bytes(pattern));
        assert_eq!(c.sp, 48);
    }

    #[test]
    fn signed_immediate_and_writeback() {
        let mut c = Cpu::new();
        c.x[1] = 24;
        c.state.v[0] = 0x1122_3344_5566_7788;
        c.state.v[2] = u128::MAX;

        c.run(0xfc1f_8c20); // STR D0, [X1, #-8]!
        assert_eq!(c.x[1], 16);
        assert_eq!(&c.ram.bytes[16..20], &[0x88, 0x77, 0x66, 0x55]);

        c.run(0xfc40_8422); // LDR D2, [X1], #8
        assert_eq!(c.x[1], 24);
        assert_eq!(c.state.v[2], 0x1122_3344_5566_7788);

        c.run(0xbc5f_8023); // LDUR S3, [X1, #-8]
        assert_eq!(c.state.v[3], 0x5566_7788);
        assert_eq!(c.x[1], 24);
    }

    #[test]
    fn vector_pair_and_second_read_fault() {
        let mut c = Cpu::new();
        c.sp = 64;
        c.state.v[0] = 0x11;
        c.state.v[1] = 1u128 << 127;

        c.run(0xadbf_07e0); // STP Q0, Q1, [SP, #-32]!
        assert_eq!(c.sp, 32);
        assert_eq!(c.ram.bytes[32], 0x11);
        assert_eq!(c.ram.bytes[63], 0x80);

        c.run(0xacc1_0fe2); // LDP Q2, Q3, [SP], #32
        assert_eq!(c.sp, 64);
        assert_eq!(c.state.v[2], 0x11);
        assert_eq!(c.state.v[3], 1u128 << 127);

        c.sp = 112;
        let before = c.state.v;
        assert_eq!(c.step(0xacc1_0fe2), Err(Error::Memory(128)));
        assert_eq!(c.sp, 112);
        assert_eq!(c.state.v, before);
    }

    #[test]
    fn interleaved_structure_wrap_and_register_writeback() {
        let mut c = Cpu::new();
        for (i, byte) in c.ram.bytes[..16].iter_mut().enumerate() {
            *byte = i as u8;
        }

        c.state.v[31] = u128::MAX;
        c.state.v[0] = u128::MAX;

        c.run(0x0cdf_803f); // LD2 {V31.8B,V0.8B}, [X1], #16
        assert_eq!(c.x[1], 16);
        assert_eq!(c.state.v[31], 0x0e0c_0a08_0604_0200);
        assert_eq!(c.state.v[0], 0x0f0d_0b09_0705_0301);

        c.run(0x0c81_803f); // ST2 {V31.8B,V0.8B}, [X1], X1
        assert_eq!(c.x[1], 32);
        assert_eq!(&c.ram.bytes[..16], &c.ram.bytes[16..32]);

        c.x[1] = 0;
        c.run(0x0c40_a022); // LD1 {V2.8B,V3.8B}, [X1]
        assert_eq!(c.state.v[2], 0x0706_0504_0302_0100);
        assert_eq!(c.state.v[3], 0x0f0e_0d0c_0b0a_0908);
        assert_eq!(c.x[1], 0);
    }

    #[test]
    fn lane_preservation_and_replicate_read_order() {
        let mut c = Cpu::new();
        c.state.v[0] = u128::MAX;
        c.ram.bytes[..2].copy_from_slice(&[0x34, 0x12]);

        c.run(0x0ddf_5020); // LD1 {V0.H}[2], [X1], #2
        assert_eq!(c.state.v[0], 0xffff_ffff_ffff_ffff_ffff_1234_ffff_ffff);
        assert_eq!(c.x[1], 2);

        c.run(0x0d00_5020); // ST1 {V0.H}[2], [X1]
        assert_eq!(&c.ram.bytes[2..4], &[0x34, 0x12]);

        c.ram.trace = 0;
        c.state.v[2] = u128::MAX;
        c.run(0x0ddf_c422); // LD1R {V2.4H}, [X1], #2
        assert_eq!(c.state.v[2], 0x1234_1234_1234_1234);
        assert_eq!(c.ram.trace, 0x1111);
        assert_eq!(c.x[1], 4);
    }

    #[test]
    fn invalid_encodings_and_unrelated_instructions() {
        let mut c = Cpu::new();
        c.x[1] = 16;
        c.state.v[0] = 99;

        for op in [
            0xdc00_0000, // Reserved literal size.
            0xec40_0000, // Reserved SIMD pair size.
            0x7dc0_0000, // Single SIMD size above 128 bits.
            0x3c40_0800, // Unsupported immediate addressing mode.
            0x3c60_0800, // Invalid register extension.
            0x0c40_1000, // Reserved multiple-structure opcode.
            0x0c40_8c00, // Interleaved 1D form.
            0x0c41_7000, // Nonzero Rm without writeback.
            0x0c60_7000, // Reserved multiple-structure bit 21.
            0x0d40_4400, // Invalid halfword lane size.
            0x0d40_9400, // Invalid doubleword lane S bit.
            0x0d00_c000, // Replicate store.
            0x0d40_d000, // Replicate load with S set.
        ] {
            assert_eq!(c.step(op), Err(Error::InvalidEncoding(op)));
        }

        for op in [0x0820_0000, 0x0880_0000, 0xc8e0_0000] {
            assert_eq!(c.step(op), Err(Error::UnsupportedAtomic(op)));
        }

        for op in [0xd503_201f, 0xf940_0000, 0x9100_0400] {
            assert_eq!(c.step(op), Ok(false));
        }

        assert_eq!(c.ram.reads, 0);
        assert_eq!(c.ram.writes, 0);
        assert_eq!(c.x[1], 16);
        assert_eq!(c.state.v[0], 99);
    }

    #[test]
    fn overflowing_guest_span_and_failed_writeback() {
        let mut c = Cpu::new();
        c.x[1] = u64::MAX - 7;

        assert_eq!(
            c.step(0x3dc0_0020), // LDR Q0, [X1]
            Err(Error::AddressOverflow {
                address: u64::MAX - 7,
                bytes: 16,
            })
        );

        c.x[1] = 24;
        c.ram.reject_writes = true;
        assert_eq!(c.step(0xfc1f_8c20), Err(Error::Memory(16)));
        assert_eq!(c.x[1], 24);
        assert_eq!(c.ram.writes, 0);
    }
}
