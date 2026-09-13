//! Where a sender's audio samples come from.
//!
//! # Why this is a function and not a queue
//!
//! Video enters a sender through a bounded queue ([`Sender::submit`]),
//! because a video producer has a *frame* — an object that exists, that
//! took work to make, and that the media clock decides when to send. Audio
//! has no such object. A 2110-30 sender emits a packet every millisecond
//! forever, and what belongs in packet `j` is entirely determined by where
//! `j` sits on the media clock.
//!
//! So audio is pulled, not pushed: the session asks an [`AudioSource`] for
//! the samples beginning at absolute sample frame `at`, and `at` is derived
//! from the session's own epoch — *the same epoch the video grid is derived
//! from*. That is what "time-aligned to the same media clock" means
//! concretely, and it falls out of the shape of the interface rather than
//! having to be arranged: a generator that is a pure function of `at`
//! cannot drift from the video it accompanies, because both are functions
//! of one number.
//!
//! It also removes a whole class of failure. A queue would need a producer
//! keeping up to the millisecond, an underrun policy, and a decision about
//! what to send when it misses — and "what to send" for audio is a click.
//!
//! # What a source may do
//!
//! It is called on the sender thread, once per packet, with a buffer that
//! was allocated when the session started. So the hot-path rules apply:
//! no allocation, no locks, no blocking, no syscalls. Generating samples
//! arithmetically (a tone, silence, a file already in memory) is what this
//! is for.
//!
//! [`Sender::submit`]: crate::Sender::submit

/// A sender's audio essence, as a function of position in the stream.
///
/// Implement this to be a 2110-30 source. `lunalux-pattern`'s tone
/// generator is the reference implementation; [`Silence`] is what a sender
/// configured with an audio essence and given no source emits, which is a
/// perfectly valid stream and not an error.
pub trait AudioSource: Send {
    /// Fill `samples` with the audio beginning at absolute sample frame
    /// `at`.
    ///
    /// `samples` is channel-interleaved and exactly
    /// `sample_frames × channels` long, so `samples[i * channels + c]` is
    /// channel `c` of sample frame `at + i`. Values must be inside the
    /// wire format's range (`st2110_core::audio::SampleFormat::range`);
    /// one that is not is counted as a packetize error rather than
    /// clipped, because clipping is a decision about someone's audio.
    ///
    /// `at` counts sample frames from the session's media-clock epoch and
    /// is exact — never accumulated — so a source that is a pure function
    /// of it stays in step with the video essence indefinitely.
    fn fill(&mut self, at: u64, samples: &mut [i32]);
}

/// Digital silence: what a sender with an audio essence and no source
/// emits.
///
/// Deliberately a real stream rather than an absence of one. A receiver
/// that has been handed an SDP with an `m=audio` section should find
/// packets on that port, arriving on the grid the description promised; a
/// sender that quietly emitted nothing would look, from the far end,
/// exactly like a sender that had failed.
#[derive(Debug, Default, Clone, Copy)]
pub struct Silence;

impl AudioSource for Silence {
    fn fill(&mut self, _at: u64, samples: &mut [i32]) {
        samples.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_is_zeroes_wherever_it_is_asked_from() {
        let mut source = Silence;
        let mut samples = [7i32; 8];
        source.fill(0, &mut samples);
        assert_eq!(samples, [0; 8]);
        source.fill(48_000 * 3600, &mut samples);
        assert_eq!(samples, [0; 8], "an hour in, still silence");
    }

    /// The property the whole interface exists for: a source that is a
    /// pure function of `at` produces the same audio for a position
    /// however the session arrived at it, so two essences derived from one
    /// epoch cannot drift apart.
    #[test]
    fn a_pure_source_answers_only_to_its_position() {
        struct Ramp;
        impl AudioSource for Ramp {
            fn fill(&mut self, at: u64, samples: &mut [i32]) {
                for (i, s) in samples.iter_mut().enumerate() {
                    *s = (at as i32).wrapping_add(i as i32);
                }
            }
        }
        let mut a = Ramp;
        let mut b = Ramp;
        let (mut first, mut second) = ([0i32; 4], [0i32; 4]);
        // One source walked there packet by packet, the other jumped.
        for at in (0..96).step_by(4) {
            a.fill(at, &mut first);
        }
        b.fill(92, &mut second);
        assert_eq!(first, second);
    }
}
