//! The viewer's second essence: ST 2110-30 audio out of the speakers, and
//! the measured A/V skew beside the picture.
//!
//! ```text
//!   AudioReceiverSession ─▶ FrameReceiver<AudioFrame> ─┐
//!                                                      │  pump thread
//!   RtcpReceiverSession  ─▶ Sender Reports ────────────┤  (owns the cpal stream)
//!                                                      ▼
//!                              AvSync  ◀── video frames (render thread)
//!                                │
//!                                ▼                  Ring (SPSC f32)
//!                           overlay readout    ─────────────▶ cpal callback ─▶ device
//! ```
//!
//! # Why a pump thread, and why it owns the `cpal` stream
//!
//! The render thread is a display thread: it blocks on the GPU and it is
//! allowed to hitch. Audio is not allowed to hitch, so the two do not share
//! a thread. And `cpal::Stream` is `!Send` on Darwin — it cannot be created
//! on one thread and dropped on another — so rather than pin it to the main
//! thread and thread an `Arc` through everything, the pump thread creates
//! it, plays it, and drops it when the viewer stops. Nothing `!Send` ever
//! crosses a thread boundary.
//!
//! # The callback does no work
//!
//! The device callback runs on the OS audio thread, where a lock or an
//! allocation is a dropout. So all it does is copy `f32`s out of a
//! lock-free ring and count what it could not fill. Everything real —
//! taking packets off the session queue, unpacking wire-native big-endian
//! L16/L24 into `f32`, noting the skew — happens on the pump thread.
//!
//! # Two clocks, and what is done about them
//!
//! The sender's 48 kHz and the sound device's 48 kHz are different clocks
//! and will drift apart by tens of parts per million. Nothing here
//! resamples: the ring simply fills or empties, and at ±50 ppm a
//! half-second ring takes over an hour to cross. When it does reach an
//! edge the correction is the one this project already ratified for video
//! — drop and repeat, both counted ([`AudioOutStats`]) — so a run that
//! clicked says how many times it clicked. Continuous rate correction is a
//! real feature and is not this brief's.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_stream::{
    AudioFrame, AudioReceiver, AudioSessionStatsSnapshot, AvSync, AvSyncSnapshot, DeliveredFrame,
    Essence, RtcpReceiver, RtcpStatsSnapshot,
};

/// The floor on how much audio the ring holds before the device is allowed
/// to start playing, and on how much the pump keeps ahead of it.
///
/// A floor rather than the figure itself, because the figure that actually
/// matters is a property of the *device*: the callback asks for a whole
/// block at a time, so a ring holding less than one block underruns on
/// every callback however fast the packets arrive. The real target is
/// [`BLOCKS_BUFFERED`] of whatever block the device turns out to use, and
/// this is the floor under it — see [`buffer_target`].
const MIN_BUFFER_MS: u64 = 12;

/// How many of the device's callback blocks the pump keeps ready.
///
/// Two is the minimum that means anything (one being played, one ready);
/// three leaves a whole block of slack for the scheduler to miss and still
/// not click. **Measured, not assumed**: at two blocks a 28 s loopback run
/// on an idle M2 produced 896 samples of underrun, and at three it
/// produces none.
const BLOCKS_BUFFERED: u64 = 3;

/// The ceiling on how far ahead of the device the pump will run.
///
/// **Leaving this out was a real bug.** The session's delivery queue holds
/// 128 ms of audio and fills while the viewer is opening a window and a GPU
/// device; a pump that simply moved everything it found inherited that
/// backlog and sat ~100 ms behind the picture for the rest of the run —
/// measured at 94 ms before this existed. So a packet that would push the
/// ring past the target is **dropped and counted**
/// ([`AudioOutStats::late_samples`]) rather than buffered, which is the
/// audio reading of the same newest-wins rule the frame queue has always
/// had: a viewer shows the current picture, and it should play the current
/// sound.
const HEADROOM_MS: u64 = 10;

/// How much audio to keep ready, in samples, given what the device's
/// callback is actually asking for.
///
/// `block_frames` is zero until the first callback has run, which is why
/// [`MIN_BUFFER_MS`] exists: the pump has to prime *something* before the
/// device can tell it anything.
fn buffer_target(sample_rate: u32, channels: usize, block_frames: u32) -> (usize, usize) {
    let floor = (sample_rate as u64 * MIN_BUFFER_MS / 1000) as usize;
    let blocks = block_frames as usize * BLOCKS_BUFFERED as usize;
    let prime_frames = floor.max(blocks);
    let max_frames = prime_frames + (sample_rate as u64 * HEADROOM_MS / 1000) as usize;
    (prime_frames * channels, max_frames * channels)
}

/// How much audio the ring can hold: half a second.
///
/// Not a latency figure — the steady-state depth is [`PRIME_MS`] — but
/// headroom, so a burst of late packets or a stalled device does not cost
/// samples. Rounded up to a power of two in sample frames.
const RING_MS: u64 = 500;

/// How long the pump waits on an empty session queue.
const IDLE_SLEEP: Duration = Duration::from_micros(500);

/// How often the pump thread assumes it wants CPU, and how much within
/// that period.
///
/// Asked for at all for M2-10's reason — a thread with no reservation
/// beside threads that have one is the thread a busy machine stops
/// scheduling — and it matters more here than for a session: a session
/// that is descheduled for 5 ms catches up, while a pump that is
/// descheduled for 5 ms with 15 ms buffered is 5 ms closer to a click.
const RESERVATION_PERIOD: Duration = Duration::from_millis(2);
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(200);

// =====================================================================
// The ring
// =====================================================================

/// A lock-free single-producer/single-consumer ring of `f32` samples.
///
/// Interleaved, in the device's channel order, so the callback's whole job
/// is a copy. Samples live in `AtomicU32` (the `f32`'s bits) rather than
/// behind an `UnsafeCell`, which costs one relaxed atomic per sample —
/// nothing at 96 000 samples a second — and needs no `unsafe` and no
/// justifying comment for it.
///
/// Capacity is a power of two so the wrap is a mask. One slot is always
/// left empty, which is what lets "full" and "empty" be told apart from
/// two indices with no third variable.
#[derive(Debug)]
pub struct Ring {
    slots: Vec<AtomicU32>,
    mask: usize,
    write: AtomicUsize,
    read: AtomicUsize,
    /// Samples the callback could not fill, and played as silence.
    underrun_samples: AtomicU64,
    /// Samples the pump could not store because the ring was full.
    overrun_samples: AtomicU64,
}

impl Ring {
    /// A ring holding at least `samples`, rounded up to a power of two.
    pub fn new(samples: usize) -> Self {
        let capacity = samples.max(2).next_power_of_two();
        Self {
            slots: (0..capacity).map(|_| AtomicU32::new(0)).collect(),
            mask: capacity - 1,
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            underrun_samples: AtomicU64::new(0),
            overrun_samples: AtomicU64::new(0),
        }
    }

    /// Samples waiting to be played.
    pub fn len(&self) -> usize {
        let write = self.write.load(Ordering::Acquire);
        let read = self.read.load(Ordering::Acquire);
        write.wrapping_sub(read) & self.mask
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Room for more, in samples.
    pub fn free(&self) -> usize {
        self.mask - self.len()
    }

    /// Producer side: store what fits, count what does not.
    ///
    /// Returns how many were stored. Dropping the *newest* rather than
    /// evicting the oldest is deliberate: the reader owns the read index,
    /// so a writer that moved it would not be single-producer any more —
    /// and an overrun means the device has stopped consuming, which
    /// discarding old audio would not fix.
    pub fn push(&self, samples: &[f32]) -> usize {
        let free = self.free();
        let take = samples.len().min(free);
        let mut write = self.write.load(Ordering::Relaxed);
        for sample in &samples[..take] {
            self.slots[write & self.mask].store(sample.to_bits(), Ordering::Relaxed);
            write = write.wrapping_add(1);
        }
        self.write.store(write, Ordering::Release);
        if take < samples.len() {
            self.overrun_samples
                .fetch_add((samples.len() - take) as u64, Ordering::Relaxed);
        }
        take
    }

    /// Consumer side: fill `out`, padding with silence and counting it.
    ///
    /// Silence rather than the last sample repeated, because a repeated
    /// sample is a DC step and this is what an underrun *is*: audio that
    /// did not arrive. Returns how many real samples were written.
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let available = self.len();
        let take = out.len().min(available);
        let mut read = self.read.load(Ordering::Relaxed);
        for slot in &mut out[..take] {
            *slot = f32::from_bits(self.slots[read & self.mask].load(Ordering::Relaxed));
            read = read.wrapping_add(1);
        }
        self.read.store(read, Ordering::Release);
        if take < out.len() {
            out[take..].fill(0.0);
            self.underrun_samples
                .fetch_add((out.len() - take) as u64, Ordering::Relaxed);
        }
        take
    }

    fn underruns(&self) -> u64 {
        self.underrun_samples.load(Ordering::Relaxed)
    }

    fn overruns(&self) -> u64 {
        self.overrun_samples.load(Ordering::Relaxed)
    }
}

// =====================================================================
// The tap: a received sound carried on to a sender (MV-11)
// =====================================================================

/// How much of a tapped sound is held before the sender starts taking it,
/// and again after it ran dry: the tap's own share of the output's delay.
const TAP_PRIME_MS: u64 = 10;

/// The furthest a tapped sound may fall behind before what arrives is
/// dropped and counted — the newest-wins rule the speakers' ring keeps
/// ([`HEADROOM_MS`]), for the same reason: the output should carry the
/// sound of the picture it carries, not a backlog.
const TAP_MAX_MS: u64 = 40;

/// Room in a tap. Headroom, not latency: the depth is [`TAP_PRIME_MS`] to
/// [`TAP_MAX_MS`].
const TAP_RING_MS: u64 = 250;

/// Which of a received sound's channels a [`SoundTap`] carries, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carve {
    /// One pair — 0 is channels 1–2 — onto the tap's first two channels,
    /// silence above: the pair the operator is listening to, as a stereo
    /// output carries it. A pair past the sound's last channel wraps round,
    /// as the speakers' pair selector does.
    Pair(u32),
    /// Channel *n* onto channel *n*, silence above what the sound carries,
    /// and anything past the tap's own count left off: a converter's
    /// sixteen, embedded as they came — OBS-05's carve, received rather
    /// than mixed.
    Straight,
}

/// `Carve::Straight` in [`SoundTap::carve`]'s one word; any other value is
/// a pair.
const CARVE_STRAIGHT: u32 = u32::MAX;

/// What a [`SoundTap`] has done, for the output's panel line.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SoundTapStats {
    /// Sound waiting for the sender, in milliseconds.
    pub buffered_ms: f64,
    /// Whether the sender is being given sound, rather than the silence a
    /// tap sends while it fills.
    pub flowing: bool,
    /// Samples the sender asked for that had not arrived, sent as silence.
    pub underrun_samples: u64,
    /// Samples dropped because keeping them would have put the output more
    /// than [`TAP_MAX_MS`] behind.
    pub late_samples: u64,
    /// Times the tap ran dry and had to fill again: the audible count.
    pub gaps: u64,
    /// The sample rate of a sound the tap would not carry — nothing is
    /// resampled — or `None`.
    pub refused_rate: Option<u32>,
}

/// A received sound, carried on to a sender (MV-11).
///
/// The wall's monitored tile is heard on the machine's speakers and sent on
/// with the wall's picture. The speakers are [`AudioMonitor`]'s own ring;
/// this is the second place the same packets go, filled by the same pump
/// (a session's queue has one reader) and emptied by a 2110-30 sender's
/// [`AudioSource`](lunalux_stream::AudioSource), which pulls on its own
/// media clock.
///
/// # The contract
///
/// - **The sender never waits.** [`take`](Self::take) is a copy out of a
///   lock-free ring, and what is not there is silence, counted.
/// - **Producers take turns.** While the monitored tile changes, the old
///   tile's pump and the new one's can both be offering for a moment; a
///   producer that finds the other one mid-offer drops its packet rather
///   than waiting (a pump is not the device callback, but it is holding a
///   session queue), and the ring is only ever written by one of them at a
///   time.
/// - **The sound is carved and scaled on the way in**, on the pump's
///   thread: to the tap's channel count ([`Carve`]) and from the received
///   format's full scale to the sender's (L16 into an L24 sender is a
///   shift, exactly).
/// - **Nothing is resampled.** A sound at a rate other than the sender's
///   is refused and said, not converted. Two 48 kHz clocks drift apart;
///   the ring's floor and ceiling turn that into an occasional counted gap
///   or drop, which is the rule the speakers' ring already keeps.
#[derive(Debug)]
pub struct SoundTap {
    slots: Vec<AtomicI32>,
    mask: usize,
    write: AtomicUsize,
    read: AtomicUsize,
    channels: usize,
    sample_rate: u32,
    full_scale: i32,
    carve: AtomicU32,
    /// Held by whichever producer is offering, with the scratch it carves
    /// into.
    producer: Mutex<Vec<i32>>,
    flowing: AtomicBool,
    prime: usize,
    max: usize,
    underrun_samples: AtomicU64,
    late_samples: AtomicU64,
    gaps: AtomicU64,
    refused_rate: AtomicU32,
}

impl SoundTap {
    /// A tap into a sender of `channels` channels at `sample_rate`, whose
    /// samples reach `full_scale` (its format's
    /// [`full_scale`](st2110_core::audio::SampleFormat::full_scale)).
    pub fn new(sample_rate: u32, channels: u16, full_scale: i32, carve: Carve) -> Arc<Self> {
        let channels = usize::from(channels.max(1));
        let per_ms = sample_rate as usize * channels / 1000;
        let capacity = (per_ms * TAP_RING_MS as usize).max(2).next_power_of_two();
        let tap = Self {
            slots: (0..capacity).map(|_| AtomicI32::new(0)).collect(),
            mask: capacity - 1,
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            channels,
            sample_rate,
            full_scale,
            carve: AtomicU32::new(CARVE_STRAIGHT),
            producer: Mutex::new(Vec::new()),
            flowing: AtomicBool::new(false),
            prime: per_ms * TAP_PRIME_MS as usize,
            max: per_ms * TAP_MAX_MS as usize,
            underrun_samples: AtomicU64::new(0),
            late_samples: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
            refused_rate: AtomicU32::new(0),
        };
        tap.set_carve(carve);
        Arc::new(tap)
    }

    /// Carry the sound this way from the next packet on.
    pub fn set_carve(&self, carve: Carve) {
        let word = match carve {
            Carve::Pair(pair) => pair.min(CARVE_STRAIGHT - 1),
            Carve::Straight => CARVE_STRAIGHT,
        };
        self.carve.store(word, Ordering::Relaxed);
    }

    pub fn carve(&self) -> Carve {
        match self.carve.load(Ordering::Relaxed) {
            CARVE_STRAIGHT => Carve::Straight,
            pair => Carve::Pair(pair),
        }
    }

    /// Channels in each of the sender's sample frames.
    pub fn channels(&self) -> u16 {
        self.channels as u16
    }

    fn len(&self) -> usize {
        let write = self.write.load(Ordering::Acquire);
        let read = self.read.load(Ordering::Acquire);
        write.wrapping_sub(read) & self.mask
    }

    /// Producer side: one received packet's samples, interleaved in
    /// `channels`, reaching `full_scale`, at `sample_rate`.
    pub fn offer(&self, samples: &[i32], channels: usize, full_scale: i32, sample_rate: u32) {
        if sample_rate != self.sample_rate {
            self.refused_rate.store(sample_rate, Ordering::Relaxed);
            return;
        }
        self.refused_rate.store(0, Ordering::Relaxed);
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        let need = frames * self.channels;
        let Ok(mut scratch) = self.producer.try_lock() else {
            // The other producer, mid-offer, during a change of tile.
            self.late_samples.fetch_add(need as u64, Ordering::Relaxed);
            return;
        };
        if scratch.len() < need {
            // Only ever grows, and only while the first packets of a new
            // packet size arrive.
            scratch.resize(need, 0);
        }
        let scale = |sample: i32| -> i32 {
            let scaled =
                i64::from(sample) * i64::from(self.full_scale) / i64::from(full_scale.max(1));
            scaled.clamp(-i64::from(self.full_scale), i64::from(self.full_scale) - 1) as i32
        };
        let carve = self.carve();
        for (frame, out) in samples
            .chunks_exact(channels)
            .zip(scratch[..need].chunks_exact_mut(self.channels))
        {
            for (channel, slot) in out.iter_mut().enumerate() {
                *slot = match carve {
                    Carve::Pair(pair) if channel < 2 => {
                        scale(frame[(pair as usize * 2 + channel) % channels])
                    }
                    Carve::Pair(_) => 0,
                    Carve::Straight if channel < channels => scale(frame[channel]),
                    Carve::Straight => 0,
                };
            }
        }
        if self.len() + need > self.max {
            self.late_samples.fetch_add(need as u64, Ordering::Relaxed);
            return;
        }
        let mut write = self.write.load(Ordering::Relaxed);
        for sample in &scratch[..need] {
            self.slots[write & self.mask].store(*sample, Ordering::Relaxed);
            write = write.wrapping_add(1);
        }
        self.write.store(write, Ordering::Release);
    }

    /// Consumer side: fill `out` — whole sample frames of this tap's
    /// channels — with sound, or silence while there is none. Never waits.
    /// Returns how many real samples were written.
    pub fn take(&self, out: &mut [i32]) -> usize {
        let available = self.len();
        if !self.flowing.load(Ordering::Relaxed) {
            if available < self.prime.max(out.len()) {
                // Filling: silence, and not an underrun — nothing was due.
                out.fill(0);
                return 0;
            }
            self.flowing.store(true, Ordering::Relaxed);
        }
        let take = out.len().min(available);
        let mut read = self.read.load(Ordering::Relaxed);
        for slot in &mut out[..take] {
            *slot = self.slots[read & self.mask].load(Ordering::Relaxed);
            read = read.wrapping_add(1);
        }
        self.read.store(read, Ordering::Release);
        if take < out.len() {
            out[take..].fill(0);
            self.underrun_samples
                .fetch_add((out.len() - take) as u64, Ordering::Relaxed);
            self.gaps.fetch_add(1, Ordering::Relaxed);
            self.flowing.store(false, Ordering::Relaxed);
        }
        take
    }

    pub fn stats(&self) -> SoundTapStats {
        let per_ms = self.sample_rate as f64 * self.channels as f64 / 1000.0;
        SoundTapStats {
            buffered_ms: if per_ms > 0.0 {
                self.len() as f64 / per_ms
            } else {
                0.0
            },
            flowing: self.flowing.load(Ordering::Relaxed),
            underrun_samples: self.underrun_samples.load(Ordering::Relaxed),
            late_samples: self.late_samples.load(Ordering::Relaxed),
            gaps: self.gaps.load(Ordering::Relaxed),
            refused_rate: match self.refused_rate.load(Ordering::Relaxed) {
                0 => None,
                rate => Some(rate),
            },
        }
    }
}

// =====================================================================
// What the overlay reads
// =====================================================================

/// What the audio output is doing, for the overlay and the run log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioOutStats {
    /// The device the samples are going to, or the reason there is none.
    pub device: Option<String>,
    /// Why no device is playing, when none is.
    pub problem: Option<String>,
    /// The device's sample rate and channel count, once one is open.
    pub sample_rate: u32,
    pub channels: u16,
    /// Audio buffered between the session and the device, in milliseconds.
    pub buffered_ms: f64,
    /// Samples played as silence because none had arrived.
    pub underrun_samples: u64,
    /// Samples dropped because the device was not consuming.
    pub overrun_samples: u64,
    /// Samples dropped because keeping them would have put the audio
    /// further behind the picture than [`MAX_BUFFER_MS`] — the startup
    /// backlog, and any drift that accumulates afterwards.
    pub late_samples: u64,
    /// Whether the ring has filled enough for playback to start.
    pub playing: bool,
    /// Times playback stopped because the ring ran dry and had to be
    /// filled again. The audible count: one of these is one gap, where a
    /// thousand underrun samples might be one gap or a hundred.
    pub reprimes: u64,
    /// Sample frames the device asks for per callback, once it has asked.
    pub block_frames: u32,
}

impl AudioOutStats {
    /// One line for the overlay.
    pub fn summary(&self) -> String {
        if let Some(problem) = &self.problem {
            return format!("audio out: {problem}");
        }
        let Some(device) = &self.device else {
            return "audio out: starting".to_string();
        };
        if !self.playing {
            return format!("audio out: {device} — filling buffer");
        }
        let mut line = format!("audio out: {device}, {:.0} ms buffered", self.buffered_ms);
        if self.reprimes > 0 || self.underrun_samples > 0 || self.overrun_samples > 0 {
            line.push_str(&format!(
                " ({} gaps, {} underrun / {} overrun samples)",
                self.reprimes, self.underrun_samples, self.overrun_samples
            ));
        }
        line
    }
}

/// Everything the viewer knows about its second essence at one moment.
#[derive(Debug, Clone)]
pub struct AudioSnapshot {
    pub session: AudioSessionStatsSnapshot,
    pub rtcp: RtcpStatsSnapshot,
    pub sync: AvSyncSnapshot,
    pub out: AudioOutStats,
}

impl AudioSnapshot {
    /// The two lines the overlay shows: what the stream's skew is, and what
    /// the viewer's own output is adding to it.
    ///
    /// Kept as two lines rather than one because they are two different
    /// facts. The skew is a property of the *sender and the network* and is
    /// what an A/V sync check is about; the buffer depth is this viewer's
    /// own contribution, which no measurement of the stream can see.
    pub fn overlay_lines(&self) -> [String; 2] {
        [self.sync.summary(), self.out.summary()]
    }
}

// =====================================================================
// The monitor
// =====================================================================

/// The viewer's audio side: a session drained into a sound device, and the
/// A/V skew measured on the way past.
///
/// Everything here is `Send + Sync` and shared by reference. The render
/// thread pushes video observations in ([`AudioMonitor::note_video`]) and
/// reads snapshots out; the pump thread does everything else.
#[derive(Debug)]
pub struct AudioMonitor {
    sync: Mutex<AvSync>,
    out: Arc<OutState>,
    session: Mutex<AudioSessionStatsSnapshot>,
    rtcp: Mutex<RtcpStatsSnapshot>,
    stop: Arc<AtomicBool>,
    pump: Mutex<Option<JoinHandle<()>>>,
    /// Which of the viewer's streams this audio belongs to, so the render
    /// thread only pairs it with that stream's frames.
    stream_index: usize,
    label: String,
    /// How many channels the essence carries, for a pair selector.
    essence_channels: u16,
    /// Where this sound is also carried on to, if anywhere (MV-11).
    tap: Mutex<Option<Arc<SoundTap>>>,
    /// Each channel's peak over the last [`METER_PERIOD`], full scale 1.0
    /// (MV-11's meters).
    levels: Mutex<Vec<f32>>,
}

/// How long a meter's reading covers. A tenth of a second is what a
/// peak meter's eye follows, and the pump publishes once per period rather
/// than per packet.
const METER_PERIOD: Duration = Duration::from_millis(100);

/// The parts of the output the pump thread publishes and the overlay reads.
#[derive(Debug, Default)]
struct OutState {
    ring: Mutex<Option<Arc<Ring>>>,
    device: Mutex<Option<String>>,
    problem: Mutex<Option<String>>,
    sample_rate: AtomicU32,
    channels: AtomicU32,
    playing: AtomicBool,
    late_samples: AtomicU64,
    /// Times the ring ran dry and playback had to be primed again.
    reprimes: AtomicU64,
    /// Sample frames the device's callback asks for at a time, published by
    /// the callback itself. Zero until it has run once.
    block_frames: AtomicU32,
    /// Which pair of the essence's channels goes to the device's first two
    /// (V-06, OBS-09's selector): 0 is channels 1–2, 1 is 3–4. Read by the
    /// callback once per block.
    pair: AtomicU32,
    /// Whether this sound goes to the device at all (V-06). A LunaLux
    /// Viewer window receives the sound routed to it whether or not it is
    /// the one window playing, so a controller sees it received; only the
    /// one playing holds the device.
    audible: AtomicBool,
}

impl AudioMonitor {
    /// Start the pump thread — and with it the sound device — for one
    /// stream's audio.
    ///
    /// Never fails: a machine with no sound device, or one whose device
    /// will not take 48 kHz, still gets the session, the counters and the
    /// skew measurement. What it does not get is sound, and
    /// [`AudioOutStats::problem`] says so in the overlay rather than in a
    /// log line nobody read.
    pub fn start(
        stream_index: usize,
        label: String,
        audio: AudioReceiver,
        rtcp: Option<RtcpReceiver>,
        sync: AvSync,
    ) -> Arc<Self> {
        Self::start_with(stream_index, label, audio, rtcp, sync, true)
    }

    /// [`AudioMonitor::start`], audible or not from the first packet —
    /// so a window that is not the one playing never opens the device,
    /// even for a moment (V-06).
    pub(crate) fn start_with(
        stream_index: usize,
        label: String,
        audio: AudioReceiver,
        rtcp: Option<RtcpReceiver>,
        sync: AvSync,
        audible: bool,
    ) -> Arc<Self> {
        let out = Arc::new(OutState::default());
        out.audible.store(audible, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let essence_channels = audio.format().channels;
        let monitor = Arc::new(Self {
            sync: Mutex::new(sync),
            out: Arc::clone(&out),
            session: Mutex::new(AudioSessionStatsSnapshot::default()),
            rtcp: Mutex::new(RtcpStatsSnapshot::default()),
            stop: Arc::clone(&stop),
            pump: Mutex::new(None),
            stream_index,
            label,
            essence_channels,
            tap: Mutex::new(None),
            levels: Mutex::new(vec![0.0; usize::from(essence_channels)]),
        });

        let pump_monitor = Arc::clone(&monitor);
        let handle = thread::Builder::new()
            .name("lunalux-viewer-audio".to_string())
            .spawn(move || pump(pump_monitor, audio, rtcp, stop))
            .ok();
        if handle.is_none() {
            *out.problem.lock().expect("fresh mutex") =
                Some("the audio thread would not start".to_string());
        }
        *monitor.pump.lock().expect("fresh mutex") = handle;
        monitor
    }

    /// Which stream's picture this audio goes with.
    pub fn stream_index(&self) -> usize {
        self.stream_index
    }

    /// The stream's name, for the overlay.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Note a displayed video frame, from the render thread.
    ///
    /// Takes the measurement's lock for the duration of two integer
    /// subtractions, at most once per displayed frame. The session threads
    /// — the hot path conventions.md's rule is about — never touch it.
    pub fn note_video(&self, frame: &impl DeliveredFrame) {
        if let Ok(mut sync) = self.sync.lock() {
            sync.note(Essence::Video, frame.rtp_time(), frame.arrival());
        }
    }

    /// Everything the overlay needs, in one lock-cycle each.
    pub fn snapshot(&self) -> AudioSnapshot {
        AudioSnapshot {
            session: self.session.lock().map(|s| *s).unwrap_or_default(),
            rtcp: self.rtcp.lock().map(|s| *s).unwrap_or_default(),
            sync: self
                .sync
                .lock()
                .map(|s| s.snapshot())
                .unwrap_or_else(|poisoned| poisoned.into_inner().snapshot()),
            out: self.out.snapshot(),
        }
    }

    /// Send this sound to the device, or stop (V-06). Receiving goes on
    /// either way; only the device is opened or closed, on the pump
    /// thread's next pass.
    pub fn set_audible(&self, on: bool) {
        self.out.audible.store(on, Ordering::Relaxed);
    }

    /// Whether this sound is going to the device.
    pub fn audible(&self) -> bool {
        self.out.audible.load(Ordering::Relaxed)
    }

    /// Play this pair of the essence's channels — 0 for 1–2, 1 for 3–4 —
    /// from the next block on (V-06). A pair past the essence's last
    /// channel plays the channels it wraps round to, never silence.
    pub fn set_pair(&self, pair: u32) {
        self.out.pair.store(pair, Ordering::Relaxed);
    }

    /// How many channels the essence carries — twice the pairs there are
    /// to choose from, rounded up.
    pub fn essence_channels(&self) -> u16 {
        self.essence_channels
    }

    /// The pair [`AudioMonitor::set_pair`] last chose.
    pub fn pair(&self) -> u32 {
        self.out.pair.load(Ordering::Relaxed)
    }

    /// Carry this sound on to `tap` as well, or stop (MV-11), from the
    /// pump's next pass. Receiving and the speakers are untouched.
    pub fn set_tap(&self, tap: Option<Arc<SoundTap>>) {
        if let Ok(mut slot) = self.tap.lock() {
            *slot = tap;
        }
    }

    /// Whether this sound is being carried on to a tap.
    pub fn tapped(&self) -> bool {
        self.tap.lock().is_ok_and(|slot| slot.is_some())
    }

    /// Each channel's peak over the last tenth of a second, 1.0 being full
    /// scale — a meter's reading, whether or not the sound is audible
    /// (MV-11). All zero until the first packets, and again once they
    /// stop.
    pub fn levels(&self) -> Vec<f32> {
        self.levels.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// Stop the pump thread, which closes the sound device with it.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.pump.lock().ok().and_then(|mut p| p.take()) {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

impl OutState {
    fn snapshot(&self) -> AudioOutStats {
        let ring = self.ring.lock().ok().and_then(|r| r.clone());
        let sample_rate = self.sample_rate.load(Ordering::Relaxed);
        let channels = self.channels.load(Ordering::Relaxed) as u16;
        let buffered_ms = match (&ring, sample_rate, channels) {
            (Some(ring), rate, channels) if rate > 0 && channels > 0 => {
                ring.len() as f64 / (rate as f64 * f64::from(channels)) * 1000.0
            }
            _ => 0.0,
        };
        AudioOutStats {
            device: self.device.lock().ok().and_then(|d| d.clone()),
            problem: self.problem.lock().ok().and_then(|p| p.clone()),
            sample_rate,
            channels,
            buffered_ms,
            underrun_samples: ring.as_ref().map(|r| r.underruns()).unwrap_or(0),
            overrun_samples: ring.as_ref().map(|r| r.overruns()).unwrap_or(0),
            late_samples: self.late_samples.load(Ordering::Relaxed),
            reprimes: self.reprimes.load(Ordering::Relaxed),
            block_frames: self.block_frames.load(Ordering::Relaxed),
            playing: self.playing.load(Ordering::Relaxed),
        }
    }

    fn fail(&self, problem: String) {
        lunalux_log::say!("viewer-dev: audio out: {problem}");
        if let Ok(mut slot) = self.problem.lock() {
            *slot = Some(problem);
        }
    }
}

// =====================================================================
// The pump thread
// =====================================================================

/// The pump thread's whole life: open the device, then move audio from the
/// session queue into the ring until told to stop.
fn pump(
    monitor: Arc<AudioMonitor>,
    audio: AudioReceiver,
    mut rtcp: Option<RtcpReceiver>,
    stop: Arc<AtomicBool>,
) {
    // Asked for before anything else on this thread, and read back from
    // the kernel rather than assumed (ADR 0009/0011) — a reservation that
    // was refused is a reservation this thread does not have.
    let _reservation = lunalux_net::reserve_realtime(
        RESERVATION_PERIOD.as_nanos() as u64,
        RESERVATION_COMPUTATION.as_nanos() as u64,
    );
    let format = audio.format();
    let ring_samples =
        (format.sample_rate as u64 * RING_MS / 1000) as usize * format.channels.max(1) as usize;

    // The device, and with it the only `!Send` value in this module. It
    // lives and dies on this thread — see the module docs — and closes
    // when this function returns. Opened while the sound is audible and
    // closed while it is not (V-06), each time with a ring of its own, so
    // a sound made audible again starts from what is arriving now rather
    // than from what was left in a ring nobody was playing.
    let mut output: Option<(Arc<Ring>, device::Handle)> = None;

    // Wire-native big-endian samples unpack into this and go straight into
    // the ring: allocated once, here, and reused for every packet.
    let mut scratch = vec![0i32; format.channels as usize * MAX_SAMPLE_FRAMES];
    let mut floats = vec![0.0f32; scratch.len()];
    let channels = format.channels.max(1) as usize;
    let full_scale = format.sample.full_scale() as f32;
    // MV-11's meters: each channel's peak since the last publication.
    let mut peaks = vec![0.0f32; channels];
    let mut metered_at = Instant::now();

    while !stop.load(Ordering::Acquire) {
        // Once a pass, not once a packet: a tile becoming the monitored
        // one reaches this pump within a pass.
        let tap = monitor.tap.lock().ok().and_then(|slot| slot.clone());
        let audible = monitor.out.audible.load(Ordering::Relaxed);
        if audible && output.is_none() {
            let ring = Arc::new(Ring::new(ring_samples));
            if let Ok(mut slot) = monitor.out.ring.lock() {
                *slot = Some(Arc::clone(&ring));
            }
            monitor.out.playing.store(false, Ordering::Relaxed);
            let handle = device::open(&monitor.out, &ring, format.sample_rate, format.channels);
            output = Some((ring, handle));
        } else if !audible && output.is_some() {
            output = None;
            monitor.out.playing.store(false, Ordering::Relaxed);
            if let Ok(mut slot) = monitor.out.ring.lock() {
                *slot = None;
            }
        }
        // Recomputed every pass rather than once: the device's block size
        // is not known until it has asked for one, and a device can be
        // reconfigured under a running stream.
        let (prime_samples, max_samples) = buffer_target(
            format.sample_rate,
            channels,
            monitor.out.block_frames.load(Ordering::Relaxed),
        );
        if let (Some(rtcp), Ok(mut sync)) = (rtcp.as_mut(), monitor.sync.lock()) {
            rtcp.drain_into(&mut sync);
        }
        let mut seen = 0usize;
        while let Some(frame) = audio.audio().try_recv() {
            // Noted before the buffer decision, always: the measurement is
            // about the stream, and a packet this viewer chose not to play
            // still arrived.
            if let Ok(mut sync) = monitor.sync.lock() {
                sync.note_audio(&frame);
            }
            seen += 1;
            // Unpacked once, whatever happens to it next: metered, carried
            // on to the tap, and played — each only if wanted.
            let Some(samples) = unpack(&frame, &mut scratch) else {
                continue;
            };
            let unpacked = &scratch[..samples];
            meter(unpacked, channels, full_scale, &mut peaks);
            if let Some(tap) = &tap {
                tap.offer(
                    unpacked,
                    channels,
                    format.sample.full_scale(),
                    format.sample_rate,
                );
            }
            if let Some((ring, _)) = output.as_ref() {
                if ring.len() + samples > max_samples {
                    // Further behind the picture than MAX_BUFFER_MS allows.
                    // Dropped, not buffered — see that constant.
                    monitor
                        .out
                        .late_samples
                        .fetch_add(samples as u64, Ordering::Relaxed);
                } else {
                    push_unpacked(unpacked, ring, &mut floats, full_scale);
                }
            }
            // Otherwise received, metered and measured, and not played:
            // this is not the sound on the speakers.
            if seen >= MAX_PACKETS_PER_PASS {
                break;
            }
        }
        if metered_at.elapsed() >= METER_PERIOD {
            metered_at = Instant::now();
            if let Ok(mut levels) = monitor.levels.lock() {
                if levels.len() == peaks.len() {
                    levels.copy_from_slice(&peaks);
                }
            }
            peaks.fill(0.0);
        }
        // Priming, with hysteresis. Playback starts once the ring holds
        // the target and stops the moment it is empty — which turns a
        // stall into one gap of silence and a re-prime, instead of a
        // dribble of half-full callbacks clicking all the way back up.
        // The two thresholds are deliberately far apart for that reason.
        if let Some((ring, _)) = output.as_ref() {
            let buffered = ring.len();
            if monitor.out.playing.load(Ordering::Relaxed) {
                if buffered == 0 {
                    monitor.out.playing.store(false, Ordering::Relaxed);
                    monitor.out.reprimes.fetch_add(1, Ordering::Relaxed);
                }
            } else if buffered >= prime_samples {
                monitor.out.playing.store(true, Ordering::Relaxed);
            }
        }

        // The counters the overlay reads, refreshed once per pass rather
        // than on every packet: the same discipline a session uses for its
        // mirrored RX stats.
        if let Ok(mut slot) = monitor.session.lock() {
            *slot = audio.stats();
        }
        if let (Some(rtcp), Ok(mut slot)) = (rtcp.as_ref(), monitor.rtcp.lock()) {
            *slot = rtcp.stats();
        }

        if seen == 0 {
            thread::sleep(IDLE_SLEEP);
        }
    }
    // `output` drops here, which is what closes the sound device.
}

/// Packets the pump handles before it comes up for air to publish counters
/// and check the stop flag. At 1 ms packets this is a tenth of a second,
/// and the loop also comes round whenever the session queue runs dry —
/// which on a live flow is every packet.
const MAX_PACKETS_PER_PASS: usize = 100;

/// The largest packet this pump will unpack in one go.
///
/// 480 sample frames is 10 ms at 48 kHz — forty times the standard packet
/// time, and more than any AES67 packet time allows. A packet longer than
/// this is not a packet time we recognise, and it is skipped rather than
/// silently truncated (the session has already counted it as delivered;
/// what is counted here is that the *device* did not get it).
const MAX_SAMPLE_FRAMES: usize = 480;

/// Unpack one packet's wire-native samples into `scratch`, returning how
/// many there are — or `None` for a packet longer than the scratch (see
/// [`MAX_SAMPLE_FRAMES`]) or one that would not unpack.
fn unpack(frame: &AudioFrame, scratch: &mut [i32]) -> Option<usize> {
    let samples = frame.samples();
    if samples > scratch.len() {
        return None;
    }
    frame.unpack_into(&mut scratch[..samples]).ok()?;
    Some(samples)
}

/// Normalise unpacked samples to `f32` and store them in the ring,
/// returning how many it stored.
fn push_unpacked(unpacked: &[i32], ring: &Ring, floats: &mut [f32], full_scale: f32) -> usize {
    let samples = unpacked.len().min(floats.len());
    for (out, raw) in floats[..samples].iter_mut().zip(unpacked) {
        *out = *raw as f32 / full_scale;
    }
    ring.push(&floats[..samples])
}

/// Unpack one packet into the ring, returning how many samples it stored:
/// the pump's two steps in one, for the tests that check the arithmetic.
#[cfg(test)]
fn push_frame(
    frame: &AudioFrame,
    ring: &Ring,
    scratch: &mut [i32],
    floats: &mut [f32],
    full_scale: f32,
) -> usize {
    match unpack(frame, scratch) {
        Some(samples) => push_unpacked(&scratch[..samples], ring, floats, full_scale),
        None => 0,
    }
}

/// Raise each channel's running peak to what this packet reached, 1.0
/// being full scale.
fn meter(unpacked: &[i32], channels: usize, full_scale: f32, peaks: &mut [f32]) {
    for frame in unpacked.chunks_exact(channels.max(1)) {
        for (peak, sample) in peaks.iter_mut().zip(frame) {
            let level = (*sample as f32).abs() / full_scale;
            if level > *peak {
                *peak = level;
            }
        }
    }
}

// =====================================================================
// The sound device
// =====================================================================

#[cfg(target_os = "macos")]
mod device {
    use super::{OutState, Ring};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    /// The block size to ask the device for, in milliseconds, when it will
    /// take a fixed one.
    ///
    /// Every millisecond of block is three milliseconds of ring (see
    /// [`BLOCKS_BUFFERED`](super::BLOCKS_BUFFERED)), so this asks for a
    /// small one — and a device that will not take it simply keeps its
    /// own, with [`buffer_target`](super::buffer_target) sizing itself
    /// from what the callback actually asks for instead.
    const WANTED_BLOCK_MS: u64 = 5;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    /// Anything that can be dropped to close the device.
    pub type Handle = Option<cpal::Stream>;

    /// Open the default output device at the stream's own sample rate, and
    /// start it playing out of `ring`.
    ///
    /// **The stream's rate, or nothing.** A device that will not take
    /// 48 kHz would need a resampler, and a resampler that quietly changed
    /// the audio would be the wrong answer to "is this stream in sync" —
    /// so this says what it cannot do and plays silence, which is the
    /// project's rule for a receiver that cannot do what was asked.
    pub fn open(out: &Arc<OutState>, ring: &Arc<Ring>, sample_rate: u32, channels: u16) -> Handle {
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            out.fail("this machine has no default output device".to_string());
            return None;
        };
        // `DeviceTrait: Display` is how cpal 0.18 names a device; the
        // structured `description()` carries more than an overlay line
        // wants.
        let name = device.to_string();

        let supported = match device.supported_output_configs() {
            Ok(configs) => configs,
            Err(e) => {
                out.fail(format!("{name} would not describe itself: {e}"));
                return None;
            }
        };
        // The narrowest device config that carries this stream: its own
        // sample rate, `f32` samples, and at least one channel per
        // essence channel where the device has them.
        // `cpal::SampleRate` is a plain `u32` in 0.18.
        let wanted: cpal::SampleRate = sample_rate;
        let Some(range) = supported
            .filter(|c| c.sample_format() == cpal::SampleFormat::F32)
            .filter(|c| c.min_sample_rate() <= wanted && wanted <= c.max_sample_rate())
            .min_by_key(|c| c.channels())
        else {
            out.fail(format!(
                "{name} does not offer {sample_rate} Hz f32 output; nothing is resampled, so \
                 there is no sound"
            ));
            return None;
        };
        let device_channels = range.channels();
        let mut config = range.with_sample_rate(wanted).config();
        // A small block if the device will take one: every millisecond of
        // block costs three in the ring (see `BLOCKS_BUFFERED`), and the
        // whole point of this path is audio that arrives with its picture.
        // A device that offers no range keeps its own default, and the
        // pump sizes itself from what the callback asks for.
        if let cpal::SupportedBufferSize::Range { min, max } = *range.buffer_size() {
            let wanted_frames = (sample_rate as u64 * WANTED_BLOCK_MS / 1000) as u32;
            config.buffer_size = cpal::BufferSize::Fixed(wanted_frames.clamp(min, max));
        }

        let ring = Arc::clone(ring);
        let out_for_errors = Arc::clone(out);
        let out_for_blocks = Arc::clone(out);
        let playing = Arc::clone(out);
        let essence_channels = channels.max(1) as usize;
        let device_channel_count = device_channels.max(1) as usize;
        // Scratch for the essence's own channel layout, allocated here and
        // captured by the callback: the callback itself allocates nothing.
        let mut staging = vec![0.0f32; 8192];

        let stream = device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let frames = data.len() / device_channel_count;
                // What the pump sizes its buffer from. One relaxed store
                // per callback, which is as close to free as a cross-thread
                // fact gets.
                out_for_blocks
                    .block_frames
                    .store(frames as u32, Ordering::Relaxed);
                // Not started, or re-priming after a stall. Silence, and
                // **not** counted as an underrun: an underrun is audio
                // that should have been there, and during priming none
                // should. Counting it would have made the one number that
                // says "this run clicked" say "this run started" instead.
                if !playing.playing.load(Ordering::Relaxed) {
                    data.fill(0.0);
                    return;
                }
                let wanted = frames * essence_channels;
                if wanted > staging.len() {
                    // A callback asking for more than the staging buffer
                    // holds would have to allocate to serve it, and an
                    // allocation on the audio thread is a dropout. Silence
                    // is the honest answer, and the ring counts the gap.
                    data.fill(0.0);
                    return;
                }
                let got = ring.pop_into(&mut staging[..wanted]);
                let _ = got;
                // The pair the operator chose (V-06): where the device's
                // first channel reads from in each essence frame.
                let first = playing.pair.load(Ordering::Relaxed) as usize * 2;
                for (frame, slot) in data.chunks_mut(device_channel_count).enumerate() {
                    for (channel, sample) in slot.iter_mut().enumerate() {
                        // Fewer essence channels than the device has: the
                        // essence's channels repeat across the device's,
                        // so stereo content out of a mono essence is the
                        // same sound in both ears rather than one silent.
                        *sample = staging
                            [frame * essence_channels + (first + channel) % essence_channels];
                    }
                }
            },
            move |e| out_for_errors.fail(format!("the sound device stopped: {e}")),
            None,
        );
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                out.fail(format!("{name} would not open at {sample_rate} Hz: {e}"));
                return None;
            }
        };
        if let Err(e) = stream.play() {
            out.fail(format!("{name} would not start: {e}"));
            return None;
        }

        out.sample_rate.store(sample_rate, Ordering::Relaxed);
        out.channels
            .store(u32::from(device_channels), Ordering::Relaxed);
        if let Ok(mut slot) = out.device.lock() {
            *slot = Some(format!("{name} ({device_channels}ch {sample_rate} Hz)"));
        }
        lunalux_log::say!(
            "viewer-dev: audio out: {name}, {device_channels} channels at {sample_rate} Hz"
        );
        Some(stream)
    }
}

/// Every platform that is not macOS, where `cpal` is not a dependency of
/// this crate.
///
/// Deliberate and stated rather than silent: `cpal`'s Linux backend links
/// ALSA through `alsa-sys`, which puts a system library (`libasound2-dev`)
/// in the way of `cargo test --workspace` on a machine that today needs
/// none. The project's first target is an ARM Mac (ADR 0001/0004) and this
/// is a dev tool, so the cost was not judged worth paying for every
/// contributor and every CI run. **The seam is one target-conditional
/// dependency and one `cfg` — see `Cargo.toml` — if the architect decides
/// otherwise.** Everything else on this page, including the skew
/// measurement, works everywhere.
#[cfg(not(target_os = "macos"))]
mod device {
    use super::{OutState, Ring};
    use std::sync::Arc;

    /// Nothing to close, because nothing was opened.
    ///
    /// A unit *struct* rather than `()` so that the `drop` at the end of
    /// `pump` — which is what closes the device on the platform that has
    /// one — is a real drop here too, and `pump` needs no `cfg` of its own.
    pub struct Handle;

    pub fn open(
        out: &Arc<OutState>,
        _ring: &Arc<Ring>,
        _sample_rate: u32,
        _channels: u16,
    ) -> Handle {
        out.fail(
            "audio output is built on macOS only in this viewer; the skew measurement below is \
             still live"
                .to_string(),
        );
        Handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Before the device has said anything, the floor applies; once it
    /// has, the target is three of its blocks — whichever is larger, so a
    /// device asking for big blocks is served and one asking for small
    /// ones does not shrink the buffer to nothing.
    #[test]
    fn the_buffer_target_follows_the_devices_block_size() {
        // Nothing known yet: MIN_BUFFER_MS of stereo at 48 kHz.
        let (prime, max) = buffer_target(48_000, 2, 0);
        assert_eq!(prime, 12 * 48 * 2);
        assert_eq!(max, (12 + 10) * 48 * 2);

        // A 128-frame block (2.7 ms) is small enough that three of them
        // are still under the floor, so the floor decides.
        assert_eq!(buffer_target(48_000, 2, 128), (prime, max));

        // A 256-frame block (5.3 ms) is not — three of them is 16 ms, and
        // that is what gets buffered.
        let (prime, max) = buffer_target(48_000, 2, 256);
        assert_eq!(prime, 256 * 3 * 2);
        assert_eq!(max, (256 * 3 + 480) * 2);

        // And a device asking for 512-frame blocks gets 32 ms, because a
        // buffer under one block underruns on every single callback.
        assert_eq!(buffer_target(48_000, 2, 512).0, 512 * 3 * 2);

        // Mono halves the sample counts and changes nothing else.
        assert_eq!(buffer_target(48_000, 1, 512).0, 512 * 3);

        // A rate other than 48 kHz scales the floor with it.
        assert_eq!(buffer_target(96_000, 2, 0).0, 12 * 96 * 2);
    }

    #[test]
    fn a_ring_rounds_its_capacity_up_and_keeps_one_slot_free() {
        let ring = Ring::new(1000);
        assert!(ring.is_empty());
        // 1024 slots, one always empty so full and empty are telling apart.
        assert_eq!(ring.free(), 1023);
    }

    #[test]
    fn what_goes_in_comes_out_in_order() {
        let ring = Ring::new(64);
        let written: Vec<f32> = (0..40).map(|i| i as f32 * 0.01).collect();
        assert_eq!(ring.push(&written), 40);
        assert_eq!(ring.len(), 40);

        let mut out = vec![0.0f32; 40];
        assert_eq!(ring.pop_into(&mut out), 40);
        assert_eq!(out, written);
        assert!(ring.is_empty());
        assert_eq!(ring.underruns(), 0);
    }

    /// The index arithmetic has to survive the wrap, which is the only
    /// thing that ever goes wrong in a ring.
    #[test]
    fn writing_and_reading_past_the_wrap_is_still_in_order() {
        let ring = Ring::new(8);
        let mut expected = 0.0f32;
        let mut out = [0.0f32; 5];
        for _ in 0..20 {
            let batch: Vec<f32> = (0..5).map(|i| expected + i as f32).collect();
            assert_eq!(ring.push(&batch), 5, "the ring was drained each round");
            assert_eq!(ring.pop_into(&mut out), 5);
            assert_eq!(out.to_vec(), batch);
            expected += 5.0;
        }
        assert_eq!(ring.overruns(), 0);
        assert_eq!(ring.underruns(), 0);
    }

    /// An underrun is silence and a counter, never a repeated sample and
    /// never a stale one.
    #[test]
    fn an_underrun_is_silence_and_is_counted() {
        let ring = Ring::new(16);
        ring.push(&[1.0, 2.0]);
        let mut out = [9.0f32; 6];
        assert_eq!(ring.pop_into(&mut out), 2);
        assert_eq!(out, [1.0, 2.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(ring.underruns(), 4);
    }

    /// An overrun drops the newest and counts it: the reader owns the read
    /// index, so the writer cannot evict the oldest without giving up
    /// being single-producer.
    #[test]
    fn an_overrun_drops_what_did_not_fit_and_counts_it() {
        let ring = Ring::new(8);
        let batch: Vec<f32> = (0..10).map(|i| i as f32).collect();
        assert_eq!(ring.push(&batch), 7, "eight slots, one kept free");
        assert_eq!(ring.overruns(), 3);

        let mut out = [0.0f32; 7];
        ring.pop_into(&mut out);
        assert_eq!(
            out,
            [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
            "the oldest survived"
        );
    }

    /// A producer and a consumer on two real threads, which is the only
    /// arrangement this type is ever used in.
    #[test]
    fn a_producer_and_a_consumer_on_two_threads_lose_nothing() {
        let ring = Arc::new(Ring::new(256));
        let writer = Arc::clone(&ring);
        let producer = thread::spawn(move || {
            let mut sent = 0u32;
            while sent < 100_000 {
                let batch: Vec<f32> = (0..48).map(|i| (sent + i) as f32).collect();
                let stored = writer.push(&batch);
                sent += stored as u32;
                if stored < batch.len() {
                    thread::yield_now();
                }
            }
        });

        let mut expected = 0.0f32;
        let mut out = [0.0f32; 32];
        let mut seen = 0u32;
        while seen < 100_000 {
            // Only ever ask for what is there, so a zero underrun count
            // means the two indices never disagreed — asking for more
            // than is available is a *legal* underrun and would prove
            // nothing here.
            let ready = ring.len().min(out.len());
            if ready == 0 {
                thread::yield_now();
                continue;
            }
            let got = ring.pop_into(&mut out[..ready]);
            for sample in &out[..got] {
                assert_eq!(*sample, expected, "a sample arrived out of order");
                expected += 1.0;
            }
            seen += got as u32;
        }
        producer.join().expect("the producer finished");
        assert_eq!(
            ring.underruns(),
            0,
            "the consumer only asked for what it saw"
        );
    }

    /// The one piece of audio *arithmetic* in this viewer, and the one
    /// nothing else would catch: wire-native big-endian L24 has to reach
    /// the device as `f32` in ±1.0, in the order it was sent.
    ///
    /// A conversion that divided by the wrong full scale would be quiet or
    /// clipped rather than wrong-looking, and a conversion that lost the
    /// interleave would be plausible-sounding audio in the wrong channels
    /// — which is exactly the failure `AudioFrame::channel_into` exists to
    /// prevent, tested here at the other end of the same path.
    #[test]
    fn wire_native_samples_reach_the_ring_as_normalised_floats() {
        use lunalux_stream::FramePool;
        use st2110_core::audio::{self, AudioFormat};

        let format = AudioFormat::l24_48k_stereo();
        let full = format.sample.full_scale();
        // The bounds, half scale and zero, in antiphase across the pair —
        // the tone's own shape. Two's complement is asymmetric, so the
        // positive bound is `full - 1` and the negative one is `-full`.
        let samples: Vec<i32> = vec![full - 1, -full, full / 2, -full / 2, 0, 0, -full, full - 1];
        let pool = FramePool::new(samples.len() * 3, 1).expect("a pool of one packet");
        let mut buf = pool.acquire().expect("a buffer");
        let written = audio::pack(&format, &samples, &mut buf).expect("in range");
        buf.set_len(written);
        let frame = AudioFrame {
            format,
            data: buf,
            sample_frames: (samples.len() / 2) as u32,
            rtp_time: 0,
            arrival: lunalux_timebase::MediaTime(0),
            index: 0,
        };

        let ring = Ring::new(64);
        let mut scratch = vec![0i32; 64];
        let mut floats = vec![0.0f32; 64];
        let stored = push_frame(&frame, &ring, &mut scratch, &mut floats, full as f32);
        assert_eq!(stored, samples.len());

        let mut out = vec![0.0f32; samples.len()];
        assert_eq!(ring.pop_into(&mut out), samples.len());
        let top = (full - 1) as f32 / full as f32;
        assert_eq!(
            out,
            vec![top, -1.0, 0.5, -0.5, 0.0, 0.0, -1.0, top],
            "interleaved, in order, normalised to the format's own full scale"
        );
        assert!(
            (1.0 - top) < 1e-6,
            "the positive bound should sit just under 1.0, not at {top}"
        );
    }

    /// A packet longer than the pump's scratch is skipped whole rather
    /// than truncated into a click.
    #[test]
    fn an_implausibly_long_packet_is_skipped_not_truncated() {
        use lunalux_stream::FramePool;
        use st2110_core::audio::{self, AudioFormat};

        let format = AudioFormat::l24_48k_stereo();
        let samples = vec![0i32; 16];
        let pool = FramePool::new(samples.len() * 3, 1).expect("a pool");
        let mut buf = pool.acquire().expect("a buffer");
        let written = audio::pack(&format, &samples, &mut buf).expect("in range");
        buf.set_len(written);
        let frame = AudioFrame {
            format,
            data: buf,
            sample_frames: 8,
            rtp_time: 0,
            arrival: lunalux_timebase::MediaTime(0),
            index: 0,
        };

        let ring = Ring::new(64);
        let mut scratch = vec![0i32; 4];
        let mut floats = vec![0.0f32; 4];
        assert_eq!(push_frame(&frame, &ring, &mut scratch, &mut floats, 1.0), 0);
        assert!(ring.is_empty(), "nothing half-written reached the device");
    }

    const L16: i32 = 1 << 15;
    const L24: i32 = 1 << 23;

    /// Enough of a sound to take a tap past its fill, in `channels`, each
    /// channel's samples the channel's number times `step`.
    fn offer_ms(tap: &SoundTap, ms: usize, channels: usize, full_scale: i32, step: i32) {
        let frames = 48 * ms;
        let samples: Vec<i32> = (0..frames * channels)
            .map(|i| (i % channels) as i32 * step + step)
            .collect();
        for packet in samples.chunks(48 * channels) {
            tap.offer(packet, channels, full_scale, 48_000);
        }
    }

    /// A stereo output carries the pair the operator is listening to,
    /// scaled from the received format to its own: an L16 sound into an
    /// L24 sender is exactly a shift of eight.
    #[test]
    fn a_tap_carries_the_chosen_pair_scaled_to_the_sender() {
        let tap = SoundTap::new(48_000, 2, L24, Carve::Pair(1));
        offer_ms(&tap, 20, 4, L16, 100);
        let mut out = vec![0i32; 2 * 48];
        assert_eq!(tap.take(&mut out), out.len());
        // Channels 3 and 4 of the sound (300, 400), at L24's scale.
        for frame in out.chunks_exact(2) {
            assert_eq!(frame, [300 * 256, 400 * 256]);
        }
    }

    /// An SDI embed carries a sound's channels where they were, and
    /// silence above what it has.
    #[test]
    fn a_straight_tap_keeps_channels_in_place_and_silences_the_rest() {
        let tap = SoundTap::new(48_000, 16, L24, Carve::Straight);
        offer_ms(&tap, 20, 2, L24, 1000);
        let mut out = vec![0i32; 16 * 6];
        assert_eq!(tap.take(&mut out), out.len());
        for frame in out.chunks_exact(16) {
            assert_eq!(&frame[..2], [1000, 2000]);
            assert!(frame[2..].iter().all(|s| *s == 0), "{frame:?}");
        }
    }

    /// A pair past the sound's last channel wraps round, as the speakers'
    /// selector does, rather than going silent.
    #[test]
    fn a_pair_past_the_last_channel_wraps_round() {
        let tap = SoundTap::new(48_000, 2, L24, Carve::Pair(3));
        offer_ms(&tap, 20, 2, L24, 10);
        let mut out = vec![0i32; 2];
        tap.take(&mut out);
        assert_eq!(out, [10, 20]);
    }

    /// Silence while it fills, and not an underrun; once flowing, a sender
    /// asking for more than there is gets silence for the rest and a gap
    /// is counted.
    #[test]
    fn a_tap_fills_before_it_flows_and_counts_a_gap_when_it_runs_dry() {
        let tap = SoundTap::new(48_000, 2, L24, Carve::Straight);
        let mut out = vec![7i32; 2 * 48];
        offer_ms(&tap, 5, 2, L24, 1);
        assert_eq!(tap.take(&mut out), 0, "5 ms is under the 10 ms fill");
        assert!(out.iter().all(|s| *s == 0));
        assert_eq!(tap.stats().underrun_samples, 0, "filling is not a gap");
        assert!(!tap.stats().flowing);

        offer_ms(&tap, 10, 2, L24, 1);
        let mut drained = 0;
        while tap.take(&mut out) == out.len() {
            drained += 1;
        }
        assert_eq!(drained, 15, "15 ms offered, taken a millisecond at a time");
        let stats = tap.stats();
        assert_eq!(stats.gaps, 1);
        assert_eq!(stats.underrun_samples, out.len() as u64);
        assert!(!stats.flowing, "it fills again before it flows again");
    }

    /// Past its ceiling a tap drops what arrives, newest first, and counts
    /// it — the output carries the sound of now, not a backlog.
    #[test]
    fn a_tap_drops_what_would_put_it_too_far_behind() {
        let tap = SoundTap::new(48_000, 2, L24, Carve::Straight);
        offer_ms(&tap, 100, 2, L24, 1);
        let stats = tap.stats();
        assert!(stats.buffered_ms <= TAP_MAX_MS as f64, "{stats:?}");
        assert_eq!(stats.late_samples, (100 - TAP_MAX_MS) * 48 * 2);
    }

    /// Nothing is resampled: a sound at another rate is refused and said.
    #[test]
    fn a_tap_refuses_a_rate_it_would_have_to_resample() {
        let tap = SoundTap::new(48_000, 2, L24, Carve::Straight);
        tap.offer(&[1, 2, 3, 4], 2, L24, 96_000);
        assert_eq!(tap.stats().refused_rate, Some(96_000));
        assert_eq!(tap.stats().buffered_ms, 0.0);
        offer_ms(&tap, 1, 2, L24, 1);
        assert_eq!(tap.stats().refused_rate, None, "a 48 kHz sound clears it");
    }

    #[test]
    fn a_meter_reads_each_channels_peak_against_full_scale() {
        let mut peaks = vec![0.0f32; 2];
        meter(&[L24 / 2, -L24 / 4, -L24, 0], 2, L24 as f32, &mut peaks);
        assert_eq!(peaks, vec![1.0, 0.25]);
    }

    #[test]
    fn the_overlay_says_what_is_wrong_rather_than_going_quiet() {
        let stats = AudioOutStats {
            problem: Some("this machine has no default output device".to_string()),
            ..Default::default()
        };
        assert_eq!(
            stats.summary(),
            "audio out: this machine has no default output device"
        );

        let filling = AudioOutStats {
            device: Some("Speakers (2ch 48000 Hz)".to_string()),
            ..Default::default()
        };
        assert_eq!(
            filling.summary(),
            "audio out: Speakers (2ch 48000 Hz) — filling buffer"
        );

        let playing = AudioOutStats {
            device: Some("Speakers (2ch 48000 Hz)".to_string()),
            buffered_ms: 21.4,
            playing: true,
            underrun_samples: 96,
            reprimes: 2,
            late_samples: 9_600,
            ..Default::default()
        };
        assert_eq!(
            playing.summary(),
            "audio out: Speakers (2ch 48000 Hz), 21 ms buffered (2 gaps, 96 underrun / 0 overrun \
             samples)"
        );

        // A clean run says only what it is doing — and a startup backlog
        // discarded to keep the audio with the picture is not a fault, so
        // `late_samples` alone does not make the line longer.
        let clean = AudioOutStats {
            device: Some("Speakers (2ch 48000 Hz)".to_string()),
            buffered_ms: 16.0,
            playing: true,
            late_samples: 6_912,
            ..Default::default()
        };
        assert_eq!(
            clean.summary(),
            "audio out: Speakers (2ch 48000 Hz), 16 ms buffered"
        );
    }
}
