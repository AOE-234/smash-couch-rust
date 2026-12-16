use super::*;
use crate::service::Signal;
pub(crate) fn load(words: &[u32]) -> Process {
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
// ADD X0, X0, #1 followed by a branch back to the ADD.
fn two_threads() -> (Process, u32) {
    let mut p = load(&[0x91000400, 0x17ffffff]);
    assert!(p.update_priority(0, 24));
    let handle = p.create_thread(CODE, 0, STACK_TOP - 0x100, 24, 0).unwrap();
    p.threads[1].life = Life::Ready;
    (p, handle)
}

#[test]
fn priorities_take_effect_and_equals_rotate() {
    let (mut p, _) = two_threads();
    p.run(1, 0).unwrap();
    p.run(1, 1).unwrap();
    assert_eq!((p.threads[0].cpu.x[0], p.threads[1].cpu.x[0]), (1, 1));
    assert!(p.update_priority(1, 4));
    p.run(2, 2).unwrap();
    assert_eq!((p.threads[0].cpu.x[0], p.threads[1].cpu.x[0]), (1, 2));
}
#[test]
fn dead_slots_do_not_retarget_live_handles_or_pending_waits() {
    let (mut p, h) = two_threads();
    p.retire_thread(1).unwrap();
    assert_eq!(p.available_threads(), MAX_THREADS - 2);
    let fresh = |p: &mut Process| p.create_thread(CODE, 0, STACK_TOP - 0x100, 24, 0).unwrap();
    let h2 = fresh(&mut p);
    assert!(matches!(p.objects.get(h2), Some(Object::Thread(2))));
    p.threads[0].waits.push(p.objects.close(h).unwrap());
    let h3 = fresh(&mut p);
    assert!(matches!(p.objects.get(h3), Some(Object::Thread(3))));
    assert_eq!(p.available_threads(), MAX_THREADS - 4);
    p.threads[0].waits.clear();
    // InfoType.FreeThreadCount expects a process handle in W2. A null
    // handle must not expose a count, even when there is only one process.
    p.threads[0].cpu.x[1..4].copy_from_slice(&[24, 0, 0]);
    p.supervise(0, 0x29).unwrap();
    assert_eq!(p.threads[0].cpu.x[0], (114 << 9) | 1);
    assert_eq!(p.threads[0].cpu.x[1], 0);
    p.threads[0].cpu.x[1..4].copy_from_slice(&[24, u64::from(handles::CURRENT_PROCESS), 0]);
    p.supervise(0, 0x29).unwrap();
    assert_eq!(p.threads[0].cpu.x[0], 0);
    assert_eq!(p.threads[0].cpu.x[1], (MAX_THREADS - 3) as u64);
    for _ in 0..MAX_THREADS + 2 {
        let handle = fresh(&mut p);
        assert!(matches!(p.objects.get(handle), Some(Object::Thread(1))));
        assert!(p.threads[1].id > 4);
        assert_eq!(p.memory.bytes::<1>(TLS + PAGE).unwrap(), [0]);
        use ryubing_cpu::Memory;
        p.memory.write(TLS + PAGE, &[1]).unwrap();
        p.threads[0].cpu.x[0] = handle as u64;
        p.supervise(0, 0x16).unwrap();
        assert_eq!(p.memory.query(TLS + PAGE).state, State::Unmapped);
    }
    assert_eq!(p.threads.len(), 4);
}
#[test]
fn later_refresh_does_not_override_an_expired_wait() {
    for (at, success) in [(99, true), (100, false), (101, false)] {
        let mut p = load(&[0x14000000]);
        p.threads[0].life = Life::Waiting(100);
        p.threads[0].waits.push(Object::Signal(Signal::Display(
            ryubing_display::Event::DisplayVsync(ryubing_display::DISPLAY_ID),
        )));
        p.advance_clock(at);
        p.display_refresh();
        p.advance_clock(102);
        assert_eq!(p.threads[0].life, Life::Ready);
        assert_eq!(p.threads[0].cpu.x[0] == 0, success);
        assert!(p.threads[0].waits.is_empty());
    }
}

#[test]
fn the_time_page_cannot_be_unmapped_as_controller_memory() {
    let mut p = load(&[0x14000000]);
    let clock = p.objects.insert(Object::TimeMemory).unwrap();
    let hid = p.objects.insert(Object::HidMemory).unwrap();
    let at = 0x1_0000;
    let perform = |proc: &mut Process, svc, handle, size| {
        proc.threads[0].cpu.x[..4].copy_from_slice(&[u64::from(handle), at, size, 1]);
        proc.supervise(0, svc).unwrap();
        proc.threads[0].cpu.x[0]
    };
    assert_eq!(perform(&mut p, 0x13, clock, PAGE), 0);
    assert_eq!(p.memory.query(at).permissions, Permissions::Read);
    assert_eq!(p.memory.bytes::<4>(at).unwrap(), 1u32.to_le_bytes());
    assert_ne!(perform(&mut p, 0x14, hid, HID_SIZE as u64), 0);
    assert_eq!(p.memory.query(at).state, State::Shared);
    assert_eq!(perform(&mut p, 0x14, clock, PAGE), 0);
    assert_eq!(p.memory.query(at).state, State::Unmapped);
}

#[test]
fn mutex_handoff_and_inheritance_reach_the_scheduler() {
    use ryubing_cpu::Memory;
    let (mut p, requester) = two_threads();
    let owner = p.threads[0].cpu.x[1] as u32;
    let mutex = STACK_TOP - 4;
    p.memory
        .write(
            mutex,
            &(owner | ryubing_arbiter::HAS_LISTENERS).to_le_bytes(),
        )
        .unwrap();
    assert!(p.update_priority(1, 7));
    p.threads[1].cpu.x[..3].copy_from_slice(&[owner as u64, mutex, requester as u64]);
    p.supervise(1, 0x1a).unwrap();
    assert_eq!(p.threads[1].life, Life::Arbitration);
    assert_eq!(p.effective_priority(0), 7);
    p.threads[0].cpu.x[0] = mutex;
    p.supervise(0, 0x1b).unwrap();
    assert_eq!(p.effective_priority(0), 24);
    assert_eq!(p.threads[1].life, Life::Ready);
    assert_eq!(p.threads[1].cpu.x[0], 0);
    assert_eq!(p.memory.bytes::<4>(mutex).unwrap(), requester.to_le_bytes());
}
#[test]
fn address_wait_does_not_block_the_mac_or_lose_a_signal() {
    let (mut p, _) = two_threads();
    let addr = STACK_TOP - 8;
    for signal in [false, true] {
        p.threads[1].cpu.x[..4].copy_from_slice(&[addr, 2, 0, 1000]);
        p.supervise(1, 0x34).unwrap();
        assert_eq!(p.threads[1].life, Life::Arbitration);
        let due = p.arbiter.next_deadline().unwrap();
        p.advance_clock(due - 1);
        assert_eq!(p.threads[1].life, Life::Arbitration);
        if signal {
            p.threads[0].cpu.x[..4].copy_from_slice(&[addr, 0, 0, 1]);
            p.supervise(0, 0x35).unwrap();
        }
        p.advance_clock(due);
        assert_eq!(p.threads[1].life, Life::Ready);
        assert_eq!(
            p.threads[1].cpu.x[0],
            if signal { 0 } else { (117 << 9) | 1 }
        );
    }
}
