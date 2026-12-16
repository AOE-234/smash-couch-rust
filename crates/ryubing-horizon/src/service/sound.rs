//! The guest hears one selected, bounded output stream. Pulling consumes
//! actual PCM frames. A muted or absent hardware device cannot acknowledge
//! an entire pending queue as if the samples had played.
use super::*;
use crate::Process;
use audio::{
    AudioDeviceState, AudioInputConfiguration, AudioResult, AudioUserBuffer, DriverConfig,
    ResultCode,
};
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
            let n = call
                .capacity(0, audio::AUDIO_DEVICE_BUFFER_COUNT_MAX * 8)
                .map_err(|_| Address)?;
            if !n.is_multiple_of(8) {
                return Err(Bad);
            }
            let mut buf = vec![0; n];
            let used = manager.session_mut(id)?.get_released_buffers_le(&mut buf)?;
            call.put(0, &buf).map_err(|_| Address)?;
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
    pub fn sound_active(&self) -> bool {
        self.services.sound.as_ref().is_some_and(|a| {
            a.selected_output()
                .and_then(|id| a.session(id).ok())
                .is_some_and(|s| s.state() == AudioDeviceState::Started)
        })
    }
    pub fn audio_samples(&mut self, out: &mut [i16]) -> Result<usize> {
        let Some(a) = self.services.sound.as_mut() else {
            out.fill(0);
            return Ok(0);
        };
        a.pull_stereo(out)
            .map_err(|_| Error::Service("audio output", 0))
    }
}
