use couch_input::LobbyTone;
use objc2::{AnyThread, MainThreadMarker, rc::Retained};
use objc2_app_kit::NSSound;
use objc2_foundation::NSData;

/// Small, memory-only PCM files made from the original lobby tones.
pub struct Sounds {
    notes: [Option<Retained<NSSound>>; 3],
}
impl Sounds {
    pub fn new(_mtm: MainThreadMarker) -> Self {
        Self {
            notes: [LobbyTone::Join, LobbyTone::Leave, LobbyTone::Start].map(|tone| {
                let sample = tone.samples();
                let mut wav = b"RIFF".to_vec();
                let n = 2 * sample.len() as u32;
                wav.extend((36 + n).to_le_bytes());
                wav.extend(b"WAVEfmt ");
                wav.extend(16u32.to_le_bytes());
                wav.extend(1u16.to_le_bytes());
                wav.extend(1u16.to_le_bytes());
                wav.extend(LobbyTone::SAMPLE_RATE.to_le_bytes());
                wav.extend((2 * LobbyTone::SAMPLE_RATE).to_le_bytes());
                wav.extend(2u16.to_le_bytes());
                wav.extend(16u16.to_le_bytes());
                wav.extend(b"data");
                wav.extend(n.to_le_bytes());
                for f in sample {
                    wav.extend(((f * 32767.0) as i16).to_le_bytes());
                }
                NSSound::initWithData(NSSound::alloc(), &NSData::with_bytes(&wav))
            }),
        }
    }
    pub fn play(&self, tone: LobbyTone) {
        let idx = match tone {
            LobbyTone::Join => 0,
            LobbyTone::Leave => 1,
            LobbyTone::Start => 2,
        };
        if let Some(sound) = self.notes[idx].as_ref() {
            let _ = sound.stop();
            let _ = sound.play();
        }
    }
}
