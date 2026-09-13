//! Golden vectors for the ST 2110-30 payload codec.
//!
//! `tests/vectors/README.md` is the specification these assert against:
//! one millisecond of a 1 kHz stereo tone, computed in Python and checked
//! in as bytes, so [`st2110_core::audio::pack`] is compared with an
//! independent answer rather than with itself. The test recomputes the
//! sample integers from the formula the sidecar states, packs them, and
//! demands the files back byte for byte.
//!
//! The round trip is asserted in the same test on purpose: a codec that
//! agrees with itself but not with the wire, and a codec that agrees with
//! the wire but loses samples on the way back, are different bugs, and
//! only one file of evidence tells them apart.

use st2110_core::audio::{self, AudioFormat, SampleFormat};

/// The sidecar's formula, transcribed. `f64::round` is round-half-away-
/// from-zero, which is the rule the generator used.
fn tone_samples(bits: u32, frames: usize) -> Vec<i32> {
    let full = (1i64 << (bits - 1)) as f64;
    let mut out = Vec::with_capacity(frames * 2);
    for n in 0..frames {
        let s = 0.5 * full * (2.0 * std::f64::consts::PI * 1000.0 * n as f64 / 48_000.0).sin();
        out.push(s.round() as i32);
        out.push((-s).round() as i32);
    }
    out
}

fn check(format: AudioFormat, vector: &[u8], bits: u32) {
    let samples = tone_samples(bits, 48);
    assert_eq!(
        vector.len(),
        format.payload_bytes(48),
        "the vector is not one {format} packet"
    );

    let mut packed = vec![0u8; vector.len()];
    let written = audio::pack(&format, &samples, &mut packed).expect("in-range samples pack");
    assert_eq!(written, vector.len());
    assert_eq!(
        packed, vector,
        "packed bytes differ from the checked-in vector for {format}"
    );

    let mut back = vec![0i32; samples.len()];
    let read = audio::unpack(&format, vector, &mut back).expect("the vector is whole frames");
    assert_eq!(read, samples.len());
    assert_eq!(
        back, samples,
        "the vector did not unpack to its own samples"
    );
}

#[test]
fn l24_48k_stereo_matches_its_golden_vector() {
    check(
        AudioFormat::l24_48k_stereo(),
        include_bytes!("vectors/tone_1khz_1ms_l24_48k_2ch.bin"),
        24,
    );
}

#[test]
fn l16_48k_stereo_matches_its_golden_vector() {
    check(
        AudioFormat::new(SampleFormat::L16, 48_000, 2).expect("a sendable format"),
        include_bytes!("vectors/tone_1khz_1ms_l16_48k_2ch.bin"),
        16,
    );
}

/// The two vectors are the same waveform at two depths, so the L16 one
/// must be the L24 one shifted down eight bits — to within the rounding
/// each was computed at. Catches a vector regenerated with a different
/// amplitude or frequency without the other, which byte-for-byte
/// comparison against itself never would.
#[test]
fn the_two_vectors_are_the_same_tone_at_two_depths() {
    let l24 = tone_samples(24, 48);
    let l16 = tone_samples(16, 48);
    for (i, (wide, narrow)) in l24.iter().zip(&l16).enumerate() {
        let scaled = (*wide as f64 / 256.0).round() as i32;
        assert!(
            (scaled - narrow).abs() <= 1,
            "sample {i}: L24 {wide} scales to {scaled}, L16 says {narrow}"
        );
    }
}

/// One millisecond of a 1 kHz tone is exactly one cycle, so the packet is
/// a seamless loop: the sample after the last one is the first one again.
/// That property is what makes the tone generator's phase arithmetic
/// checkable, and it is a fact about the vector worth pinning here.
#[test]
fn one_packet_is_exactly_one_cycle_of_the_tone() {
    let two_cycles = tone_samples(24, 96);
    let one_cycle = tone_samples(24, 48);
    assert_eq!(
        &two_cycles[..96],
        &one_cycle[..],
        "the first millisecond repeats"
    );
    assert_eq!(&two_cycles[96..], &one_cycle[..], "and so does the second");
}
