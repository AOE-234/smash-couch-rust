use super::*;

struct Ram {
    data: [u8; 0x1000],
    reads: usize,
}
impl Ram {
    fn tone(n: i16) -> Self {
        let mut data = [0; 0x1000];
        for sample in data.as_chunks_mut::<2>().0 {
            *sample = n.to_le_bytes();
        }
        Self { data, reads: 0 }
    }
}
impl Memory for Ram {
    fn readable(&self, r: GuestRange) -> bool {
        GuestRange {
            address: 0x1000,
            size: 0x1000,
        }
        .contains(r)
    }
    fn read(&mut self, addr: u64, out: &mut [u8]) -> bool {
        let Some(start) = addr.checked_sub(0x1000) else {
            return false;
        };
        let Some(src) = self
            .data
            .get(start as usize..)
            .and_then(|d| d.get(..out.len()))
        else {
            return false;
        };
        self.reads += 1;
        out.copy_from_slice(src);
        true
    }
}
fn config(n: u32) -> Config {
    let words = [48_000, 240, 2, 0, n, 1, 0, 0, 0, 0, 0, 0, 0x3656_4552_u32];
    Config::parse(
        &words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    )
    .unwrap()
}
fn word(b: &mut [u8], offset: usize, w: u32) {
    b[offset..offset + 4].copy_from_slice(&w.to_le_bytes());
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

// Independently lay out a REV6 device update as sent by a simple audio
// client. A single voice controls one or two interleaved source channels.
struct Frame {
    bytes: Vec<u8>,
    voice: usize,
    mix: usize,
    status: usize,
}
impl Frame {
    fn new(channels: usize) -> Self {
        let res = 0x50 + 0x80 * channels;
        let voice = res + 0x70 * channels;
        let mix = voice + 0x170 * channels;
        let sink = mix + 0x930;
        let total = sink + 0x150;
        let mut b = vec![0; total];
        for (i, value) in [
            (0, 0x3656_4552),
            (4, 16),
            (8, 128 * channels),
            (12, 0x170 * channels),
            (16, 0x70 * channels),
            (24, 0x930),
            (28, 0x140),
            (32, 16),
            (60, total),
            (64, 0x3656_4552),
            (80, 0x1000),
            (88, 0x1000),
            (96, 4),
            (voice + 12, 48_000),
            (voice + 24, channels),
            (voice + 60, 1),
            (voice + 0x60, 0x1000),
            (voice + 0x68, 960 * channels),
            (voice + 0x74, 480),
            (mix + 4, 48_000),
            (mix + 8, 2),
            (mix + 0x924, 0x7fff_ffff),
            (sink + 0x120, 2),
        ] {
            word(&mut b, i, value as u32);
        }
        for channel in 0..channels {
            let start = res + channel * 0x70;
            word(&mut b, start, channel as u32);
            b[start + 0x64] = 1;
            word(&mut b, start + 4 + 4 * channel, 1_f32.to_bits());
            word(&mut b, voice + 0x140 + 4 * channel, channel as u32);
        }
        if channels == 1 {
            word(&mut b, res + 8, 0.5_f32.to_bits());
        }
        b[voice + 8..voice + 12].copy_from_slice(&[1, 1, 0, 2]);
        word(&mut b, voice + 28, 1_f32.to_bits());
        word(&mut b, voice + 32, 1_f32.to_bits());
        word(&mut b, voice + 0x5c, u32::MAX);
        b[voice + 0x15c] = 2; // direct PCM
        for i in 1..4 {
            b[voice + 0x60 + 0x38 * i + 0x1a] = 1;
        }
        word(&mut b, mix, 1_f32.to_bits());
        b[mix + 12] = 1;
        word(&mut b, mix + 0x928, u32::MAX);
        b[sink] = 1;
        b[sink + 1] = 1;
        b[sink + 0x125] = 1;
        Self {
            bytes: b,
            voice,
            mix,
            status: 0x40 + 0x40 * channels,
        }
    }
    fn sent(&mut self) {
        self.bytes[self.voice + 8] = 0;
        self.bytes[self.voice + 0x7a] = 1;
        word(&mut self.bytes, 0x60, 5);
    }
}

#[test]
fn pcm_is_copied_once_consumed_once_and_reported_after_rendering() {
    let mut e = Engine::new(config(1)).unwrap();
    let mut mem = Ram::tone(12000);
    let mut f = Frame::new(1);
    let output = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u32_at(&output, 64), 5);
    assert_eq!(u64_at(&output, f.status), 0);
    mem.data.fill(0);
    f.sent();
    let first = e.render().unwrap();
    assert_eq!(&first[..2], &[0, 0]);
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 240);
    assert_eq!(u32_at(&ack, f.status + 8), 0);
    assert_eq!(u64_at(&ack, ack.len() - 16), 1);
    assert_eq!(&e.render().unwrap()[..4], &[12000, 6000, 12000, 6000]);
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 480);
    assert_eq!(u32_at(&ack, f.status + 8), 1);
    assert_eq!(e.render().unwrap(), [0; 480]);
    assert_eq!(mem.reads, 1);
    word(&mut f.bytes, 96, 2);
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u32_at(&ack, 64), 3);
}

#[test]
fn stereo_channels_keep_their_own_samples_but_share_a_frame_count() {
    let mut e = Engine::new(config(2)).unwrap();
    let mut mem = Ram::tone(4200);
    for pair in mem.data.as_chunks_mut::<4>().0 {
        pair[2..].copy_from_slice(&(-8100_i16).to_le_bytes());
    }
    let mut f = Frame::new(2);
    word(&mut f.bytes, f.mix, 0.5_f32.to_bits());
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    f.sent();
    e.render().unwrap();
    assert_eq!(&e.render().unwrap()[..2], &[2100, -4050]);
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 480);
    assert_eq!(u32_at(&ack, f.status + 8), 1);
    assert_eq!(mem.reads, 1);
}

#[test]
fn unreadable_bad_length_and_double_counted_channels_are_rejected_before_a_read() {
    let mut e = Engine::new(config(2)).unwrap();
    let mut mem = Ram::tone(42);
    let mut f = Frame::new(2);
    word(&mut f.bytes, f.voice + 0x60, 0x2000);
    assert_eq!(e.update(&f.bytes, 4096, &mut mem), Err(Error::Memory));
    word(&mut f.bytes, f.voice + 0x60, 0x1000);
    word(&mut f.bytes, f.voice + 0x68, 960);
    assert_eq!(e.update(&f.bytes, 4096, &mut mem), Err(Error::Update));
    word(&mut f.bytes, f.voice + 0x68, 1920);
    word(&mut f.bytes, f.voice + 0x144, 0);
    assert_eq!(e.update(&f.bytes, 4096, &mut mem), Err(Error::Update));
    assert_eq!(mem.reads, 0);
    assert!(e.pools.iter().all(Option::is_none));
    assert_eq!(e.render().unwrap(), [0; SAMPLES]);
}

#[test]
fn a_busy_pool_and_an_undersized_reply_do_not_change_the_mix() {
    let mut e = Engine::new(config(1)).unwrap();
    let mut mem = Ram::tone(800);
    let mut f = Frame::new(1);
    assert_eq!(e.update(&f.bytes, 1, &mut mem), Err(Error::Output));
    assert_eq!(mem.reads, 0);
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    f.sent();
    e.render().unwrap();
    word(&mut f.bytes, f.mix, 0);
    word(&mut f.bytes, 96, 2);
    assert_eq!(e.update(&f.bytes, 4096, &mut mem), Err(Error::Memory));
    assert_eq!(e.elapsed_frames(), 1);
    assert_eq!(&e.render().unwrap()[..2], &[800, 400]);
}

#[test]
fn pause_keeps_position_and_an_explicit_flush_discards_a_loop() {
    let mut e = Engine::new(config(1)).unwrap();
    let mut mem = Ram::tone(5000);
    let mut f = Frame::new(1);
    f.bytes[f.voice + 0x78] = 1;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    f.sent();
    e.render().unwrap();
    f.bytes[f.voice + 10] = 2;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    e.render().unwrap();
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 240);
    f.bytes[f.voice + 10] = 0;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    e.render().unwrap();
    e.render().unwrap();
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 720);
    assert_eq!(u32_at(&ack, f.status + 8), 0);
    f.bytes[f.voice + 0x159] = 1;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    f.bytes[f.voice + 0x159] = 0;
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u32_at(&ack, f.status + 8), 1);
    assert!(e.tracks[0].as_ref().unwrap().queue.is_empty());
}

#[test]
fn an_empty_slot_can_be_reused_in_the_next_trip_around_the_ring() {
    let mut e = Engine::new(config(1)).unwrap();
    let mut mem = Ram::tone(1234);
    let mut f = Frame::new(1);
    let base = f.voice + 0x60;
    word(&mut f.bytes, f.voice + 60, 2);
    word(&mut f.bytes, f.voice + 64, 3);
    f.bytes.copy_within(base..base + 56, base + 168);
    word(&mut f.bytes, base + 168 + 20, 240);
    word(&mut f.bytes, base + 20, 240);
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    let t = e.tracks[0].as_ref().unwrap();
    assert_eq!(
        t.queue.iter().map(|c| c.slot).collect::<Vec<_>>(),
        vec![3, 0]
    );
    e.render().unwrap();
    e.render().unwrap();
    assert_eq!(
        e.tracks[0].as_ref().unwrap().status().consumed_wave_buffers,
        2
    );
    f.sent();
    word(&mut f.bytes, f.voice + 64, 0);
    word(&mut f.bytes, f.voice + 60, 1);
    f.bytes[base + 0x1a] = 0;
    mem = Ram::tone(5500);
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(&e.render().unwrap()[..2], &[5500, 2750]);
}

#[test]
fn the_voice_filter_is_a_real_q14_audio_stage() {
    let mut mem = Ram::tone(12000);
    let mut f = Frame::new(1);
    let mut e = Engine::new(config(1)).unwrap();
    f.bytes[f.voice + 0x24] = 1;
    f.bytes[f.voice + 0x26..f.voice + 0x28].copy_from_slice(&8192_i16.to_le_bytes());
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    e.render().unwrap();
    assert_eq!(&e.render().unwrap()[..2], &[6000, 3000]);
}

#[test]
fn unsupported_processing_is_reported_before_opening() {
    let mut cfg = config(1);
    cfg.effect_count = 1;
    assert!(matches!(Engine::new(cfg), Err(Error::Unsupported)));
    cfg.effect_count = 0;
    cfg.sink_count = 2;
    assert!(matches!(Engine::new(cfg), Err(Error::Unsupported)));
    assert!(matches!(Engine::new(config(257)), Err(Error::Unsupported)));
}

#[test]
fn a_stopped_voice_can_be_primed_and_a_later_stop_resets_its_position() {
    let mut f = Frame::new(1);
    let mut e = Engine::new(config(1)).unwrap();
    let mut mem = Ram::tone(456);
    f.bytes[f.voice + 10] = 1;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(e.render().unwrap(), [0; 480]);
    f.sent();
    f.bytes[f.voice + 10] = 0;
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u32_at(&ack, f.status + 8), 0);
    assert!(e.render().unwrap().iter().any(|&s| s != 0));
    f.bytes[f.voice + 10] = 1;
    e.update(&f.bytes, 4096, &mut mem).unwrap();
    let ack = e.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&ack, f.status), 0);
    assert_eq!(u32_at(&ack, f.status + 8), 1);
}

// Eight predictor pairs, two starting histories and 480 encoded samples.
// Each frame contains one predictor/scale byte and fourteen signed nibbles.
fn adpcm() -> (Frame, Ram) {
    let mut f = Frame::new(1);
    let mut ram = Ram::tone(0);
    f.bytes[f.voice + 11] = 6;
    for (off, n) in [
        (0x48, 0x1400),
        (0x50, 32),
        (0x68, 275),
        (0x80, 0x1500),
        (0x88, 6),
    ] {
        word(&mut f.bytes, f.voice + off, n);
    }
    // Predictor zero, scale 9. Signed nibbles 4 and -2.
    for block in ram.data[..275].chunks_mut(8) {
        block[0] = 9;
        block[1..].fill(0x4e);
    }
    (f, ram)
}

#[test]
fn gc_adpcm_plays_from_a_snapshot_and_consumes_the_partial_last_frame() {
    let mut engine = Engine::new(config(1)).unwrap();
    let (mut f, mut mem) = adpcm();
    engine.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(mem.reads, 3);
    f.sent();
    mem.data.fill(255);
    engine.render().unwrap();
    let middle = engine.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&middle, f.status), 240);
    assert_eq!(u32_at(&middle, f.status + 8), 0);
    let last = engine.render().unwrap();
    for pair in last.as_chunks::<4>().0 {
        assert_eq!(*pair, [2048, 1024, -1024, -512]);
    }
    let end = engine.update(&f.bytes, 4096, &mut mem).unwrap();
    assert_eq!(u64_at(&end, f.status), 480);
    assert_eq!(u32_at(&end, f.status + 8), 1);
    assert_eq!(mem.reads, 3);
    assert_eq!(engine.render().unwrap(), [0; SAMPLES]);
}

#[test]
fn a_mid_frame_loop_reloads_its_initial_prediction_and_history() {
    let mut engine = Engine::new(config(1)).unwrap();
    let (mut f, mut mem) = adpcm();
    // 3 samples per pass starting at the low nibble. The first header
    // belongs to data preceding the requested start and is not referenced.
    word(&mut f.bytes, f.voice + 0x70, 1);
    word(&mut f.bytes, f.voice + 0x74, 4);
    f.bytes[f.voice + 0x78] = 1;
    mem.data[..3].copy_from_slice(&[0xf0, 0x01, 0x21]);
    mem.data[0x400..0x402].copy_from_slice(&2048i16.to_le_bytes());
    mem.data[0x500..0x506].copy_from_slice(&[1, 0, 100, 0, 0, 0]);
    engine.update(&f.bytes, 4096, &mut mem).unwrap();
    mem.data.fill(0);
    engine.render().unwrap();
    let block = engine.render().unwrap();
    for triple in block.as_chunks::<6>().0 {
        assert_eq!(*triple, [102, 51, 106, 53, 108, 54]);
    }
}

#[test]
fn invalid_adpcm_tables_and_bad_last_frames_are_rejected_before_playback() {
    let mut engine = Engine::new(config(1)).unwrap();
    for (off, value) in [
        (0x48, 0x2000),
        (0x50, 30),
        (0x50, 0),
        (0x68, 274),
        (0x80, 0x1ffd),
        (0x88, 5),
    ] {
        let (mut f, mut mem) = adpcm();
        word(&mut f.bytes, f.voice + off, value);
        assert!(
            engine.update(&f.bytes, 4096, &mut mem).is_err(),
            "offset {off:x}"
        );
        assert_eq!(mem.reads, 0);
        assert!(engine.pools.iter().all(Option::is_none));
    }
    for offset in [272, 0x500] {
        let (f, mut mem) = adpcm();
        mem.data[offset] = 0x80;
        assert_eq!(engine.update(&f.bytes, 4096, &mut mem), Err(Error::Update));
        assert_eq!(engine.render().unwrap(), [0; SAMPLES]);
    }
    let (f, mut mem) = adpcm();
    engine.update(&f.bytes, 4096, &mut mem).unwrap();
    assert!(engine.render().unwrap().iter().any(|&s| s != 0));
}

#[test]
fn side_data_cannot_be_detached_until_the_last_adpcm_sample_is_consumed() {
    struct ExtraPool(Ram);
    impl Memory for ExtraPool {
        fn readable(&self, r: GuestRange) -> bool {
            self.0.readable(r)
                || GuestRange {
                    address: 0x3000,
                    size: 0x1000,
                }
                .contains(r)
        }
        fn read(&mut self, a: u64, dst: &mut [u8]) -> bool {
            self.0.read(if a >= 0x3000 { a - 0x2000 } else { a }, dst)
        }
    }
    for offset in [0x48, 0x80] {
        let mut engine = Engine::new(config(1)).unwrap();
        let (mut f, mem) = adpcm();
        let mut mem = ExtraPool(mem);
        let at = f.voice + offset;
        let target = 0x2000 + u32_at(&f.bytes, at);
        word(&mut f.bytes, at, target);
        word(&mut f.bytes, 0x70, 0x3000);
        word(&mut f.bytes, 0x78, 0x1000);
        word(&mut f.bytes, 0x80, 4);
        engine.update(&f.bytes, 4096, &mut mem).unwrap();
        f.sent();
        word(&mut f.bytes, 0x80, 2);
        assert_eq!(engine.update(&f.bytes, 4096, &mut mem), Err(Error::Memory));
        engine.render().unwrap();
        engine.render().unwrap();
        let ack = engine.update(&f.bytes, 4096, &mut mem).unwrap();
        assert_eq!(u32_at(&ack, 0x50), 3);
    }
}
