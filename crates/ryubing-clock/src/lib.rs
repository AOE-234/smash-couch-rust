#![forbid(unsafe_code)]
// SPDX-License-Identifier: MIT
// Copyright (c) Ryujinx Team and Contributors

//! Deterministic, read-only time:u services.
//!
//! The caller supplies a Unix epoch at guest counter zero, the clock source
//! identifier in guest byte order, and absolute guest counter readings.
//! All integer IPC fields are little-endian. No host clock is consulted.

const TICKS_PER_SECOND: i64 = 19_200_000;
const NS_PER_SECOND: i64 = 1_000_000_000;
const PAGE_SIZE: usize = 0x1000;
const POINT_SIZE: usize = 0x18;
const CONTEXT_SIZE: usize = 0x20;

const AUTOMATIC_CORRECTION: bool = false;
const RTC_RESET_DETECTED: bool = false;

const fn time_error(description: u32) -> u32 {
    (description << 9) | 116
}

const SUCCESS: u32 = 0;
const PERMISSION_DENIED: u32 = time_error(1);
const TIME_MISMATCH: u32 = time_error(102);
const UNINITIALIZED_CLOCK: u32 = time_error(103);
const OVERFLOW: u32 = time_error(201);
const OUT_OF_RANGE: u32 = time_error(902);
const NOT_IMPLEMENTED: u32 = time_error(990);
const NETWORK_TIME_NOT_AVAILABLE: u32 = time_error(1000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Root,
    User,
    Network,
    Steady,
    TimeZone,
    Local,
    EphemeralNetwork,
}

#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Reply {
    pub code: u32,
    pub data: Vec<u8>,
    pub child: Option<Service>,
    pub shared_memory: bool,
}

impl Reply {
    fn status(code: u32) -> Self {
        Self {
            code,
            data: Vec::new(),
            child: None,
            shared_memory: false,
        }
    }

    fn bytes<const N: usize>(data: [u8; N]) -> Self {
        Self {
            data: data.to_vec(),
            ..Self::status(SUCCESS)
        }
    }
}

enum Operation {
    Open(Service),
    CopyPage,
    Current,
    GetContext,
    GetOffset,
    GetRtcReset,
    GetSetupResult,
    GetCorrection,
    SetCorrection,
    Reject(u32),
}

/// Keep request sizes and dispatch operations in a single command table.
fn command(service: Service, cmd: u32) -> Option<(usize, Operation)> {
    use Operation::*;
    use Service::*;

    Some(match (service, cmd) {
        // IStaticServiceForGlue
        (Root, 0) => (0, Open(User)),
        (Root, 1) => (0, Open(Network)),
        (Root, 2) => (0, Open(Steady)),
        (Root, 3) => (0, Open(TimeZone)),
        (Root, 4) => (0, Open(Local)),
        (Root, 5) => (0, Open(EphemeralNetwork)),
        (Root, 20) => (0, CopyPage),
        (Root, 50) => (8, Reject(PERMISSION_DENIED)),
        (Root, 51) => (0, Reject(NOT_IMPLEMENTED)),
        (Root, 100) => (0, GetCorrection),
        (Root, 101) => (1, SetCorrection),
        (Root, 102) => (0, Reject(NOT_IMPLEMENTED)),
        (Root, 200) => (0, Reject(NETWORK_TIME_NOT_AVAILABLE)),
        (Root, 201) => (0, Reject(NOT_IMPLEMENTED)),
        (Root, 300) => (CONTEXT_SIZE, Reject(NOT_IMPLEMENTED)),

        // ISteadyClock
        (Steady, 0) => (0, Current),
        (Steady, 2 | 200) => (0, GetOffset),
        (Steady, 3 | 201) => (8, Reject(PERMISSION_DENIED)),
        (Steady, 100) => (0, Reject(NOT_IMPLEMENTED)),
        (Steady, 101) => (0, GetRtcReset),
        (Steady, 102) => (0, GetSetupResult),

        // ISystemClock
        (User | Local, 0) => (0, Current),
        (User | Local, 2) => (0, GetContext),
        (Network | EphemeralNetwork, 0 | 2) => (0, Reject(UNINITIALIZED_CLOCK)),
        (User | Local | Network | EphemeralNetwork, 1) => (8, Reject(PERMISSION_DENIED)),
        (User | Local | Network | EphemeralNetwork, 3) => (CONTEXT_SIZE, Reject(PERMISSION_DENIED)),
        (User | Local | Network | EphemeralNetwork, 4) => (0, Reject(NOT_IMPLEMENTED)),

        // Snapshot commands require guest buffer descriptors. The supplied
        // extract also lacks the time-zone command implementations.
        (Root, 400 | 401 | 500 | 501) | (TimeZone, _) => return None,
        _ => return None,
    })
}

/// Exact inline request size, excluding CMIF headers and transport padding.
///
/// Recognized denied commands retain their declared input sizes.
/// `None` means the command cannot be decoded by this inline-only layer.
pub fn inline_size(service: Service, cmd: u32) -> Option<usize> {
    command(service, cmd).map(|(size, _)| size)
}

#[derive(Clone, Copy)]
struct SteadyTimePoint {
    seconds: i64,
    source_id: [u8; 16],
}

impl SteadyTimePoint {
    fn encode(self) -> [u8; POINT_SIZE] {
        let mut bytes = [0u8; POINT_SIZE];
        bytes[..8].copy_from_slice(&self.seconds.to_le_bytes());
        bytes[8..].copy_from_slice(&self.source_id);
        bytes
    }
}

#[derive(Clone, Copy)]
struct SystemClockContext {
    offset: i64,
    steady: SteadyTimePoint,
}

impl SystemClockContext {
    fn encode(self) -> [u8; CONTEXT_SIZE] {
        let mut bytes = [0u8; CONTEXT_SIZE];
        bytes[..8].copy_from_slice(&self.offset.to_le_bytes());
        bytes[8..].copy_from_slice(&self.steady.encode());
        bytes
    }

    fn time_at(self, now: SteadyTimePoint) -> Result<i64, u32> {
        if self.steady.source_id != now.source_id {
            return Err(TIME_MISMATCH);
        }

        self.offset.checked_add(now.seconds).ok_or(OVERFLOW)
    }
}

/// First publication into a zero-filled TimeSharedMemory record.
///
/// The initial generation is zero. Publishing generation one selects
/// the second object slot. All region boundaries and padding are fixed
/// internally and never supplied by the guest.
fn publish_initial(region: &mut [u8], padding: usize, value: &[u8]) {
    let start = 4 + padding + value.len();
    region[start..start + value.len()].copy_from_slice(value);
    region[..4].copy_from_slice(&1u32.to_le_bytes());
}

pub struct State {
    source_id: [u8; 16],
    local: SystemClockContext,
    cached_raw_ns: i64,
    page: [u8; PAGE_SIZE],
}

impl State {
    /// Initialize local and user time at guest counter zero.
    ///
    /// The steady setup value, test offset, and internal offset start at
    /// zero. The signed Unix epoch belongs to the local clock context.
    pub fn new(unix_seconds: i64, source_id: [u8; 16]) -> Self {
        let origin = SteadyTimePoint {
            seconds: 0,
            source_id,
        };

        let local = SystemClockContext {
            offset: unix_seconds,
            steady: origin,
        };

        let mut page = [0u8; PAGE_SIZE];

        // ContinuousAdjustmentTimePoint, packed size 0x38.
        // ClockOffset is the tick-derived nanosecond count at setup.
        // DivisorLog2 and the embedded context offset are zero.
        let adjustment_context = SystemClockContext {
            offset: 0,
            steady: origin,
        };

        let mut adjustment = [0u8; 0x38];
        adjustment[0x08..0x10].copy_from_slice(&1i64.to_le_bytes());
        adjustment[0x18..].copy_from_slice(&adjustment_context.encode());
        publish_initial(&mut page[0xd0..0x148], 4, &adjustment);

        // SteadyClockContext contains a u64 nanosecond offset followed
        // by the 16-byte clock source ID. Raw time minus ticks is zero
        // at this deterministic setup point.
        let mut steady = [0u8; 0x18];
        steady[0x08..].copy_from_slice(&source_id);
        publish_initial(&mut page[0x00..0x38], 4, &steady);

        publish_initial(&mut page[0x38..0x80], 4, &local.encode());

        // Network context at 0x80..0xc8 remains unpublished.
        // Automatic correction uses one-byte slots without padding.
        publish_initial(&mut page[0xc8..0xd0], 0, &[u8::from(AUTOMATIC_CORRECTION)]);

        Self {
            source_id,
            local,
            cached_raw_ns: 0,
            page,
        }
    }

    /// Immutable shared-memory image for the parent's read-only mapping.
    ///
    /// The page contains setup contexts. Ordinary clock reads do not
    /// republish them or increment their generations.
    pub fn shared_memory(&self) -> &[u8] {
        &self.page
    }

    fn current(&mut self, service: Service, counter: u64) -> Result<Reply, u32> {
        // TimeSpanType.FromTicks performs whole-second division FIRST.
        // Preserve that truncation and reject unrepresentable spans.
        let ticks = i64::try_from(counter).map_err(|_| OVERFLOW)?;
        let elapsed_ns = (ticks / TICKS_PER_SECOND)
            .checked_mul(NS_PER_SECOND)
            .ok_or(OVERFLOW)?;

        // StandardSteadyClockCore.GetCurrentRawTimePoint clamps a
        // backwards counter reading to the cached raw time.
        let raw_ns = self.cached_raw_ns.max(elapsed_ns);

        let now = SteadyTimePoint {
            seconds: raw_ns / NS_PER_SECOND,
            source_id: self.source_id,
        };

        let reply = match service {
            Service::Steady => Reply::bytes(now.encode()),
            Service::Local | Service::User => {
                let posix = self.local.time_at(now)?;
                Reply::bytes(posix.to_le_bytes())
            }
            _ => return Err(NOT_IMPLEMENTED),
        };

        // A rejected request must not advance the cached time.
        self.cached_raw_ns = raw_ns;
        Ok(reply)
    }

    /// Dispatch one decoded CMIF command.
    ///
    /// `data` must contain exactly the inline request bytes.
    /// `counter` is the absolute guest tick count since initialization.
    pub fn dispatch(&mut self, service: Service, cmd: u32, data: &[u8], counter: u64) -> Reply {
        use Operation::*;

        let Some((size, operation)) = command(service, cmd) else {
            return Reply::status(NOT_IMPLEMENTED);
        };

        if data.len() != size {
            return Reply::status(OUT_OF_RANGE);
        }

        match operation {
            Open(child) => Reply {
                child: Some(child),
                ..Reply::status(SUCCESS)
            },
            CopyPage => Reply {
                shared_memory: true,
                ..Reply::status(SUCCESS)
            },
            Current => self.current(service, counter).unwrap_or_else(Reply::status),
            GetContext => Reply::bytes(self.local.encode()),
            GetOffset => Reply::bytes(0i64.to_le_bytes()),
            GetRtcReset => Reply::bytes([u8::from(RTC_RESET_DETECTED)]),
            GetSetupResult => Reply::bytes(SUCCESS.to_le_bytes()),
            GetCorrection => Reply::bytes([u8::from(AUTOMATIC_CORRECTION)]),
            SetCorrection => match data {
                [0] | [1] => Reply::status(PERMISSION_DENIED),
                _ => Reply::status(OUT_OF_RANGE),
            },
            Reject(code) => Reply::status(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Service::*;
    use super::*;

    const ID: [u8; 16] = *b"0123456789abcdef";

    fn read(state: &mut State, service: Service, cmd: u32, counter: u64) -> Vec<u8> {
        let reply = state.dispatch(service, cmd, &[], counter);
        assert_eq!(reply.code, 0);
        assert_eq!(reply.child, None);
        assert!(!reply.shared_memory);
        reply.data
    }

    fn rejected(reply: Reply, expected: u32) {
        assert_eq!(reply.code, expected);
        assert!(reply.data.is_empty());
        assert_eq!(reply.child, None);
        assert!(!reply.shared_memory);
    }

    #[test]
    fn root_objects_and_copy_handle() {
        let mut state = State::new(123, ID);

        for (cmd, child) in [
            (0, User),
            (1, Network),
            (2, Steady),
            (3, TimeZone),
            (4, Local),
            (5, EphemeralNetwork),
        ] {
            assert_eq!(inline_size(Root, cmd), Some(0));
            assert_eq!(
                state.dispatch(Root, cmd, &[], 0),
                Reply {
                    code: 0,
                    data: Vec::new(),
                    child: Some(child),
                    shared_memory: false,
                }
            );
        }

        assert_eq!(
            state.dispatch(Root, 20, &[], 0),
            Reply {
                code: 0,
                data: Vec::new(),
                child: None,
                shared_memory: true,
            }
        );
    }

    #[test]
    fn signed_epoch_whole_seconds_and_cached_steady_time() {
        let mut state = State::new(-2, ID);

        let mut context = [0u8; 32];
        context[..8].copy_from_slice(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        context[16..].copy_from_slice(&ID);

        assert_eq!(read(&mut state, Local, 2, 0), context);
        assert_eq!(read(&mut state, User, 2, 0), context);

        assert_eq!(read(&mut state, User, 0, 19_199_999), (-2i64).to_le_bytes());
        assert_eq!(read(&mut state, Local, 0, 19_200_000), [0xff; 8]);

        // 57,599,999 ticks is one tick short of three seconds.
        let mut point = [0u8; 24];
        point[0] = 2;
        point[8..].copy_from_slice(&ID);
        assert_eq!(read(&mut state, Steady, 0, 57_599_999), point);

        // The cached steady time remains two seconds after rollback.
        assert_eq!(read(&mut state, Steady, 0, 0), point);
        assert_eq!(read(&mut state, User, 0, 0), [0; 8]);
        assert_eq!(read(&mut state, Local, 0, 57_600_000), 1i64.to_le_bytes());

        // The setup context remains unchanged as time advances.
        assert_eq!(read(&mut state, User, 2, u64::MAX), context);
    }

    #[test]
    fn shared_page_matches_first_publication_byte_for_byte() {
        let mut state = State::new(0x0102_0304_0506_0708, ID);
        let mut expected = [0u8; 0x1000];

        for index in [0x00, 0x38, 0xc8, 0xd0] {
            expected[index] = 1;
        }

        // Steady slot 1 starts at 0x20.
        expected[0x28..0x38].copy_from_slice(&ID);

        // Local slot 1 starts at 0x60.
        expected[0x60..0x68].copy_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
        expected[0x70..0x80].copy_from_slice(&ID);

        // Continuous adjustment slot 1 starts at 0x110.
        expected[0x118] = 1;
        expected[0x138..0x148].copy_from_slice(&ID);

        assert_eq!(state.shared_memory(), &expected[..]);

        assert_eq!(
            read(&mut state, User, 0, 19_200_000),
            [9, 7, 6, 5, 4, 3, 2, 1]
        );
        assert_eq!(state.shared_memory(), &expected[..]);
    }

    #[test]
    fn steady_metadata_and_disabled_correction() {
        let mut state = State::new(0, ID);

        assert_eq!(read(&mut state, Root, 100, 0), [0]);
        assert_eq!(read(&mut state, Steady, 2, 0), [0; 8]);
        assert_eq!(read(&mut state, Steady, 200, 0), [0; 8]);
        assert_eq!(read(&mut state, Steady, 101, 0), [0]);
        assert_eq!(read(&mut state, Steady, 102, 0), [0; 4]);

        rejected(state.dispatch(Steady, 100, &[], 0), 0x7bc74);
    }

    #[test]
    fn malformed_lengths_flags_and_writes_are_rejected() {
        let mut state = State::new(42, ID);
        let bytes = [0u8; 33];
        let original = state.shared_memory().to_vec();

        for (service, cmd, size) in [
            (Root, 50, 8),
            (Root, 101, 1),
            (Steady, 3, 8),
            (Steady, 201, 8),
            (User, 1, 8),
            (Local, 3, 32),
            (Network, 1, 8),
            (EphemeralNetwork, 3, 32),
        ] {
            assert_eq!(inline_size(service, cmd), Some(size));

            rejected(state.dispatch(service, cmd, &bytes[..size - 1], 0), 0x70c74);
            rejected(state.dispatch(service, cmd, &bytes[..size + 1], 0), 0x70c74);
            rejected(state.dispatch(service, cmd, &bytes[..size], 0), 0x274);
        }

        rejected(state.dispatch(Root, 101, &[1], 0), PERMISSION_DENIED);
        rejected(state.dispatch(Root, 101, &[2], 0), OUT_OF_RANGE);
        rejected(state.dispatch(Root, 101, &[255], 0), OUT_OF_RANGE);
        rejected(state.dispatch(Root, 20, &[0], 0), OUT_OF_RANGE);
        rejected(state.dispatch(Steady, 0, &[0], 57_600_000), OUT_OF_RANGE);
        rejected(state.dispatch(Root, 300, &[0; 31], 0), OUT_OF_RANGE);
        rejected(state.dispatch(Root, 300, &[0; 32], 0), NOT_IMPLEMENTED);

        assert_eq!(state.shared_memory(), original.as_slice());
        assert_eq!(read(&mut state, User, 0, 0), 42i64.to_le_bytes());
    }

    #[test]
    fn unavailable_state_and_missing_features_fail_closed() {
        let mut state = State::new(0, ID);

        for service in [Network, EphemeralNetwork] {
            for cmd in [0, 2] {
                rejected(state.dispatch(service, cmd, &[], 0), 0xce74);
            }
        }

        rejected(state.dispatch(Root, 200, &[], 0), 0x7d074);

        for cmd in [51, 102, 201] {
            rejected(state.dispatch(Root, cmd, &[], 0), NOT_IMPLEMENTED);
        }

        for cmd in [400, 401, 500, 501, u32::MAX] {
            assert_eq!(inline_size(Root, cmd), None);
            rejected(state.dispatch(Root, cmd, &[], 0), NOT_IMPLEMENTED);
        }

        rejected(state.dispatch(TimeZone, 0, &[], 0), NOT_IMPLEMENTED);
        rejected(state.dispatch(User, 4, &[], 0), NOT_IMPLEMENTED);
        rejected(state.dispatch(Steady, 1, &[], 0), NOT_IMPLEMENTED);
    }

    #[test]
    fn checked_arithmetic_and_clock_identity() {
        let mut state = State::new(i64::MAX, ID);

        rejected(state.dispatch(User, 0, &[], 19_200_000), 0x19274);
        assert_eq!(read(&mut state, Local, 0, 0), i64::MAX.to_le_bytes());

        // 9,223,372,037 seconds is the first whole-second count
        // whose nanosecond representation exceeds i64::MAX.
        let mut state = State::new(-9_223_372_036, ID);
        assert_eq!(read(&mut state, User, 0, 177_088_743_110_399_999), [0; 8]);
        rejected(
            state.dispatch(Steady, 0, &[], 177_088_743_110_400_000),
            OVERFLOW,
        );
        rejected(state.dispatch(Local, 0, &[], u64::MAX), OVERFLOW);

        let foreign = SteadyTimePoint {
            seconds: 0,
            source_id: [0; 16],
        };
        assert_eq!(state.local.time_at(foreign), Err(0xcc74));
    }
}
