//! The guest hears one selected, bounded output stream. Pulling consumes
//! actual PCM frames. A muted or absent hardware device cannot acknowledge
//! an entire pending queue as if the samples had played.
use super::*;
use crate::Process;
use audio::{AudioInputConfiguration, AudioResult, AudioUserBuffer, DriverConfig, ResultCode};
const MAX_PCM: usize = 1024 * 1024;
const NAME_LEN: usize = 0x100;

fn downmix(input: [i16; 6]) -> [i16; 2] {
    let src = input.map(|n| [f32::from(n)]);
    let mut left = [0.];
    let mut right = [0.];
    let samples = std::array::from_fn(|i| src[i].as_slice());
    // Six finite i16 samples, a known coefficient table and one output frame.
    if ryubing_audio::downmix(
        samples,
        audio::DEFAULT_SURROUND_TO_STEREO_COEFFICIENTS,
        &mut left,
        &mut right,
    )
    .is_err()
    {
        return [0, 0];
    }
    [left[0] as i16, right[0] as i16]
}
fn driver() -> AudioResult<audio::Manager> {
    let mut d = DriverConfig::new(MAX_PCM);
    d.downmix = Some(downmix);
    audio::Manager::new(d)
}
fn device_name() -> [u8; NAME_LEN] {
    let name = audio::DEFAULT_DEVICE_OUTPUT_NAME.as_bytes();
    let mut field = [0; NAME_LEN];
    field[..name.len()].copy_from_slice(name);
    field
}
/// Map-alias buffers are A/B descriptors. Auto-select buffers supply a
/// matching X/C pointer descriptor as well, with one of the addresses null.
fn layout(d: &ryubing_ipc::Descriptors) -> AudioResult<audio::BufferLayout> {
    use audio::BufferLayout as Layout;
    use audio::BufferMode as Mode;
    let bad = ResultCode::InvalidUpdateInfo;
    if !d.exchange.is_empty()
        || d.send.len() > 1
        || d.receive.len() > 1
        || d.send
            .iter()
            .chain(&d.receive)
            .any(|b| b.mode != ryubing_ipc::BufferMode::Normal)
    {
        return Err(bad);
    }
    let pointers = d.receive_list.entries();
    let auto = !d.statics.is_empty() || !pointers.is_empty();
    if auto
        && (d.statics.len() != d.send.len()
            || pointers.len() != d.receive.len()
            || d.statics
                .iter()
                .zip(&d.send)
                .any(|(x, a)| x.address != 0 && a.address != 0)
            || pointers
                .iter()
                .zip(&d.receive)
                .any(|(c, b)| c.address != 0 && b.address != 0))
    {
        return Err(bad);
    }
    let mode = if auto {
        Mode::AutoSelect
    } else {
        Mode::MapAlias
    };
    Ok(match (d.send.is_empty(), d.receive.is_empty()) {
        (true, true) => Layout::None,
        (false, true) => Layout::In(mode),
        (true, false) => Layout::Out(mode),
        (false, false) => Layout::InAndOut(mode),
    })
}
impl Services {
    pub(super) fn sound(&mut self, service: Service, call: &mut Call<'_>) -> Result<Answer> {
        if self.sound.is_none() {
            self.sound = Some(driver().map_err(|_| Error::Resource)?)
        }
        let manager = self.sound.as_mut().ok_or(Error::Resource)?;
        let result = match service {
            Service::AudioManager => audio_manager(manager, call),
            Service::Audio(id) => audio_port(manager, id, call),
            _ => return Err(Error::Ipc),
        };
        Ok(result.unwrap_or_else(|err| Answer {
            code: err.raw(),
            ..Default::default()
        }))
    }
}
fn audio_manager(manager: &mut audio::Manager, call: &mut Call<'_>) -> AudioResult<Answer> {
    use ResultCode::{InvalidAddressInfo as Address, InvalidUpdateInfo as Bad};
    use audio::manager_command::*;
    audio::check_manager_layout(call.cmd, layout(&call.req.descriptors)?)?;
    let room = call.capacity(0, NAME_LEN).map_err(|_| Address)?;
    match call.cmd {
        LIST_AUDIO_OUTS | LIST_AUDIO_OUTS_AUTO => {
            if room < NAME_LEN {
                return Ok(Answer::value(0u32.to_le_bytes()));
            }
            call.put(0, &device_name()).map_err(|_| Address)?;
            Ok(Answer::value(1u32.to_le_bytes()))
        }
        OPEN_AUDIO_OUT | OPEN_AUDIO_OUT_AUTO => {
            if room < NAME_LEN {
                return Err(Bad);
            }
            // AudioInputConfiguration contains a u32 rate and two u16 fields.
            let raw = call.fixed::<8>().map_err(|_| Bad)?;
            let sample_rate = u32::from_le_bytes(raw[..4].try_into().map_err(|_| Bad)?);
            let channel_count = u32::from(u16::from_le_bytes([raw[4], raw[5]]));
            let field = call
                .input(0, NAME_LEN)
                .map_err(|_| Address)?
                .unwrap_or_default();
            let end = field.iter().position(|v| *v == 0).unwrap_or(field.len());
            let name = std::str::from_utf8(&field[..end]).map_err(|_| Bad)?;
            let output = manager.open_audio_out(
                name,
                AudioInputConfiguration {
                    sample_rate,
                    channel_count,
                },
            )?;
            if call.put(0, &device_name()).is_err() {
                let _ = manager.close(output.id);
                return Err(Address);
            }
            let mut answer = Answer::child(Service::Audio(output.id));
            // Ryujinx.Audio/Common/SampleFormat.cs defines PcmInt16 as 2.
            answer.data.extend(output.configuration.to_le_bytes(2));
            Ok(answer)
        }
        _ => Err(ResultCode::UnsupportedOperation),
    }
}

fn audio_port(
    manager: &mut audio::Manager,
    id: audio::SessionId,
    call: &mut Call<'_>,
) -> AudioResult<Answer> {
    use ResultCode::{InvalidAddressInfo as Address, InvalidUpdateInfo as Bad};
    use audio::command::*;
    audio::check_session_layout(call.cmd, layout(&call.req.descriptors)?)?;
    let tag = || call.fixed::<8>().map(u64::from_le_bytes).map_err(|_| Bad);
    let out = match call.cmd {
        GET_AUDIO_OUT_STATE => Answer::value((manager.session(id)?.state() as u32).to_le_bytes()),
        START => {
            if manager
                .selected_output()
                .is_some_and(|current| current != id)
            {
                return Err(ResultCode::OperationFailed);
            }
            manager.session_mut(id)?.start()?;
            manager.select_output(Some(id))?;
            Answer::default()
        }
        STOP => {
            manager.session_mut(id)?.stop()?;
            if manager.selected_output() == Some(id) {
                manager.select_output(None)?
            }
            Answer::default()
        }
        APPEND_AUDIO_OUT_BUFFER | APPEND_AUDIO_OUT_BUFFER_AUTO => {
            let tag = tag()?;
            let descriptor = call
                .input(0, audio::USER_BUFFER_SIZE * 32)
                .map_err(|_| Address)?
                .ok_or(Bad)?;
            let buffer = AudioUserBuffer::first_in_span(&descriptor)?;
            let session = manager.session_mut(id)?;
            let area = buffer.checked_region(session.configuration().channel_count, MAX_PCM)?;
            call.memory
                .check(area.address, area.len, Permissions::Read)
                .map_err(|_| Address)?;
            let mut pcm = vec![0; area.len];
            call.memory
                .read(area.address, &mut pcm)
                .map_err(|_| Address)?;
            session.append_pcm16_le(tag, &pcm)?;
            Answer::default()
        }
        REGISTER_BUFFER_EVENT => {
            Answer::signal(Signal::Audio(manager.session(id)?.register_buffer_event()))
        }
        GET_RELEASED_AUDIO_OUT_BUFFERS | GET_RELEASED_AUDIO_OUT_BUFFERS_AUTO => {
            let (_, length) = call.req.descriptors.output_buffer(0).ok_or(Bad)?;
            if !length.is_multiple_of(8) {
                return Err(Bad);
            }
            let n = call
                .capacity(0, audio::AUDIO_DEVICE_BUFFER_COUNT_MAX * 8)
                .map_err(|_| Address)?;
            let mut buf = vec![0; n];
            let used = manager.session_mut(id)?.get_released_buffers_le(&mut buf)?;
            // The ABI clears the first slot on an empty result and leaves
            // every later slot untouched. Only commit those defined bytes.
            let written = (used as usize).max(1) * 8;
            call.put(0, &buf[..written.min(n)]).map_err(|_| Address)?;
            Answer::value(used.to_le_bytes())
        }
        CONTAINS_AUDIO_OUT_BUFFER => {
            Answer::value([manager.session(id)?.contains_buffer(tag()?) as u8])
        }
        GET_AUDIO_OUT_BUFFER_COUNT => {
            Answer::value(manager.session(id)?.buffer_count().to_le_bytes())
        }
        GET_AUDIO_OUT_PLAYED_SAMPLE_COUNT => {
            Answer::value(manager.session(id)?.played_sample_count().to_le_bytes())
        }
        FLUSH_AUDIO_OUT_BUFFERS => Answer::value([manager.session_mut(id)?.flush_buffers() as u8]),
        SET_AUDIO_OUT_VOLUME => {
            let volume = f32::from_bits(call.scalar().map_err(|_| Bad)?);
            manager.session_mut(id)?.set_volume(volume)?;
            Answer::default()
        }
        GET_AUDIO_OUT_VOLUME => Answer::value(manager.session(id)?.volume().to_le_bytes()),
        _ => return Err(ResultCode::UnsupportedOperation),
    };
    Ok(out)
}
impl Process {
    pub fn sound_stream(&self) -> Option<crate::SoundStream> {
        let direct = self.services.sound.as_ref().and_then(|m| m.stream());
        let renderer = self.services.renderer.stream();
        (direct.is_some() || renderer.is_some()).then_some(crate::SoundStream { direct, renderer })
    }
    pub fn sound_active(&self) -> bool {
        self.sound_stream().is_some()
    }
    pub fn audio_samples(&mut self, out: &mut [i16]) -> Result<usize> {
        if !out.len().is_multiple_of(2) {
            return Err(Error::Service("audio output", 0));
        }
        let count = match &mut self.services.sound {
            Some(m) => m
                .pull_stereo(out)
                .map_err(|_| Error::Service("audio output", 0))?,
            None => {
                out.fill(0);
                0
            }
        };
        let count = count.max(self.services.renderer.mix(out));
        self.poll_waits();
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{PAGE, State};
    use ryubing_ipc::{BufferDescriptor, Command, Descriptors};

    #[test]
    fn a_restart_or_reused_id_changes_the_stream_between_pulls() {
        use audio::command::{START, STOP};
        let mut m = driver().unwrap();
        let open = |m: &mut audio::Manager| m.open_audio_out("", Default::default()).unwrap().id;
        let mut buf = [0; 128];
        Command::default().write(&mut buf, 0).unwrap();
        let mut call = Call {
            req: &Request::decode(&buf, 0, false).unwrap(),
            memory: &mut AddressSpace::new(),
            counter: 0,
            cmd: START,
        };
        let id = open(&mut m);
        audio_port(&mut m, id, &mut call).unwrap();
        let first = m.stream().unwrap();
        assert!(audio_port(&mut m, id, &mut call).is_err());
        assert_eq!(m.stream(), Some(first));
        call.cmd = STOP;
        audio_port(&mut m, id, &mut call).unwrap();
        assert!(m.stream().is_none());
        call.cmd = START;
        audio_port(&mut m, id, &mut call).unwrap();
        assert_eq!(m.stream(), Some((id, first.1 + 1)));
        m.close(id).unwrap();
        assert!(m.stream().is_none());
        let next = open(&mut m);
        assert_eq!(next.index(), id.index());
        audio_port(&mut m, next, &mut call).unwrap();
        assert_ne!(m.stream().unwrap(), first);
        // Playback generations belong to one manager, even on the same thread.
        let current = m.stream();
        let mut other = driver().unwrap();
        let second = open(&mut other);
        audio_port(&mut other, second, &mut call).unwrap();
        assert_eq!(m.stream(), current);
    }
    #[test]
    fn released_audio_does_not_clear_unwritten_guest_slots() {
        let mut m = driver().unwrap();
        let id = m
            .open_audio_out("", AudioInputConfiguration::default())
            .unwrap()
            .id;
        let mut mem = AddressSpace::new();
        mem.map(PAGE, PAGE, State::Heap, Permissions::ReadWrite)
            .unwrap();
        for size in [32, 8 * audio::AUDIO_DEVICE_BUFFER_COUNT_MAX as u64 + 1] {
            mem.write(PAGE, &[0xab; 32]).unwrap();
            let cmd = audio::command::GET_RELEASED_AUDIO_OUT_BUFFERS;
            let request = Command {
                command_id: cmd,
                descriptors: Descriptors {
                    receive: vec![BufferDescriptor {
                        address: PAGE,
                        size,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = [0; 128];
            request.write(&mut buf, 0).unwrap();
            let req = Request::decode(&buf, 0, false).unwrap();
            let result = audio_port(
                &mut m,
                id,
                &mut Call {
                    req: &req,
                    memory: &mut mem,
                    counter: 0,
                    cmd,
                },
            );
            if size == 32 {
                assert_eq!(result.unwrap().data, 0u32.to_le_bytes());
                assert_eq!(mem.bytes::<8>(PAGE).unwrap(), [0; 8]);
            } else {
                assert_eq!(result.err(), Some(ResultCode::InvalidUpdateInfo));
                assert_eq!(mem.bytes::<8>(PAGE).unwrap(), [0xab; 8]);
            }
            assert_eq!(mem.bytes::<24>(PAGE + 8).unwrap(), [0xab; 24]);
        }
    }
}
