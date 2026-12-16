use super::*;

#[test]
fn pcm_channels_and_truncation() -> Result<()> {
    let mut c = Context::default();
    let mut out = [0; 3];
    Source::Float(&[0., -2., 0., 0.5, 0., 2.], 2).decode(1, 0, &mut c, &mut out)?;
    assert_eq!(out, [-32768, 16383, 32767]);
    Source::Pcm16(&[1, 2, 3, 4, 5, 6, 7, 8], 2).decode(0, 1, &mut c, &mut out)?;
    assert_eq!(out, [3, 5, 7]);
    assert_eq!(pcm16(-1.0)?, -32767);
    assert_eq!(pcm_float(32767), 1.0);
    Ok(())
}

#[test]
fn odd_split_and_frame_header() -> Result<()> {
    let source = Source::Adpcm {
        bytes: &[0, 0x1f, 0x80, 0, 0, 0, 0, 0, 0x11, 0x7f],
        coefficients: &[2048, 0, 0, 0],
    };
    let mut c = Context::default();
    let mut out = [0; 16];
    source.decode(0, 0, &mut c, &mut out[..1])?;
    source.decode(0, 1, &mut c, &mut out[1..])?;
    assert_eq!(&out[..3], &[1, 0, -8]);
    assert_eq!(&out[13..], &[-8, 14, -2]);
    assert_eq!(
        c,
        Context {
            pred_scale: 17,
            history0: -2,
            history1: 14
        }
    );
    assert_eq!(adpcm_size(15)?, 10);
    Ok(())
}

#[test]
fn loop_context_and_eos() -> Result<()> {
    let mut w = Wave::new(
        Source::Adpcm {
            bytes: &[0, 0x12, 0x30],
            coefficients: &[2048, 0],
        },
        0..3,
    );
    w.repeats = Some(2);
    w.loop_frames = Some(1..3);
    w.loop_context = Some(Context {
        history0: 10,
        ..Context::default()
    });
    w.end_of_stream = true;
    let waves = [w];
    let mut stream = Stream::default();
    let mut out = [0; 7];
    assert_eq!(stream.read(&waves, 0, &mut out[..4])?, 4);
    assert_eq!(stream.loops, 1);
    assert_eq!(stream.read(&waves, 0, &mut out[4..])?, 3);
    assert_eq!(out, [1, 3, 6, 12, 15, 12, 15]);
    assert_eq!((stream.played, stream.consumed), (0, 1));
    Ok(())
}

#[test]
fn coefficient_banks_and_phase() -> Result<()> {
    let mut out = [0.0];
    let mut impulse = [0; 8];
    impulse[0] = i16::MIN;
    for (ratio, normal, high) in [(1., 68., 12.), (1.25, -3195., -418.), (1.5, -6600., 582.)] {
        for (q, expected) in [(Quality::Default, normal), (Quality::High, high)] {
            let mut phase = 0.0;
            resample(q, &impulse, ratio, &mut phase, &mut out)?;
            assert_eq!(out[0], expected);
            assert_eq!(phase, ratio - 1.);
        }
    }
    let mut phase = 1.0 / 128.0;
    resample(Quality::Default, &impulse, 1., &mut phase, &mut out)?;
    assert_eq!(out, [200.]);
    Ok(())
}

#[test]
fn ramps_filter_and_downmix() -> Result<()> {
    let mut x = [5.; 4];
    volume(&mut x, Ramp(0., 1.))?;
    assert_eq!(x, [0., 1., 2., 4.]);
    let delay = Biquad([0, 16384, 0, 0, 0]);
    let mut state = [0.; 2];
    delay.filter(&mut state, &mut x)?;
    assert_eq!(x, [0., 0., 1., 2.]);
    assert_eq!(state[0], 4.);
    let mut l = [0.];
    let mut r = [0.];
    downmix(
        [&[1.], &[2.], &[3.], &[4.], &[5.], &[6.]],
        [1., 1., 0.5, 0.],
        &mut l,
        &mut r,
    )?;
    assert_eq!((l, r), ([6.], [7.]));
    Ok(())
}

#[test]
fn block_history_and_starvation() -> Result<()> {
    let waves = [Wave::new(Source::Pcm16(&[10, 20, 30], 1), 0..3)];
    let mut voices = [Voice::new(&waves, 0, 24000)];
    voices[0].quality = Some(Quality::Low);
    let mut m = Mixer::default();
    let mut l = [0.; 8];
    let mut r = [0.; 8];
    m.render(48000, &mut voices, &mut l, &mut r)?;
    assert_eq!(l, [0.; 8]);
    assert!(voices[0].state.starved);
    m.render(48000, &mut voices, &mut l, &mut r)?;
    assert_eq!(r, [10., 10., 20., 20., 30., 30., 0., 0.]);
    Ok(())
}

#[test]
fn stereo_and_retirement() -> Result<()> {
    let waves = [Wave::new(Source::Pcm16(&[100, -100], 2), 0..1)];
    let mut voices = [Voice::new(&waves, 0, 48000), Voice::new(&waves, 1, 48000)];
    voices[0].sends[1] = Ramp(0., 0.);
    voices[1].sends[0] = Ramp(0.5, 0.5);
    let mut m = Mixer::default();
    let mut l = [0.];
    let mut r = [0.];
    m.render(48000, &mut voices, &mut l, &mut r)?;
    assert_eq!((l, r), ([50.], [-100.]));
    m.retire(&mut voices[1].state)?;
    m.render(48000, &mut [], &mut l, &mut r)?;
    assert_eq!((l, r), ([-48.], [-96.]));
    Ok(())
}

#[test]
fn hostile_sources() {
    let mut c = Context::default();
    let mut out = [0];
    for channels in [0, 7, usize::MAX] {
        assert_eq!(
            Source::Pcm16(&[0], channels).decode(0, 0, &mut c, &mut out),
            Err(Error::Channel)
        );
    }
    let bad = Source::Adpcm {
        bytes: &[0xf0, 0],
        coefficients: &[0; 16],
    };
    assert_eq!(bad.decode(0, 0, &mut c, &mut out), Err(Error::Predictor));
    assert_eq!(bad.decode(0, 2, &mut c, &mut out), Err(Error::Short));
    assert_eq!(
        bad.decode(0, usize::MAX, &mut c, &mut out),
        Err(Error::Overflow)
    );
    assert_eq!(pcm16(f32::NAN), Err(Error::NonFinite));
    assert_eq!(Wave::new(bad, 0..0).validate(0), Err(Error::Range));
}

#[test]
fn invalid_resampling() {
    for ratio in [0., -1., f32::NAN, f32::INFINITY, f32::MAX] {
        assert!(resample(Quality::High, &[0; 8], ratio, &mut 0., &mut [0.]).is_err());
    }
    assert_eq!(
        resample(Quality::High, &[0; 7], 1., &mut 0., &mut [0.]),
        Err(Error::Short)
    );
    assert_eq!(
        resample(Quality::Low, &[1], 1., &mut 1., &mut [0.]),
        Err(Error::Rate)
    );
}

#[test]
fn rejected_second_voice_rolls_back_first() {
    let waves = [Wave::new(Source::Pcm16(&[8], 1), 0..1)];
    let mut voices = [Voice::new(&waves, 0, 48000), Voice::new(&waves, 1, 48000)];
    let mut mixer = Mixer::default();
    let mut l = [9.];
    let mut r = [7.];
    assert_eq!(
        mixer.render(48000, &mut voices, &mut l, &mut r),
        Err(Error::Channel)
    );
    assert_eq!((l, r), ([9.], [7.]));
    assert_eq!(voices[0].state, State::default());
}
