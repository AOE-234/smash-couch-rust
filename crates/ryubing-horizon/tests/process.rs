//! Synthetic inputs for later testing. There is no game data in these fixtures.
use ryubing_cpu::Memory;
use ryubing_horizon::{
    COUNTER_HZ, Error, Process, Run,
    memory::{Permissions, State},
};
use ryubing_loader::ProcessImage;
fn load(words: &[u32]) -> Process {
    let mut image = vec![0; 0x100 + words.len() * 4];
    image[..4].copy_from_slice(b"NSO0");
    for (i, n) in [
        (0x10, 0x100u32),
        (0x18, (words.len() * 4) as u32),
        (0x24, 4096),
        (0x34, 4096),
        (0x3c, 4096),
    ] {
        image[i..i + 4].copy_from_slice(&n.to_le_bytes());
    }
    for (slot, word) in image[0x100..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    Process::load(ProcessImage::standalone(&image).unwrap()).unwrap()
}
const fn svc(n: u32) -> u32 {
    0xd4000001 | (n << 5)
}
#[test]
fn maps_code_and_bss_separately() {
    let mut p = load(&[svc(7)]);
    let pc = p.cpu(0).unwrap().pc;
    assert_eq!(p.memory.query(pc).permissions, Permissions::ReadExecute);
    assert!(p.memory.write(pc, &[1, 2, 3, 4]).is_err());
    assert_eq!(p.memory.bytes::<8>(pc + 4096).unwrap(), [0; 8]);
    assert!(p.memory.fetch(pc + 4096, &mut [0; 4]).is_err());
}
#[test]
fn calls_tick_reads_tls_and_stops() {
    let mut p = load(&[0xd53bd062, 0xd53be003, svc(0x1e), svc(7)]);
    assert_eq!(p.run(2, 77).unwrap(), Run::Budget);
    let cpu = p.cpu(0).unwrap();
    assert_eq!(p.memory.query(cpu.x[2]).state, State::ThreadLocal);
    assert_eq!(cpu.x[3], COUNTER_HZ);
    assert_eq!(p.run(8, 91).unwrap(), Run::Exited);
    assert_eq!(p.cpu(0).unwrap().x[0], 91);
}
#[test]
fn cannot_spin_past_instruction_budget() {
    let mut p = load(&[0x14000000]);
    let pc = p.cpu(0).unwrap().pc;
    assert_eq!(p.run(12, 0).unwrap(), Run::Budget);
    assert_eq!(p.cpu(0).unwrap().pc, pc);
}
#[test]
fn unsupported_system_calls_stop() {
    assert!(matches!(
        load(&[svc(0xb1)]).run(1, 0),
        Err(Error::Syscall(0xb1))
    ));
}
#[test]
fn yield_and_resume() {
    let mut p = load(&[0xd28007e0, svc(0xb), svc(7)]);
    assert_eq!(p.run(4, 10).unwrap(), Run::WaitingUntil(12));
    assert_eq!(p.run(1, 10).unwrap(), Run::WaitingUntil(12));
    assert_eq!(p.run(1, 12).unwrap(), Run::Exited);
}
