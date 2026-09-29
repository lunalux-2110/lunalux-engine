//! One compressed receiver session: a thread that turns ST 2110-22 packets
//! into decoded frames.
//!
//! ```text
//!   PacketSource ─▶ session thread ─▶ FrameSender ─▶ FrameReceiver (consumer)
//!                        │
//!                        ├─ st2110_core::rtp          (parse)
//!                        ├─ st2110_core::reassemble   (frame lifecycle — unchanged)
//!                        ├─ st2110_core::coded        (payload, unit reassembly)
//!                        ├─ Decoder                   (the plugin)
//!                        ├─ FramePool                 (buffers)
//!                        └─ CodedSessionStats         (counters)
//! ```
//!
//! # The frame lifecycle is not re-implemented
//!
//! [`FrameAssembler`](st2110_core::reassemble::FrameAssembler) reads
//! sequence numbers, timestamps and the marker bit and nothing else, which
//! makes it codec-agnostic already — so a -22 stream runs it unchanged,
//! with the same seven ratified reassembly policies, the same resync
//! behaviour and the same honest loss accounting the -20 path has had
//! since M2-02. What is new is one layer under it: turning payload
//! fragments back into the codec's own packets
//! ([`UnitAssembler`](st2110_core::coded::UnitAssembler)), and handing
//! those to a decoder.
//!
//! # What loss does here
//!
//! Three things, at three levels, and keeping them apart is the whole of
//! the honesty story:
//!
//! - **A packet is lost.** The assembler sees the gap in the sequence
//!   numbers and counts it (`packets_lost`), exactly as for -20.
//! - **A coded unit is therefore incomplete.** It is dropped whole and
//!   counted (`units_lost`), and the decoder is never told it existed —
//!   coded bytes with a hole in them are not slightly-worse coded bytes.
//! - **The frame is decoded anyway**, from the units that did arrive. The
//!   ABI requires the missing regions to come back filled
//!   deterministically, so the result is a defined picture rather than a
//!   torn one, and the frame is delivered flagged `Damaged` rather than
//!   withheld (frame-model.md).
//!
//! A decoder that refuses outright is a fourth thing
//! (`frames_dropped_decode`) and is counted apart from all of them,
//! because that one is the codec's doing and not the network's.
//!
//! **Joining mid-frame is none of these** (TEST-03). A receiver that
//! arrives part-way through a frame proves no gap — it never saw the
//! packets before its first — so, while still joining, a frame whose first
//! payload is not unit 0's start is dropped whole and counted
//! (`frames_dropped_partial_start`), exactly as the -20 session drops one
//! that does not start at the image origin. Decoded, it would come out
//! `Complete` over the decoder's fill.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecFrameMut, CodecPlugin, Decoder};

use crate::planar_stage::PlanarStage;
use lunalux_net::{reserve_receive_thread, FlowId, RxPacket, ThreadReservation};
use lunalux_timebase::{MediaTime, TimeBase};
use st2110_core::coded::{self, UnitAssembler};
use st2110_core::reassemble::{
    DiscardReason, FrameAssembler, FrameReport, PacketMeta, PacketOutcome,
};
use st2110_core::rtp;

use crate::coded_config::{CodedReceiverConfig, ConsumerFrames};
use crate::coded_stats::{CodedSessionStats, CodedSessionStatsSnapshot};
use crate::error::StreamError;
use crate::frame::{FrameBuf, FrameIntegrity, FramePool, VideoFrame};
use crate::gpu_frame::GpuVideoFrame;
use crate::planar_frame::PlanarFramePool;
use crate::queue::{self, FrameReceiver, FrameSender};
use crate::session::SessionId;
use crate::source::PacketSource;

/// Packets processed before the loop comes up for air.
const DRAIN_BURST: usize = 1024;

/// Frames this session will absorb into the joining state before letting
/// ordinary health accounting take over (C-07).
///
/// The -20 path's number and the -20 path's reasoning, deliberately not
/// re-derived: `session::MAX_JOINING_FRAMES` is 64, sized from M4-15's
/// live measurement (1–3 frame boundaries typical, 15 in the worst
/// transient recorded) with generous headroom over the worst case while
/// staying clearly finite. An unbounded "still joining" would hide real,
/// ongoing loss behind the join forever, which is the failure mode this
/// project cares about most. A compressed stream joins the same way a raw
/// one does — the group, the tap and the thread still do not go live on
/// one instant — so it gets the same allowance.
const MAX_JOINING_FRAMES: u32 = 64;

/// How long the thread sleeps when its source has nothing.
const IDLE_SLEEP: Duration = Duration::from_micros(200);

/// How long a packet can arrive on this flow without one being *placed*
/// before this session concludes its sequence space is wedged rather than
/// merely reordering, and forces [`FrameAssembler::force_resync`].
///
/// **MV-08's bug, found on the bench 2026-09-26.** A second sender briefly
/// shared this flow's multicast group; once it stopped, every packet the
/// real sender went on to send read as a straggler for a sequence space
/// that had moved on without it — inside the reassembler's own reorder
/// window (`st2110_core::reassemble::DEFAULT_REORDER_WINDOW`), so nothing
/// about the frame lifecycle's own
/// resync logic ever fired. `lunalux-probe` on the same machine kept
/// receiving the real stream live; this session's log showed 60 frames
/// and then nothing, `packets_lost` stuck at 0 because nothing was ever
/// charged as forward loss — every later packet was discarded as a
/// duplicate or a straggler instead. A raw (-20) receiver on a flow that
/// busy self-heals long before ten seconds pass, simply because it blows
/// past a 4096-packet reorder window on packet count alone; a compressed
/// stream's much lower packet rate can sit inside that same window
/// indefinitely, so this session watches the wall clock instead.
///
/// One second is generous next to a 2110-22 flow's own frame period (at
/// most a few tens of milliseconds), so a session that is placing packets
/// normally never comes close to it, and it is what MV-08's reproduction
/// needs to see the tile resume.
const STALL_TIMEOUT: Duration = Duration::from_millis(500);

const RESERVATION_PERIOD: Duration = Duration::from_micros(500);
/// As for the compressed sender: this thread runs a decoder, which C-01
/// measured at ~1 ms per 1080p frame, so it declares what it uses.
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(400);

/// A running compressed receiver session.
#[derive(Debug)]
pub struct CodedReceiverSession {
    id: SessionId,
    name: String,
    stats: Arc<CodedSessionStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
}

/// Everything a compressed receiver needs before its first packet, built
/// and checked **before any socket exists** (LX-09).
///
/// The order is the fix for a startup loss the-brain's bench run showed:
/// the engine used to bind the socket and start the RX thread first and
/// create the decoder second, and a Vulkan decoder takes hundreds of
/// milliseconds to come up (C-11 measured 0.6 s of pipeline compilation).
/// Every packet that arrived meanwhile filled the RX queue with nobody
/// draining it — 8 950 datagrams counted as receive drops on a stream
/// that had lost nothing. Preparing first means a session's socket opens
/// on a decoder that is ready, and a codec or a GPU that refuses is heard
/// before anything has been joined.
pub(crate) struct PreparedCodedReceiver {
    config: CodedReceiverConfig,
    decoder: Decoder,
    stage: PlanarStage,
    output: Output,
    frames_rx: FrameReceiver,
    gpu_rx: Option<FrameReceiver<GpuVideoFrame>>,
}

impl PreparedCodedReceiver {
    /// Validate, create the decoder, allocate every frame.
    pub(crate) fn new(
        config: CodedReceiverConfig,
        plugin: &CodecPlugin,
    ) -> Result<Self, StreamError> {
        config.validate()?;

        // The decoder before anything else, so a codec that refuses this
        // geometry is heard synchronously and in its own words.
        let decoder = plugin
            .decoder(config.codec_config())
            .map_err(|source| StreamError::Codec { source })?;

        let (frames_tx, frames_rx) = queue::channel(config.frame_queue_capacity)?;
        let (output, gpu_rx) = match config.consumer {
            ConsumerFrames::Packed => (
                Output::Packed {
                    pool: FramePool::for_geometry(
                        &config.format,
                        config.width,
                        config.height,
                        config.frame_pool_frames,
                    )?,
                    tx: frames_tx,
                },
                None,
            ),
            ConsumerFrames::Gpu => {
                if !plugin.info().accepts_surface() {
                    return Err(StreamError::GpuFrames {
                        reason: format!(
                            "{} does not take GPU-resident frames on this platform",
                            plugin.info().display_name
                        ),
                    });
                }
                let chroma =
                    crate::coded_config::planar_chroma(config.chroma).ok_or_else(|| {
                        StreamError::GpuFrames {
                            reason: format!(
                                "a codec configured {:?} has no planar frame shape here",
                                config.chroma
                            ),
                        }
                    })?;
                let pool = PlanarFramePool::gpu_resident(
                    config.width,
                    config.height,
                    chroma,
                    // One the decoder writes, the queue's, and the ones a
                    // display holds until its GPU pass has read them.
                    config.frame_pool_frames,
                )?;
                let (tx, rx) = queue::channel(config.frame_queue_capacity)?;
                (
                    Output::Gpu {
                        pool,
                        tx,
                        _packed: frames_tx,
                    },
                    Some(rx),
                )
            }
        };

        // Allocated here, where a failure is a session that does not start
        // rather than a stream that stops.
        let stage = PlanarStage::new(
            config.width,
            config.height,
            // A decoder fills these planes and the session packs them
            // back into wire bytes at its own edge (C-05's
            // interpretation 1), so they are the wire's structure.
            st2110_core::planar::PlanarChroma::Yuv422,
            // Surfaces only when the codec is configured for the chroma
            // these frames are in; otherwise it would have to convert one,
            // which on a surface costs the staging copy the surface path
            // exists to avoid. See `planar_stage`'s module docs.
            config.frame_chroma() == config.chroma,
        )?;
        Ok(Self {
            config,
            decoder,
            stage,
            output,
            frames_rx,
            gpu_rx,
        })
    }

    /// The config this session will run with.
    pub(crate) fn config(&self) -> &CodedReceiverConfig {
        &self.config
    }
}

/// Where a finished frame goes.
enum Output {
    /// Packed into a pooled `FrameBuf` and sent as a [`VideoFrame`].
    Packed { pool: FramePool, tx: FrameSender },
    /// Decoded into GPU-resident planes and sent as a [`GpuVideoFrame`]
    /// (LX-09). The packed sender is held and never used, so a consumer of
    /// [`CodedReceiver::frames`](crate::CodedReceiver::frames) sees a live
    /// session with no packed frames rather than one that has ended.
    Gpu {
        pool: PlanarFramePool,
        tx: FrameSender<GpuVideoFrame>,
        _packed: FrameSender,
    },
}

impl CodedReceiverSession {
    /// Start a prepared compressed receiver reading `source`.
    #[allow(clippy::type_complexity)]
    pub(crate) fn start<S: PacketSource + 'static>(
        id: SessionId,
        prepared: PreparedCodedReceiver,
        source: S,
        flow: FlowId,
        timebase: Arc<dyn TimeBase>,
    ) -> Result<(Self, FrameReceiver, Option<FrameReceiver<GpuVideoFrame>>), StreamError> {
        let PreparedCodedReceiver {
            config,
            decoder,
            stage,
            output,
            frames_rx,
            gpu_rx,
        } = prepared;
        let stats = Arc::new(CodedSessionStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();

        let core = Core {
            source,
            flow,
            payload_type: config.payload_type,
            timebase,
            decoder,
            stage,
            assembler: FrameAssembler::new(),
            units: UnitAssembler::new(config.max_coded_unit_bytes),
            output,
            stats: Arc::clone(&stats),
            config,
            open: None,
            frame_index: 0,
            units_this_frame: 0,
            joining: true,
            frames_seen_while_joining: 0,
            since_kept: 0,
            last_placed: Instant::now(),
            resyncs_seen: 0,
        };

        let thread_stop = Arc::clone(&stop);
        let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-coded-rx-{}", id.0))
            .spawn(move || {
                let _ = policy_tx.send(reserve_receive_thread(
                    RESERVATION_PERIOD.as_nanos() as u64,
                    RESERVATION_COMPUTATION.as_nanos() as u64,
                ));
                run(core, thread_stop);
            })
            .map_err(|source| StreamError::SpawnSessionThread { source })?;
        let thread_policy = policy_rx.recv().unwrap_or(None);

        Ok((
            Self {
                id,
                name,
                stats,
                stop,
                thread: Some(thread),
                thread_policy,
            },
            frames_rx,
            gpu_rx,
        ))
    }

    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now.
    pub fn stats(&self) -> CodedSessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// A handle on the counters that outlives the session.
    pub fn stats_handle(&self) -> Arc<CodedSessionStats> {
        Arc::clone(&self.stats)
    }

    /// The real-time reservation in force on this session's thread.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// Whether the session thread is still running.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop the session and take its final counters.
    pub fn stop(mut self) -> CodedSessionStatsSnapshot {
        self.stop_and_join();
        self.stats.snapshot()
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CodedReceiverSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// The frame currently being received.
enum Open {
    /// A frame is open and its arrival instant is known. Coded units go to
    /// the decoder as they complete; the pixels appear at `finish`.
    Filling { arrival: MediaTime },
    /// The session joined this frame part-way through (TEST-03): counted
    /// as `frames_dropped_partial_start` when it started, its payloads go
    /// nowhere, and it is never delivered.
    Abandoned,
    /// Passed over for the rate (MV-20): its payloads are counted and go
    /// nowhere — not to the unit assembler, not to the decoder. PyroWave
    /// is intra-only, so the next kept frame decodes on its own.
    Skipped,
}

/// Everything one compressed receiver thread owns.
struct Core<S: PacketSource> {
    source: S,
    flow: FlowId,
    payload_type: Option<u8>,
    timebase: Arc<dyn TimeBase>,
    decoder: Decoder,
    /// The planar frame the decoder writes into, allocated once.
    ///
    /// **Ruling 8**: pgroups never cross the codec boundary, so a decoder
    /// produces planar samples and this session packs them into the -20
    /// wire bytes every consumer downstream expects.
    stage: PlanarStage,
    assembler: FrameAssembler,
    units: UnitAssembler,
    output: Output,
    stats: Arc<CodedSessionStats>,
    config: CodedReceiverConfig,
    open: Option<Open>,
    frame_index: u64,
    /// Coded units handed to the decoder for the frame currently open, so
    /// a frame that received nothing at all is distinguishable from one
    /// that received everything.
    units_this_frame: u32,
    /// True until a frame is delivered clean (C-07).
    ///
    /// The -20 session's flag, with the same meaning and the same bound:
    /// the group join, the tap attach and the session thread starting are
    /// not one instant (M4-15), so loss in that window is the join's cost
    /// rather than the stream's health. It matters *more* on this path
    /// than on the raw one, because a compressed receiver arriving
    /// mid-frame abandons whole coded units — C-06 measured 15 to 20 of
    /// them on a clean loopback run, which is why every health check
    /// built on `units_lost` used to fail on the first frame of every
    /// stream.
    ///
    /// Turned off between frames, never mid-frame, so every unit and
    /// packet belonging to a frame is accounted to the same side of the
    /// line as the frame itself.
    joining: bool,
    /// Frames closed since the session started, while still joining —
    /// the bound that stops "still joining" from hiding real loss
    /// forever. See [`MAX_JOINING_FRAMES`].
    frames_seen_while_joining: u32,
    /// Frames started since the last one kept, when keeping one frame in
    /// a stride (MV-20). 0 means the next frame is kept.
    since_kept: u32,
    /// When a packet on this flow was last *placed* — not merely
    /// received, since a wedged sequence space (MV-08) keeps packets
    /// arriving that are all discarded. Read by [`Core::check_stall`]
    /// against [`STALL_TIMEOUT`].
    last_placed: Instant,
    /// [`FrameAssembler::resyncs`] as of the last time it was mirrored
    /// into `stats`, so only the change since is added (the -20 session's
    /// own `note_resyncs`, unchanged in shape).
    resyncs_seen: u64,
}

/// The session thread body.
fn run<S: PacketSource>(mut core: Core<S>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let mut received = 0usize;
        while received < DRAIN_BURST {
            match core.source.try_recv() {
                Some(packet) => {
                    core.on_packet(&packet);
                    received += 1;
                }
                None => break,
            }
        }
        // Once per pass, exactly as the -20 session does it (C-08): the
        // counters below this session — the kernel tap's buffer, the pool,
        // the queue — are what tell a stream losing packets *in this
        // machine* apart from one losing them on the wire.
        core.publish_source_stats();
        if received == 0 {
            if !core.source.is_running() {
                break;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
    // Whatever was in flight is reported as it stands: a partial frame at
    // teardown is delivered flagged, not silently dropped.
    if let Some(report) = core.assembler.flush() {
        core.finish_frame(report, true);
    }
    // And a last refresh after the flush, so the final snapshot a caller
    // reads describes the whole run rather than its second-to-last pass.
    core.publish_source_stats();
}

impl<S: PacketSource> Core<S> {
    fn on_packet(&mut self, packet: &RxPacket) {
        if packet.flow != self.flow {
            self.stats.packet_ignored_flow();
            return;
        }
        let Ok(parsed_rtp) = rtp::parse(&packet.data) else {
            self.stats.parse_error_rtp();
            return;
        };
        if let Some(expected) = self.payload_type {
            if parsed_rtp.header.payload_type != expected {
                self.stats.packet_wrong_payload_type();
                return;
            }
        }
        let Ok(payload) = coded::parse(parsed_rtp.payload) else {
            self.stats.parse_error_payload();
            return;
        };

        self.check_stall();

        // The frame lifecycle, unchanged: the -22 payload carries the same
        // extended sequence number -20's does, and the same marker bit
        // closes the frame.
        let meta = PacketMeta::new(
            payload.header.ext_seq_num,
            parsed_rtp.header.sequence_number,
            parsed_rtp.header.timestamp,
            parsed_rtp.header.marker,
        );
        let step = self.assembler.push(meta);
        self.note_resyncs();

        if let Some(report) = step.finished_before {
            self.finish_frame(report, false);
        }
        match step.packet {
            PacketOutcome::Place { starts_frame } => {
                if starts_frame {
                    self.start_frame(packet.rx_time, &payload.header);
                }
                self.place(&payload);
                self.last_placed = Instant::now();
            }
            PacketOutcome::Discard(DiscardReason::Duplicate)
            | PacketOutcome::Discard(DiscardReason::TooLate) => {}
        }
        if let Some(report) = step.finished_with {
            self.finish_frame(report, false);
        }
    }

    /// MV-08's fix: if a packet on this flow has not been *placed* for
    /// [`STALL_TIMEOUT`], this session's sequence space is not merely
    /// reordering — force the frame lifecycle to forget it and start
    /// fresh from whatever arrives next, exactly as it would for the very
    /// first packet it ever saw.
    ///
    /// Checked once per accepted packet rather than on a timer of its own:
    /// this session already runs on a thread that only ever wakes up for
    /// packets or its own idle sleep, and a packet passing through this
    /// point is the only evidence "the source is still delivering data"
    /// this module has. A source gone genuinely quiet leaves `last_placed`
    /// stale too, but nothing calls here to notice — correctly, since a
    /// quiet source is a different condition (no signal) with its own
    /// handling, not this one.
    fn check_stall(&mut self) {
        if self.last_placed.elapsed() < STALL_TIMEOUT {
            return;
        }
        if let Some(report) = self.assembler.force_resync() {
            self.finish_frame(report, false);
        }
        self.note_resyncs();
    }

    fn note_resyncs(&mut self) {
        let resyncs = self.assembler.resyncs();
        if resyncs != self.resyncs_seen {
            self.stats.sequence_resyncs(resyncs - self.resyncs_seen);
            self.resyncs_seen = resyncs;
        }
    }

    fn start_frame(&mut self, arrival: MediaTime, first: &coded::CodedHeader) {
        // Any unit still open belonged to the frame that just ended.
        //
        // This is the site the join transient actually arrives through:
        // a receiver that starts mid-frame sees payloads for a frame the
        // assembler never opened, so `finish_frame` never runs for it and
        // the units it left behind are collected here, when the *next*
        // frame starts.
        let orphaned = u64::from(self.units.start_frame());
        self.units_abandoned(orphaned, false);
        self.units_this_frame = 0;

        // The raw session's rule (`starts_at_image_origin`), in this
        // payload's terms (TEST-03). A session that joined a stream
        // mid-frame has no way to know what it missed: sequence numbers
        // only prove loss *between* two packets it saw. The first packet
        // it sees opens a frame, and when that packet is not unit 0's
        // start the units before it went past before this receiver
        // existed. Decoded anyway, the frame came out `Complete` with its
        // top rows the decoder's fill — measured on the-brain as ~1 in 12
        // joins under light load (TEST-02, `latency_pair`). While joining,
        // such a frame is dropped rather than delivered looking whole.
        // Past the join, a missing head is ordinary loss the sequence
        // numbers prove, and the frame is delivered `Damaged` as before.
        if self.joining && !(first.unit == 0 && first.unit_start) {
            self.stats.frame_dropped_partial_start();
            self.open = Some(Open::Abandoned);
            return;
        }
        // MV-20: the early drop, before a unit is assembled or the decoder
        // hears of the frame — the raw session's rule, in the same place.
        if !self.keep_for_rate() {
            self.stats.frame_skipped_rate();
            self.open = Some(Open::Skipped);
            return;
        }
        self.open = Some(Open::Filling { arrival });
    }

    /// Whether the frame starting now is kept, keeping one frame in
    /// [`CodedSessionStats::frame_stride`] — the raw session's
    /// `keep_for_rate`, unchanged.
    fn keep_for_rate(&mut self) -> bool {
        let stride = self.stats.frame_stride();
        let keep = self.since_kept == 0 || self.since_kept >= stride;
        self.since_kept = if keep || stride <= 1 {
            u32::from(stride > 1)
        } else {
            self.since_kept + 1
        };
        keep
    }

    fn publish_source_stats(&self) {
        self.stats.set_rx(self.source.stats_snapshot());
    }

    /// Account for coded units abandoned whole, to the bucket this moment
    /// of the session's life belongs to (C-07).
    ///
    /// One function rather than three branches at three call sites,
    /// because the three sites are the same fact — a unit that will never
    /// be completed — observed at different moments, and a health counter
    /// that disagreed with itself depending on which of them noticed
    /// would be worse than no counter at all.
    fn units_abandoned(&self, count: u64, at_teardown: bool) {
        if count == 0 {
            return;
        }
        if at_teardown {
            self.stats.units_lost_at_teardown(count);
        } else if self.joining {
            self.stats.units_lost_at_join(count);
        } else {
            self.stats.units_lost(count);
        }
    }

    /// Rebuild coded units out of this payload and hand the complete ones
    /// to the decoder.
    fn place(&mut self, payload: &coded::CodedPayload<'_>) {
        if matches!(self.open, Some(Open::Skipped)) {
            self.stats.packet_skipped_rate();
            return;
        }
        if !matches!(self.open, Some(Open::Filling { .. })) {
            // A payload for a frame the assembler has not opened, or one
            // abandoned at its start. The lifecycle owns that judgement;
            // nothing to do but not corrupt the unit assembler's state
            // with it.
            return;
        }
        self.stats.packet_placed(payload.data.len());
        let step = self.units.push(payload);
        // The unit assembler re-syncing onto a payload whose leading
        // fragment it never saw — which is ordinary loss mid-stream, and
        // the cost of arriving late while still joining.
        self.units_abandoned(u64::from(step.units_lost), false);
        if !step.complete {
            return;
        }
        match self.decoder.packet(self.units.completed()) {
            Ok(()) => {
                self.stats.unit_decoded();
                self.units_this_frame += 1;
            }
            // The decoder refusing a *whole* unit is the codec's doing,
            // not the network's, and is counted apart from `units_lost`.
            Err(_) => self.stats.unit_refused(),
        }
    }

    /// A frame is finished: decode it and hand it to the consumer.
    /// `at_teardown` is true only for the frame the flush in [`run`]
    /// closes at session end: a lifecycle artifact (frame-model.md policy
    /// 7), not a stream-health signal, so its damage and its one orphaned
    /// unit are counted separately from ordinary loss.
    fn finish_frame(&mut self, report: FrameReport, at_teardown: bool) {
        // An abandoned frame still counts toward the join below — its
        // missing packets are the join's, and it is one of the frames the
        // join is bounded by — exactly as the -20 session's does.
        let (arrival, skipped) = match self.open.take() {
            Some(Open::Filling { arrival }) => (Some(arrival), false),
            Some(Open::Abandoned) => (None, false),
            // Its loss below is counted like any frame's; it is simply
            // never decoded (MV-20).
            Some(Open::Skipped) => (None, true),
            None => return,
        };
        // Captured before anything below can change it, exactly as the
        // -20 session does: this frame's loss belongs to the join if the
        // session was still joining when the frame *closed*, which is by
        // construction true of every packet placed into it — `joining`
        // only ever turns off between frames.
        let was_joining = self.joining;
        if was_joining {
            self.frames_seen_while_joining += 1;
        }

        // A unit still open when the frame closed never finished.
        let orphaned = u64::from(self.units.start_frame());
        self.units_abandoned(orphaned, at_teardown);

        let missing = report.missing_packets;
        if missing > 0 {
            if was_joining {
                self.stats.packets_lost_at_join(u64::from(missing));
            } else {
                self.stats.packets_lost(u64::from(missing));
            }
        }

        // A frame that arrived whole, out of units that all arrived, is
        // the signal that the join is over — the -20 path's test, with
        // the added condition that something was actually decoded into
        // it. Bounded per [`MAX_JOINING_FRAMES`] so a stream that never
        // produces one clean frame cannot hide real loss behind "still
        // joining" forever.
        //
        // **Decided here, before the frame pool and the decoder get their
        // say**, and that ordering is deliberate: the join is over when
        // the *network* has settled, and a frame lost afterwards to an
        // exhausted pool or a codec refusal is a different problem with
        // its own counter. Deciding it further down would leave a session
        // whose consumer had stalled marked "still joining" — quietly
        // charging real loss to the join — until the bound above rescued
        // it 64 frames later.
        let clean = arrival.is_some() && report.is_complete() && self.units_this_frame > 0;
        if was_joining && (clean || self.frames_seen_while_joining > MAX_JOINING_FRAMES) {
            self.joining = false;
        }
        // Already counted where it was abandoned or skipped, and never
        // delivered. A skipped frame still takes its index, as the -20
        // assembler's frames do, so a consumer reading the gap between
        // two kept frames sees the stream's rate rather than half of it.
        let Some(arrival) = arrival else {
            if skipped {
                self.frame_index += 1;
            }
            return;
        };

        if matches!(self.output, Output::Gpu { .. }) {
            self.finish_gpu_frame(report, arrival, clean, missing, at_teardown);
            return;
        }
        let Output::Packed { pool, .. } = &self.output else {
            unreachable!("the GPU output returned above");
        };
        let Some(mut buf) = pool.acquire() else {
            // Every frame buffer is still held by the consumer or the
            // queue. Honest failure: count it, keep receiving — and still
            // finish the decoder's frame, so the next one does not begin
            // with this one's packets in it.
            self.stats.frame_dropped_no_buffer();
            self.discard_decoder_frame();
            self.frame_index += 1;
            return;
        };

        // Timed inside, decode and pack apart. It was timed here as well
        // until LX-09, which recorded every frame's decode twice — once
        // alone and once with the pack in it — so the "decode mean" the
        // bench read was the codec plus half the pack.
        if !self.decode_into(&mut buf) {
            self.stats.frame_dropped_decode();
            self.frame_index += 1;
            return;
        }

        let integrity = if clean {
            FrameIntegrity::Complete
        } else {
            if at_teardown {
                self.stats.frame_damaged_at_teardown();
            } else {
                self.stats.frame_damaged();
            }
            FrameIntegrity::Damaged {
                missing_packets: missing,
            }
        };
        let frame = VideoFrame {
            format: self.config.format,
            width: self.config.width,
            height: self.config.height,
            data: buf,
            rtp_time: report.rtp_timestamp,
            arrival,
            integrity,
            index: self.frame_index,
        };
        self.frame_index += 1;

        let Output::Packed { tx, .. } = &self.output else {
            unreachable!("the GPU output returned above");
        };
        let delivery = tx.send(frame);
        self.count_delivery(delivery);
        let _ = self.timebase.now();
    }

    fn count_delivery(&self, delivery: queue::Delivery) {
        match delivery {
            queue::Delivery::Queued => self.stats.frame_delivered(),
            queue::Delivery::EvictedOldest => {
                self.stats.frame_delivered();
                self.stats.frame_dropped_consumer();
            }
            queue::Delivery::NoConsumer => self.stats.frame_dropped_consumer(),
        }
    }

    /// The GPU consumer's half of [`finish_frame`](Self::finish_frame)
    /// (LX-09): decode straight into GPU-resident planes in the codec's own
    /// chroma, and hand them over. No pack, and nothing comes back through
    /// host memory — `pack` is never recorded on this path, so its mean
    /// reads zero because it *is* zero.
    fn finish_gpu_frame(
        &mut self,
        report: FrameReport,
        arrival: MediaTime,
        clean: bool,
        missing: u32,
        at_teardown: bool,
    ) {
        let Output::Gpu { pool, .. } = &self.output else {
            return;
        };
        let Some(mut planes) = pool.acquire() else {
            // Every GPU frame is held by the queue or by a display still
            // reading one. Counted exactly as the packed path counts it.
            self.stats.frame_dropped_no_buffer();
            self.discard_decoder_frame();
            self.frame_index += 1;
            return;
        };

        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.chroma,
            self.config.frame_depth(),
        );
        let began = Instant::now();
        let decoded = {
            let mut view = planes.stage_mut().write_view();
            let mut out = CodecFrameMut {
                width,
                height,
                chroma,
                depth,
                storage: view.storage(),
            };
            self.decoder.finish(&mut out).is_ok()
        };
        self.stats.decoded(began.elapsed().as_nanos() as u64);
        if !decoded {
            self.stats.frame_dropped_decode();
            self.frame_index += 1;
            return;
        }

        let integrity = if clean {
            FrameIntegrity::Complete
        } else {
            if at_teardown {
                self.stats.frame_damaged_at_teardown();
            } else {
                self.stats.frame_damaged();
            }
            FrameIntegrity::Damaged {
                missing_packets: missing,
            }
        };
        let frame = GpuVideoFrame {
            planes,
            format: self.config.format,
            width,
            height,
            rtp_time: report.rtp_timestamp,
            arrival,
            integrity,
            index: self.frame_index,
        };
        self.frame_index += 1;
        let Output::Gpu { tx, .. } = &self.output else {
            return;
        };
        let delivery = tx.send(frame);
        self.count_delivery(delivery);
    }

    /// Ask the decoder for the frame, then hand back -20 wire bytes.
    ///
    /// **Ruling 8 in the receive direction.** The decoder fills the planar
    /// stage — pgroups never cross the codec boundary in either direction
    /// — and this session packs those samples into `buf`, because
    /// everything downstream of it speaks the engine's wire format. The
    /// session is that edge, and converting here rather than pushing
    /// planar frames outward keeps `VideoFrame` meaning exactly what it
    /// means on the -20 path.
    fn decode_into(&mut self, buf: &mut FrameBuf) -> bool {
        // The frame's own structure, not the decoder's configuration
        // (ruling 1). Still 4:2:2 — ruling 8 changed the layout the codec
        // sees, not the chroma.
        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.frame_chroma(),
            self.config.frame_depth(),
        );

        let began = Instant::now();
        let decoded = {
            let Self { decoder, stage, .. } = self;
            let mut view = stage.write_view();
            let mut out = CodecFrameMut {
                width,
                height,
                chroma,
                depth,
                storage: view.storage(),
            };
            decoder.finish(&mut out).is_ok()
        };
        self.stats.decoded(began.elapsed().as_nanos() as u64);
        if !decoded {
            return false;
        }

        // The mirror of the sender's unpack, timed on its own for the same
        // reason: it is the engine's pixel format being paid for, not the
        // codec's work, and it is what disappears for a consumer that can
        // take planar frames.
        let began_pack = Instant::now();
        let packed = self.stage.pack_into(&mut buf[..]);
        self.stats.packed(began_pack.elapsed().as_nanos() as u64);
        packed
    }

    /// Close the decoder's frame and throw the picture away, for the path
    /// where there is nowhere to put it.
    ///
    /// The `finish` still has to happen: the ABI's decode is per frame,
    /// and skipping it would carry this frame's packets into the next
    /// one's picture. The stage is this session's own, so the throwaway
    /// needs no buffer from the pool at all — it decodes into the stage
    /// and simply does not pack it out.
    fn discard_decoder_frame(&mut self) {
        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.frame_chroma(),
            self.config.frame_depth(),
        );
        let Self { decoder, stage, .. } = self;
        let mut view = stage.write_view();
        let mut out = CodecFrameMut {
            width,
            height,
            chroma,
            depth,
            storage: view.storage(),
        };
        let _ = decoder.finish(&mut out);
    }
}
