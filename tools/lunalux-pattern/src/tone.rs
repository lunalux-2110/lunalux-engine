//! The ST 2110-30 tone generator: `pattern tone`, and the `--with-tone`
//! companion to every video pattern.
//!
//! # A tone is a function of position, not a stream of samples
//!
//! `lunalux_stream::AudioSource` asks for the samples beginning at absolute
//! sample frame `at`, and that is the whole interface — see its module docs
//! for why. What it buys here is the property the M5-01 brief actually asks
//! for: the tone is *time-aligned to the same media clock* as the video,
//! not approximately and not by being started at the same moment, but
//! because both are functions of one epoch. `pattern grid --with-tone` run
//! for eight hours has the same relationship between picture and sound in
//! the eighth hour as in the first.
//!
//! # Exact phase, forever
//!
//! The naive `sin(2*pi*f*at/rate)` loses precision as `at` grows: eight
//! hours at 48 kHz is 1.4 billion sample frames, and an f64 angle of
//! ~10^10 radians has about five decimal digits left. So the position is
//! reduced modulo the sample rate first. That is exact rather than
//! approximate for a whole number of hertz — `f` cycles fit into `rate`
//! samples with nothing left over, and sine is 2π-periodic — which is why
//! [`Tone::new`] takes an integer frequency and refuses zero.
//!
//! # What it sounds like
//!
//! A sine at [`DEFAULT_FREQ_HZ`] and half of digital full scale, with odd
//! channels in antiphase. Half scale rather than full leaves headroom on
//! both sides, so no sample lands on the asymmetric `-full` bound by
//! accident and a downstream device's meters read a sensible -6 dBFS.
//! Antiphase rather than a copy makes a channel-order mistake audible and
//! visible: two channels that should cancel and do not are a wiring fault,
//! where two identical channels look correct however they are ordered.
//!
//! The same waveform is pinned by `st2110-core`'s golden vectors
//! (`crates/st2110-core/tests/vectors/README.md`), and independently
//! transcribed by the loopback acceptance test, so there are three
//! statements of it and they are checked against each other rather than
//! derived from each other.

use lunalux_stream::AudioSource;
use st2110_core::audio::AudioFormat;

/// The tone an operator means when they say "send a tone": 1 kHz, the
/// broadcast line-up reference.
pub const DEFAULT_FREQ_HZ: u32 = 1000;

/// Default amplitude as a fraction of digital full scale — -6 dBFS.
pub const DEFAULT_AMPLITUDE: f64 = 0.5;

/// A sine tone, as a pure function of position in the stream.
#[derive(Debug, Clone, Copy)]
pub struct Tone {
    freq_hz: u32,
    sample_rate: u32,
    channels: u16,
    /// Peak sample value: `amplitude × full scale`, precomputed.
    peak: f64,
    /// The wire format's representable range. Two's complement is not
    /// symmetric — L24 runs to +8388607 and −8388608 — so a sine at full
    /// amplitude reaches a positive value that cannot be encoded. See
    /// [`Tone::sample_at`].
    min: i32,
    max: i32,
    /// Every channel the same and in phase, instead of the default
    /// odd-channels-in-antiphase. The antiphase line-up signal exists to
    /// make a wiring mistake audible — but two antiphase channels summed
    /// by a mono monitor are *silence*, which reads as "no audio" to an
    /// operator doing a presence check (it did, on the bench, 2026-09-21).
    /// A presence/sync tone must be the audible one; see
    /// [`sync_test::Blips`], which made the same choice for the same
    /// reason.
    in_phase: bool,
}

impl Tone {
    /// A tone at `freq_hz` and `amplitude` (a fraction of full scale) for
    /// this format.
    ///
    /// Refuses what it cannot generate honestly rather than clamping:
    /// a zero frequency is not a tone, a frequency above Nyquist is an
    /// alias of a lower one and would be a lie about what is on the wire,
    /// and an amplitude over 1.0 would clip every peak into the flat top
    /// that `st2110_core::audio::pack` correctly refuses.
    pub fn new(format: &AudioFormat, freq_hz: u32, amplitude: f64) -> Result<Self, String> {
        if freq_hz == 0 {
            return Err("--freq must be at least 1 Hz: zero is silence, not a tone".to_string());
        }
        if freq_hz * 2 > format.sample_rate {
            return Err(format!(
                "--freq {freq_hz} is above the Nyquist limit of {} Hz for a {} Hz essence: what \
                 would go on the wire is a different, lower tone",
                format.sample_rate / 2,
                format.sample_rate
            ));
        }
        if !(amplitude > 0.0 && amplitude <= 1.0) {
            return Err(format!(
                "--amplitude {amplitude} is not a fraction of full scale in (0, 1]"
            ));
        }
        let (min, max) = format.sample.range();
        Ok(Self {
            freq_hz,
            sample_rate: format.sample_rate,
            channels: format.channels,
            peak: amplitude * f64::from(format.sample.full_scale()),
            min,
            max,
            in_phase: false,
        })
    }

    /// Every channel the same and in phase — the presence-check shape,
    /// audible on any monitor including one that sums a pair to mono.
    /// The default (odd channels in antiphase) is the wiring diagnostic.
    pub fn in_phase(mut self) -> Self {
        self.in_phase = true;
        self
    }

    /// Channel 0's sample at absolute sample frame `at`.
    ///
    /// `at % sample_rate` first — see the module docs on exact phase.
    ///
    /// The clamp at the end is the one place this generator rounds toward
    /// the wire rather than toward the maths, and it is worth being
    /// explicit about why. Amplitude is a fraction of *full scale*, which
    /// for L24 is 8388608 — but two's complement can encode +8388607 and
    /// −8388608, so a sine at amplitude 1.0 asks for a positive peak that
    /// has no encoding. One code of a single sample per cycle is the
    /// smallest possible answer; the alternatives are scaling the whole
    /// waveform down by a code (which would put this generator's output a
    /// count away from the golden vectors' documented formula) or
    /// forbidding amplitude 1.0 (which would be an odd thing to refuse of
    /// a test-signal generator). Nothing here clips *someone else's*
    /// audio: `st2110_core::audio::pack` still refuses an out-of-range
    /// sample, which is why this must not hand it one.
    pub fn sample_at(&self, at: u64) -> i32 {
        let n = (at % u64::from(self.sample_rate)) as f64;
        let phase =
            2.0 * std::f64::consts::PI * f64::from(self.freq_hz) * n / f64::from(self.sample_rate);
        // `f64::round` is round-half-away-from-zero, which is the rule the
        // golden vectors were generated with.
        let value = (self.peak * phase.sin()).round() as i32;
        value.clamp(self.min, self.max)
    }
}

impl AudioSource for Tone {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        let channels = self.channels as usize;
        for (frame, chunk) in samples.chunks_mut(channels).enumerate() {
            let value = self.sample_at(at + frame as u64);
            for (channel, slot) in chunk.iter_mut().enumerate() {
                // Odd channels in antiphase, so a channel-order mistake is
                // a sign flip rather than a plausible waveform. Clamped
                // again on the way out, because two's complement is
                // asymmetric in the other direction too: the negation of
                // the lowest encodable sample is one code past the highest.
                // In-phase mode skips the flip: a presence tone has to be
                // audible even summed to mono.
                *slot = if self.in_phase || channel % 2 == 0 {
                    value
                } else {
                    value.saturating_neg().clamp(self.min, self.max)
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::audio::SampleFormat;

    fn stereo() -> AudioFormat {
        AudioFormat::l24_48k_stereo()
    }

    fn tone() -> Tone {
        Tone::new(&stereo(), DEFAULT_FREQ_HZ, DEFAULT_AMPLITUDE).expect("a 1 kHz tone")
    }

    /// The waveform `st2110-core`'s golden vectors pin, transcribed from
    /// the same formula. If this drifts, one of the three statements of
    /// the tone has moved without the others.
    #[test]
    fn the_first_millisecond_is_the_golden_vector() {
        let mut tone = tone();
        let mut samples = [0i32; 96];
        tone.fill(0, &mut samples);

        let mut expected = vec![0u8; 288];
        st2110_core::audio::pack(&stereo(), &samples, &mut expected).expect("in range");
        assert_eq!(
            expected,
            include_bytes!(
                "../../../crates/st2110-core/tests/vectors/tone_1khz_1ms_l24_48k_2ch.bin"
            )
        );
    }

    /// The property the whole design rests on: the samples for a position
    /// do not depend on how the generator got there.
    #[test]
    fn the_tone_is_a_pure_function_of_position() {
        let mut walked = tone();
        let mut jumped = tone();
        let (mut a, mut b) = ([0i32; 96], [0i32; 96]);
        for at in (0..48_000 * 7).step_by(48) {
            walked.fill(at, &mut a);
        }
        jumped.fill(48_000 * 7 - 48, &mut b);
        assert_eq!(a, b);
    }

    /// An hour in, the phase is still exactly the phase — which is the
    /// point of reducing the position modulo the sample rate.
    #[test]
    fn phase_stays_exact_however_long_the_stream_runs() {
        let tone = tone();
        let hour = 48_000u64 * 3_600;
        for offset in 0..48 {
            assert_eq!(
                tone.sample_at(hour + offset),
                tone.sample_at(offset),
                "sample {offset} of the hour is not sample {offset} of the first second"
            );
        }
    }

    /// One millisecond of 1 kHz is exactly one cycle, so a packet is a
    /// seamless loop and the tone has no discontinuity at any packet
    /// boundary.
    #[test]
    fn a_1khz_tone_repeats_every_packet_at_the_default_packet_time() {
        let tone = tone();
        for n in 0..48 {
            assert_eq!(tone.sample_at(n), tone.sample_at(n + 48));
        }
    }

    #[test]
    fn channels_alternate_phase_so_a_wiring_mistake_shows() {
        let mut tone = tone();
        let mut samples = [0i32; 8];
        tone.fill(12, &mut samples);
        for pair in samples.chunks(2) {
            assert_eq!(
                pair[0], -pair[1],
                "channel 1 is not the inverse of channel 0"
            );
        }
        assert!(
            samples.iter().any(|s| *s != 0),
            "sample frame 12 of a 1 kHz tone is not a zero crossing"
        );
    }

    #[test]
    fn in_phase_puts_the_same_sample_on_every_channel() {
        // The presence-check shape: a pair summed to mono must NOT cancel.
        // (The antiphase default read as "no audio" on a mono-summed SDI
        // monitor at the bench, 2026-09-21.)
        let mut tone = tone().in_phase();
        let mut samples = [0i32; 8];
        tone.fill(12, &mut samples);
        for pair in samples.chunks(2) {
            assert_eq!(pair[0], pair[1], "in-phase channels must be identical");
        }
        assert!(
            samples.iter().any(|s| *s != 0),
            "sample frame 12 of a 1 kHz tone is not a zero crossing"
        );
    }

    /// Every sample must be inside the wire format's range, or the sender
    /// counts a packetize error rather than sending the packet. Full
    /// amplitude is the case that finds it: a sine at 1.0 reaches a
    /// positive peak two's complement has no code for.
    #[test]
    fn full_amplitude_still_fits_the_wire_format() {
        for format in [
            AudioFormat::l24_48k_stereo(),
            AudioFormat::new(SampleFormat::L16, 48_000, 2).unwrap(),
        ] {
            let mut tone = Tone::new(&format, 997, 1.0).expect("full scale is allowed");
            let mut samples = vec![0i32; 48 * 2];
            let (min, max) = format.sample.range();
            for packet in 0..1000u64 {
                tone.fill(packet * 48, &mut samples);
                assert!(
                    samples.iter().all(|s| *s >= min && *s <= max),
                    "{format} produced a sample outside {min}..={max}"
                );
            }
        }
    }

    /// Refusals name what to change, in the operator's own units.
    #[test]
    fn what_cannot_be_generated_is_refused_by_name() {
        let format = stereo();
        assert!(Tone::new(&format, 0, 0.5).unwrap_err().contains("--freq"));
        let err = Tone::new(&format, 30_000, 0.5).unwrap_err();
        assert!(err.contains("Nyquist"), "{err}");
        assert!(err.contains("24000"), "{err}");
        assert!(Tone::new(&format, 1000, 0.0)
            .unwrap_err()
            .contains("--amplitude"));
        assert!(Tone::new(&format, 1000, 1.5).is_err());
    }
}
