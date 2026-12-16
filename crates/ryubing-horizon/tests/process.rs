//! Entirely synthetic process checks. There is no game data in these fixtures.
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

#[test]
fn guest_runs_another_thread_on_its_own_stack_then_recovers_the_data() {
    // An original ARM64 guest. The main thread asks for the stack region,
    // lends a page, and later reads the child's first push through the heap.
    #[rustfmt::skip]
    let mut p=load(&[
        0xd2a00401,svc(1),0xaa0103f3,0x528001c1, // SetHeapSize 2 MiB
        0x128fffc2,0xd2800003,svc(0x29),0xaa0103f4, // GetInfo StackRegionAddress
        0xaa1403e0,0xaa1303e1,0xd2820002,svc(4), // MapMemory
        0x2a0003f5,0x10000221,0x528cb0e2,0x91400683,
        0x528003c4,0x52800025,svc(8),0x2a0103e0, // CreateThread(entry, 0x6587, sp, 30, 1)
        svc(9),0xd2807d00,svc(0xb),0xaa1403e0, // start and yield
        0xaa1303e1,0xd2820002,svc(5),0x2a0003f6, // UnmapMemory
        0xf947fa77,svc(7),0xf81f0fe0,svc(0xa), // read and exit / child pushes and exits
    ]);
    let Run::WaitingUntil(wake) = p.run(100, 0).unwrap() else {
        panic!("expected a bounded guest sleep")
    };
    let parent = p.cpu(0).unwrap();
    let (heap, stack) = (parent.x[19], parent.x[20]);
    assert_eq!(parent.x[21], 0);
    assert_eq!(p.memory.query(heap).permissions, Permissions::None);
    assert_eq!(p.memory.query(stack).state, State::Stack);
    assert_eq!(p.cpu(1).unwrap().sp, stack + 4080);
    assert_eq!(p.run(100, wake).unwrap(), Run::Exited);
    assert_eq!(p.cpu(0).unwrap().x[22], 0);
    assert_eq!(p.cpu(0).unwrap().x[23], 0x6587);
    assert_eq!(p.memory.query(heap).permissions, Permissions::ReadWrite);
    assert_eq!(p.memory.query(stack).state, State::Unmapped);
}
