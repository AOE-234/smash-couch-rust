//! A fixed, self-contained check of the actual player. The first guest is our
//! original ARM64 program. It lives in the player and takes no arguments,
//! files or hardware. No game loader keys, saves or host devices are opened.
use super::{PlayerInput, Result, controls};
use ryubing_hid::Hid;
use ryubing_horizon::{Process, Run};
use ryubing_ipc::{BufferDescriptor, Command, Descriptors, Handles, MessageType, write_tipc};
use ryubing_loader::ProcessImage;

const DATA: u64 = 0x0850_1000;
const ANSWERS: usize = 0xb00;
const PCM: [i16; 8] = [15, -15, 1024, -1024, -32, 17, 500, -700];

// Every service handle and shared-memory address is established by the
// emulated CPU. The host only changes the controller state between sleeps.
#[rustfmt::skip]
const PROGRAM:&[u32]=&[
    0x1000_0881,0xd400_03e1,0x2a01_03f9,0x1000_7fb4, // ConnectToNamedPort("sm:"), x20 = data
    0x2a19_03e2,0xd280_2001,0xaa14_03e0,0xd400_0441, // get hid
    0xb940_0e93,0x2a13_03e2,0xd280_2001,0x9104_0280,
    0xd400_0441,0xb941_0e82,0xd280_2001,0x9108_0280, // get applet resource
    0xd400_0441,0xb942_0e97,0x2a13_03e2,0xd280_2001, // get shared memory
    0x910c_0280,0xd400_0441,0x2a17_03e0,0xd2a4_0001, // activate, map at 0x20000000
    0xd2a0_0082,0xd280_0023,0xd400_0261,0x3500_0500, // 256 KiB, read only, branch out on failure
    0x2a19_03e2,0xd280_2001,0x9110_0280,0xd400_0441, // get audout:u
    0xb944_0e82,0xd280_2001,0x9114_0280,0xd400_0441, // open stereo output
    0xb945_0e93,0x2a13_03e2,0xd280_2001,0x9118_0280,
    0xd400_0441,0x2a13_03e2,0xd280_2001,0x911c_0280, // start
    0xd400_0441,0x912c_0298,0x5280_0055,0xd280_7d00, // append, x24 = answers, two passes
    0xd400_0161,0xd2a4_001a,0xd293_451b,0x8b1b_035a, // sleep, x26 = first FullKey ring
    0x5280_011b,0xd280_061c,0xf940_0b45,0x9b1c_68a6, // 8 slots, stride 48, index at +16
    0xf940_18c7,0xf800_8707,0x9140_175a,0x7100_077b, // copy current buttons and advance 0x5000
    0x54ff_ff41,0x7100_06b5,0x54ff_fe21,0x2a17_03e0, // loop over slots, then passes
    0xd2a4_0001,0xd2a0_0082,0xd400_0281,0xd400_00e1, // unmap and exit
    0x003a_6d73, // "sm:\0"
];

fn executable() -> Result<Vec<u8>> {
    let mut state = [0u8; 0xc00];
    let region = |offset, size| BufferDescriptor {
        address: DATA + offset,
        size,
        ..Default::default()
    };
    let mut request = |index: usize, cmd: Command| -> Result<()> {
        let offset = index * 256;
        cmd.write(&mut state[offset..offset + 256], DATA + offset as u64)?;
        Ok(())
    };
    request(
        1,
        Command {
            data: vec![0; 8],
            ..Default::default()
        },
    )?;
    request(2, Command::default())?;
    request(
        3,
        Command {
            command_id: 103,
            data: vec![0; 8],
            ..Default::default()
        },
    )?;
    request(
        5,
        Command {
            command_id: 1,
            data: [48000u32.to_le_bytes(), 2u32.to_le_bytes(), [0; 4], [0; 4]].concat(),
            descriptors: Descriptors {
                handles: Some(Handles {
                    pid: Some(0),
                    copy: vec![0xffff_8001],
                    ..Default::default()
                }),
                send: vec![region(0x800, 256)],
                receive: vec![region(0x900, 256)],
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    request(
        6,
        Command {
            command_id: 1,
            ..Default::default()
        },
    )?;
    request(
        7,
        Command {
            command_id: 3,
            data: 1u64.to_le_bytes().into(),
            descriptors: Descriptors {
                send: vec![region(0xa00, 40)],
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    write_tipc(
        &mut state[..256],
        DATA,
        MessageType(17),
        None,
        b"hid\0\0\0\0\0",
    )?;
    write_tipc(
        &mut state[0x400..0x500],
        DATA + 0x400,
        MessageType(17),
        None,
        b"audout:u",
    )?;
    for (chunk, n) in
        state[0xa00..0xa28]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([0, DATA + 0xa40, 16, 16, 0])
    {
        *chunk = n.to_le_bytes();
    }
    for (slot, v) in state[0xa40..0xa50]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(PCM)
    {
        *slot = v.to_le_bytes();
    }
    // A missing second read must not look like a successful button release.
    state[ANSWERS..ANSWERS + 128].fill(0xff);
    let mut nso = vec![0; 256];
    nso[..4].copy_from_slice(b"NSO0");
    let n = std::mem::size_of_val(PROGRAM) as u32;
    for (at, value) in [
        (0x10, 256),
        (0x18, n),
        (0x24, 4096),
        (0x30, 256 + n),
        (0x34, 4096),
        (0x38, state.len() as u32),
    ] {
        nso[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    nso.extend(PROGRAM.iter().copied().flat_map(u32::to_le_bytes));
    nso.extend(state);
    Ok(nso)
}

fn run_program(executable: &[u8]) -> Result<()> {
    let mut process = Process::load_at(ProcessImage::standalone(executable)?, 1_700_000_000)?;
    let mut hid = Hid::new();
    process.set_input(hid.bytes())?;
    let mut now = 0;
    // Each slot has a different labelled button. Expected values below
    // are independent of the player's translation table.
    for pressed in [true, false] {
        let Run::WaitingUntil(next) = process.run(256, now)? else {
            return Err("The sample missed a controller update.".into());
        };
        if !process.wants_controllers() || next <= now || next - now > 100 {
            return Err("The sample did not request the controller data.".into());
        }
        let input = std::array::from_fn(|i| {
            controls::pad(PlayerInput {
                live: true,
                buttons: if pressed { 1 << (i + 1) } else { 0 },
                ..Default::default()
            })
        });
        process.update_controllers(&mut hid, &input)?;
        if pressed {
            let mut samples = [0; 10];
            if !process.sound_active()
                || process.audio_samples(&mut samples)? != 4
                || samples[..8] != PCM
                || samples[8..] != [0; 2]
            {
                return Err("The sample sound was different.".into());
            }
        }
        now = next;
    }
    if process.run(256, now)? != Run::Exited || process.wants_controllers() {
        return Err("The sample did not close normally.".into());
    }
    let data = process.memory.bytes::<128>(DATA + ANSWERS as u64)?;
    let mut expected = [0u64; 16];
    expected[..8].copy_from_slice(&[2, 1, 8, 4, 16, 32, 64, 128]);
    for (entry, want) in data.as_chunks::<8>().0.iter().zip(expected) {
        if u64::from_le_bytes(*entry) != want {
            return Err("The sample controller data was different.".into());
        }
    }
    Ok(())
}

pub(super) fn run() -> std::result::Result<(), couch_session::SampleFailure> {
    use couch_session::SampleFailure;
    executable()
        .and_then(|bytes| run_program(&bytes))
        .map_err(|_| SampleFailure::ControlsAndSound)?;
    ryubing_horizon::display_sample::check().map_err(|_| SampleFailure::Pictures)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_reads_and_releases_eight_pads_and_sends_stereo_samples() {
        run().unwrap();
    }
    #[test]
    fn missing_the_second_pass_is_a_failure() {
        let mut nso = executable().unwrap();
        let loops = 0x100 + 0xb8;
        nso[loops..loops + 4].copy_from_slice(&0x5280_0035u32.to_le_bytes()); // one pass
        assert!(run_program(&nso).is_err());
    }
    #[test]
    fn a_skipped_write_is_detected_even_if_all_other_steps_run() {
        let mut nso = executable().unwrap();
        let store = 0x100 + 0xe4;
        nso[store..store + 4].copy_from_slice(&0xd503_201fu32.to_le_bytes()); // NOP
        assert_eq!(
            run_program(&nso).unwrap_err().to_string(),
            "The sample controller data was different."
        );
    }
    #[test]
    fn a_changed_sound_sample_is_detected() {
        let mut nso = executable().unwrap();
        let offset = 0x100 + std::mem::size_of_val(PROGRAM) + 0xa40;
        nso[offset + 5] ^= 1;
        assert_eq!(
            run_program(&nso).unwrap_err().to_string(),
            "The sample sound was different."
        );
    }
    #[test]
    fn a_repeating_guest_cannot_keep_the_check_running() {
        let mut nso = executable().unwrap();
        nso[0x100..0x104].copy_from_slice(&0x1400_0000u32.to_le_bytes());
        assert!(run_program(&nso).is_err());
    }
}
