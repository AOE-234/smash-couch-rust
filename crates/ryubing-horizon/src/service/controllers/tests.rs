use super::*;
use crate::{Life, Process, memory::State, scheduling::load};
use ryubing_hid::{Hid, Pad, Style};
use ryubing_ipc::{Command, Descriptors, Domain as Target, Response};

fn root(p: &mut Process) -> u32 {
    p.objects.insert(Object::Channel(Service::Hid)).unwrap()
}

fn command(id: u32, value: u64) -> Command {
    let (len, pid) = match id {
        106 | 123 => (24, true),
        108 => (4, false),
        103 | 104 | 121 | 129 => (8, true),
        _ => (16, true),
    };
    let mut data = vec![0; len];
    let n = len.min(8);
    data[..n].copy_from_slice(&value.to_le_bytes()[..n]);
    Command {
        command_id: id,
        data,
        descriptors: Descriptors {
            handles: pid.then_some(Wire {
                pid: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn route(p: &mut Process, channel: u32, cmd: Command, out: usize) -> Result<Response> {
    let address = 0x8000;
    let domain = cmd.domain.is_some();
    let mut input = [0; 256];
    cmd.write(&mut input, address).unwrap();
    let raw = p
        .services
        .route(&mut p.objects, &mut p.memory, channel, address, &input, 0)?;
    Ok(Response::decode(&raw, address, domain, out).unwrap())
}
fn request(p: &mut Process, h: u32, id: u32, param: u64, out: usize) -> Response {
    let r = route(p, h, command(id, param), out).unwrap();
    assert_eq!(r.result, 0, "HID command {id}");
    r
}
fn event(p: &mut Process, h: u32, index: u64) -> (u32, Signal) {
    let r = request(p, h, 106, index, 0);
    let handles = r.handles().unwrap();
    assert!(handles.moved.is_empty());
    let [e] = *handles.copy.as_slice() else {
        panic!("one copied event expected")
    };
    let Some(Object::Signal(signal)) = p.objects.get(e) else {
        panic!("no readable event")
    };
    (e, signal.clone())
}

#[test]
fn one_player_can_have_two_listeners_and_another_can_stay_asleep() {
    let mut p = load(&[0x14000000]);
    let h = root(&mut p);
    request(&mut p, h, 103, 0, 0);
    assert!(!p.wants_controllers());
    let (a, first) = event(&mut p, h, 2);
    assert!(p.services.signaled(&first));
    assert!(p.wants_controllers());
    p.services.clear(&first);
    let (b, copy) = event(&mut p, h, 2);
    assert_ne!(a, b);
    assert!(p.services.signaled(&first));
    p.services.clear(&copy);
    assert!(!p.services.signaled(&first));
    let (c, other) = event(&mut p, h, 7);
    p.services.clear(&other);
    p.threads[0].waits = vec![Object::Signal(other.clone()), Object::Signal(copy.clone())];
    p.threads[0].life = Life::Waiting(1000);
    assert!(p.services.close(&mut p.objects, a));
    let mut hid = Hid::new();
    let mut pads = [Pad::default(); 8];
    pads[2] = Pad::connected(Style::JoyDual).unwrap();
    p.update_controllers(&mut hid, &pads).unwrap();
    assert_eq!(p.threads[0].life, Life::Ready);
    assert_eq!(&p.threads[0].cpu.x[..2], &[0, 1]);
    assert!(p.services.signaled(&copy));
    assert!(!p.services.signaled(&other));
    p.services.clear(&copy);
    pads[2].buttons = 4;
    p.update_controllers(&mut hid, &pads).unwrap();
    assert!(!p.services.signaled(&first));
    pads[2] = Pad::connected(Style::FullKey).unwrap();
    p.update_controllers(&mut hid, &pads).unwrap();
    assert!(p.services.signaled(&copy));
    p.services.clear(&copy);
    pads[2] = Pad::default();
    p.update_controllers(&mut hid, &pads).unwrap();
    assert!(p.services.signaled(&first));
    assert!(!p.services.signaled(&other));
    assert!(p.services.close(&mut p.objects, b));
    assert!(p.services.close(&mut p.objects, c));
    drop((first, copy, other));
    assert!(!p.wants_controllers());
}

#[test]
fn domain_sessions_still_return_a_readable_handle_and_never_a_child_object() {
    let mut p = load(&[0x14000000]);
    let h = root(&mut p);
    let id = route(
        &mut p,
        h,
        Command {
            control: true,
            ..Default::default()
        },
        4,
    )
    .unwrap();
    let mut cmd = command(106, 32);
    cmd.domain = Some(Target {
        object_id: u32::from_le_bytes(id.data.try_into().unwrap()),
        ..Default::default()
    });
    let response = route(&mut p, h, cmd, 0).unwrap();
    assert_eq!(response.result, 0);
    assert!(response.objects.is_empty());
    let signal = response.handles().unwrap().copy[0];
    assert!(
        matches!(p.objects.get(signal),Some(Object::Signal(Signal::Local(flag))) if flag.get())
    );
    assert!(p.services.npads.changes[HANDHELD_SLOT].get());
    assert!(!p.services.npads.changes[UNKNOWN_SLOT].get());
}

#[test]
fn leds_match_all_eight_original_patterns_and_invalid_ids_cannot_signal() {
    let mut p = load(&[0x14000000]);
    let h = root(&mut p);
    for (i, want) in [
        0b0001u64, 0b0011, 0b0111, 0b1111, 0b1001, 0b0101, 0b1101, 0b0110,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            request(&mut p, h, 108, i as u64, 8).data,
            want.to_le_bytes()
        );
    }
    for id in [16, 32] {
        assert_eq!(request(&mut p, h, 108, id, 8).data, [0; 8]);
    }
    for id in [8, 9, 17, 31, u32::MAX as u64] {
        for cmd in [106, 108, 122, 124] {
            let r = route(&mut p, h, command(cmd, id), 0).unwrap();
            assert_eq!(r.result, (123 << 9) | 202);
            assert!(r.handles().is_none());
        }
    }
    assert!(!p.services.npads.changes.iter().any(|f| f.get()));
    assert!(p.services.npads.single.iter().all(Option::is_none));
}

#[test]
fn activity_keeps_the_guest_assignment_until_the_device_changes() {
    let mut p = load(&[0x14000000]);
    let h = root(&mut p);
    request(&mut p, h, 103, 0, 0);
    let mut hid = Hid::new();
    let mut pads = [Pad::default(); 8];
    pads[7] = Pad::connected(Style::JoyDual).unwrap();
    p.update_controllers(&mut hid, &pads).unwrap();
    let copies = [0x1_0000u64, 0x4000_0000];
    for base in copies {
        p.memory
            .map_image(
                base,
                &p.services.hid,
                HID_SIZE as u64,
                State::Shared,
                Permissions::Read,
            )
            .unwrap();
        p.services.mappings.push(base);
    }
    let (_, change) = event(&mut p, h, 7);
    p.services.clear(&change);
    let read = |p: &Process, want: u32| {
        let offset = NPAD_OFFSET + 7 * NPAD_SIZE + 4;
        assert_eq!(&p.services.hid[offset..offset + 4], want.to_le_bytes());
        for base in copies {
            assert_eq!(
                p.memory.bytes::<4>(base + offset as u64).unwrap(),
                want.to_le_bytes()
            );
            assert_eq!(
                p.memory
                    .bytes::<4>(base + offset as u64 - NPAD_SIZE as u64)
                    .unwrap(),
                [0; 4]
            );
        }
    };
    read(&p, 0);
    for (id, want) in [(122, 1), (124, 0), (123, 1)] {
        request(&mut p, h, id, 7, 0);
        read(&p, want);
        pads[7].buttons ^= 2;
        p.update_controllers(&mut hid, &pads).unwrap();
        read(&p, want);
        assert!(!p.services.signaled(&change));
    }
    pads[7] = Pad::connected(Style::FullKey).unwrap();
    p.update_controllers(&mut hid, &pads).unwrap();
    assert!(p.services.signaled(&change));
    read(&p, 0);
}

#[test]
fn orientation_and_handheld_mode_are_independent_and_invalid_updates_are_atomic() {
    let mut p = load(&[0x14000000]);
    let h = root(&mut p);
    for (set, get, limit) in [(120, 121, 1u64), (128, 129, 2u64)] {
        assert_eq!(request(&mut p, h, get, 0, 8).data, [0; 8]);
        for value in 0..=limit {
            request(&mut p, h, set, value, 0);
            assert_eq!(request(&mut p, h, get, 0, 8).data, value.to_le_bytes());
        }
        let invalid = route(&mut p, h, command(set, limit + 1), 0).unwrap();
        assert_eq!(invalid.result, (122 << 9) | 202);
        assert_eq!(request(&mut p, h, get, 0, 8).data, limit.to_le_bytes());
    }
    request(&mut p, h, 132, 1, 0);
    assert_eq!(request(&mut p, h, 131, 0, 1).data, [1]);
    request(&mut p, h, 132, 0, 0);
    assert_eq!(request(&mut p, h, 131, 0, 1).data, [0]);
}

#[test]
fn no_notification_when_the_request_cannot_return_a_handle() {
    let mut p = load(&[0x14000000]);
    p.objects = Handles::new(1).unwrap();
    let h = root(&mut p);
    let mut short = command(106, 0);
    short.data.truncate(16);
    assert!(matches!(route(&mut p, h, short, 0), Err(Error::Ipc)));
    assert!(matches!(
        route(&mut p, h, command(106, 0), 0),
        Err(Error::Resource)
    ));
    assert!(!p.services.npads.changes[0].get());
}
