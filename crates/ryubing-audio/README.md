# ryubing-audio

Standalone, dependency-free Rust 2024 library ported from the Ryubing audio renderer. See LICENSE for the original notice. Use as a local path dependency with Rust 1.85 or newer.

```rust
use ryubing_audio::{Mixer, Quality, Source, Voice, Wave};

fn example() -> ryubing_audio::Result<()> {
    let pcm = [100_i16, 200, -100, -200];
    let mut wave = Wave::new(Source::Pcm16(&pcm, 1), 0..pcm.len());
    wave.repeats = None;
    let waves = [wave];
    let mut voices = [Voice::new(&waves, 0, 32000)];
    voices[0].quality = Some(Quality::Default);
    let mut mixer = Mixer::default();
    let mut left = [0.0; 160];
    let mut right = [0.0; 160];
    for _ in 0..2 {
        mixer.render(48000, &mut voices, &mut left, &mut right)?;
        // Consume the planar f32 buffers here. Units are PCM16, without clipping.
    }
    mixer.retire(&mut voices[0].state)?;
    mixer.render(48000, &mut [], &mut left, &mut right)
}
```

## Using the port

- One voice selects one interleaved PCM16 or normalized float channel (1–6 channels), or one Nintendo DSP ADPCM stream. For stereo input use two voices with independent sends. Both sends default to unity. Float decoding multiplies by 32767, saturates and truncates.
- Wave ranges are absolute frames with exclusive ends. Set repeats to the number of **additional** passes or None for infinite playback. A zero loop endpoint selects the original range. ADPCM uses 14 samples per 8 bytes, signed Q11 predictor pairs and saturating history. Supply context for partial frames. At a repeat, loop_context overrides context. With neither supplied, history carries forward.
- Keep voices and mixer across calls. Stream.index advances through the supplied playlist. To refill after exhaustion, replace the playlist and reset index to zero, retaining the remaining state. Short reads feed silence through the chain. Check state.starved and stream.consumed. End-of-stream resets the played counter.
- Render replaces equal-length stereo buffers at 32 or 48 kHz. It decodes, optionally resamples, applies volume, runs up to two Q14 direct-form stages, adds ramped sends and applies signed depop. Call retire when removing a voice. Ramp(start, end) starts at start and increments by (end − start) / block length. Update ramps for each new block. Separate kernels include transposed biquad and six-channel downmix.
- Bypass requires matching rates and unity pitch. Low uses sample selection. Default and High use all six original 128-phase Q15 curves across the two qualities. As in the scalar source, coefficients are divided by 32768 and accumulated in f32 with ties-to-even rounding. Initial history is four zeros (eight for High). Reset phase and history when changing quality. Both output length and decoded input plus history must fit 0x3f00 samples.
- Render allocates scratch space per call and commits only on success. Lower-level kernels can write a prefix before an error. Wave validation checks layout and bounds. Float values and predictor indices are checked as decoded. Invalid predictors return errors. ADPCM sums explicitly wrap at the source's 32-bit intermediate before widened rounding.

## Scope and validation

This crate processes audio samples. It uses a playlist and scalar arithmetic. Results can differ from a vectorized implementation. The [guest renderer](../ryubing-audio-renderer/), [output sessions](../ryubing-audio-out/) and [Mac output adapter](../ryubing-audio-mac/) handle separate parts of the sound path.

Run the mixer checks from the workspace root.

    cargo test --locked -p ryubing-audio --jobs 1 -- --test-threads=1

The [system checks](../../docs/CHECKS.md) use samples in memory. Listening on a Mac is still a separate step.
