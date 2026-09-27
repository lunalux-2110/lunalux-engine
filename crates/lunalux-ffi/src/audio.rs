//! The buffer between a host's audio callback and a 2110-30 sender, and
//! the contract it keeps.
//!
//! # Why audio needs a shape of its own
//!
//! The video surface is a token per frame: the host asks for a buffer,
//! fills it, hands it back, and each of those is one picture that exists.
//! Audio has no such object. `lunalux-stream`'s sender **pulls** — it asks
//! an [`AudioSource`] for the samples beginning at absolute sample frame
//! `at`, once per packet, for ever — because what belongs in packet `j` is
//! decided entirely by where `j` sits on the media clock (M5-01a's own
//! reasoning, and what makes the two essences of one sender provably
//! aligned).
//!
//! A host pushes. So something has to sit between a push and a pull, and
//! this is it: a lock-free single-producer single-consumer ring of sample
//! frames.
//!
//! # The contract, which is the thing to read before using this
//!
//! 1. **Neither side ever blocks.** The producer is the host's audio
//!    callback, which stalls the host's whole audio pipeline if it waits.
//!    The consumer is the sender session thread, which is holding a media
//!    clock. Nothing here takes a lock, allocates, or waits on the other.
//! 2. **The ring is the only buffer.** [`AUDIO_RING_MS`] of it. Its
//!    *occupancy* is the delay between a sample arriving from the host and
//!    that sample reaching the wire, and it is reported
//!    ([`AudioRing::buffered_frames`]) rather than left to be guessed at.
//! 3. **An overrun refuses the block that would not fit, whole.** Not a
//!    partial write: half a block of audio is a click in the middle of
//!    somebody's sentence, and the counter says what was lost.
//! 4. **An underrun emits silence, and counts it.** Never a repeat of the
//!    last packet, never a stretched one — concealment is a decision for
//!    whoever plays the audio, which is the same rule the receive path
//!    follows (M5-01a: *"nothing invents silence to cover a hole"* — here
//!    the silence *is* the hole, and it is counted as one).
//! 5. **Nothing is resampled.** The host's audio clock and this sender's
//!    media clock are different clocks and will drift apart. That is not a
//!    bug to be hidden; it is a fact to be reported, and a steady trickle
//!    in the drop or silence counter is exactly what it looks like. Rate
//!    adaptation is a sample-rate converter and a much larger decision
//!    than this brief.
//!
//! # Where the float becomes an integer, and why here
//!
//! A host has `float` samples; the wire wants integers in the format's own
//! range. The conversion happens **on the producer's thread**, inside
//! [`AudioRing::push`], for two reasons. It keeps the sender thread's pull
//! down to a copy, which matters because that thread is the one holding
//! the pacing. And the decision inside the conversion — what to do with a
//! sample outside ±1.0 — belongs where it can be counted rather than
//! where it would have to be silently absorbed.
//!
//! That decision is **clamp, and count**. `AudioSource`'s own contract
//! says an out-of-range sample is a packetize error rather than something
//! to clip, "because clipping is a decision about someone's audio" — and
//! it is right that the *engine* does not make it. But a host mixer's
//! float output legitimately exceeds ±1.0 (OBS's does), and turning a
//! loud moment into a lost packet would be far worse than turning it into
//! a loud moment. So the decision is made here, at the boundary, in the
//! open, with [`LlSenderStats::audio_samples_clipped`] saying how often.
//!
//! [`AudioSource`]: lunalux_stream::AudioSource
//! [`LlSenderStats::audio_samples_clipped`]: crate::sender::LlSenderStats

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use lunalux_stream::AudioSource;
use st2110_core::audio::AudioFormat;

/// The default size of the ring, milliseconds — what a sender gets when a
/// host does not ask for a particular one (OBS-15's `audio_ring_ms` field
/// on [`crate::sender::LlSenderConfig`] carries a host's own choice; this
/// is what zero there means).
///
/// Sized against what a host actually delivers rather than against a
/// latency target: OBS hands an output 1024 sample frames at a time, which
/// is 21.3 ms at 48 kHz, so anything under about 25 ms would refuse part of
/// every block it was given. A hundred milliseconds leaves room for a host
/// that hesitates for three or four blocks without losing a sample.
///
/// It is **not** the delay: the delay is how full the ring actually is,
/// which is set by how far ahead of the media clock the host is running and
/// is typically one of its blocks. Capacity only decides how much jitter is
/// absorbed before something is dropped.
pub const AUDIO_RING_MS: usize = 100;

/// A lock-free SPSC ring of channel-interleaved samples, in the wire
/// format's own integer range.
///
/// One producer (the host's audio callback) and one consumer (the sender
/// session thread), which is what makes the two plain atomic cursors
/// sufficient. Both count in *sample frames* and only ever increase; the
/// slot for frame `n` is `n % capacity_frames`.
pub(crate) struct AudioRing {
    /// `capacity_frames * channels` samples. Written only by the producer,
    /// read only by the consumer, and never at the same index at the same
    /// time — the cursors below are what guarantee that.
    slots: UnsafeCell<Vec<i32>>,
    capacity_frames: usize,
    channels: usize,
    /// Smallest and largest sample the wire format can carry.
    range: (i32, i32),

    /// Frames the producer has written. Only the producer stores.
    write: AtomicUsize,
    /// Frames the consumer has taken. Only the consumer stores.
    read: AtomicUsize,

    pushed: AtomicU64,
    dropped: AtomicU64,
    silence: AtomicU64,
    clipped: AtomicU64,
    peak_frames: AtomicUsize,
}

// SAFETY: the `UnsafeCell` is only ever touched at indices the cursors
// prove are not shared — the producer writes only where `write..read +
// capacity` allows, the consumer reads only `read..write` — and both
// cursors are published with `Release` and observed with `Acquire`, so the
// data a cursor makes visible is visible with it.
unsafe impl Send for AudioRing {}
unsafe impl Sync for AudioRing {}

impl AudioRing {
    /// A ring holding `ring_ms` of `format` — see [`AUDIO_RING_MS`] for what
    /// a host asking for the default gets.
    pub(crate) fn new(format: &AudioFormat, ring_ms: usize) -> Arc<AudioRing> {
        let channels = usize::from(format.channels).max(1);
        let capacity_frames = (format.sample_rate as usize * ring_ms / 1000)
            .max(channels)
            .max(1);
        Arc::new(AudioRing {
            slots: UnsafeCell::new(vec![0; capacity_frames * channels]),
            capacity_frames,
            channels,
            range: format.sample.range(),
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            pushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            silence: AtomicU64::new(0),
            clipped: AtomicU64::new(0),
            peak_frames: AtomicUsize::new(0),
        })
    }

    /// Channels one sample frame carries.
    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Sample frames waiting to be sent — the delay, in frames, between a
    /// sample arriving and that sample reaching the wire.
    pub(crate) fn buffered_frames(&self) -> usize {
        self.write
            .load(Ordering::Acquire)
            .saturating_sub(self.read.load(Ordering::Acquire))
    }

    /// The counters, as C reads them: pushed, dropped, silence, clipped,
    /// peak occupancy.
    pub(crate) fn counters(&self) -> (u64, u64, u64, u64, usize) {
        (
            self.pushed.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.silence.load(Ordering::Relaxed),
            self.clipped.load(Ordering::Relaxed),
            self.peak_frames.load(Ordering::Relaxed),
        )
    }

    /// Take `frames` sample frames of interleaved host audio.
    ///
    /// `samples` is `frames * channels` long. Returns `true` if it was
    /// taken, `false` if the ring had no room for the whole of it and the
    /// block was refused — see the module docs on why a partial write is
    /// worse than none.
    ///
    /// **Producer side only**, and never called concurrently with itself.
    pub(crate) fn push(&self, samples: &[f32], frames: usize) -> bool {
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let free = self.capacity_frames - (write - read);
        if frames > free {
            self.dropped.fetch_add(frames as u64, Ordering::Relaxed);
            return false;
        }

        let (low, high) = self.range;
        let scale = f32::from(1u8) * (low.unsigned_abs() as f32);
        let mut clipped = 0u64;
        // SAFETY: the producer writes only into the `free` frames the
        // cursors above prove the consumer is not reading. No other
        // producer exists (SPSC), so no other writer is in here.
        let slots = unsafe { &mut *self.slots.get() };
        for frame in 0..frames {
            let slot = ((write + frame) % self.capacity_frames) * self.channels;
            for channel in 0..self.channels {
                let value = samples[frame * self.channels + channel];
                // `round` before the comparison, so a sample a hair over
                // full scale is clamped rather than wrapped by the cast.
                let scaled = (value * scale).round();
                let sample = if scaled > high as f32 {
                    clipped += 1;
                    high
                } else if scaled < low as f32 {
                    clipped += 1;
                    low
                } else {
                    scaled as i32
                };
                slots[slot + channel] = sample;
            }
        }
        // Release: everything written above is visible to a consumer that
        // observes this cursor.
        self.write.store(write + frames, Ordering::Release);

        self.pushed.fetch_add(frames as u64, Ordering::Relaxed);
        if clipped > 0 {
            self.clipped.fetch_add(clipped, Ordering::Relaxed);
        }
        let depth = write + frames - read;
        self.peak_frames.fetch_max(depth, Ordering::Relaxed);
        true
    }

    /// Fill `out` with the next sample frames, silence where there are
    /// none.
    ///
    /// **Consumer side only.** `out` is `frames * channels` long.
    fn pull(&self, out: &mut [i32]) {
        let frames = out.len() / self.channels;
        let read = self.read.load(Ordering::Relaxed);
        let available = self.write.load(Ordering::Acquire) - read;
        let taken = available.min(frames);

        // SAFETY: the consumer reads only the `taken` frames the cursors
        // prove the producer has finished writing. No other consumer
        // exists (SPSC).
        let slots = unsafe { &*self.slots.get() };
        for frame in 0..taken {
            let slot = ((read + frame) % self.capacity_frames) * self.channels;
            out[frame * self.channels..(frame + 1) * self.channels]
                .copy_from_slice(&slots[slot..slot + self.channels]);
        }
        if taken > 0 {
            // Release: the slots read above are free for the producer only
            // once it observes this cursor.
            self.read.store(read + taken, Ordering::Release);
        }
        if taken < frames {
            out[taken * self.channels..].fill(0);
            self.silence
                .fetch_add((frames - taken) as u64, Ordering::Relaxed);
        }
    }
}

/// The [`AudioSource`] the engine pulls, reading from the ring a host
/// pushes into.
///
/// Deliberately the whole of the engine-facing side: a source is a function
/// of `at`, and this one ignores `at` because a ring is already in order.
/// What that costs is stated in the module docs — the two clocks drift, and
/// the counters are where it shows.
pub(crate) struct RingSource {
    ring: Arc<AudioRing>,
}

impl RingSource {
    pub(crate) fn new(ring: Arc<AudioRing>) -> Self {
        RingSource { ring }
    }
}

impl AudioSource for RingSource {
    fn fill(&mut self, _at: u64, samples: &mut [i32]) {
        self.ring.pull(samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::audio::SampleFormat;

    fn ring() -> Arc<AudioRing> {
        AudioRing::new(&AudioFormat::l24_48k_stereo(), AUDIO_RING_MS)
    }

    #[test]
    fn what_is_pushed_is_what_is_pulled() {
        let ring = ring();
        let full_scale = SampleFormat::L24.full_scale() as f32;
        let samples = [0.0f32, 0.5, -0.5, 0.25];
        assert!(ring.push(&samples, 2));
        assert_eq!(ring.buffered_frames(), 2);

        let mut out = [0i32; 4];
        ring.pull(&mut out);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], (0.5 * full_scale) as i32);
        assert_eq!(out[2], (-0.5 * full_scale) as i32);
        assert_eq!(out[3], (0.25 * full_scale) as i32);
        assert_eq!(ring.buffered_frames(), 0);
    }

    /// The underrun rule: silence, counted, never a repeat of what went
    /// before.
    #[test]
    fn an_empty_ring_is_silence_and_says_so() {
        let ring = ring();
        assert!(ring.push(&[1.0, 1.0], 1));
        let mut out = [7i32; 8];
        ring.pull(&mut out);
        assert_ne!(out[0], 0, "the one frame there was came out");
        assert!(
            out[2..].iter().all(|s| *s == 0),
            "the rest is silence, not the last frame again"
        );
        assert_eq!(ring.counters().2, 3, "three frames of silence, counted");
    }

    /// The overrun rule: the block that will not fit is refused whole.
    #[test]
    fn a_block_that_does_not_fit_is_refused_whole_and_counted() {
        let ring = ring();
        let capacity = ring.capacity_frames;
        let block = vec![0.1f32; capacity * 2];
        assert!(ring.push(&block, capacity), "an exactly-full ring is legal");
        assert_eq!(ring.buffered_frames(), capacity);

        let more = vec![0.9f32; 4];
        assert!(!ring.push(&more, 2), "there is no room");
        assert_eq!(ring.counters().1, 2, "two frames dropped, counted");
        assert_eq!(
            ring.buffered_frames(),
            capacity,
            "and nothing of the refused block was written"
        );

        // Draining makes room again, and what comes out is the audio that
        // was accepted rather than the audio that was refused.
        let mut out = vec![0i32; 8];
        ring.pull(&mut out);
        assert!(out
            .iter()
            .all(|s| *s > 0 && *s < SampleFormat::L24.full_scale() / 4));
        assert!(ring.push(&more, 2));
    }

    /// A host mixer's float legitimately exceeds ±1.0. Clamping is the
    /// decision this boundary makes, and it is counted rather than
    /// absorbed.
    #[test]
    fn a_sample_past_full_scale_is_clamped_and_counted() {
        let ring = ring();
        assert!(ring.push(&[4.0, -4.0], 1));
        let mut out = [0i32; 2];
        ring.pull(&mut out);
        let (low, high) = SampleFormat::L24.range();
        assert_eq!(out[0], high);
        assert_eq!(out[1], low);
        assert_eq!(ring.counters().3, 2, "both samples clipped, counted");
    }

    /// The wrap is where an off-by-one in the modulo would show, so it is
    /// driven several times round with values that say where they came
    /// from.
    #[test]
    fn the_ring_wraps_without_losing_or_reordering_a_frame() {
        let ring = ring();
        // Several times round, so an off-by-one in the modulo shows.
        let frames = (ring.capacity_frames / 64 + 3) * 64;
        for index in 0..frames {
            let value = (index % 1000) as f32 / 4000.0;
            assert!(ring.push(&[value, value], 1));

            let mut out = [0i32; 2];
            ring.pull(&mut out);
            let want = (value * SampleFormat::L24.full_scale() as f32).round() as i32;
            assert_eq!(out[0], want, "frame {index} came back wrong");
            assert_eq!(out[1], want);
        }
        assert_eq!(ring.counters().0, frames as u64);
        assert_eq!(ring.counters().1, 0, "nothing was dropped");
        assert_eq!(ring.counters().2, 0, "nothing was silence");
    }

    /// The two threads, driven against each other for real: the producer
    /// pushes host-sized blocks, the consumer pulls packet-sized ones, and
    /// every sample that was accepted comes out exactly once and in order.
    #[test]
    fn a_producer_and_a_consumer_on_two_threads_keep_the_order() {
        let ring = ring();
        let consumer = Arc::clone(&ring);
        let taken = std::thread::spawn(move || {
            let mut got = Vec::new();
            // 48 frames is one 1 ms packet at 48 kHz — the size the sender
            // actually pulls.
            let mut out = [0i32; 48 * 2];
            // Stop when 4096 real samples have crossed, **not** when 4096
            // slots have been pulled.
            //
            // The difference is the whole reliability of this test. A
            // consumer that stops after a fixed number of *pulls* stops
            // after however much silence the scheduler happened to hand
            // it: it can outrun a producer that has not been given a
            // timeslice yet, fill `got` with zeros, and leave only a few
            // hundred real samples for the ordering check below. That is
            // not a load problem and no amount of test isolation fixes it
            // — LX-03 measured it failing 4 times in 10 on a completely
            // idle machine, and it was the one thing standing between
            // the-brain and a green Linux gate.
            //
            // Counting what crossed is also strictly the stronger test.
            // The ring is lossless by construction — `push` refuses a
            // block it has no room for and the producer retries, so every
            // sample written is eventually readable — which means this
            // loop terminates on any scheduler, and when it does, the
            // comparison below covers *all* 4096 samples instead of
            // whatever fraction of them happened to make it.
            let mut crossed = 0usize;
            while crossed < 4096 {
                consumer.pull(&mut out);
                for frame in out.chunks(2) {
                    got.push(frame[0]);
                    // Silence is the padding `pull` writes when the ring
                    // was empty; the producer never sends a zero.
                    if frame[0] != 0 {
                        crossed += 1;
                    }
                }
                std::thread::yield_now();
            }
            got
        });

        // 1024 frames is the block OBS hands an output.
        let mut sent = Vec::new();
        let mut value = 0u32;
        while sent.len() < 4096 {
            let block: Vec<f32> = (0..1024 * 2)
                .map(|i| {
                    if i % 2 == 0 {
                        value += 1;
                    }
                    // Never zero: silence is how the consumer recognises a
                    // frame it was not given, so a legitimate zero sample
                    // would be indistinguishable from one.
                    (value % 997 + 1) as f32 / 4000.0
                })
                .collect();
            if ring.push(&block, 1024) {
                sent.extend(block.chunks(2).map(|frame| frame[0]));
            }
            std::thread::yield_now();
        }

        let got = taken.join().expect("the consumer thread finished");
        let scale = SampleFormat::L24.full_scale() as f32;
        // Everything the consumer saw that was not silence must be the
        // sequence the producer sent, in order.
        let mut expected = sent.iter().map(|s| (s * scale).round() as i32);
        let mut checked = 0;
        for sample in got.iter().copied().filter(|s| *s != 0) {
            let want = expected.next().expect("more audio came out than went in");
            assert_eq!(sample, want, "after {checked} samples");
            checked += 1;
        }
        // Every sample, not "enough" of them: the consumer above ran
        // until they had all crossed, so a shortfall here is the ring
        // losing or duplicating one, never the scheduler.
        assert_eq!(checked, 4096, "samples crossed");
    }
}
