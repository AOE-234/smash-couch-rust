//! Validate transport and resource requirements before invoking a service.
//! Raw CMIF command data contains alignment and pointer table bytes. Those
//! bytes cannot supply a missing command argument.
use super::*;
use ryubing_ipc::{Descriptors, RequestLayout};

pub(super) fn display_size(s: vi::Service, cmd: u32) -> usize {
    match (s, cmd) {
        (vi::Service::Root, 0) => 4,
        (vi::Service::ApplicationDisplay, 1010) => 64,
        (vi::Service::ApplicationDisplay, 1020 | 1102 | 2021 | 5202) => 8,
        (vi::Service::ApplicationDisplay, 2020) => 80,
        (vi::Service::ApplicationDisplay, 2460) => 16,
        (vi::Service::Relay, 0 | 1 | 3) => 12,
        (vi::Service::Relay, 2) => 8,
        _ => 0,
    }
}

fn service_for(endpoint: &Object, req: &Request) -> Result<Option<Service>> {
    if !matches!(req.kind, RequestKind::Tipc | RequestKind::Command) {
        return Ok(None);
    }
    match endpoint {
        Object::Channel(s) => Ok(Some(*s)),
        Object::Domain(d) => {
            let domain = req.domain.as_ref().ok_or(Error::Ipc)?;
            if !domain.objects.is_empty() {
                return Err(Error::Ipc);
            }
            d.borrow()
                .services
                .get(&domain.object_id)
                .copied()
                .map(Some)
                .ok_or(Error::Ipc)
        }
        _ => Err(Error::Ipc),
    }
}

fn validate_handles(service: Option<Service>, cmd: u32, d: &Descriptors) -> Result<()> {
    use Service::*;
    let handles = d.handles.as_ref();
    let copies = handles.map_or(&[][..], |h| h.copy.as_slice());
    let pid = handles.is_some_and(|h| h.pid.is_some());
    // Input handle moves are unsupported. They must never be acknowledged
    // while their ownership would still be retained by the sender.
    if handles.is_some_and(|h| !h.moved.is_empty()) || !d.exchange.is_empty() {
        return Err(Error::Ipc);
    }
    let valid = match (service, cmd) {
        (Some(FileSystem), 1) | (Some(LogManager), 0) => pid && copies.is_empty(),
        (Some(RendererManager), 0) => pid && matches!(copies, [_, CURRENT_PROCESS]),
        (Some(Video), 3) => matches!(copies, [CURRENT_PROCESS, _]) && !pid,
        (Some(Application(am::ROOT)), 0) | (Some(AudioManager), 1 | 3) => {
            pid && copies == [CURRENT_PROCESS]
        }
        (Some(LocalUser(user::Service::Account)), 50 | 100 | 140 | 160)
        | (Some(Manager), 0)
        | (Some(Display(vi::Service::ApplicationDisplay)), 2020) => pid && copies.is_empty(),
        (
            Some(Hid),
            0 | 1 | 11 | 21 | 31 | 100..=104 | 106 | 109 | 120..=124 | 128 | 129 | 131 | 132,
        ) => copies.is_empty(),
        _ => handles.is_none(),
    };
    if !valid {
        return Err(Error::Ipc);
    }
    let inputs = d.statics.len().max(d.send.len());
    let outputs = d.receive_list.entries().len().max(d.receive.len());
    let ok = match (service, cmd) {
        (Some(Logger), 0) => {
            // AutoSelect permits one pointer and one map-alias descriptor.
            // A zero-length alternate is normal. Don't ignore two payloads.
            inputs == 1
                && outputs == 0
                && d.statics
                    .iter()
                    .map(|v| (v.address, v.size))
                    .chain(d.send.iter().map(|v| (v.address, v.size)))
                    .filter(|(a, n)| *a != 0 && *n != 0)
                    .count()
                    == 1
                && d.input_buffer(0).is_some_and(|(a, n)| a != 0 && n != 0)
        }
        (Some(Hid), 102) => d.statics.len() == 1 && d.send.is_empty() && outputs == 0,
        (Some(LocalUser(user::Service::Account)), 2 | 3 | 60 | 131 | 141)
        | (Some(LocalUser(user::Service::Settings)), 1) => {
            inputs == 0 && d.receive.is_empty() && d.receive_list.entries().len() == 1
        }
        (Some(LocalUser(user::Service::Profile)), 0) => {
            inputs == 0
                && d.receive.is_empty()
                && d.receive_list.entries().len() == 1
                && d.receive_list.entries()[0].size == user::USER_DATA_SIZE as u64
        }
        (Some(LocalUser(user::Service::Profile)), 11)
        | (Some(LocalUser(user::Service::Settings)), 5 | 11) => {
            inputs == 0 && d.receive_list.entries().is_empty() && d.receive.len() == 1
        }
        (Some(Save(endpoint)), _) => endpoint.layout(cmd, d),
        (Some(ProgramData), 0) => {
            inputs == 0 && d.receive.len() == 1 && d.receive_list.entries().is_empty()
        }
        (Some(Video), 0) => inputs == 1 && outputs == 0,
        (Some(Video), 1) => inputs <= 1 && outputs <= 1,
        (Some(Video), 11) => inputs <= 2 && outputs <= 1,
        (Some(Video), 12) => inputs <= 1 && outputs <= 2,
        (Some(Display(vi::Service::Relay)), 0 | 3) => inputs == 1 && outputs == 1,
        (Some(Display(vi::Service::ApplicationDisplay)), 1000 | 2020) => {
            inputs == 0 && outputs == 1
        }
        (Some(s @ (RendererManager | AudioRenderer(_) | AudioDevice(_))), _) => {
            renderer::descriptors(s, cmd, d)
        }
        (Some(AudioManager | Audio(_)), _) => inputs <= 1 && outputs <= 1, // Exact layout in sound.rs.
        (Some(Application(_)), 10) => inputs <= 1 && outputs == 0,
        (Some(Application(_)), 11) => inputs == 0 && outputs <= 1,
        _ => inputs == 0 && outputs == 0,
    };
    if !ok {
        return Err(Error::Ipc);
    }
    Ok(())
}

impl Services {
    fn request_size(&self, service: Option<Service>, cmd: u32, tipc: bool) -> Result<usize> {
        use Service::*;
        Ok(match (service, cmd) {
            (None, 0 | 2 | 3) => 0,
            (None, 1 | 4) => 4,
            (Some(Manager), 0) if tipc => 0,
            (Some(PowerManager), 0 | 1 | 6) | (Some(LogManager | Logger), 0) => 0,
            (Some(PowerSession), 0) => 8,
            (Some(PowerSession | Logger), 1) => 4,
            (Some(PowerSession), 2) => 1,
            (Some(LocalUser(s)), _) => {
                user::inline_size(s, cmd).ok_or(Error::Service("profile and settings", cmd))?
            }
            (Some(Clock(s)), _) => time::inline_size(s, cmd).ok_or(Error::Service("clock", cmd))?,
            (Some(Manager), 0 | 1) => 8,
            (Some(Hid), 108) => 4,
            (Some(Hid), 0 | 1 | 11 | 21 | 31 | 101..=104 | 121 | 129) => 8,
            (Some(Hid), 100 | 109 | 120 | 122 | 124 | 128 | 131 | 132) => 16,
            (Some(Hid), 106 | 123) => 24,
            (Some(HidResource), 0) => 0,
            (Some(FileSystem), 1) => 8,
            (Some(FileSystem), 51) => 72,
            (Some(Save(endpoint)), _) => endpoint.size(cmd)?,
            (Some(FileSystem), 200 | 1005) => 0,
            (Some(FileSystem), 205) => 1,
            (Some(ProgramData), 0) => 16,
            (Some(ProgramData), 4) => 0,
            (Some(Video), 0) => 0,
            (Some(Video), 1 | 11 | 12) => 8,
            (Some(Video), 2 | 3) => 4,
            (Some(Application(s)), _) => self.applet.inline_size(s, cmd),
            (Some(Display(s)), _) => display_size(s, cmd),
            (Some(RendererManager), 0) => 72,
            (Some(AudioRenderer(_)), 8 | 12) => 4,
            (Some(AudioRenderer(_)), 0..=13) => 0,
            (Some(RendererManager), 1) => 0x34,
            (Some(RendererManager), 2) => 8,
            (Some(RendererManager), 4) => 16,
            (Some(AudioDevice(_)), 1 | 7) => 4,
            (Some(AudioDevice(_)), 0..=8 | 10..=14) => 0,
            (Some(AudioManager), 0 | 2) => 0,
            (Some(AudioManager), 1 | 3) => 16,
            (Some(Audio(_)), 3 | 6 | 7) => 8,
            (Some(Audio(_)), 12) => 4,
            (Some(Audio(_)), _) => 0,
            _ => return Err(Error::Service("command layout", cmd)),
        })
    }
    /// Some(true) uses a handle even when the target is a domain object.
    fn returns_object(&self, service: Option<Service>, cmd: u32) -> Option<bool> {
        use Service::*;
        match (service, cmd) {
            (None, 1 | 2 | 4) => Some(true),
            (Some(Save(endpoint)), _) if endpoint.returns_object(cmd) => Some(false),
            (Some(FileSystem), 51 | 200 | 205) => Some(false),
            (Some(Clock(time::Service::Root)), 20) => Some(true),
            (Some(Clock(time::Service::Root)), 0..=5)
            | (Some(LocalUser(user::Service::Account)), 5)
            | (Some(PowerManager | LogManager), 0)
            | (Some(Manager), 1)
            | (Some(Hid), 0)
            | (Some(RendererManager), 0 | 2 | 4)
            | (Some(AudioManager), 1 | 3)
            | (Some(Display(vi::Service::Root)), 0)
            | (Some(Display(vi::Service::ApplicationDisplay)), 100 | 103) => Some(false),
            (Some(HidResource), 0)
            | (Some(Hid), 106)
            | (Some(AudioRenderer(_)), 7)
            | (Some(AudioDevice(_)), 4 | 11 | 12)
            | (Some(Audio(_)), 4)
            | (Some(Display(vi::Service::ApplicationDisplay)), 5202)
            | (Some(Display(vi::Service::Relay)), 2) => Some(true),
            (Some(Application(s)), _) => self.applet.returned_object(s, cmd),
            _ => None,
        }
    }
    pub(super) fn prepare_request(
        &self,
        req: Request,
        endpoint: &Object,
        table: &Handles<Object>,
        input: &[u8],
        tls: u64,
    ) -> Result<(Request, u32, Option<Service>)> {
        use RequestKind::*;
        if matches!(req.kind, CloseSession | TipcClose | CloseDomain) {
            if req.descriptors != Descriptors::default() {
                return Err(Error::Ipc);
            }
            return Ok((req, 0, None));
        }
        let tipc = req.kind == Tipc;
        let service = service_for(endpoint, &req)?;
        let cmd = if tipc {
            u32::from(req.message_type.0.checked_sub(16).ok_or(Error::Ipc)?)
        } else {
            req.command_id.ok_or(Error::Ipc)?
        };
        let domain = req.domain.is_some();
        validate_handles(service, cmd, &req.descriptors)?;
        let size = self.request_size(service, cmd, tipc)?;
        let pointers = req.descriptors.receive_list.entries();
        let fixed = matches!(
            (service, cmd),
            (Some(Service::LocalUser(user::Service::Profile)), 0)
        );
        let np = if tipc || fixed { 0 } else { pointers.len() };
        // Sixteen bytes of alignment allowance precede the CMIF header.
        // The domain envelope and variable-size output table are separate.
        let required = if tipc {
            size.div_ceil(4)
        } else {
            let bytes = 32 + if domain { 16 } else { 0 };
            (bytes + size.next_multiple_of(2) + np * 2).div_ceil(4)
        };
        let advertised = u32::from_le_bytes(
            input
                .get(4..8)
                .ok_or(Error::Ipc)?
                .try_into()
                .map_err(|_| Error::Ipc)?,
        ) & 1023;
        if required != advertised as usize {
            return Err(Error::Ipc);
        }
        let checked = Request::decode_with_layout(
            input,
            tls,
            RequestLayout {
                domain,
                data_size: Some(size),
                out_pointer_sizes: np,
            },
        )
        .map_err(|_| Error::Ipc)?;
        if checked
            .out_pointer_sizes
            .iter()
            .zip(pointers)
            .any(|(&n, p)| u64::from(n) != p.size)
        {
            return Err(Error::Ipc);
        }
        let target = self.returns_object(service, cmd);
        if let Some(handle) = target {
            if domain && !handle {
                let Object::Domain(d) = endpoint else {
                    return Err(Error::Ipc);
                };
                let d = d.borrow();
                if d.services.len() >= 256 || d.next == u32::MAX {
                    return Err(Error::Resource);
                }
            } else if table.is_full() {
                return Err(Error::Resource);
            }
        }
        // Ensure all success fields fit before a service has any side
        // effects. A service layout specifies an upper bound for inline
        // output. Bulk data travels in separately checked buffers.
        let bound = match (service, cmd) {
            (None, 0 | 3) => 4,
            (None, _) => 0,
            (Some(Service::Manager | Service::HidResource), _) => 0,
            (Some(Service::Hid), 101) => 4,
            (Some(Service::Hid), 108 | 121 | 129) => 8,
            (Some(Service::Hid), 131) => 4,
            (Some(Service::Hid), _) => 0,
            (Some(Service::LocalUser(user::Service::Profile)), 0 | 1) => user::PROFILE_BASE_SIZE,
            (Some(Service::Clock(_)), _) => 32,
            (Some(Service::Video), 0) => 8,
            (Some(Service::Video), _) => 4,
            (Some(Service::AudioManager), 1 | 3) => 16,
            (Some(Service::AudioManager), _) => 4,
            (Some(Service::Audio(_)), _) => 8,
            _ => 16,
        };
        let handle = target.is_some_and(|h| h || !domain);
        let objects = usize::from(domain && target == Some(false));
        let minimum = if tipc {
            8 + 4 + bound + usize::from(handle) * 8
        } else {
            8 + 32 + usize::from(domain) * 16 + bound + objects * 4 + usize::from(handle) * 8
        };
        if minimum > input.len() {
            return Err(Error::Ipc);
        }
        Ok((checked, cmd, service))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ryubing_ipc::{Command, Message, MessageType, Response, write_tipc};
    #[test]
    fn a_tipc_request_can_open_a_service() {
        let mut s = Services::new();
        let mut objects = Handles::new(8).unwrap();
        let h = objects.insert(Object::Channel(Service::Manager)).unwrap();
        let mut input = [0; 256];
        write_tipc(&mut input, 0, MessageType(17), None, b"hid\0\0\0\0\0").unwrap();
        let output = s
            .route(&mut objects, &mut AddressSpace::new(), h, 0, &input, 0)
            .unwrap();
        let (message, _) = Message::decode(&output, 0).unwrap();
        assert_eq!(message.raw_words, 0u32.to_le_bytes());
        let child = message.descriptors.handles.unwrap().moved[0];
        assert!(matches!(
            objects.get(child),
            Some(Object::Channel(Service::Hid))
        ));
    }
    #[test]
    fn a_failed_conversion_preserves_the_channel() {
        let mut s = Services::new();
        let mut objects = Handles::new(8).unwrap();
        let h = objects.insert(Object::Channel(Service::Hid)).unwrap();
        let mut small = [0; 40];
        Command {
            control: true,
            ..Default::default()
        }
        .write(&mut small, 0)
        .unwrap();
        assert!(
            s.route(&mut objects, &mut AddressSpace::new(), h, 0, &small, 0)
                .is_err()
        );
        assert!(matches!(
            objects.get(h),
            Some(Object::Channel(Service::Hid))
        ));
    }
    #[test]
    fn malformed_or_unsupported_styles_preserve_the_user_selection() {
        let mut s = Services::new();
        let mut objects = Handles::new(8).unwrap();
        let h = objects.insert(Object::Channel(Service::Hid)).unwrap();
        let was = s.style;
        for (size, handle) in [
            (0, false),
            (12, false),
            (16, true),
            (20, false),
            (16, false),
        ] {
            let mut input = [0; 256];
            let mut data = vec![0; size];
            if size == 16 {
                data[3] = 0x80;
            }
            let descriptors = Descriptors {
                handles: handle.then_some(Wire {
                    moved: vec![h],
                    ..Default::default()
                }),
                ..Default::default()
            };
            Command {
                command_id: 100,
                data,
                descriptors,
                ..Default::default()
            }
            .write(&mut input, 0)
            .unwrap();
            let result = s.route(&mut objects, &mut AddressSpace::new(), h, 0, &input, 0);
            if size == 16 && !handle {
                assert_eq!(
                    Response::decode(&result.unwrap(), 0, false, 0)
                        .unwrap()
                        .result,
                    (122 << 9) | 202
                );
            } else {
                assert!(result.is_err())
            }
            assert!(objects.get(h).is_some());
            assert_eq!(s.style, was);
        }
    }
}
