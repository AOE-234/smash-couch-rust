//! The memory guard observes samples, so memory can rise between checks.
//! Check deadlines before accepting a late frame. Ignore duplicate samples.

use crate::files::{Dir, bounded, invalid, optional};
use serde::{Deserialize, Serialize};
use std::{io, time::Duration};

pub(crate) const PERIOD: Duration = Duration::from_millis(250);
const FIRST: Duration = Duration::from_secs(5);
const STALE: Duration = Duration::from_secs(3);
const MAX_FRAME: usize = 4096;

#[cfg(target_os = "macos")]
pub(crate) fn physical_ram() -> io::Result<u64> {
    let mut ram = 0_u64;
    let mut len = size_of::<u64>();
    // SAFETY: Read-only sysctl with an eight-byte output and a matching length.
    let result = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut ram as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len != size_of::<u64>() || ram == 0 {
        return Err(invalid("Could not check how much memory this Mac has."));
    }
    Ok(ram)
}

#[cfg(target_os = "macos")]
pub(crate) fn footprint() -> io::Result<u64> {
    // macOS mach/task_info.h, TASK_VM_INFO_REV1_COUNT. phys_footprint
    // occupies the last two 32-bit words of revision 1, at byte 144.
    const TASK_VM_INFO: u32 = 22;
    const REV1_WORDS: usize = 38;
    unsafe extern "C" {
        // The mach_task_self() macro in mach/mach_init.h reads this port.
        static mach_task_self_: libc::mach_port_t;
    }
    let mut words = [0_i32; REV1_WORDS];
    let mut count = REV1_WORDS as u32;
    // SAFETY: This is our own task port. Count specifies the buffer capacity
    // in 32-bit integers. We request only the stable prefix of task_vm_info.
    let result = unsafe {
        libc::task_info(
            mach_task_self_,
            TASK_VM_INFO,
            words.as_mut_ptr(),
            &mut count,
        )
    };
    if result != libc::KERN_SUCCESS || count != REV1_WORDS as u32 {
        return Err(invalid("Could not measure the player’s memory use."));
    }
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&words[36].to_ne_bytes());
    bytes[4..].copy_from_slice(&words[37].to_ne_bytes());
    Ok(u64::from_ne_bytes(bytes))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn physical_ram() -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Playing requires macOS.",
    ))
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn footprint() -> io::Result<u64> {
    physical_ram()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sample {
    schema_version: u8,
    nonce: String,
    pid: u32,
    sequence: u64,
    physical_footprint_bytes: u64,
}

impl Sample {
    pub fn new(nonce: &str, pid: u32, sequence: u64, bytes: u64) -> Self {
        Self {
            schema_version: 1,
            nonce: nonce.to_owned(),
            pid,
            sequence,
            physical_footprint_bytes: bytes,
        }
    }

    fn parse(bytes: &[u8], nonce: &str, pid: u32) -> Option<Self> {
        if bytes.len() > MAX_FRAME
            || pid == 0
            || nonce.len() != 32
            || !nonce.as_bytes().iter().all(u8::is_ascii_hexdigit)
        {
            return None;
        }
        let value: Self = serde_json::from_slice(bytes).ok()?;
        if value.schema_version != 1
            || value.pid != pid
            || value.sequence == 0
            || value.nonce != nonce
        {
            return None;
        }
        // The wire schema has a fixed order and contains no whitespace in
        // strings. This also rules out escaped names and alternate numbers.
        let exact = serde_json::to_vec(&value).ok()?;
        bytes
            .iter()
            .filter(|c| !c.is_ascii_whitespace())
            .eq(exact.iter())
            .then_some(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Reason {
    TelemetryMissing,
    TelemetryStale,
    TelemetryInvalid,
    SampledThreshold,
    LauncherFailure,
    RequestedStop,
}

impl Reason {
    pub fn message(self) -> &'static str {
        match self {
            Reason::TelemetryMissing => "The player did not finish starting.",
            Reason::TelemetryStale => "The player stopped reporting its memory use.",
            Reason::TelemetryInvalid => "The player’s safety check failed.",
            Reason::SampledThreshold => "The game reached its memory limit.",
            Reason::LauncherFailure => "The launcher could not finish setting up the game.",
            Reason::RequestedStop => "The game was asked to stop.",
        }
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    pub sample_count: u64,
    last_sequence: u64,
    last_footprint_bytes: u64,
    peak_footprint_bytes: u64,
    threshold_bytes: u64,
    pub stop_reason: Option<Reason>,
    pub survivor_observed: bool,
}

pub(crate) struct Watch {
    pub summary: Summary,
    accepted_at: Option<Duration>,
    nonce: String,
    pid: u32,
}

impl Watch {
    pub fn new(nonce: String, pid: u32, ram: u64) -> Self {
        let threshold_bytes = (ram / 2).clamp(8 << 30, 24 << 30);
        Self {
            summary: Summary {
                threshold_bytes,
                ..Default::default()
            },
            accepted_at: None,
            nonce,
            pid,
        }
    }

    pub fn read(&self, data: &Dir, file: &str) -> io::Result<Option<Vec<u8>>> {
        optional(data.reader(file, true).and_then(|f| bounded(f, MAX_FRAME)))
    }

    pub fn remove_owned_frame(&self, data: &Dir, file: &str) -> io::Result<()> {
        if let Some(bytes) = self.read(data, file)? {
            Sample::parse(&bytes, &self.nonce, self.pid)
                .ok_or_else(|| invalid("An unexpected safety record was kept for inspection."))?;
            data.remove_verified(file, &bytes)?;
        }
        Ok(())
    }

    pub fn observe(
        &mut self,
        now: Duration,
        sample: io::Result<Option<Vec<u8>>>,
    ) -> Option<Reason> {
        match self.accepted_at {
            None if now >= FIRST => return Some(Reason::TelemetryMissing),
            Some(stamp) if now < stamp => return Some(Reason::TelemetryInvalid),
            Some(stamp) if now - stamp >= STALE => return Some(Reason::TelemetryStale),
            _ => (),
        }
        let frame = match sample {
            Ok(None) => return None,
            Ok(Some(bytes)) => Sample::parse(&bytes, &self.nonce, self.pid),
            Err(_) => None,
        };
        let Some(frame) = frame else {
            return Some(Reason::TelemetryInvalid);
        };
        let stats = &mut self.summary;
        let bytes = frame.physical_footprint_bytes;
        if frame.sequence < stats.last_sequence
            || (frame.sequence == stats.last_sequence && bytes != stats.last_footprint_bytes)
        {
            return Some(Reason::TelemetryInvalid);
        }
        if frame.sequence > stats.last_sequence {
            self.accepted_at = Some(now);
            stats.last_sequence = frame.sequence;
            stats.sample_count += 1;
            stats.last_footprint_bytes = bytes;
            stats.peak_footprint_bytes = stats.peak_footprint_bytes.max(bytes);
        }
        (bytes >= stats.threshold_bytes).then_some(Reason::SampledThreshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "901234567890abcdef0123456789abcd";
    fn frame(seq: u64, bytes: u64) -> io::Result<Option<Vec<u8>>> {
        Ok(Some(serde_json::to_vec(&Sample::new(
            NONCE, 77, seq, bytes,
        ))?))
    }

    #[test]
    fn requires_exact_nonce_pid_shape_and_order() {
        let raw = frame(1, 42).unwrap().unwrap();
        assert!(Sample::parse(&raw, NONCE, 77).is_some());
        assert!(Sample::parse(&raw, NONCE, 76).is_none());
        assert!(Sample::parse(&raw, &"0".repeat(32), 77).is_none());
        let text = String::from_utf8(raw).unwrap();
        for change in [
            text.replace("\"pid\":77", "\"pid\":77,\"pid\":77"),
            text.replace("\"pid\":77", "\"pid\":77.0"),
            text.replace("\"sequence\":1", "\"sequence\":0"),
            text.replace("\"pid\":77,\"sequence\":1", "\"sequence\":1,\"pid\":77"),
            text.replace("\"pid\"", r#""p\u0069d""#),
            format!("{text}{}", " ".repeat(MAX_FRAME)),
        ] {
            assert!(Sample::parse(change.as_bytes(), NONCE, 77).is_none());
        }
    }

    #[test]
    fn late_and_duplicate_samples_do_not_extend_deadlines() {
        let mut watch = Watch::new(NONCE.into(), 77, 24 << 30);
        assert_eq!(
            watch.observe(FIRST, frame(1, 42)),
            Some(Reason::TelemetryMissing)
        );
        let mut watch = Watch::new(NONCE.into(), 77, 24 << 30);
        assert_eq!(watch.observe(Duration::ZERO, frame(1, 42)), None);
        assert_eq!(watch.observe(PERIOD, frame(1, 42)), None);
        assert_eq!(watch.summary.sample_count, 1);
        assert_eq!(
            watch.observe(STALE, frame(2, 42)),
            Some(Reason::TelemetryStale)
        );
    }

    #[test]
    fn regression_rewrite_and_threshold_are_stops() {
        for (ram, limit) in [(8, 8), (24, 12), (96, 24)] {
            let mut watch = Watch::new(NONCE.into(), 77, ram << 30);
            assert_eq!(
                watch.observe(Duration::ZERO, frame(1, (limit << 30) - 1)),
                None
            );
            assert_eq!(
                watch.observe(PERIOD, frame(2, limit << 30)),
                Some(Reason::SampledThreshold)
            );
        }
        let mut watch = Watch::new(NONCE.into(), 77, 32 << 30);
        assert_eq!(watch.observe(PERIOD, frame(5, 10)), None);
        assert_eq!(
            watch.observe(PERIOD, frame(5, 11)),
            Some(Reason::TelemetryInvalid)
        );
        assert_eq!(
            watch.observe(PERIOD, frame(4, 10)),
            Some(Reason::TelemetryInvalid)
        );
    }
}
