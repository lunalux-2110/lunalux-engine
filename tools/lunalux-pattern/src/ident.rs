//! The per-channel identification signal: `--with-tone --tone-ident`.
//!
//! # What it is for
//!
//! A steady tone on every channel proves audio is *present* and says
//! nothing about *which channel is which*. At the bench on 2026-09-21 the
//! Blackmagic converter embedded our audio at an unexplained +2 channel
//! offset — stream channel 1 came out of SDI channel 3 — and with the same
//! tone everywhere the offset could only be inferred from where the
//! silence was. This signal makes the question answerable by ear:
//! **channel *n* announces itself as *n* counted beeps**, so hearing three
//! beeps on SDI 3 while the stream's channel 1 is the one counting is a
//! measurement, not a deduction.
//!
//! # The scheme
//!
//! Channels take turns. Channel *n* sounds *n* short pips, then rests
//! while every other channel takes its turn, then the whole cycle repeats
//! after a longer rest:
//!
//! ```text
//!   ch1: *            ch2: * *          ch3: * * *        ...  [rest]
//!        |---slot 1---|---- slot 2 ----|----- slot 3 -----|
//! ```
//!
//! Only one channel is ever sounding, which is what lets a single monitor
//! — mono, stereo, one pair at a time — pick each channel out in turn.
//! The first pip of every count is an octave above the rest, so the ear
//! knows where a count *starts*; without it, a listener joining mid-burst
//! cannot tell four beeps from the tail of six.
//!
//! Slots are as long as their count needs and no longer, rather than all
//! being sized for the highest channel. Equal slots would make a 64-channel
//! cycle four times longer for no gain, since 63 of every 64 slots would
//! be mostly silence.
//!
//! # Exact phase, forever — and in phase within a count
//!
//! Like [`crate::tone::Tone`] and [`crate::sync_test::Blips`], this is a
//! pure function of the absolute sample frame: the position is reduced
//! modulo the cycle length first, and each pip's phase is measured from
//! its *own* onset, so a pip an hour in is the same samples as the first
//! one. See `tone.rs`'s module docs for why that property is the whole
//! design.
//!
//! # The eye counts what the ear could not (AUD-02)
//!
//! At the bench on 2026-09-23 this signal worked and was still useless:
//! the beeps were correct, and a person listening to them could not
//! reliably count four against five. So the count is now *also* a picture.
//! [`Ident::slot_at`] reads the same slot clock the samples are generated
//! from and answers the two questions a video overlay needs — which
//! channel is announcing itself, and whether its numeral is lit this
//! instant — and `crate::channel_ident` draws that numeral, large, in the
//! middle of the frame. Channel 4 shows a `4` and blinks it four times,
//! one blink per beep.
//!
//! One clock, read two ways, is the whole point: a numeral derived from
//! anything but the audio's own schedule could disagree with the beeps,
//! and a channel map measured against a lying numeral is worse than no
//! measurement. The tempo slowed to [`PIP_PERIOD_MS`] to make both
//! countable.
//!
//! Every pip is generated in positive phase — never the odd-channel
//! antiphase of the line-up tone. Two antiphase channels summed by a mono
//! monitor are silence, which reads as "no audio" (the trap found on the
//! bench the same day, documented in `tone.rs`). Here the channels are
//! staggered so no two ever sum anyway, but the rule still holds for the
//! pair-summing monitors this signal is meant to be heard on.

use lunalux_stream::AudioSource;
use st2110_core::audio::AudioFormat;

/// How long one pip sounds, in milliseconds.
pub const PIP_MS: u64 = 60;
/// Silence between one pip and the next *within* a count, in
/// milliseconds. Pip plus gap is [`PIP_PERIOD_MS`], the tempo the whole
/// signal — ear and eye — is counted at.
pub const PIP_GAP_MS: u64 = 240;
/// One beat of the count: a pip and the silence after it, 300 ms, so a
/// count runs at three and a third beats a second.
///
/// **This is the number the bench changed.** AUD-01 ran at 150 ms — six
/// and a half beats a second — which kept a 16-channel cycle under half a
/// minute and was, at the bench on 2026-09-23, uncountable: the owner
/// could not reliably tell four beeps from five, so the channel map could
/// not be read and the +2 offset stayed a hypothesis. Slowing to 300 ms
/// roughly doubles the cycle (28 s to 54 s at 16 channels) and is the
/// trade AUD-02 asks for in writing: legibility beats speed, because a
/// fast signal nobody can count measures nothing.
///
/// It is also the visual ident's blink rate — [`Ident::slot_at`] lights
/// the on-screen numeral for the first half of every beat — so the number
/// on the picture and the beep in the monitor are the same clock, and
/// slowing one slows both.
pub const PIP_PERIOD_MS: u64 = PIP_MS + PIP_GAP_MS;
/// Silence after a channel's count, before the next channel starts.
/// Comfortably longer than a whole beat, so the end of a count is never
/// mistaken for a pause inside one — and long enough that the numeral
/// goes dark for an unmistakable beat before the next one appears.
pub const CHANNEL_GAP_MS: u64 = 700;
/// Silence after the last channel, before the cycle repeats. Longer again,
/// so someone listening to every channel summed hears where the sequence
/// begins.
pub const CYCLE_REST_MS: u64 = 1500;

/// The pacing the bench asked for, guarded where nobody can miss it: a
/// beat slower than a quarter of a second, and channels separated by more
/// than a whole beat so two counts never run together.
///
/// AUD-01's 150 ms beat was correct and uncountable (bench, 2026-09-23),
/// which is the entire reason AUD-02 exists. Anyone speeding it back up
/// has to delete this and read why.
const _: () = assert!(
    PIP_PERIOD_MS >= 250,
    "the beat must be slow enough for a person to count"
);
const _: () = assert!(
    CHANNEL_GAP_MS > PIP_PERIOD_MS,
    "the gap between channels must outlast a beat, or two counts run together"
);

/// Attack and release ramp on each pip, in milliseconds — the same
/// quarter-millisecond raised cosine `sync_test` uses, and for the same
/// reason: a hard edge on a sine is a broadband click, and a click is not
/// a countable beep.
const RAMP_MS: f64 = 0.25;

/// The slot clock at one instant, as the video overlay needs it: the
/// channel that is announcing itself, and whether its numeral is lit.
///
/// Returned by [`Ident::slot_at`]. There is no variant for "between
/// counts" — that is `None`, because a numeral for a channel that is not
/// sounding is exactly the lie this signal exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// The channel announcing itself, numbered from **one**: the numeral
    /// to put on the screen and the number to write in the channel map.
    pub channel: u16,
    /// Whether the numeral is lit at this instant. One lit run per pip,
    /// so channel *n*'s numeral blinks *n* times.
    pub lit: bool,
}

/// The channel identification signal, as a pure function of position.
#[derive(Debug, Clone, Copy)]
pub struct Ident {
    sample_rate: u32,
    channels: u16,
    /// Sample frames one pip sounds for.
    pip_samples: u64,
    /// Sample frames from one pip's onset to the next one's.
    pip_period: u64,
    /// Sample frames the on-screen numeral stays lit after a pip's onset:
    /// half a beat, so the blink is a square wave the eye can count
    /// rather than a spark it can miss. See [`Ident::slot_at`].
    blink_samples: u64,
    /// Sample frames of silence after a count.
    channel_gap: u64,
    /// Sample frames in the whole cycle — the modulus everything is
    /// reduced by, which is what makes this exact however long the stream
    /// runs.
    cycle: u64,
    /// Attack/release length in sample frames.
    ramp_samples: u64,
    /// Pitch of every pip after the first of a count.
    freq_hz: u32,
    /// Pitch of the first pip of a count: an octave up.
    accent_freq_hz: u32,
    /// Peak sample value: `amplitude × full scale`, precomputed.
    peak: f64,
    min: i32,
    max: i32,
}

impl Ident {
    /// Build the signal for this essence, or say what cannot be built.
    ///
    /// Refusals name the flag to change in the operator's own units, this
    /// crate's habit — a channel ident that is *nearly* right would be
    /// believed, and believing a wrong channel map is the whole failure
    /// this signal exists to prevent.
    pub fn new(format: &AudioFormat, freq_hz: u32, amplitude: f64) -> Result<Self, String> {
        let rate = u64::from(format.sample_rate);
        if freq_hz == 0 {
            return Err(
                "--tone-freq must be at least 1 Hz: zero is silence, not a beep".to_string(),
            );
        }
        // The accent is an octave up, so the pitch that has to fit under
        // Nyquist is twice the one that was asked for. Refused rather than
        // folded down to the base pitch: a count whose first pip sounds
        // like all the others cannot be started from.
        let accent_freq_hz = freq_hz.saturating_mul(2);
        if u64::from(accent_freq_hz) * 2 > rate {
            return Err(format!(
                "--tone-freq {freq_hz} leaves no room for the ident's accent pip, an octave up at \
                 {accent_freq_hz} Hz: that is above the Nyquist limit of {} Hz for a {} Hz \
                 essence, so what went on the wire would be a different, lower pitch",
                format.sample_rate / 2,
                format.sample_rate
            ));
        }
        if !(amplitude > 0.0 && amplitude <= 1.0) {
            return Err(format!(
                "--tone-amplitude {amplitude} is not a fraction of full scale in (0, 1]"
            ));
        }
        let pip_samples = PIP_MS * rate / 1000;
        if pip_samples == 0 {
            return Err(format!(
                "a {PIP_MS} ms pip is less than one sample at {} Hz",
                format.sample_rate
            ));
        }
        let pip_period = PIP_PERIOD_MS * rate / 1000;
        let channel_gap = CHANNEL_GAP_MS * rate / 1000;
        let rest = CYCLE_REST_MS * rate / 1000;
        let channels = format.channels;
        let (min, max) = format.sample.range();
        let mut ident = Self {
            sample_rate: format.sample_rate,
            channels,
            pip_samples,
            pip_period,
            blink_samples: (pip_period / 2).max(1),
            channel_gap,
            // Filled in below: `slot_start` needs the rest of the fields.
            cycle: 0,
            ramp_samples: ((RAMP_MS * f64::from(format.sample_rate) / 1000.0) as u64).max(1),
            freq_hz,
            accent_freq_hz,
            peak: amplitude * f64::from(format.sample.full_scale()),
            min,
            max,
        };
        ident.cycle = ident.slot_start(u32::from(channels)) + rest;
        Ok(ident)
    }

    /// The sample frame channel `c`'s slot begins at, counting channels
    /// from zero.
    ///
    /// Channel `k` (one-based) occupies `k` pip periods plus a gap, so the
    /// start of slot `c` is the triangular number `c(c+1)/2` of pip
    /// periods plus `c` gaps. Closed form rather than a running sum, so
    /// this is O(1) and callable from the binary search below.
    ///
    /// Defined for `c == channels` too, where it is the instant the last
    /// channel's gap ends and the cycle rest begins.
    fn slot_start(&self, c: u32) -> u64 {
        let triangle = u64::from(c) * (u64::from(c) + 1) / 2;
        triangle * self.pip_period + u64::from(c) * self.channel_gap
    }

    /// Which channel is sounding at `pos` sample frames into the cycle,
    /// and how far into its count that is — or `None` during a gap or the
    /// cycle rest.
    ///
    /// Binary search rather than a scan: [`slot_start`](Self::slot_start)
    /// is monotone, and this is called once per sample frame on the send
    /// path, where 64 comparisons would be 64 times more than six.
    fn active_at(&self, pos: u64) -> Option<(u16, u64)> {
        let mut hi = u32::from(self.channels);
        if pos >= self.slot_start(hi) {
            // The cycle rest, after the last channel's gap.
            return None;
        }
        // Largest `c` with `slot_start(c) <= pos`. `lo` is always a
        // candidate (slot_start(0) is 0) and `hi` never is.
        let mut lo = 0u32;
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if self.slot_start(mid) <= pos {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let within = pos - self.slot_start(lo);
        // Channel `lo` counts `lo + 1` pips; past them is its own gap.
        if within >= (u64::from(lo) + 1) * self.pip_period {
            return None;
        }
        Some((lo as u16, within))
    }

    /// One pip's sample, `within` sample frames into a channel's count.
    fn pip_sample(&self, within: u64) -> i32 {
        let since = within % self.pip_period;
        if since >= self.pip_samples {
            // The gap between two pips of the same count.
            return 0;
        }
        let freq = if within < self.pip_period {
            self.accent_freq_hz
        } else {
            self.freq_hz
        };
        // Phase measured from this pip's own onset, so every pip starts at
        // phase zero: no step at the attack, and `since` stays small
        // enough that the f64 angle never loses precision — the same
        // discipline `sync_test` uses and `tone` gets by reducing modulo
        // the sample rate.
        let phase = 2.0 * std::f64::consts::PI * f64::from(freq) * (since as f64)
            / f64::from(self.sample_rate);
        let value = (self.peak * self.envelope(since) * phase.sin()).round() as i32;
        value.clamp(self.min, self.max)
    }

    /// A raised-cosine attack and release: zero at the pip's first sample
    /// and at its last, one in between.
    fn envelope(&self, since: u64) -> f64 {
        let ramp = self.ramp_samples;
        let remaining = (self.pip_samples - 1).saturating_sub(since);
        let position = match (since < ramp, remaining <= ramp) {
            // A pip shorter than two ramps: whichever end is nearer wins,
            // so the envelope still starts and ends at zero.
            (true, true) => since.min(remaining),
            (true, false) => since,
            (false, true) => remaining,
            (false, false) => return 1.0,
        };
        0.5 * (1.0 - (std::f64::consts::PI * position as f64 / ramp as f64).cos())
    }

    /// Channel `channel`'s sample at absolute sample frame `at`, stated
    /// the plain way: ask what is sounding, ask what it sounds like.
    ///
    /// [`AudioSource::fill`] is the same arithmetic with the per-channel
    /// dispatch hoisted out of the inner loop, which is why this exists
    /// only for the tests — `fill_agrees_with_sample_at` is what stops
    /// that optimisation from becoming a second, divergent statement of
    /// the signal, and the rest of the tests read the signal through here.
    #[cfg(test)]
    pub fn sample_at(&self, channel: u16, at: u64) -> i32 {
        match self.active_at(at % self.cycle) {
            Some((c, within)) if c == channel => self.pip_sample(within),
            _ => 0,
        }
    }

    /// Sample frames in one full cycle — every channel's count, its gap,
    /// and the rest at the end.
    pub fn cycle_samples(&self) -> u64 {
        self.cycle
    }

    /// Channels this signal counts through — the highest numeral the
    /// video overlay has to make room for.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// What the slot clock says at absolute sample frame `at`, read for
    /// the eye: which channel is announcing itself and whether its
    /// numeral is lit this instant — or `None` between counts, when
    /// nothing is sounding and there is nothing to show.
    ///
    /// This is the *same* function of position the samples come from:
    /// [`active_at`](Self::active_at) decides the channel, and the blink
    /// is that channel's own progress through its count. A numeral drawn
    /// from any other clock could disagree with the beeps, and the entire
    /// value of this signal is that it cannot.
    ///
    /// The numeral is lit for the first half of each beat rather than
    /// only while the pip sounds. A 60 ms flash is a spark; half a beat
    /// is a square wave, and the eye counts a square wave. Both start on
    /// the pip's own onset, so the blink and the beep are in step and
    /// there are exactly as many of each.
    pub fn slot_at(&self, at: u64) -> Option<Slot> {
        let (channel, within) = self.active_at(at % self.cycle)?;
        Some(Slot {
            // One-based: the numeral a person reads off the monitor is
            // the channel number they will write in the map, not an
            // index into anything.
            channel: channel + 1,
            lit: within % self.pip_period < self.blink_samples,
        })
    }

    /// One phrase naming what this signal is, for the banner and the log.
    ///
    /// The cycle length is in it because it is the number an operator at
    /// the bench actually needs: it is how long they may have to wait for
    /// the channel they are monitoring to announce itself, and at high
    /// channel counts it is minutes, not seconds.
    pub fn describe(&self) -> String {
        format!(
            "channel ident, {} channels as 1..{} x {PIP_MS} ms pips ({} Hz, first of each {} Hz) \
             with the channel number blinked on the picture, {:.1} s cycle",
            self.channels,
            self.channels,
            self.freq_hz,
            self.accent_freq_hz,
            self.cycle_samples() as f64 / f64::from(self.sample_rate),
        )
    }
}

impl AudioSource for Ident {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        let channels = self.channels as usize;
        for (frame, chunk) in samples.chunks_mut(channels).enumerate() {
            // Silence is the common case — one channel in `channels` is
            // sounding at a time — so the whole frame is zeroed and at
            // most one slot written back. No per-channel sine, and no
            // allocation: this runs on the send path.
            chunk.fill(0);
            let pos = (at + frame as u64) % self.cycle;
            if let Some((c, within)) = self.active_at(pos) {
                if let Some(slot) = chunk.get_mut(c as usize) {
                    *slot = self.pip_sample(within);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::audio::SampleFormat;

    fn format(channels: u16) -> AudioFormat {
        AudioFormat::new(SampleFormat::L24, 48_000, channels).expect("a legal essence")
    }

    fn ident(channels: u16) -> Ident {
        Ident::new(&format(channels), crate::tone::DEFAULT_FREQ_HZ, 0.5).expect("a legal ident")
    }

    /// Count the pips channel `channel` sounds between `from` and `to`, by
    /// observing the samples rather than by re-deriving the schedule.
    ///
    /// A pip is a run of activity preceded by silence. "Silence" has to
    /// mean a *long* run of zeroes, because a sine crosses zero twice a
    /// cycle and those crossings land on samples: a quiet run as long as a
    /// whole pip is far longer than any crossing and far shorter than the
    /// gap between two pips, so it separates pips and nothing else.
    fn pips_between(ident: &Ident, channel: u16, from: u64, to: u64) -> u32 {
        let quiet_needed = ident.pip_samples;
        let mut pips = 0;
        // Start as if already quiet: a pip beginning at `from` counts.
        let mut quiet = quiet_needed;
        for at in from..to {
            if ident.sample_at(channel, at) == 0 {
                quiet += 1;
            } else {
                if quiet >= quiet_needed {
                    pips += 1;
                }
                quiet = 0;
            }
        }
        pips
    }

    fn pips_in_a_cycle(ident: &Ident, channel: u16) -> u32 {
        pips_between(ident, channel, 0, ident.cycle_samples())
    }

    /// The property the whole design rests on, stated the same way
    /// `tone.rs` states it: the samples for a position do not depend on
    /// how the generator got there.
    #[test]
    fn the_ident_is_a_pure_function_of_position() {
        let (mut walked, mut jumped) = (ident(8), ident(8));
        let (mut a, mut b) = ([0i32; 48 * 8], [0i32; 48 * 8]);
        let landing = 48_000 * 31;
        for at in (0..landing).step_by(48) {
            walked.fill(at, &mut a);
        }
        jumped.fill(landing - 48, &mut b);
        assert_eq!(a, b);
    }

    /// An hour in, the cycle is still exactly the cycle — the point of
    /// reducing the position modulo the cycle length.
    #[test]
    fn the_cycle_stays_exact_however_long_the_stream_runs() {
        let ident = ident(16);
        let hour_ish = (48_000u64 * 3_600 / ident.cycle_samples()) * ident.cycle_samples();
        for offset in (0..ident.cycle_samples()).step_by(97) {
            for channel in 0..16 {
                assert_eq!(
                    ident.sample_at(channel, hour_ish + offset),
                    ident.sample_at(channel, offset),
                    "channel {channel} at {offset} into the cycle drifted after an hour"
                );
            }
        }
    }

    /// The signal's entire claim: channel *n* says *n*, and says it
    /// nowhere else in the cycle.
    #[test]
    fn channel_n_carries_exactly_n_beeps_per_cycle() {
        for channels in [1u16, 2, 4, 8] {
            let ident = ident(channels);
            for channel in 0..channels {
                assert_eq!(
                    pips_in_a_cycle(&ident, channel),
                    u32::from(channel) + 1,
                    "channel {} of {channels} does not count itself",
                    channel + 1
                );
            }
        }
    }

    /// The staggering: at any instant at most one channel is sounding, so
    /// a single monitor picks each channel out in turn and no two channels
    /// can sum to anything — including to silence.
    #[test]
    fn channels_are_silent_outside_their_own_slot() {
        const CHANNELS: usize = 8;
        let mut ident = ident(CHANNELS as u16);
        let mut samples = vec![0i32; CHANNELS * 256];
        let mut heard = [false; CHANNELS];
        let blocks = ident.cycle_samples().div_ceil(256);
        for block in 0..blocks {
            ident.fill(block * 256, &mut samples);
            for frame in samples.chunks(CHANNELS) {
                let mut sounding = None;
                for (channel, sample) in frame.iter().enumerate() {
                    if *sample != 0 {
                        assert!(
                            sounding.is_none(),
                            "channels {} and {channel} sounded at the same instant",
                            sounding.unwrap()
                        );
                        sounding = Some(channel);
                        heard[channel] = true;
                    }
                }
            }
        }
        assert!(
            heard.iter().all(|h| *h),
            "some channel never sounded in a whole cycle: {heard:?}"
        );
    }

    /// Every pip opens in positive phase on its own channel — never the
    /// line-up tone's odd-channel antiphase, which a mono-summed monitor
    /// turns into silence (the bench trap of 2026-09-21).
    ///
    /// The envelope makes a pip's first sample zero, so the test is on the
    /// first sample that is not: a sine rising from zero is positive
    /// there, and one that was flipped is not.
    #[test]
    fn every_channels_pips_are_in_phase() {
        let ident = ident(4);
        for channel in 0..4u16 {
            let onset = ident.slot_start(u32::from(channel));
            let first = (0..ident.pip_samples)
                .map(|s| ident.sample_at(channel, onset + s))
                .find(|s| *s != 0)
                .expect("a pip that sounds");
            assert!(
                first > 0,
                "channel {} opens its count in antiphase",
                channel + 1
            );
        }
    }

    /// The first pip of a count is an octave above the rest, so a listener
    /// joining mid-burst can still tell where a count begins.
    ///
    /// Measured as zero crossings inside one pip, which is what "an octave
    /// up" means on the wire: twice as many.
    #[test]
    fn the_first_pip_of_a_count_is_an_octave_up() {
        let ident = ident(4);
        let crossings = |pip: u64| {
            let onset = ident.slot_start(3) + pip * ident.pip_period;
            let mut changes = 0;
            let mut previous = 0i32;
            for s in 0..ident.pip_samples {
                let value = ident.sample_at(3, onset + s);
                if value != 0 {
                    if previous != 0 && (value > 0) != (previous > 0) {
                        changes += 1;
                    }
                    previous = value;
                }
            }
            changes
        };
        let (accent, ordinary) = (crossings(0), crossings(1));
        assert!(ordinary > 0, "the second pip of the count does not sound");
        assert!(
            accent * 10 >= ordinary * 18 && accent * 10 <= ordinary * 22,
            "the accent pip is {accent} crossings against the ordinary pip's {ordinary}: not an \
             octave"
        );
    }

    /// [`AudioSource::fill`] hoists the channel dispatch out of the inner
    /// loop; this is what stops that optimisation from becoming a second,
    /// divergent statement of the signal.
    #[test]
    fn fill_agrees_with_sample_at() {
        let mut ident = ident(6);
        let mut samples = vec![0i32; 6 * 128];
        for block in [0u64, 7, 4_001, 48_000 * 13] {
            ident.fill(block, &mut samples);
            for (frame, chunk) in samples.chunks(6).enumerate() {
                for (channel, slot) in chunk.iter().enumerate() {
                    assert_eq!(
                        *slot,
                        ident.sample_at(channel as u16, block + frame as u64),
                        "fill and sample_at disagree at {block}+{frame}, channel {channel}"
                    );
                }
            }
        }
    }

    /// Every sample must be inside the wire format's range or the sender
    /// counts a packetize error instead of sending the packet. Full
    /// amplitude is the case that finds it.
    #[test]
    fn full_amplitude_still_fits_the_wire_format() {
        for sample in [SampleFormat::L16, SampleFormat::L24] {
            let format = AudioFormat::new(sample, 48_000, 4).unwrap();
            let mut ident = Ident::new(&format, 997, 1.0).expect("full scale is allowed");
            let (min, max) = sample.range();
            let mut samples = vec![0i32; 48 * 4];
            for packet in 0..2_000u64 {
                ident.fill(packet * 48, &mut samples);
                assert!(
                    samples.iter().all(|s| *s >= min && *s <= max),
                    "{format} produced a sample outside {min}..={max}"
                );
            }
        }
    }

    /// The cycle is every count, every gap and the rest — nothing
    /// overlapping and nothing unaccounted for.
    #[test]
    fn the_cycle_is_as_long_as_the_counts_it_holds() {
        let ident = ident(16);
        let pips: u64 = (1..=16).sum();
        let expected = pips * ident.pip_period + 16 * ident.channel_gap + 48 * CYCLE_REST_MS;
        assert_eq!(ident.cycle_samples(), expected);
    }

    /// Up to 64 channels, the most one essence may declare. The highest
    /// channel is the one the arithmetic can break on, and it is checked
    /// over its own slot — that it sounds nowhere else is
    /// `channels_are_silent_outside_their_own_slot`'s job.
    #[test]
    fn it_works_at_every_channel_count_an_essence_can_ask_for() {
        for channels in [16u16, 32, st2110_core::audio::MAX_CHANNELS] {
            let ident = ident(channels);
            let last = channels - 1;
            let slot = ident.slot_start(u32::from(last))..ident.slot_start(u32::from(channels));
            assert_eq!(
                pips_between(&ident, last, slot.start, slot.end),
                u32::from(channels),
                "the last channel of {channels} does not count itself"
            );
        }
    }

    // ---------------------------------------------------------------
    // The visual half (AUD-02): the numeral is the same clock as the beep
    // ---------------------------------------------------------------

    /// The property the whole visual ident rests on: at **every** instant
    /// of a cycle, the numeral on screen is the channel the ear is
    /// hearing — and there is no numeral when nothing is sounding.
    ///
    /// Read against the samples themselves rather than against
    /// `active_at`, so this is two independent answers agreeing and not
    /// one answer asked twice: the channel whose sample is non-zero is
    /// the channel whose number must be on the picture.
    #[test]
    fn the_numeral_is_the_channel_the_ear_is_hearing() {
        const CHANNELS: u16 = 8;
        let ident = ident(CHANNELS);
        for at in 0..ident.cycle_samples() {
            let sounding = (0..CHANNELS).find(|c| ident.sample_at(*c, at) != 0);
            match (sounding, ident.slot_at(at)) {
                (Some(channel), Some(slot)) => assert_eq!(
                    slot.channel,
                    channel + 1,
                    "at {at} the ear hears channel {} and the eye is shown {}",
                    channel + 1,
                    slot.channel
                ),
                // A pip's own envelope is zero at its first and last
                // sample, and a sine crosses zero inside every pip, so
                // "nothing sounding" does not mean "no slot". The slot
                // must still name the channel whose count this is.
                (None, Some(_)) | (None, None) => {}
                (Some(channel), None) => {
                    panic!(
                        "channel {} sounds at {at} with no numeral shown",
                        channel + 1
                    )
                }
            }
        }
    }

    /// The other direction, stated where it is unambiguous: outside every
    /// channel's count — the inter-channel gaps and the cycle rest — the
    /// screen shows nothing at all.
    #[test]
    fn nothing_is_shown_between_counts() {
        const CHANNELS: u16 = 6;
        let ident = ident(CHANNELS);
        for channel in 0..u32::from(CHANNELS) {
            let count_ends =
                ident.slot_start(channel) + (u64::from(channel) + 1) * ident.pip_period;
            let gap_ends = ident.slot_start(channel + 1);
            for at in count_ends..gap_ends {
                assert_eq!(
                    ident.slot_at(at),
                    None,
                    "channel {}'s numeral is still up {} samples into its gap",
                    channel + 1,
                    at - count_ends
                );
            }
        }
        for at in ident.slot_start(u32::from(CHANNELS))..ident.cycle_samples() {
            assert_eq!(ident.slot_at(at), None, "a numeral is up during the rest");
        }
    }

    /// The signal's visual claim, the mirror of
    /// `channel_n_carries_exactly_n_beeps_per_cycle`: channel *n*'s
    /// numeral lights *n* times, and the numeral is *n*.
    ///
    /// Counted as lit runs observed sample by sample, not derived from
    /// the schedule.
    #[test]
    fn channel_n_blinks_its_numeral_exactly_n_times() {
        for channels in [1u16, 2, 4, 8, 16] {
            let ident = ident(channels);
            let mut blinks = vec![0u32; usize::from(channels)];
            let mut was_lit = false;
            for at in 0..ident.cycle_samples() {
                let lit = match ident.slot_at(at) {
                    Some(slot) => {
                        if slot.lit && !was_lit {
                            blinks[usize::from(slot.channel - 1)] += 1;
                        }
                        slot.lit
                    }
                    None => false,
                };
                was_lit = lit;
            }
            for (index, count) in blinks.iter().enumerate() {
                assert_eq!(
                    *count,
                    index as u32 + 1,
                    "channel {} of {channels} blinked {count} times",
                    index + 1
                );
            }
        }
    }

    /// Each blink opens on its own pip's onset — that is what "in step
    /// with the beeps" means, and it is why a person can match the number
    /// they see to the beeps they hear on one SDI channel.
    #[test]
    fn every_blink_opens_on_a_beep() {
        let ident = ident(8);
        for channel in 0..8u32 {
            let start = ident.slot_start(channel);
            for pip in 0..=channel {
                let onset = start + u64::from(pip) * ident.pip_period;
                assert!(
                    ident.slot_at(onset).expect("inside the count").lit,
                    "channel {}'s pip {pip} sounds with the numeral dark",
                    channel + 1
                );
                // ...and it is a *new* blink, not one still running from
                // the previous beat. A cycle back, so the very first
                // onset asks about the end of the rest rather than
                // underflowing.
                let before = onset + ident.cycle_samples() - 1;
                assert!(
                    !ident.slot_at(before).map(|s| s.lit).unwrap_or(false),
                    "channel {}'s numeral never went dark before pip {pip}",
                    channel + 1
                );
            }
        }
    }

    /// The visual ident is a pure function of position too — the same
    /// property the samples have, and for the same reason: an operator
    /// who looks up an hour into a run must see the count the beeps are
    /// actually on.
    #[test]
    fn the_numeral_is_a_pure_function_of_position() {
        let ident = ident(16);
        let hour_ish = (48_000u64 * 3_600 / ident.cycle_samples()) * ident.cycle_samples();
        for offset in (0..ident.cycle_samples()).step_by(89) {
            assert_eq!(
                ident.slot_at(hour_ish + offset),
                ident.slot_at(offset),
                "the numeral at {offset} into the cycle drifted after an hour"
            );
        }
    }

    /// The numeral is lit for a good part of every beat — a square wave
    /// the eye counts, not a spark it misses. (The beat's own length is
    /// asserted at compile time, beside the constants.)
    #[test]
    fn the_numeral_is_lit_for_about_half_of_every_beat() {
        let ident = ident(4);
        let lit = (0..ident.pip_period)
            .filter(|s| ident.slot_at(*s).expect("inside channel 1's count").lit)
            .count() as u64;
        assert!(
            lit * 5 >= ident.pip_period * 2 && lit * 5 <= ident.pip_period * 3,
            "the numeral is lit for {lit} of {} samples a beat: not a square wave",
            ident.pip_period
        );
    }

    /// Refusals name what to change, in the operator's own units.
    #[test]
    fn what_cannot_be_generated_is_refused_by_name() {
        let format = format(2);
        assert!(Ident::new(&format, 0, 0.5)
            .unwrap_err()
            .contains("--tone-freq"));
        // 13 kHz is under Nyquist, but its octave is not.
        let err = Ident::new(&format, 13_000, 0.5).unwrap_err();
        assert!(err.contains("Nyquist"), "{err}");
        assert!(err.contains("26000"), "{err}");
        assert!(Ident::new(&format, 1000, 0.0)
            .unwrap_err()
            .contains("--tone-amplitude"));
        assert!(Ident::new(&format, 1000, 1.5).is_err());
    }
}
