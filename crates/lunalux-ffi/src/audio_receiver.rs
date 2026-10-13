//! The audio receiver half of the C ABI (OBS-09): open an SDP's `m=audio`
//! section, pull its samples as float, and learn where each run of them
//! belongs against the picture.
//!
//! O-04 gave the ABI audio on the way *out*; this is the way in. Its
//! consumer is the OBS source, which until now carried the picture of a
//! stream with both essences and stayed silent.
//!
//! # What a host pulls
//!
//! [`lunalux_audio_receiver_read`] copies **one contiguous run** of sample
//! frames into a buffer the host owns: interleaved `float`, full scale
//! ±1.0, every channel the essence carries. A run never spans a
//! discontinuity the host would have to know about, and it comes with the
//! one number a presenter needs — [`LlAudioRead::present_ns`], the stamp
//! on the video's own clock that its first sample lines up with.
//!
//! Callback-free and non-blocking, like the video receiver's
//! `try_recv_latest`: [`LL_AGAIN`] when nothing is waiting. A host calls it
//! on the tick it already has, until it says `LL_AGAIN`.
//!
//! # Loss is filled, and said
//!
//! A packet that never arrived leaves a hole in the sender's timeline.
//! Closing it up would pull every later sample earlier — out of sync with
//! the picture by the length of the hole, for the rest of the run — so the
//! hole is **filled with silence of exactly its length**, and counted:
//! [`LlAudioRead::filled_frames`] on the run, and
//! [`LlAudioStats::frames_filled`] for the session. Silence standing in for
//! loss is never passed off as the sender's silence; the counters say which
//! is which.
//!
//! A hole longer than [`LL_AUDIO_MAX_FILL_MS`] is not a loss, it is the stream
//! stopping and starting again (a sender restart, a re-route). That starts
//! a new run with [`LlAudioRead::resynced`] set and a fresh
//! `present_ns`, so the host places it where it belongs rather than where
//! the old timeline would have put it.
//!
//! # Where a run belongs: the A/V pairing
//!
//! A video frame's `arrival_ns` is when its first packet reached us. The
//! question for a sample is *which* video arrival stamp it goes with — the
//! one for the frame that the sender made at the same instant. That is
//! `lunalux_stream::AvSync`'s skew exactly (the difference between the two
//! essences' delays, both epochs cancelling), so:
//!
//! ```text
//!   present_ns = arrival of the run's first sample − measured skew
//! ```
//!
//! For that the pairing needs both essences' timelines. The audio it sees
//! itself; the video it is **told**, by the host calling
//! [`lunalux_audio_receiver_note_video`] with each frame's `rtp_time` and
//! `arrival_ns` — two numbers the host already has from
//! `lunalux_receiver_try_recv_latest`. That keeps the video receiver
//! exactly as it was: no shared state, no lock on its path, nothing a
//! video-only host can notice. The basis is the sender's RTCP Sender
//! Reports when they arrive, or the description's shared `a=mediaclk` when
//! both essences declare one (see [`LlAvAlignment`]).
//!
//! # Nothing here takes the engine lock on the pull path
//!
//! `read`, `note_video` and `stats` touch the session's delivery queue and
//! this handle's own small `Mutex` — never the engine's. Opening and
//! freeing take the engine lock, as the video receiver's do.

use std::ffi::{c_char, CStr};
use std::sync::Mutex;

use lunalux_stream::rtcp::SenderReport;
use lunalux_stream::{
    AudioFrame, AudioReceiver, AudioReceiverConfig, AvSync, Essence, RtcpReceiver,
    RtcpReceiverConfig, SessionId,
};
use lunalux_timebase::MediaTime;

use crate::engine::{lock, null_arg, LlEngine, SharedEngine};
use crate::error::{
    clear_error, set_error, LL_AGAIN, LL_ERR_CONFIG, LL_ERR_OPEN, LL_ERR_PANIC, LL_ERR_SDP, LL_OK,
};
use crate::guard;
use crate::receiver::{interface_selector, into_c_string};

/// The longest hole filled with silence, in milliseconds. Anything longer
/// is the stream restarting, not packets lost, and starts a new run.
///
/// Long enough to ride out a host that did not pull for most of a second
/// (the session's queue holds [`QUEUE_MS`]; what it evicted comes back as
/// a hole this size), short enough that a sender restarting a second later
/// is not stitched onto its old timeline.
pub const LL_AUDIO_MAX_FILL_MS: u32 = 1000;

/// How much audio the session's delivery queue holds for a host that is
/// late to pull: half a second. At the converter's 125 µs packet time that
/// is 4000 packets — the engine's default of 128 would be 16 ms, shorter
/// than one OBS tick.
const QUEUE_MS: u32 = 500;

/// Whether a run's `present_ns` is aligned with the picture, and on what
/// evidence.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlAvAlignment {
    /// There is no picture to align with: the description carries no video
    /// essence. `present_ns` is the arrival stamp, unadjusted.
    Unpaired = 0,
    /// Aligned by what the description *declares* the sender's
    /// packetization contributes (`a=ptime` less `TROFF`), because nothing
    /// has been measured yet — no Sender Report from both essences, and no
    /// shared `mediaclk`. Usually within a millisecond or two of the truth,
    /// and never better than it.
    Declared = 1,
    /// Aligned by the measured skew between the two essences.
    Measured = 2,
}

/// What the audio essence is, read once from the SDP at open.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlAudioInfo {
    /// Samples per second per channel: 48000 for ST 2110-30.
    pub sample_rate: u32,
    /// Channels in the essence — 2 for an ordinary stereo sender, 16 for a
    /// converter's native shape. A host lays its read buffer out for this
    /// many, and says so to [`lunalux_audio_receiver_read`].
    pub channels: u16,
    /// Bits per sample on the wire: 16 (L16) or 24 (L24). What a host
    /// receives is float either way; this is for saying what the stream is.
    pub bits: u16,
    /// Sample frames per packet the description declares (`a=ptime`): 48
    /// at 1 ms, 6 at 125 µs.
    pub packet_frames: u32,
    /// Non-zero if the description also carries a video essence, so runs
    /// can be aligned with its picture. Zero means every run is
    /// [`LlAvAlignment::Unpaired`].
    pub paired: i32,
}

/// One run of audio, as [`lunalux_audio_receiver_read`] wrote it.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlAudioRead {
    /// Sample frames written: `frames * channels` floats.
    pub frames: usize,
    /// Channels per sample frame in what was written — the essence's own.
    pub channels: u16,
    /// Sample rate of what was written.
    pub sample_rate: u32,
    /// RTP timestamp (at `sample_rate`) of the first frame written.
    pub rtp_time: u32,
    /// When the first frame written reached us, nanoseconds on the engine's
    /// timebase — the clock `LlVideoFrame::arrival_ns` is on.
    pub arrival_ns: i64,
    /// Where the first frame written belongs against the picture: the
    /// `arrival_ns` a video frame made at the same instant arrived with.
    /// See [`alignment`](Self::alignment) for how it was found.
    pub present_ns: i64,
    /// How `present_ns` was found.
    pub alignment: LlAvAlignment,
    /// Of `frames`, how many are silence standing in for packets that never
    /// arrived. Zero on a clean run.
    pub filled_frames: usize,
    /// Non-zero if this run does not continue the one before it — the first
    /// run, or the stream restarting — so it must be placed by its own
    /// `present_ns` rather than after the previous run.
    pub resynced: i32,
}

impl LlAudioRead {
    fn empty() -> Self {
        Self {
            frames: 0,
            channels: 0,
            sample_rate: 0,
            rtp_time: 0,
            arrival_ns: 0,
            present_ns: 0,
            alignment: LlAvAlignment::Unpaired,
            filled_frames: 0,
            resynced: 0,
        }
    }
}

/// An audio session's counters, flattened for C.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlAudioStats {
    /// Packets the session delivered to this handle's queue.
    pub packets_delivered: u64,
    /// Packets the network lost (sequence gaps, after the join).
    pub packets_lost: u64,
    /// Distinct gaps behind `packets_lost`.
    pub loss_events: u64,
    /// Packets the queue evicted because the host did not pull for longer
    /// than it holds (half a second). The *host* is behind, not the network.
    pub packets_dropped_consumer: u64,
    /// Packets that arrived after their place in the timeline had already
    /// been read, and were dropped.
    pub packets_late: u64,
    /// Sample frames handed to the host, fill included.
    pub frames_read: u64,
    /// Sample frames of silence standing in for audio that never arrived.
    pub frames_filled: u64,
    /// Holes filled — one long outage and many short ones differ.
    pub gaps_filled: u64,
    /// Times the timeline started again (the first run, and every hole too
    /// long to fill).
    pub resyncs: u64,
    /// How the latest run was aligned.
    pub alignment: LlAvAlignment,
    /// The mean measured skew, nanoseconds: positive means the audio of an
    /// instant arrives later than the video of that instant. Zero unless
    /// `alignment` is [`LlAvAlignment::Measured`].
    pub skew_mean_ns: i64,
    /// Skew measurements behind the mean.
    pub skew_samples: u64,
}

/// An opaque audio receiver handle, as C sees it.
pub struct LlAudioReceiver {
    engine: SharedEngine,
    session: SessionId,
    rtcp_session: Option<SessionId>,
    receiver: AudioReceiver,
    info: LlAudioInfo,
    /// Everything the pull path mutates. Its own lock, not the engine's: a
    /// host's panel reading `stats` on one thread while its tick reads audio
    /// on another must not race, and must not wait on an open elsewhere.
    state: Mutex<State>,
}

struct State {
    rtcp: Option<RtcpReceiver>,
    sync: Option<AvSync>,
    /// The Sender Reports last handed to `sync`, per essence, so each is
    /// noted once rather than on every read.
    noted: [Option<SenderReport>; 2],
    reader: Reader,
    alignment: LlAvAlignment,
    /// Integer samples for one packet's conversion, reused.
    scratch: Vec<i32>,
}

// ---------------------------------------------------------------------
// The reader: continuity, fill and resync, with no engine in it
// ---------------------------------------------------------------------

/// One packet's audio, converted, with its place on the timeline.
#[derive(Debug, Clone, Default)]
struct Staged {
    rtp_time: u32,
    arrival_ns: i64,
    frames: u32,
    /// Interleaved float, `frames * channels`.
    samples: Vec<f32>,
    /// Frames of it already handed out.
    consumed: u32,
}

/// Turns a stream of packets into contiguous runs.
///
/// Pure bookkeeping over [`Staged`] packets, so every rule in the module
/// docs is testable with made-up packets and no network.
#[derive(Debug)]
struct Reader {
    channels: usize,
    sample_rate: u32,
    max_fill_frames: u32,
    /// The packet in hand, when one did not fit in the last read.
    pending: Option<Staged>,
    /// A spare staging buffer, so converting a packet never allocates once
    /// the first two have been sized.
    spare: Staged,
    /// RTP timestamp of the next sample the timeline expects, or `None`
    /// before the first run and after a resync.
    next_rtp: Option<u32>,
    /// Silence still owed to a hole being filled.
    fill_owed: u32,
    /// Arrival stamp to give a run that starts inside a hole: the next
    /// real packet's arrival, backed off by the rest of the hole.
    fill_arrival_ns: i64,
    stats: ReaderStats,
}

#[derive(Debug, Default, Clone, Copy)]
struct ReaderStats {
    packets_late: u64,
    frames_read: u64,
    frames_filled: u64,
    gaps_filled: u64,
    resyncs: u64,
}

/// What one read produced, before alignment is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    frames: usize,
    rtp_time: u32,
    arrival_ns: i64,
    filled_frames: usize,
    resynced: bool,
}

impl Reader {
    fn new(channels: u16, sample_rate: u32) -> Self {
        Self {
            channels: usize::from(channels.max(1)),
            sample_rate: sample_rate.max(1),
            max_fill_frames: (u64::from(sample_rate) * u64::from(LL_AUDIO_MAX_FILL_MS) / 1000)
                as u32,
            pending: None,
            spare: Staged::default(),
            next_rtp: None,
            fill_owed: 0,
            fill_arrival_ns: 0,
            stats: ReaderStats::default(),
        }
    }

    fn frames_to_ns(&self, frames: u32) -> i64 {
        (u64::from(frames) * 1_000_000_000 / u64::from(self.sample_rate)) as i64
    }

    /// Fill `out` (room for `capacity` frames) with the next contiguous
    /// run, taking packets from `next` as needed. `None` when there was
    /// nothing to read.
    fn read(
        &mut self,
        out: &mut [f32],
        capacity: usize,
        next: &mut dyn FnMut(&mut Staged) -> bool,
    ) -> Option<Run> {
        let mut run: Option<Run> = None;
        let mut written = 0usize;

        while written < capacity {
            // Silence owed to a hole comes first: it is the timeline's.
            if self.fill_owed > 0 {
                let n = (self.fill_owed as usize).min(capacity - written);
                out[written * self.channels..(written + n) * self.channels].fill(0.0);
                let rtp = self.next_rtp.unwrap_or(0);
                let arrival = self.fill_arrival_ns;
                let run = run.get_or_insert(Run {
                    frames: 0,
                    rtp_time: rtp,
                    arrival_ns: arrival,
                    filled_frames: 0,
                    resynced: false,
                });
                run.filled_frames += n;
                written += n;
                self.fill_owed -= n as u32;
                self.fill_arrival_ns += self.frames_to_ns(n as u32);
                self.next_rtp = Some(rtp.wrapping_add(n as u32));
                self.stats.frames_filled += n as u64;
                continue;
            }

            let mut packet = match self.pending.take() {
                Some(packet) => packet,
                None => {
                    let mut staged = std::mem::take(&mut self.spare);
                    if !next(&mut staged) {
                        self.spare = staged;
                        break;
                    }
                    staged.consumed = 0;
                    staged
                }
            };

            let start_rtp = packet.rtp_time.wrapping_add(packet.consumed);
            match self.next_rtp {
                None => {
                    // The first run, or the first after a resync.
                    if run.is_some() {
                        // Never splice a new timeline onto a run in progress.
                        self.pending = Some(packet);
                        break;
                    }
                    self.stats.resyncs += 1;
                    run = Some(Run {
                        frames: 0,
                        rtp_time: start_rtp,
                        arrival_ns: packet.arrival_ns + self.frames_to_ns(packet.consumed),
                        filled_frames: 0,
                        resynced: true,
                    });
                    self.next_rtp = Some(start_rtp);
                }
                Some(expected) => {
                    let ahead = start_rtp.wrapping_sub(expected) as i32;
                    if ahead < 0 {
                        // Behind the timeline: all of it already read, or
                        // an overlap to skip.
                        let behind = ahead.unsigned_abs();
                        let left = packet.frames - packet.consumed;
                        if behind >= left {
                            self.stats.packets_late += 1;
                            self.recycle(packet);
                            continue;
                        }
                        packet.consumed += behind;
                    } else if ahead > 0 {
                        let hole = ahead as u32;
                        if hole > self.max_fill_frames {
                            // The stream started again. End what we have;
                            // the next read begins a new timeline.
                            self.next_rtp = None;
                            self.pending = Some(packet);
                            if run.is_some() {
                                break;
                            }
                            continue;
                        }
                        self.stats.gaps_filled += 1;
                        self.fill_owed = hole;
                        self.fill_arrival_ns = packet.arrival_ns - self.frames_to_ns(hole);
                        self.pending = Some(packet);
                        continue;
                    }
                }
            }

            // Copy what fits.
            let offset = packet.consumed as usize;
            let left = (packet.frames - packet.consumed) as usize;
            let n = left.min(capacity - written);
            if run.is_none() {
                run = Some(Run {
                    frames: 0,
                    rtp_time: packet.rtp_time.wrapping_add(packet.consumed),
                    arrival_ns: packet.arrival_ns + self.frames_to_ns(packet.consumed),
                    filled_frames: 0,
                    resynced: false,
                });
            }
            out[written * self.channels..(written + n) * self.channels].copy_from_slice(
                &packet.samples[offset * self.channels..(offset + n) * self.channels],
            );
            written += n;
            packet.consumed += n as u32;
            self.next_rtp = Some(packet.rtp_time.wrapping_add(packet.consumed));
            if packet.consumed < packet.frames {
                self.pending = Some(packet);
            } else {
                self.recycle(packet);
            }
        }

        let mut run = run?;
        run.frames = written;
        self.stats.frames_read += written as u64;
        Some(run)
    }

    fn recycle(&mut self, packet: Staged) {
        if packet.samples.capacity() > self.spare.samples.capacity() {
            self.spare = packet;
        }
    }
}

/// Convert one delivered packet into `into`, reusing its buffer.
///
/// Wire-native big-endian L16/L24 to float at full scale ±1.0. A packet the
/// format cannot unpack (the session has already refused malformed ones,
/// so this is belt and braces) converts to nothing and is skipped.
fn stage(frame: &AudioFrame, into: &mut Staged, scratch: &mut Vec<i32>) -> bool {
    let samples = frame.samples();
    scratch.resize(samples, 0);
    let Ok(written) = frame.unpack_into(scratch) else {
        return false;
    };
    let scale = 1.0 / (1u32 << (frame.format.sample.bits() - 1)) as f32;
    into.samples.clear();
    into.samples
        .extend(scratch[..written].iter().map(|&s| s as f32 * scale));
    into.rtp_time = frame.rtp_time;
    into.arrival_ns = frame.arrival.0;
    into.frames = (written / usize::from(frame.format.channels.max(1))) as u32;
    into.frames > 0
}

// ---------------------------------------------------------------------
// The entry points
// ---------------------------------------------------------------------

/// Open a receiver on the audio essence `sdp` describes — its first
/// `m=audio` section.
///
/// The same description a video receiver was opened from, when it carries
/// both: the two are independent sessions on one engine timebase, which is
/// exactly what aligning them needs. A description with **no** audio
/// section is refused with [`LL_ERR_CONFIG`] and a sentence saying so — a
/// host that wants to know first reads it for an `m=audio` line.
///
/// `iface` is as for `lunalux_receiver_open_sdp`.
///
/// # Safety
///
/// `engine` must be a live handle. `sdp` and `iface` must be null or
/// NUL-terminated C strings. `out` must point to writable storage for one
/// pointer.
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_open_sdp(
    engine: *mut LlEngine,
    sdp: *const c_char,
    iface: *const c_char,
    out: *mut *mut LlAudioReceiver,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: checked non-null; the caller guarantees it is writable.
    unsafe { *out = std::ptr::null_mut() };
    if engine.is_null() {
        return null_arg("engine");
    }
    if sdp.is_null() {
        return null_arg("sdp");
    }
    // SAFETY: the caller contract — a live engine, NUL-terminated strings,
    // all borrowed for this call only.
    let shared = unsafe { (*engine).shared() }.clone();
    let sdp_text = match unsafe { CStr::from_ptr(sdp) }.to_str() {
        Ok(text) => text,
        Err(_) => return set_error(LL_ERR_SDP, "SDP text is not valid UTF-8"),
    };
    let interface = match unsafe { interface_selector(iface) } {
        Ok(selector) => selector,
        Err(code) => return code,
    };

    let opened = match guard::catch(|| open(&shared, sdp_text, interface)) {
        Ok(Ok(receiver)) => receiver,
        Ok(Err((code, message))) => return set_error(code, message),
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    clear_error();
    // SAFETY: `out` checked non-null at the top.
    unsafe { *out = Box::into_raw(Box::new(opened)) };
    LL_OK
}

fn open(
    shared: &SharedEngine,
    sdp_text: &str,
    interface: lunalux_net::InterfaceSelector,
) -> Result<LlAudioReceiver, (i32, String)> {
    let parsed = lunalux_sdp::parse(sdp_text).map_err(|e| (LL_ERR_SDP, e.to_string()))?;
    let description = &parsed.description;
    let has_audio = description
        .media
        .iter()
        .any(|m| m.media_type == lunalux_sdp::model::MediaType::Audio);
    if !has_audio {
        return Err((
            LL_ERR_CONFIG,
            "this stream description has no audio section, so there is no audio to receive"
                .to_string(),
        ));
    }
    let config = AudioReceiverConfig::from_stream_description(description)
        .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
        .with_interface(interface.clone());

    // Room for half a second, whatever the packet time.
    let per_packet = config.sample_frames_per_packet.max(1);
    let packets =
        (u64::from(config.format.sample_rate) * u64::from(QUEUE_MS) / 1000 / u64::from(per_packet))
            .max(64) as usize;
    let config = config.with_audio_buffers(packets + packets / 4, packets);

    let format = config.format;
    let sync = AvSync::from_stream_description(description);
    let info = LlAudioInfo {
        sample_rate: format.sample_rate,
        channels: format.channels,
        bits: format.sample.bits() as u16,
        packet_frames: config.sample_frames_per_packet,
        paired: i32::from(sync.is_some()),
    };

    let mut engine = lock(shared);
    let receiver = engine
        .add_audio_receiver(config)
        .map_err(|e| (LL_ERR_OPEN, e.to_string()))?;
    let session = receiver.id();

    // The Sender Reports that make the alignment a measurement. Only worth
    // a session when there is a picture to align with, and never a reason
    // to refuse: a sender with no RTCP is legal, and the pairing then uses
    // the description's `mediaclk` or says it is declared.
    let rtcp = match (
        &sync,
        RtcpReceiverConfig::from_stream_description(description),
    ) {
        (Some(_), Ok(Some(rtcp))) => engine
            .add_rtcp_receiver(rtcp.with_interface(interface))
            .ok(),
        _ => None,
    };
    let rtcp_session = rtcp.as_ref().map(RtcpReceiver::id);
    drop(engine);

    Ok(LlAudioReceiver {
        engine: shared.clone(),
        session,
        rtcp_session,
        receiver,
        info,
        state: Mutex::new(State {
            rtcp,
            sync,
            noted: [None, None],
            reader: Reader::new(format.channels, format.sample_rate),
            alignment: LlAvAlignment::Unpaired,
            scratch: Vec::new(),
        }),
    })
}

impl LlAudioReceiver {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// This session's counters, in the shape every receiver reports through
    /// the node service (N-13): [`lunalux_node_service::Counters`].
    ///
    /// There is no video-style frame here, so "last frame" becomes "last
    /// packet" (N-14): `frames` carries packets delivered, which is exactly
    /// what the meter needs to say a stalled sound is no signal within the
    /// same 2 s. `frames_damaged` is filled gaps — a delivered run standing
    /// in silence for one, the audio reading of a frame delivered with a
    /// hole in it.
    pub(crate) fn counters(&self) -> lunalux_node_service::Counters {
        let session = self.receiver.stats();
        let gaps_filled = self.state().reader.stats.gaps_filled;
        lunalux_node_service::Counters {
            payload_bytes: session.rx.bytes,
            packets: session.rx.packets,
            frames: session.packets_delivered,
            packets_lost: session.packets_lost_net(),
            frames_damaged: gaps_filled,
            raster_mismatch: None,
            two_senders: None,
            picture: None,
        }
    }
}

impl State {
    /// Hand any new Sender Report to the pairing, once each.
    fn note_reports(&mut self) {
        let (Some(rtcp), Some(sync)) = (&self.rtcp, &mut self.sync) else {
            return;
        };
        for (slot, essence) in [(0, Essence::Video), (1, Essence::Audio)] {
            if let Some(report) = rtcp.latest(essence) {
                if self.noted[slot] != Some(report) {
                    self.noted[slot] = Some(report);
                    sync.note_report(essence, report);
                }
            }
        }
    }

    /// The correction to take off an arrival stamp, and on what evidence.
    fn alignment(&self) -> (LlAvAlignment, i64) {
        let Some(sync) = &self.sync else {
            return (LlAvAlignment::Unpaired, 0);
        };
        let snapshot = sync.snapshot();
        match (snapshot.basis, snapshot.mean_ns) {
            (Some(_), Some(mean)) => (LlAvAlignment::Measured, mean),
            _ => (LlAvAlignment::Declared, snapshot.expected_ns),
        }
    }
}

/// What the audio essence is. Cannot fail on a live handle.
///
/// # Safety
///
/// `receiver` must be a live handle; `out` must point to writable storage
/// for one [`LlAudioInfo`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_info(
    receiver: *const LlAudioReceiver,
    out: *mut LlAudioInfo,
) -> i32 {
    if receiver.is_null() {
        return null_arg("receiver");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*receiver };
    clear_error();
    // SAFETY: checked non-null above.
    unsafe { *out = handle.info };
    LL_OK
}

/// Tell the pairing about a video frame the host has just taken.
///
/// Call it with the `rtp_time` and `arrival_ns` of every frame
/// `lunalux_receiver_try_recv_latest` hands over — the frames it *shows*,
/// not the ones newest-wins skipped, is plenty. Without it the alignment
/// stays [`LlAvAlignment::Declared`]. Cheap: two integers and a
/// subtraction.
///
/// # Safety
///
/// `receiver` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_note_video(
    receiver: *const LlAudioReceiver,
    rtp_time: u32,
    arrival_ns: i64,
) -> i32 {
    if receiver.is_null() {
        return null_arg("receiver");
    }
    // SAFETY: checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*receiver };
    let noted = guard::catch(|| {
        let mut state = handle.state();
        if let Some(sync) = &mut state.sync {
            sync.note(Essence::Video, rtp_time, MediaTime(arrival_ns));
        }
    });
    if let Err(message) = noted {
        return set_error(LL_ERR_PANIC, message);
    }
    clear_error();
    LL_OK
}

/// Copy the next contiguous run of audio into `out`.
///
/// `out` holds `capacity_frames * channels` floats, interleaved, and
/// `channels` must be the essence's own ([`LlAudioInfo::channels`]) — said
/// back here so a buffer laid out for another count is refused by name
/// rather than overrun. Returns [`LL_OK`] with `read` filled, or
/// [`LL_AGAIN`] with `read` zeroed when nothing is waiting. Never blocks.
///
/// Call it until it returns `LL_AGAIN`: a run ends at `capacity_frames`,
/// at a restart of the stream, or when the queue is empty.
///
/// # Safety
///
/// `receiver` must be a live handle; `out` must point to writable storage
/// for `capacity_frames * channels` floats; `read` must point to writable
/// storage for one [`LlAudioRead`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_read(
    receiver: *const LlAudioReceiver,
    out: *mut f32,
    capacity_frames: usize,
    channels: u16,
    read: *mut LlAudioRead,
) -> i32 {
    if read.is_null() {
        return null_arg("read");
    }
    // SAFETY: checked non-null; zeroed first so a caller that ignores the
    // return code reads no stale run.
    unsafe { *read = LlAudioRead::empty() };
    if receiver.is_null() {
        return null_arg("receiver");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*receiver };
    if channels != handle.info.channels {
        return set_error(
            LL_ERR_CONFIG,
            format!(
                "this audio essence has {} channel(s), and the buffer is laid out for {channels}: \
                 reading into it would overrun it. Size it from lunalux_audio_receiver_info.",
                handle.info.channels
            ),
        );
    }
    if capacity_frames == 0 {
        return set_error(
            LL_ERR_CONFIG,
            "a read buffer with room for no sample frames can hold no audio",
        );
    }
    let Some(len) = capacity_frames.checked_mul(usize::from(channels)) else {
        return set_error(LL_ERR_CONFIG, "the read buffer's size overflows");
    };
    // SAFETY: the caller guarantees `out` is writable for exactly this
    // many floats, and nothing else holds it for the length of this call.
    let buffer = unsafe { std::slice::from_raw_parts_mut(out, len) };

    let outcome = guard::catch(|| {
        let mut state = handle.state();
        state.note_reports();
        let queue = handle.receiver.audio();
        let run = {
            let State {
                reader,
                sync,
                scratch,
                ..
            } = &mut *state;
            let mut next = |into: &mut Staged| loop {
                let Some(frame) = queue.try_recv() else {
                    return false;
                };
                if let Some(sync) = sync.as_mut() {
                    sync.note_audio(&frame);
                }
                if stage(&frame, into, scratch) {
                    return true;
                }
            };
            reader.read(buffer, capacity_frames, &mut next)?
        };
        let (alignment, correction) = state.alignment();
        state.alignment = alignment;
        Some(LlAudioRead {
            frames: run.frames,
            channels,
            sample_rate: handle.info.sample_rate,
            rtp_time: run.rtp_time,
            arrival_ns: run.arrival_ns,
            present_ns: run.arrival_ns - correction,
            alignment,
            filled_frames: run.filled_frames,
            resynced: i32::from(run.resynced),
        })
    });
    match outcome {
        Ok(Some(filled)) => {
            clear_error();
            // SAFETY: `read` checked non-null at the top.
            unsafe { *read = filled };
            LL_OK
        }
        Ok(None) => {
            clear_error();
            LL_AGAIN
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// This session's counters, and the pairing's state, as of now.
///
/// # Safety
///
/// `receiver` must be a live handle; `out` must point to writable storage
/// for one [`LlAudioStats`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_stats(
    receiver: *const LlAudioReceiver,
    out: *mut LlAudioStats,
) -> i32 {
    if receiver.is_null() {
        return null_arg("receiver");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*receiver };
    let stats = guard::catch(|| {
        let session = handle.receiver.stats();
        let state = handle.state();
        let snapshot = state.sync.as_ref().map(AvSync::snapshot);
        let measured = state.alignment == LlAvAlignment::Measured;
        LlAudioStats {
            packets_delivered: session.packets_delivered,
            packets_lost: session.packets_lost,
            loss_events: session.loss_events,
            packets_dropped_consumer: session.packets_dropped_consumer,
            packets_late: state.reader.stats.packets_late,
            frames_read: state.reader.stats.frames_read,
            frames_filled: state.reader.stats.frames_filled,
            gaps_filled: state.reader.stats.gaps_filled,
            resyncs: state.reader.stats.resyncs,
            alignment: state.alignment,
            skew_mean_ns: if measured {
                snapshot.and_then(|s| s.mean_ns).unwrap_or(0)
            } else {
                0
            },
            skew_samples: snapshot.map(|s| s.samples).unwrap_or(0),
        }
    });
    match stats {
        Ok(stats) => {
            clear_error();
            // SAFETY: checked non-null above.
            unsafe { *out = stats };
            LL_OK
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// One sentence on the A/V pairing: the measured skew and its basis, or
/// exactly why there is none yet.
///
/// Returns a string to free with `lunalux_string_free`, or null for a null
/// handle.
///
/// # Safety
///
/// `receiver` must be null or a live handle.
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_sync_note(
    receiver: *const LlAudioReceiver,
) -> *mut c_char {
    if receiver.is_null() {
        null_arg("receiver");
        return std::ptr::null_mut();
    }
    // SAFETY: checked non-null; the caller guarantees liveness.
    let handle = unsafe { &*receiver };
    let note = guard::catch(|| match &handle.state().sync {
        Some(sync) => sync.snapshot().summary(),
        None => "no picture in this stream description to align the audio with".to_string(),
    });
    match note {
        Ok(text) => {
            clear_error();
            into_c_string(text)
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Stop this handle's sessions and release it. Null is a no-op.
///
/// # Safety
///
/// `receiver` must be a handle from [`lunalux_audio_receiver_open_sdp`]
/// that has not already been freed, and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_audio_receiver_free(receiver: *mut LlAudioReceiver) {
    if receiver.is_null() {
        return;
    }
    // SAFETY: the pointer `lunalux_audio_receiver_open_sdp` boxed, handed
    // back exactly once.
    let owned = unsafe { Box::from_raw(receiver) };
    let _ = guard::catch(|| {
        let mut engine = lock(&owned.engine);
        engine.stop_audio_session(owned.session);
        if let Some(id) = owned.rtcp_session {
            engine.stop_rtcp_session(id);
        }
    });
    clear_error();
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const CH: u16 = 2;

    /// A packet whose every sample says where it is: channel 0 carries the
    /// frame's RTP timestamp (as a float), channel 1 its negation.
    fn packet(rtp: u32, frames: u32, arrival_ns: i64) -> Staged {
        let mut samples = Vec::new();
        for i in 0..frames {
            let at = rtp.wrapping_add(i) as f32;
            samples.push(at);
            samples.push(-at);
        }
        Staged {
            rtp_time: rtp,
            arrival_ns,
            frames,
            samples,
            consumed: 0,
        }
    }

    fn feeder(packets: Vec<Staged>) -> impl FnMut(&mut Staged) -> bool {
        let mut packets = packets.into_iter();
        move |into: &mut Staged| match packets.next() {
            Some(p) => {
                *into = p;
                true
            }
            None => false,
        }
    }

    fn read(
        reader: &mut Reader,
        feed: &mut dyn FnMut(&mut Staged) -> bool,
        cap: usize,
    ) -> (Option<Run>, Vec<f32>) {
        let mut out = vec![f32::NAN; cap * usize::from(CH)];
        let run = reader.read(&mut out, cap, feed);
        let used = run.map(|r| r.frames).unwrap_or(0) * usize::from(CH);
        out.truncate(used);
        (run, out)
    }

    /// Consecutive packets come out as one run, split only by the buffer,
    /// and the first run says it starts a timeline.
    #[test]
    fn contiguous_packets_are_one_run() {
        let mut reader = Reader::new(CH, RATE);
        let mut feed = feeder(
            (0..10)
                .map(|i| packet(1000 + i * 48, 48, i64::from(i) * 1_000_000))
                .collect(),
        );
        let (run, samples) = read(&mut reader, &mut feed, 200);
        let run = run.unwrap();
        assert_eq!(
            (run.frames, run.rtp_time, run.arrival_ns, run.resynced),
            (200, 1000, 0, true)
        );
        assert_eq!(samples[2 * 199], 1199.0, "sample 199 is RTP 1199");
        // The rest continues where that left off, mid-packet.
        let (run, samples) = read(&mut reader, &mut feed, 1000);
        let run = run.unwrap();
        assert_eq!((run.frames, run.rtp_time, run.resynced), (280, 1200, false));
        assert_eq!(samples[0], 1200.0);
        // 1200 is 200 frames into the stream: packet 4, 8 frames in.
        assert_eq!(run.arrival_ns, 4_000_000 + 8 * 1_000_000_000 / 48_000);
        assert_eq!(reader.stats.frames_filled, 0);
    }

    /// A lost packet is filled with exactly its length of silence, so every
    /// later sample stays where it belongs — and the fill is counted.
    #[test]
    fn a_hole_is_filled_with_its_own_length_and_counted() {
        let mut reader = Reader::new(CH, RATE);
        let mut feed = feeder(vec![packet(0, 48, 0), packet(96, 48, 2_000_000)]);
        let (run, samples) = read(&mut reader, &mut feed, 1000);
        let run = run.unwrap();
        assert_eq!((run.frames, run.filled_frames), (144, 48));
        assert!(
            samples[2 * 48..2 * 96].iter().all(|&s| s == 0.0),
            "the hole is silence"
        );
        assert_eq!(
            samples[2 * 96],
            96.0,
            "and what follows is where it was sent"
        );
        assert_eq!(
            (reader.stats.frames_filled, reader.stats.gaps_filled),
            (48, 1)
        );
    }

    /// A hole longer than a second is the stream restarting: the run ends,
    /// and the next one starts a new timeline at its own arrival.
    #[test]
    fn a_hole_too_long_to_fill_starts_a_new_timeline() {
        let mut reader = Reader::new(CH, RATE);
        let far = 5 * RATE;
        let mut feed = feeder(vec![packet(0, 48, 0), packet(far, 48, 5_000_000_000)]);
        let (first, _) = read(&mut reader, &mut feed, 1000);
        assert_eq!(first.unwrap().frames, 48);
        let (second, samples) = read(&mut reader, &mut feed, 1000);
        let second = second.unwrap();
        assert!(second.resynced);
        assert_eq!(
            (second.rtp_time, second.arrival_ns, second.filled_frames),
            (far, 5_000_000_000, 0)
        );
        assert_eq!(samples[0], far as f32);
        assert_eq!(reader.stats.resyncs, 2);
    }

    /// A packet whose place has already been read is dropped and counted;
    /// one that overlaps it gives only its new part.
    #[test]
    fn late_and_overlapping_packets_do_not_repeat_audio() {
        let mut reader = Reader::new(CH, RATE);
        let mut feed = feeder(vec![
            packet(0, 48, 0),
            packet(0, 48, 0),
            packet(24, 48, 0),
            packet(72, 48, 0),
        ]);
        let (run, samples) = read(&mut reader, &mut feed, 1000);
        let run = run.unwrap();
        assert_eq!(run.frames, 120);
        let channel0: Vec<f32> = samples.iter().step_by(2).copied().collect();
        assert!(
            channel0.iter().enumerate().all(|(i, &s)| s == i as f32),
            "one timeline, no repeats"
        );
        assert_eq!(reader.stats.packets_late, 1);
    }

    /// The RTP clock wraps; the timeline does not notice.
    #[test]
    fn the_rtp_wrap_is_just_the_next_sample() {
        let mut reader = Reader::new(CH, RATE);
        let start = u32::MAX - 23;
        let mut feed = feeder(vec![
            packet(start, 48, 0),
            packet(start.wrapping_add(48), 48, 0),
        ]);
        let (run, _) = read(&mut reader, &mut feed, 1000);
        let run = run.unwrap();
        assert_eq!((run.frames, run.filled_frames), (96, 0));
    }

    /// Nothing to read is `None`, not an empty run.
    #[test]
    fn nothing_waiting_is_nothing() {
        let mut reader = Reader::new(CH, RATE);
        let mut feed = feeder(Vec::new());
        assert_eq!(read(&mut reader, &mut feed, 100).0, None);
    }
}
