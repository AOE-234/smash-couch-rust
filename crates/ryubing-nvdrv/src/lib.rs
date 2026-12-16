#![forbid(unsafe_code)]

//! One NvDrv per authenticated guest, with one session-wide GPU address space.
//! The parent decodes CMIF, supplies the same ownership domain on every call,
//! and serializes guest memory changes with validation, submission and scanout.

use ryubing_nvmap::{self as nv, Backing, Driver, GpfifoEntry, ioctl, submit_flags};
use std::{collections::BTreeMap, num::NonZeroU64};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum NvResult {
    Success = 0,
    NotImplemented = 1,
    NotSupported = 2,
    NotInitialized = 3,
    InvalidParameter = 4,
    Timeout = 5,
    InsufficientMemory = 6,
    ReadOnlyAttribute = 7,
    InvalidState = 8,
    InvalidAddress = 9,
    InvalidSize = 10,
    InvalidValue = 11,
    AlreadyAllocated = 13,
    Busy = 14,
    ResourceError = 15,
    CountMismatch = 16,
    SharedMemoryTooSmall = 0x1000,
    FileOperationFailed = 0x30003,
    DirectoryOperationFailed = 0x30004,
    NotAvailableInProduction = 0x30006,
    IoctlFailed = 0x3000f,
    AccessDenied = 0x30010,
    FileNotFound = 0x30013,
    ModuleNotPresent = 0xa000e,
}

use NvResult::*;

pub type Nv<T> = Result<T, NvResult>;

impl From<nv::Error> for NvResult {
    fn from(error: nv::Error) -> Self {
        match error {
            nv::Error::InvalidInput => InvalidValue,
            nv::Error::InvalidSize => InvalidSize,
            nv::Error::InvalidAddress => InvalidAddress,
            nv::Error::OutOfMemory => InsufficientMemory,
            nv::Error::Busy => Busy,
            nv::Error::NotSupported => NotSupported,
            nv::Error::NotImplemented => NotImplemented,
        }
    }
}

pub trait Host {
    /// Resolve and consume the two copied handles for this request, validate
    /// the transfer size and return the authenticated process ID.
    fn initialize(&mut self, transfer_size: u32) -> Nv<NonZeroU64>;

    /// Authorize the entire interval, including ownership, heap, flags and access.
    fn valid(&self, backing: Backing) -> bool;

    /// Closing a GPU descriptor discards its unfinished command packets.
    fn close_channel(&mut self) {}

    /// Complete one transfer synchronously. Validate all secondary accesses.
    /// Return an error for unsupported commands. Earlier transfers stay committed.
    fn submit(&mut self, driver: &Driver, entry: GpfifoEntry) -> Nv<()>;
}

/// Empty slices and zero capacities represent absent descriptors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Buffers<'a> {
    pub input: &'a [u8],
    pub output_capacity: usize,
    pub extra_input: &'a [u8], // Ioctl2
    pub extra_capacity: usize, // Ioctl3
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Reply {
    /// Open returns (i32 fd, u32 NvResult). Other methods return u32 NvResult.
    pub inline: Vec<u8>,
    pub output: Vec<u8>,
    /// Write only this prefix of Ioctl3's second output descriptor.
    pub extra: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum File {
    Map,
    AsGpu,
    Gpu { bound: Option<i32> },
    CtrlGpu,
    // Registry entries with no supported device methods in this subset.
    Ctrl,
    Vic,
    NvDec,
}

#[derive(Default)]
pub struct NvDrv {
    owner: Option<NonZeroU64>,
    last_fd: i32,
    files: BTreeMap<i32, File>,
    driver: Driver,
}

fn word(data: &[u8]) -> Nv<u32> {
    Ok(u32::from_le_bytes(
        data.try_into().map_err(|_| InvalidSize)?,
    ))
}

impl NvDrv {
    pub fn new() -> Self {
        Self::default()
    }

    /// The same memory tables used by ioctl and submission.
    /// The parent must revalidate backing when performing scanout.
    pub fn set_display_objects(
        &mut self,
        ids: &[u32],
        valid: impl FnMut(Backing) -> bool,
    ) -> Nv<()> {
        self.driver
            .set_display_objects(ids, valid)
            .map_err(NvResult::from)
    }
    pub fn driver(&self) -> &Driver {
        &self.driver
    }

    /// Pass the path in input for Open. Ioctl, Ioctl2 and Ioctl3 take
    /// the signed fd followed by the ioctl word in data, both little-endian.
    pub fn dispatch(
        &mut self,
        cmd: u32,
        data: &[u8],
        b: Buffers<'_>,
        host: &mut dyn Host,
    ) -> Reply {
        let mut reply = Reply::default();
        let mut fd = -1i32;
        let status = match cmd {
            3 if b == Buffers::default() => self.initialize(data, host),
            3 => Err(InvalidSize),
            0..=2 | 4 | 5 | 11 | 12 if self.owner.is_none() => Err(NotInitialized),
            0 if data.is_empty()
                && b.output_capacity == 0
                && b.extra_input.is_empty()
                && b.extra_capacity == 0 =>
            {
                self.open(b.input).map(|id| fd = id)
            }
            2 if b == Buffers::default() => word(data).and_then(|id| {
                let id = id as i32;
                if matches!(self.file(id)?, File::Gpu { .. }) {
                    host.close_channel();
                }
                self.files.remove(&id);
                Ok(())
            }),
            0 | 2 => Err(InvalidSize),
            1 | 11 | 12 => self.ioctl(cmd, data, b, &mut reply, host),
            _ => Err(NotImplemented),
        };

        let code = match status {
            Ok(()) => Success,
            Err(Success) => ResourceError,
            Err(code) => code,
        };

        if cmd == 0 {
            reply.inline.extend_from_slice(&fd.to_le_bytes());
        }
        reply.inline.extend_from_slice(&(code as u32).to_le_bytes());
        reply
    }

    fn initialize(&mut self, data: &[u8], host: &mut dyn Host) -> Nv<()> {
        // u32 per CMIF, also accepted with the zero padding read by ReadInt64.
        let size = match data {
            [a, b, c, d] | [a, b, c, d, 0, 0, 0, 0] => u32::from_le_bytes([*a, *b, *c, *d]),
            _ => return Err(InvalidSize),
        };
        let pid = host.initialize(size)?;
        if self.owner.is_some_and(|owner| owner != pid) {
            return Err(AccessDenied);
        }
        self.owner = Some(pid);
        Ok(())
    }

    fn open(&mut self, path: &[u8]) -> Nv<i32> {
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        if !path[..end].is_ascii() || path[end..].iter().any(|&c| c != 0) {
            return Err(InvalidParameter);
        }

        let file = match &path[..end] {
            b"/dev/nvmap" => File::Map,
            b"/dev/nvhost-as-gpu" => {
                if self.files.values().any(|f| *f == File::AsGpu) {
                    return Err(Busy);
                }
                File::AsGpu
            }
            b"/dev/nvhost-gpu" => {
                if self.files.values().any(|v| matches!(v, File::Gpu { .. })) {
                    return Err(Busy);
                }
                File::Gpu { bound: None }
            }
            b"/dev/nvhost-ctrl-gpu" => File::CtrlGpu,
            b"/dev/nvhost-ctrl" => File::Ctrl,
            b"/dev/nvhost-vic" => File::Vic,
            b"/dev/nvhost-nvdec" => File::NvDec,
            b"/dev/nvhost-dbg-gpu" | b"/dev/nvhost-prof-gpu" => {
                return Err(NotSupported);
            }
            _ => return Err(FileOperationFailed),
        };

        // Never recycle a descriptor into an old channel binding.
        if self.files.len() >= 128 {
            return Err(ResourceError);
        }
        let fd = self.last_fd.checked_add(1).ok_or(FileOperationFailed)?;
        self.files.insert(fd, file);
        self.last_fd = fd;
        Ok(fd)
    }

    fn file(&self, fd: i32) -> Nv<File> {
        if fd < 0 {
            return Err(InvalidParameter);
        }
        self.files.get(&fd).copied().ok_or(NotImplemented)
    }

    fn ioctl(
        &mut self,
        cmd: u32,
        data: &[u8],
        b: Buffers<'_>,
        reply: &mut Reply,
        host: &mut dyn Host,
    ) -> Nv<()> {
        if data.len() != 8
            || (cmd != 11 && !b.extra_input.is_empty())
            || (cmd != 12 && b.extra_capacity != 0)
        {
            return Err(InvalidSize);
        }

        let fd = word(&data[..4])? as i32;
        let raw = word(&data[4..])?;
        let size = ioctl::size(raw);
        let dir = ioctl::direction(raw);
        let read = dir & 1 != 0;
        let write = dir & 2 != 0;
        let n = b.input.len();

        // Bound the primary scratch buffer by the 14-bit ioctl size field.
        if n > 0x3fff
            || b.output_capacity > 0x3fff
            || (read && n < size)
            || (!read && n != 0)
            || (write && b.output_capacity < n.max(size))
            || (!write && b.output_capacity != 0)
        {
            return Err(InvalidSize);
        }

        let file = self.file(fd)?;

        // SubmitGpfifo may encode just its header or the whole inline array.
        let inline_fifo = cmd == 1 && matches!(file, File::Gpu { .. }) && raw == 0xc018_4808;
        if read && n != size && !inline_fifo {
            return Err(InvalidSize);
        }

        let mut args = if read {
            b.input.to_vec()
        } else {
            vec![0; size]
        };

        let result = match (cmd, file) {
            (1, File::Map) => self
                .driver
                .nvmap_ioctl(raw, &mut args, |r| host.valid(r))
                .map_err(NvResult::from),

            (1, File::AsGpu) if raw == ioctl::BIND_CHANNEL => {
                let channel = word(&args)? as i32;
                match self.file(channel)? {
                    File::Gpu { .. } => {
                        self.files.insert(channel, File::Gpu { bound: Some(fd) });
                        Ok(())
                    }
                    _ => Err(InvalidValue),
                }
            }

            (1, File::AsGpu) => self
                .driver
                .as_gpu_ioctl(raw, &mut args, |r| host.valid(r))
                .map_err(NvResult::from),

            (12, File::AsGpu) if b.extra_capacity != 0 => Err(InvalidSize),

            (12, File::AsGpu) => self
                .driver
                .as_gpu_ioctl3(raw, &mut args)
                .map_err(NvResult::from),

            (1 | 12, File::CtrlGpu) => {
                control(cmd, raw, &mut args, b.extra_capacity, &mut reply.extra)
            }

            (1 | 11, File::Gpu { bound }) => {
                self.channel(cmd, raw, bound, &mut args, b.extra_input, host)
            }

            (_, File::Ctrl | File::Vic | File::NvDec) => Err(NotSupported),
            _ => Err(NotImplemented),
        };

        // NvDrv copies writable arguments back even on device errors.
        if write && result != Err(NotImplemented) {
            args.resize(b.output_capacity, 0);
            reply.output = args;
        }
        result
    }

    fn channel(
        &self,
        cmd: u32,
        raw: u32,
        bound: Option<i32>,
        args: &mut [u8],
        extra: &[u8],
        host: &mut dyn Host,
    ) -> Nv<()> {
        match (cmd, raw as u16) {
            (1, 0x4808) => {
                if ioctl::direction(raw) != 3 {
                    return Err(InvalidValue);
                }
                let batch = nv::Submission::parse(args)?;

                // The original method copies its header by value. Changes
                // to that local fence and flags never reach the caller.
                self.transfer(bound, batch.flags, || batch.entries(), host)
            }

            // Switch KickoffPb ABI assumption. The GPU-specific override
            // is absent from the extract. Entries come from descriptor 1.
            (11, 0x481b) => {
                check(raw, 0xc018_481b)?;
                let count = word(&args[8..12])?;
                if count > i32::MAX as u32
                    || usize::try_from(count).ok().and_then(|n| n.checked_mul(8))
                        != Some(extra.len())
                {
                    return Err(InvalidSize);
                }

                let flags = word(&args[12..16])?;
                self.transfer(
                    bound,
                    flags,
                    || {
                        extra.as_chunks::<8>().0.iter().map(|bytes| {
                            let mut le = [0; 8];
                            le.copy_from_slice(bytes);
                            GpfifoEntry::from_le_bytes(le)
                        })
                    },
                    host,
                )?;

                // Synchronous completion has no allocated syncpoint.
                // Return NvFence.InvalidSyncPointId and a zero value.
                args[12..24].fill(0);
                args[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
                Ok(())
            }

            _ => Err(NotImplemented),
        }
    }

    fn transfer<I: ExactSizeIterator<Item = GpfifoEntry>>(
        &self,
        bound: Option<i32>,
        flags: u32,
        entries: impl Fn() -> I,
        host: &mut dyn Host,
    ) -> Nv<()> {
        use submit_flags::*;

        if flags & !KNOWN != 0 || (flags & FENCE_WAIT != 0 && flags & INCREMENT_WITH_VALUE != 0) {
            return Err(InvalidValue);
        }

        // Only ordinary packed entry submission is supported.
        if flags & !HW_FORMAT != 0 {
            return Err(NotSupported);
        }
        if entries().len() == 0 || entries().len() > 1024 {
            return Err(InvalidSize);
        }
        if bound.and_then(|id| self.files.get(&id)) != Some(&File::AsGpu) {
            return Err(InvalidState);
        }

        // The descriptor supplies entry bytes directly. Header.Address is
        // opaque. No guest address is ever converted into a host pointer.
        let validate = |host: &dyn Host, entry: GpfifoEntry| -> Nv<()> {
            if entry.level() || entry.sync() {
                return Err(NotSupported);
            }
            entry.translate(&self.driver, |range| host.valid(range))?;
            Ok(())
        };

        // Reject malformed batches before the first transfer.
        let mut words_left = 1_048_576usize;
        for entry in entries() {
            words_left = words_left
                .checked_sub(entry.words() as usize)
                .ok_or(InvalidSize)?;
            validate(host, entry)?;
        }

        // Earlier callbacks may change the guest backing policy.
        for entry in entries() {
            validate(host, entry)?;
            host.submit(&self.driver, entry)?;
        }
        Ok(())
    }
}

fn check(raw: u32, expected: u32) -> Nv<()> {
    if ioctl::size(raw) != ioctl::size(expected) {
        Err(InvalidSize)
    } else if raw != expected {
        Err(InvalidValue)
    } else {
        Ok(())
    }
}

// GpuCharacteristics as LE words, including the high halves of all longs.
const CHARACTERISTICS: [u32; 40] = [
    0x120,
    0xb,
    0xa1,
    1,
    0x40000,
    0,
    0,
    0,
    2,
    0x20,
    0x20000,
    0x20000,
    0x1b,
    0x30000,
    1,
    0x503,
    0x503,
    0x80,
    0x28,
    0,
    0x55,
    0,
    0x902d,
    0xb197,
    0xb1c0,
    0xb06f,
    0xa140,
    0xb0b5,
    1,
    0,
    2,
    1,
    0,
    1,
    0x21d70,
    0,
    0x3032_6d67,
    0x62,
    0,
    0,
];

fn words(out: &mut [u8], values: &[u32]) {
    for (slot, value) in out.as_chunks_mut::<4>().0.iter_mut().zip(values) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

fn control(cmd: u32, raw: u32, a: &mut [u8], cap: usize, extra: &mut Vec<u8>) -> Nv<()> {
    match raw as u16 {
        0x4701 if cmd == 1 => {
            check(raw, 0x8004_4701)?;
            words(a, &[1]);
        }

        0x4702 if cmd == 1 => {
            check(raw, 0x8028_4702)?;
            words(a, &[32, 32, 0x400, 0x800, 32, 32, 0xc0, 32, 64, 16]);
        }

        0x4705 => {
            check(raw, 0xc0b0_4705)?;
            if cmd == 12 && cap < 0xa0 {
                return Err(InvalidSize);
            }

            // BufferAddress is preserved. The characteristics are embedded
            // in the fixed argument and copied to Ioctl3's second output.
            a[..8].copy_from_slice(&0xa0u64.to_le_bytes());
            words(&mut a[16..], &CHARACTERISTICS);
            if cmd == 12 {
                extra.extend_from_slice(&a[16..]);
            }
        }

        0x4706 => {
            check(raw, 0xc018_4706)?;
            let size = word(&a[..4])?;
            if size == 0 {
                return Ok(());
            }
            if size != 4 || (cmd == 12 && cap < 4) {
                return Err(InvalidSize);
            }

            a[16..20].copy_from_slice(&3u32.to_le_bytes());
            if cmd == 12 {
                extra.extend_from_slice(&a[16..20]);
            }
        }

        _ => return Err(NotImplemented),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|n| n.to_le_bytes()).collect()
    }

    #[derive(Default)]
    struct Memory {
        pid: u64,
        seen: Vec<(u64, u32)>,
        fail_at: Option<u64>,
        revoked: bool,
        resets: u32,
    }

    impl Host for Memory {
        fn initialize(&mut self, size: u32) -> Nv<NonZeroU64> {
            if size != 0x1000 {
                return Err(SharedMemoryTooSmall);
            }
            NonZeroU64::new(self.pid).ok_or(AccessDenied)
        }

        fn valid(&self, b: Backing) -> bool {
            !self.revoked
                && b.heap_mask == 0
                && b.flags == 0
                && b.address >= 0x8000
                && b.address
                    .checked_add(b.size)
                    .is_some_and(|end| end <= 0xa000)
        }

        fn close_channel(&mut self) {
            self.resets += 1;
        }
        fn submit(&mut self, driver: &Driver, entry: GpfifoEntry) -> Nv<()> {
            let addr = entry.translate(driver, |r| self.valid(r))?.cpu_address;
            if self.fail_at == Some(addr) {
                return Err(ResourceError);
            }
            self.seen.push((addr, entry.words()));
            Ok(())
        }
    }

    #[derive(Default)]
    struct Guest {
        dev: NvDrv,
        mem: Memory,
    }

    fn success(r: Reply) -> Vec<u8> {
        assert_eq!(r.inline, [0; 4]);
        r.output
    }

    impl Guest {
        fn send(&mut self, cmd: u32, data: &[u32], b: Buffers<'_>) -> Reply {
            self.dev.dispatch(cmd, &le(data), b, &mut self.mem)
        }

        fn init() -> Self {
            let mut g = Self::default();
            g.mem.pid = 7;
            success(g.send(3, &[0x1000], Buffers::default()));
            g
        }

        fn open(&mut self, name: &[u8]) -> u32 {
            let r = self.send(
                0,
                &[],
                Buffers {
                    input: name,
                    ..Default::default()
                },
            );
            assert_eq!(&r.inline[4..], &[0; 4]);
            word(&r.inline[..4]).unwrap()
        }

        fn io(&mut self, fd: u32, raw: u32, args: &[u32]) -> Reply {
            let input = le(args);
            self.send(
                1,
                &[fd, raw],
                Buffers {
                    input: &input,
                    output_capacity: if raw >> 31 == 1 { input.len() } else { 0 },
                    ..Default::default()
                },
            )
        }

        fn mapped() -> (Self, u32, u32, u32) {
            let mut g = Self::init();
            let m = g.open(b"/dev/nvmap\0");
            let a = g.open(b"/dev/nvhost-as-gpu");
            let c = g.open(b"/dev/nvhost-gpu");

            assert_eq!(
                success(g.io(m, ioctl::CREATE, &[0x1800, 0])),
                le(&[0x1800, 4])
            );

            let mut alloc = [4, 0, 1, 0, 0, 0, 0x8000, 0];
            assert_eq!(g.io(m, ioctl::ALLOC, &alloc).inline, le(&[9]));
            assert_eq!(g.dev.driver().object(4).unwrap().address, None);

            alloc[2] = 0;
            let allocated = success(g.io(m, ioctl::ALLOC, &alloc));
            assert_eq!(&allocated[12..16], &0x1000u32.to_le_bytes());

            // The second CPU page at 0x9000 maps to GPU VA 0x100000000.
            let map = [0, 0, 4, 0, 0x1000, 0, 0x1000, 0, 0, 0];
            let va = success(g.io(a, ioctl::MAP_BUFFER_EX, &map));
            assert_eq!(&va[32..], &0x1_0000_0000u64.to_le_bytes());
            (g, m, a, c)
        }
    }

    #[test]
    fn a_channel_is_exclusive_and_reopening_starts_fresh() {
        let mut g = Guest::init();
        let path = b"/dev/nvhost-gpu";
        let first = g.open(path);
        let busy = g.send(
            0,
            &[],
            Buffers {
                input: path,
                ..Default::default()
            },
        );
        assert_eq!(word(&busy.inline[4..]).unwrap(), Busy as u32);
        assert_eq!(g.mem.resets, 0);
        success(g.send(2, &[first], Buffers::default()));
        assert_eq!(g.mem.resets, 1);
        assert_ne!(g.open(path), first);
    }
    #[test]
    fn lifecycle_and_shapes() {
        let mut g = Guest::default();
        let none = Buffers::default();

        assert_eq!(g.send(0, &[], none).inline, le(&[u32::MAX, 3]));
        assert_eq!(g.send(3, &[1], none).inline, le(&[0x1000]));
        assert_eq!(g.send(3, &[0x1000, 1], none).inline, le(&[10]));

        g.mem.pid = 7;
        success(g.send(3, &[0x1000, 0], none));
        g.mem.pid = 8;
        assert_eq!(g.send(3, &[0x1000], none).inline, le(&[0x30010]));
        g.mem.pid = 7;

        let bad = Buffers {
            input: b"/dev/nvmap\0x",
            ..none
        };
        assert_eq!(g.send(0, &[], bad).inline, le(&[u32::MAX, 4]));

        let unknown = Buffers {
            input: b"/unknown",
            ..none
        };
        assert_eq!(g.send(0, &[], unknown).inline, le(&[u32::MAX, 0x30003]));

        let m = g.open(b"/dev/nvmap");
        assert_eq!(g.send(1, &[m], none).inline, le(&[10]));
        let create = [m, 0xc008_0101];

        for cap in [7, usize::MAX] {
            let input = le(&[1, 0]);
            let b = Buffers {
                input: &input,
                output_capacity: cap,
                ..none
            };
            assert_eq!(g.send(1, &create, b).inline, le(&[10]));
        }

        assert_eq!(g.io(m, 0x4008_0101, &[1, 0]).inline, le(&[11]));
        assert_eq!(g.io(m, 0xc008_0102, &[1, 0]).inline, le(&[2]));
        assert_eq!(g.io(m, 0xc008_4105, &[1, 0]).inline, le(&[1]));
        assert_eq!(g.io(m, ioctl::CREATE, &[0, 0]).inline, le(&[11]));

        // No failed request consumed a handle.
        assert_eq!(success(g.io(m, ioctl::CREATE, &[1, 0])), le(&[1, 4]));

        assert_eq!(g.send(2, &[u32::MAX], none).inline, le(&[4]));
        success(g.send(2, &[m], none));
        assert_eq!(g.send(2, &[m], none).inline, le(&[1]));
        assert_ne!(g.open(b"/dev/nvmap"), m);
    }

    #[test]
    fn channel_and_scanout_use_same_driver() {
        let (mut g, m, a, c) = Guest::mapped();

        // Packed high words contain address bit 32 and word count << 10.
        let batch = [0, 0, 2, 4, 0, 0, 0x20, 0x801, 0x40, 0x401];
        assert_eq!(g.io(c, 0xc028_4808, &batch).inline, le(&[8]));
        assert_eq!(g.io(a, ioctl::BIND_CHANNEL, &[m]).inline, le(&[11]));
        success(g.io(a, ioctl::BIND_CHANNEL, &[c]));

        let out = success(g.io(c, 0xc028_4808, &batch));
        assert_eq!(out, le(&batch));
        assert_eq!(g.mem.seen, [(0x9020, 2), (0x9040, 1)]);

        let t = g
            .dev
            .driver()
            .translate(0x1_0000_0040, 4, |r| g.mem.valid(r))
            .unwrap();
        assert_eq!(
            (t.handle, t.cpu_address, t.object_offset),
            (4, 0x9040, 0x1040)
        );

        let free = [4, 0, 0, 0, 0, 0];
        assert_eq!(g.io(m, ioctl::FREE, &free).inline, le(&[14]));

        success(g.io(a, ioctl::UNMAP_BUFFER, &[0, 1]));
        assert_eq!(
            success(g.io(m, ioctl::FREE, &free)),
            le(&[4, 0, 0x8000, 0, 0x2000, 0])
        );

        success(g.send(2, &[a], Buffers::default()));
        assert_eq!(g.io(c, 0xc018_4808, &batch).inline, le(&[8]));
    }

    #[test]
    fn preflight_and_separate_entries() {
        let (mut g, _, a, c) = Guest::mapped();
        success(g.io(a, ioctl::BIND_CHANNEL, &[c]));

        // The second fetch crosses the end of its mapping by four bytes.
        let mut batch = [0, 0, 2, 0, 0, 0, 0x20, 0x801, 0xffc, 0x801];
        assert_eq!(g.io(c, 0xc018_4808, &batch).inline, le(&[9]));

        batch[8] = 0x40;
        for (high, flags, code) in [
            (0x501, 0, 2),       // Privileged.
            (0x601, 0, 2),       // Level.
            (0x401, 2, 2),       // Fence increment.
            (0x401, 0x101, 11),  // Wait plus increment with value.
            (0x401, 8, 11),      // Unknown flag.
            (0x8000_0401, 0, 2), // Sync.
        ] {
            batch[9] = high;
            batch[3] = flags;
            assert_eq!(g.io(c, 0xc028_4808, &batch).inline, le(&[code]));
        }

        let negative = [0, 0, u32::MAX, 0, 0, 0];
        assert_eq!(g.io(c, 0xc018_4808, &negative).inline, le(&[10]));
        assert!(g.mem.seen.is_empty());

        let header = le(&[0, 0, 3, 0, 0, 0]);
        let entries = le(&[0x20, 0x801, 0x40, 0x401, 0x60, 0x401]);
        let mut b = Buffers {
            input: &header,
            extra_input: &entries[..16],
            output_capacity: 24,
            extra_capacity: 0,
        };
        let request = [c, 0xc018_481b];

        assert_eq!(g.send(11, &request, b).inline, le(&[10]));
        b.extra_input = &entries;
        assert_eq!(g.send(11, &[c, 0xc018_4808], b).inline, le(&[1]));

        g.mem.revoked = true;
        assert_eq!(g.send(11, &request, b).inline, le(&[9]));
        assert!(g.mem.seen.is_empty());

        g.mem.revoked = false;
        g.mem.fail_at = Some(0x9040);
        assert_eq!(g.send(11, &request, b).inline, le(&[15]));
        assert_eq!(g.mem.seen, [(0x9020, 2)]);

        g.mem.fail_at = None;
        assert_eq!(
            success(g.send(11, &request, b)),
            le(&[0, 0, 3, 0, u32::MAX, 0])
        );
        assert_eq!(&g.mem.seen[1..], &[(0x9020, 2), (0x9040, 1), (0x9060, 1)]);
    }

    #[test]
    fn ioctl3_regions_and_characteristics() {
        let mut g = Guest::init();
        let a = g.open(b"/dev/nvhost-as-gpu");

        let mut regions = [0; 64];
        regions[8] = 48;
        let b = Buffers {
            input: &regions,
            output_capacity: 64,
            ..Default::default()
        };
        let va = success(g.send(12, &[a, 0xc040_4108], b));
        assert_eq!(
            &va[16..],
            &le(&[0, 1, 4096, 0, 0x300000, 0, 0, 4, 65536, 0, 0x1c0000, 0,])[..]
        );

        let ctrl = g.open(b"/dev/nvhost-ctrl-gpu");
        let req = [ctrl, 0xc0b0_4705];
        let mut b = Buffers {
            input: &[0; 176],
            output_capacity: 176,
            extra_capacity: 159,
            ..Default::default()
        };
        assert_eq!(g.send(12, &req, b).inline, le(&[10]));

        b.extra_capacity = 160;
        let r = g.send(12, &req, b);
        assert_eq!(r.inline, [0; 4]);
        assert_eq!(&r.output[..8], &160u64.to_le_bytes());
        assert_eq!(r.extra.as_slice(), &r.output[16..]);
        assert_eq!(&r.extra[..4], &0x120u32.to_le_bytes());
        assert_eq!(&r.extra[0x64..0x68], &0xb06fu32.to_le_bytes());
        assert_eq!(&r.extra[0x90..0x98], b"gm20b\0\0\0");
        assert_eq!(success(g.io(ctrl, req[1], &[0; 44])), r.output);

        let mask = le(&[4, 0, 0, 0, 0, 0]);
        let b = Buffers {
            input: &mask,
            output_capacity: 24,
            extra_capacity: 4,
            ..Default::default()
        };
        let r = g.send(12, &[ctrl, 0xc018_4706], b);
        assert_eq!(r.inline, [0; 4]);
        assert_eq!(r.extra, le(&[3]));
        assert_eq!(&r.output[16..20], &3u32.to_le_bytes());

        let z = Buffers {
            output_capacity: 4,
            ..Default::default()
        };
        assert_eq!(success(g.send(1, &[ctrl, 0x8004_4701], z)), le(&[1]));
    }
}
