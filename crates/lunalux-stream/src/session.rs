//! One receiver session: a thread that turns packets into frames.
//!
//! ```text
//!   PacketSource ─▶ session thread ─▶ FrameSender ─▶ FrameReceiver (consumer)
//!                        │
//!                        ├─ st2110_core::rtp / srd     (parse)
//!                        ├─ st2110_core::reassemble    (frame lifecycle)
//!                        ├─ st2110_core::scanline      (pixel placement)
//!                        ├─ FramePool                  (buffers)
//!                        └─ SessionStats               (counters)
//! ```
//!
//! The thread owns everything on that list, which is what makes sessions
//! independent: one session's slow consumer, empty frame pool or dead source
//! cannot touch another's, because there is no shared mutable state between
//! them at all. Nothing here allocates after startup, nothing blocks on the
//! consumer, and nothing is discarded without a counter moving.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_net::{reserve_receive_thread, FlowId, RxPacket, ThreadReservation};
use lunalux_timebase::{MediaTime, TimeBase};
use st2110_core::format::ScanMode;
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};
use st2110_core::reassemble::{
    DiscardReason, FrameAssembler, FrameReport, PacketMeta, PacketOutcome,
};
use st2110_core::rtp;
use st2110_core::scanline::Depacketizer;
use st2110_core::srd::{self, SrdSegment};

use crate::config::ReceiverConfig;
use crate::drain::DrainSnapshot;
use crate::error::StreamError;
use crate::frame::{FrameBuf, FrameIntegrity, FramePool, VideoFrame};
use crate::queue::{self, FrameReceiver, FrameSender};
use crate::rate::RateEstimator;
use crate::source::PacketSource;
use crate::stats::{SessionStats, SessionStatsSnapshot};

/// Packets processed before the loop comes up for air to publish counters and
/// check for shutdown. At 1080p59.94 (~270k packets/s) this is ~4 ms of
/// packets, so shutdown is prompt and the counter refresh is cheap.
const DRAIN_BURST: usize = 1024;

/// How long the thread sleeps when its source has nothing. Short enough that
/// a 2110 flow never waits on it (packets arrive every few microseconds),
/// long enough that an idle session is not a spinning core.
const IDLE_SLEEP: Duration = Duration::from_micros(200);

/// How often the session thread's reservation assumes it wants CPU.
///
/// The same period the RX thread asks for (M2-06), and for the same reason:
/// a reservation on this platform is a floor on CPU share, not a wakeup
/// timer, so the period only has to be short enough that a stall inside one
/// cannot overflow the queue. 500 µs is 130 packets of 1080p60 against a
/// 4096-packet queue.
const RESERVATION_PERIOD: Duration = Duration::from_micros(500);

/// CPU reserved within each period: 20% of a core.
///
/// Sized from measurement, as ADR 0009 clause 2 requires — admission
/// control reserves what is declared, so declaring more than is used takes
/// capacity from every other real-time thread on the machine. M2-10
/// measured this thread at **6.6–8.1% busy** sustaining 1080p60 on the
/// bench machine (~300 ns per packet: RTP parse, SRD parse, and the pixel
/// copy into the frame buffer). 100 µs of 500 µs is ~2.5x that, which is
/// the headroom to *catch up* — a session that has just been preempted has
/// a backlog to clear as well as the live rate to keep, and a reservation
/// with no slack would never close the gap.
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(100);

/// Frames a session will absorb into the joining state (see
/// [`Core::joining`]) before giving up on ever seeing one clean frame and
/// letting ordinary health accounting take over.
///
/// Sized from the M4-15 live measurement this policy answers: joining a real
/// 1080p60 flow on this project's bench hardware cost between 1 and 3 frame
/// boundaries end to end (session spawn to first clean, complete frame), and
/// the worst transient recorded before this policy existed (M4-13,
/// `bench-20260825-044502`) needed 15 (14 damaged + the one already-dropped
/// partial start) to resolve. 64 leaves generous headroom over that worst
/// case while staying clearly finite — an unbounded "still joining" would
/// hide real, ongoing loss behind the join forever, which is the failure
/// mode this project cares about most.
const MAX_JOINING_FRAMES: u32 = 64;

/// Whole frames in a row, each short of the declared raster by the same
/// amount, before a session says the stream is a **raster mismatch**
/// (MV-16) — [`SessionStatsSnapshot::raster_mismatch`].
///
/// No short frame is ever shown, whatever this is: the first one is
/// already withheld. This only sets how soon the *reason* is given. 15 is
/// a quarter of a second at 60 fps and half a second at 30, so a tile says
/// why it is dark within the second the bench asks for at any common rate,
/// and one odd frame from a sender that is otherwise right never names a
/// mismatch.
pub const RASTER_MISMATCH_AFTER: u32 = 15;

/// Identifies a session within an [`Engine`](crate::Engine).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session-{}", self.0)
    }
}

/// A running receiver session. Dropping it stops the session and joins its
/// thread; every buffer the session owned is released by the time drop
/// returns.
#[derive(Debug)]
pub struct ReceiverSession {
    id: SessionId,
    name: String,
    stats: Arc<SessionStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
}

impl ReceiverSession {
    /// Start a session reading `source`, delivering frames through the
    /// returned [`FrameReceiver`].
    ///
    /// `flow` selects which of a shared source's flows belongs to this
    /// session ([`FlowId`] is the index of the socket within the set given to
    /// `spawn_rx`); packets from any other flow are counted and ignored.
    ///
    /// `timebase` is the engine's clock. A session needs it for exactly one
    /// thing — reading the moment a finished frame is handed over, which is
    /// the far end of the arrival→delivery latency M2-HW-01 had to measure
    /// from outside the engine because nothing in here could. Packet arrival
    /// stamps still come from the packets themselves.
    pub fn spawn<S: PacketSource + 'static>(
        id: SessionId,
        config: ReceiverConfig,
        source: S,
        flow: FlowId,
        timebase: Arc<dyn TimeBase>,
    ) -> Result<(Self, FrameReceiver), StreamError> {
        if config.frame_pool_frames <= config.frame_queue_capacity {
            return Err(StreamError::InvalidFramePool {
                reason: "the frame pool must hold more frames than the delivery queue, or a full \
                         queue leaves the session nothing to fill",
            });
        }
        let depacketizer = Depacketizer::new(config.width, config.height)?;
        let pool = FramePool::for_geometry(
            &config.format,
            config.width,
            config.height,
            config.frame_pool_frames,
        )?;
        let (tx, rx) = queue::channel(config.frame_queue_capacity)?;

        let stats = Arc::new(SessionStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();

        let core = Core {
            source,
            flow,
            payload_type: config.payload_type,
            rate: RateEstimator::new(config.frame_rate),
            timebase,
            config,
            depacketizer,
            assembler: FrameAssembler::new(),
            pool,
            tx,
            stats: Arc::clone(&stats),
            current: Current::Idle,
            joining: true,
            frames_seen_while_joining: 0,
            resyncs_seen: 0,
            raster: RasterWatch::default(),
            since_kept: 0,
        };

        let thread_stop = Arc::clone(&stop);
        // The session thread reports its own scheduling back before it
        // starts draining, so `thread_policy` is exact from the moment
        // `spawn` returns rather than eventually-correct — the same
        // rendezvous `spawn_rx` uses, and just as much a startup-only cost.
        let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-session-{}", id.0))
            .spawn(move || {
                // M2-10: the asymmetry that cost the last 0.078%. M2-06
                // gave the RX thread a reservation and this thread none,
                // so a busy machine would stop scheduling it for ~16 ms at
                // a time — long enough to overflow the queue between them,
                // while the RX thread carried on filling it. Best-effort,
                // exactly like the RX thread's: a refusal leaves ordinary
                // priority, which still receives, just more starvably.
                let _ = policy_tx.send(reserve_receive_thread(
                    RESERVATION_PERIOD.as_nanos() as u64,
                    RESERVATION_COMPUTATION.as_nanos() as u64,
                ));
                run(core, thread_stop)
            })
            .map_err(|source| StreamError::SpawnSessionThread { source })?;

        // A send error means the thread died before it could report; its
        // absence then shows up as a session that is not running.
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
            rx,
        ))
    }

    /// This session's identity within its engine.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The name from the configuration (the SDP session name, by default).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now.
    pub fn stats(&self) -> SessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// What this session's thread has been doing between packets — the
    /// instrument that makes a full RX queue explicable. See
    /// [`SessionStats::drain`].
    pub fn drain(&self) -> DrainSnapshot {
        self.stats.drain()
    }

    /// The live counters, shareable with a monitoring thread. They outlive
    /// the session, so a final read after teardown still works.
    pub fn stats_handle(&self) -> Arc<SessionStats> {
        Arc::clone(&self.stats)
    }

    /// The real-time reservation actually in force on this session's
    /// thread, or `None` if it runs at ordinary priority — because the
    /// platform has no such band, or because the kernel refused.
    ///
    /// Read back from the kernel rather than echoed from the request
    /// (ADR 0011): `KERN_SUCCESS` does not mean "what you asked for".
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// Whether the session thread is still running. A session whose source
    /// has ended stops on its own.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop the session and wait for its thread, returning the final
    /// counters. Equivalent to dropping it, except you get the numbers and
    /// know the thread is gone.
    pub fn stop(mut self) -> SessionStatsSnapshot {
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

impl Drop for ReceiverSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// The frame buffer being filled, or why there isn't one.
enum Current {
    /// No frame in flight.
    Idle,
    /// Filling this buffer; `arrival` is when the frame's first packet
    /// arrived, and `cover` is how much of the raster it has reached.
    Filling {
        buf: FrameBuf,
        arrival: MediaTime,
        cover: Coverage,
    },
    /// A frame is in flight but will not be delivered — no buffer was free,
    /// or the session joined the stream mid-frame. Its packets are counted
    /// and thrown away until the next frame starts.
    Abandoned,
    /// A frame passed over for the rate (MV-20): the session keeps one
    /// frame in [`SessionStats::frame_stride`]. No buffer is taken and
    /// nothing is placed, so it costs a header parse a packet and nothing
    /// else; the assembler still sees every packet, so its loss is counted.
    Skipped,
}

/// Everything one session thread owns.
struct Core<S: PacketSource> {
    source: S,
    flow: FlowId,
    payload_type: Option<u8>,
    /// The engine's clock, read once per delivered frame for the latency
    /// figure. Never read per packet.
    timebase: Arc<dyn TimeBase>,
    /// Sender rate and clock drift, per ADR 0010 decision 1: fed one
    /// sample per assembled frame.
    rate: RateEstimator,
    config: ReceiverConfig,
    depacketizer: Depacketizer,
    assembler: FrameAssembler,
    pool: FramePool,
    tx: FrameSender,
    stats: Arc<SessionStats>,
    current: Current,
    /// True until a frame is delivered clean: the group join, the BPF tap
    /// attach and the session thread starting are not one instant, so more
    /// than the first frame a session sees can start before the session
    /// (or the tap) was ready for it (M4-15). While this is true, loss and
    /// damage are the join's cost (`packets_lost_at_join`,
    /// `frames_damaged_at_join`), not the stream's health — bounded by
    /// [`MAX_JOINING_FRAMES`] so a stream that never produces one clean
    /// frame cannot hide real loss behind "still joining" indefinitely.
    joining: bool,
    /// Frames accounted for (closed) since `joining` last became true. Reset
    /// implicitly by never needing to: a session only ever joins once.
    frames_seen_while_joining: u32,
    resyncs_seen: u64,
    /// Whether the stream fills the raster it was declared (MV-16).
    raster: RasterWatch,
    /// Frames started since the last one kept, when keeping one frame in
    /// a stride (MV-20). 0 means the next frame is kept.
    since_kept: u32,
}

/// The session thread body. Allocates nothing: every buffer it uses was
/// allocated before it started.
fn run<S: PacketSource>(mut core: Core<S>, stop: Arc<AtomicBool>) {
    // The two clock reads per pass that make `drops_queue_full` explicable
    // (see [`crate::drain`]). Once per pass, never per packet: ~10 000 a
    // second against 259 200 packets a second.
    let mut looked_away = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let awake = Instant::now();
        // Sampled before the drain, where the backlog that built up during
        // the gap is still standing.
        let queued = core.source.queued();
        let mut received = 0usize;
        while received < DRAIN_BURST {
            match core.source.try_recv() {
                Some(packet) => {
                    core.on_packet(&packet);
                    received += 1;
                }
                None => break,
            }
            // The packet's buffer returns to the packet pool here, as soon as
            // its pixels have been copied into the frame.
        }
        core.publish_source_stats();
        let finished = Instant::now();
        core.stats.record_drain_pass(
            awake.saturating_duration_since(looked_away),
            finished.saturating_duration_since(awake),
            queued,
        );
        looked_away = finished;
        if received == 0 {
            if !core.source.is_running() {
                break;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
    // Whatever was in flight is reported as it stands: a partial frame at
    // teardown is delivered flagged damaged, not silently dropped.
    core.finish_in_flight();
    core.publish_source_stats();
}

impl<S: PacketSource> Core<S> {
    fn on_packet(&mut self, packet: &RxPacket) {
        if packet.flow != self.flow {
            self.stats.packets_ignored_flow(1);
            return;
        }
        let Ok(rtp) = rtp::parse(&packet.data) else {
            self.stats.parse_errors_rtp(1);
            return;
        };
        if let Some(expected) = self.payload_type {
            if rtp.header.payload_type != expected {
                self.stats.packets_wrong_payload_type(1);
                return;
            }
        }
        let Ok(parsed) = srd::parse(rtp.payload) else {
            self.stats.parse_errors_srd(1);
            return;
        };

        let meta = PacketMeta::new(
            parsed.ext_seq_num,
            rtp.header.sequence_number,
            rtp.header.timestamp,
            rtp.header.marker,
        );
        let step = self.assembler.push(meta);
        self.note_resyncs();

        if let Some(report) = step.finished_before {
            self.finish_frame(report, false);
        }
        match step.packet {
            PacketOutcome::Place { starts_frame } => {
                if starts_frame {
                    self.start_frame(parsed.segments(), packet.rx_time);
                }
                self.place(parsed.segments());
            }
            PacketOutcome::Discard(DiscardReason::Duplicate) => self.stats.packets_duplicate(1),
            PacketOutcome::Discard(DiscardReason::TooLate) => self.stats.packets_too_late(1),
        }
        if let Some(report) = step.finished_with {
            self.finish_frame(report, false);
        }
    }

    /// Take a buffer for a frame that is just starting, or decide the frame
    /// cannot be delivered.
    fn start_frame(&mut self, segments: &[SrdSegment], arrival: MediaTime) {
        // A session that joined a stream mid-frame has no way to know what it
        // missed: sequence numbers only prove loss *between* two packets we
        // saw. If a frame does not begin at the top-left of the image, drop
        // it rather than deliver a frame that looks complete and is not.
        // While still joining (see `Self::joining`), this can and does fire
        // on more than the very first frame — the group join, the tap and
        // the session becoming live are not one instant (M4-15).
        if self.joining && !starts_at_image_origin(segments) {
            self.stats.frames_dropped_partial_start(1);
            self.current = Current::Abandoned;
            return;
        }
        // MV-20: the early drop. Decided before a buffer is taken, so a
        // skipped frame costs no pool, no placement, no upload and no
        // decode downstream — only the header parse that lets the
        // assembler go on counting its packets.
        if !self.keep_for_rate() {
            self.stats.frames_skipped_rate(1);
            self.current = Current::Skipped;
            return;
        }
        self.current = match self.pool.acquire() {
            Some(buf) => Current::Filling {
                buf,
                arrival,
                cover: Coverage::default(),
            },
            None => {
                // Every frame buffer is still held by the consumer or the
                // queue. Honest failure: count it, keep receiving.
                self.stats.frames_dropped_no_buffer(1);
                Current::Abandoned
            }
        };
    }

    fn place(&mut self, segments: &[SrdSegment]) {
        match &mut self.current {
            Current::Filling { buf, cover, .. } => match self.depacketizer.place(segments, buf) {
                Ok(()) => {
                    cover.reach(segments);
                    self.stats.packets_placed(1);
                }
                // The segment does not fit the geometry the SDP declared:
                // a sender/description mismatch, not packet loss.
                Err(_) => {
                    cover.refused = true;
                    self.stats.placement_errors(1);
                }
            },
            // The frame this packet belongs to was abandoned at its start.
            Current::Abandoned => self.stats.packets_dropped_no_frame(1),
            // Or passed over for the rate: dropped on purpose, before
            // placement (MV-20).
            Current::Skipped => self.stats.packets_skipped_rate(1),
            // Cannot happen: the assembler only asks for placement while a
            // frame is open. Counted rather than ignored, so a future bug
            // here shows up in the numbers instead of vanishing.
            Current::Idle => self.stats.packets_dropped_no_frame(1),
        }
    }

    /// A frame is finished: account for it and hand it to the consumer.
    ///
    /// `at_teardown` is true only for the frame [`Self::finish_in_flight`]
    /// closes at session end: a lifecycle artifact (frame-model.md), not a
    /// stream-health signal, so it is counted separately from ordinary
    /// damage.
    fn finish_frame(&mut self, report: FrameReport, at_teardown: bool) {
        // Captured before anything below can change it: this frame's own
        // loss and damage are the join's cost if the session was still
        // joining when the frame *closed* (which is also, by construction,
        // true for every packet placed into it — `joining` only ever turns
        // off between frames, never mid-frame).
        let was_joining = self.joining;
        if was_joining {
            self.frames_seen_while_joining += 1;
        }

        // Loss is loss whether or not the frame it belonged to survives —
        // except while still joining, where it is the cost of the join
        // rather than evidence the stream is unhealthy (frame-model.md's
        // lifecycle-artifact principle, M4-15: policy 6 already exempted the
        // one frame in flight when a session starts; the group join, the tap
        // and the session do not all go live on the same instant, so the
        // exemption has to cover the frames after it too, not just that one).
        if report.missing_packets > 0 {
            if was_joining {
                self.stats
                    .packets_lost_at_join(report.missing_packets as u64);
            } else {
                self.stats.packets_lost(report.missing_packets as u64);
            }
            self.stats.loss_events(report.loss_events as u64);
            if let Some(position) = report.last_loss {
                self.stats.set_last_loss(position);
            }
        }
        if report.reordered_packets > 0 {
            self.stats
                .packets_reordered(report.reordered_packets as u64);
        }

        // A frame delivered (not abandoned at its start) whole is the signal
        // that the join is over: its own head was proven — by
        // `starts_at_image_origin` at `start_frame`, or this frame would
        // never have been filled while still joining — and nothing about it
        // is missing. Bounded per `MAX_JOINING_FRAMES`, so a stream that
        // never produces one clean frame cannot hide real, ongoing loss
        // behind "still joining" forever.
        let delivered = matches!(self.current, Current::Filling { .. });
        let clean = delivered && report.is_complete();
        if was_joining && (clean || self.frames_seen_while_joining > MAX_JOINING_FRAMES) {
            self.joining = false;
        }

        let (buf, arrival, cover) = match std::mem::replace(&mut self.current, Current::Idle) {
            Current::Filling {
                buf,
                arrival,
                cover,
            } => (buf, arrival, cover),
            // Already counted where it was abandoned or skipped. A skipped
            // frame leaves here too, before the raster is judged: it placed
            // nothing, so it can never pass for a short frame (MV-16/MV-20).
            Current::Abandoned | Current::Skipped | Current::Idle => return,
        };

        // MV-16: a frame whose every packet came and was placed, and that
        // still covers only a corner of the raster, is a sender that
        // changed format without a new SDP. It is never shown — that is
        // the stale inset — and a run of them says so on the snapshot.
        //
        // Judged only on frames this session filled from their first
        // packet to their last. A frame abandoned or skipped anywhere
        // before this point (no buffer, a mid-frame join, a consumer that
        // would not take it) has already returned above, and a frame with
        // a packet missing or unplaced is not evidence of anything, so a
        // dropped frame can never pass for a short one.
        let whole = report.is_complete() && !cover.refused && cover.placed == report.packets;
        let progressive = self.config.format.scan == ScanMode::Progressive;
        let declared = (self.config.width, self.config.height);
        let judged = self.raster.judge(whole && progressive, cover, declared);
        if let Some(arriving) = judged.changed {
            self.stats.set_raster_mismatch(arriving);
        }
        if !judged.show {
            self.stats.frames_dropped_raster_mismatch(1);
            return;
        }

        let integrity = if report.is_complete() {
            self.stats.frames_completed(1);
            FrameIntegrity::Complete
        } else {
            if at_teardown {
                self.stats.frames_damaged_at_teardown(1);
            } else if was_joining {
                self.stats.frames_damaged_at_join(1);
            } else {
                self.stats.frames_damaged(1);
            }
            FrameIntegrity::Damaged {
                missing_packets: report.missing_packets,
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
            index: report.index,
        };

        // The two measurements this frame makes possible, both taken
        // before it is handed over (after that it belongs to the consumer
        // and may already have been dropped).
        //
        // Arrival→delivery is the far end of the gap M2-HW-01 flagged: the
        // frame's first packet landed at `arrival`, and this is the moment
        // it becomes available to a consumer.
        let delivered_at = self.timebase.now();
        self.stats
            .record_latency_ns(delivered_at.0.saturating_sub(arrival.0).max(0) as u64);
        // And the sender's rate and clock, which no receiver may assume
        // (ADR 0010 decision 1). Fed from the frame's own identity and
        // timing, so it costs one call per frame and nothing per packet.
        let estimate = self.rate.observe(frame.index, frame.rtp_time, arrival);
        self.stats.set_rate(estimate);

        // Timed because frame-model.md's delivery channel is the one lock
        // on this thread's path, and "the session thread was stuck in the
        // frame mutex" is a hypothesis a full RX queue is consistent with.
        // 60 measurements a second, so the instrument costs nothing.
        let handoff_started = Instant::now();
        let delivery = self.tx.send(frame);
        self.stats.record_frame_handoff(handoff_started.elapsed());
        if delivery.dropped_a_frame() {
            self.stats.frames_dropped_consumer(1);
        }
    }

    /// Whether the frame starting now is one the session keeps, when it
    /// keeps one frame in [`SessionStats::frame_stride`] (MV-20). Counted
    /// in frames the session saw start, so a frame lost whole shifts which
    /// ones are kept rather than costing a kept one. Switching to half
    /// rate keeps the very next frame.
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

    /// Close the frame in flight at teardown or end of stream.
    fn finish_in_flight(&mut self) {
        if let Some(report) = self.assembler.flush() {
            self.finish_frame(report, true);
        }
    }

    fn note_resyncs(&mut self) {
        let resyncs = self.assembler.resyncs();
        if resyncs != self.resyncs_seen {
            self.stats.sequence_resyncs(resyncs - self.resyncs_seen);
            self.resyncs_seen = resyncs;
        }
    }

    fn publish_source_stats(&self) {
        self.stats.set_rx(self.source.stats_snapshot());
    }
}

/// How far one frame's placed segments reached into the raster (MV-16).
///
/// Two maxima and a count per packet: the hot path's whole cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Coverage {
    /// One past the lowest row any segment landed on.
    rows: u32,
    /// One past the rightmost pixel any segment landed on.
    width: u32,
    /// Packets placed without error.
    placed: u32,
    /// A packet did not fit the declared geometry.
    refused: bool,
}

impl Coverage {
    /// Record one placed packet's segments.
    fn reach(&mut self, segments: &[SrdSegment]) {
        for seg in segments {
            self.rows = self.rows.max(u32::from(seg.row_number) + 1);
            let pixels = (seg.data.len() / PGROUP_BYTES * PGROUP_PIXELS) as u32;
            self.width = self.width.max(u32::from(seg.pixel_offset) + pixels);
        }
        self.placed += 1;
    }
}

/// Whether a stream fills the raster it was declared (MV-16): the policy
/// that turns a sender's silent format change into a tile that says so.
///
/// RFC 4175 carries no frame width, so a 720p sender on a route declared
/// 1080p is not an error anywhere: its rows are valid rows of the bigger
/// buffer, and they land in its top-left corner with the rest keeping
/// whatever was there (frame-model.md: holes keep the previous pixels).
/// Only the *shape* of what arrived gives it away — every packet came, and
/// together they stopped short of the raster.
#[derive(Debug, Default)]
struct RasterWatch {
    /// The short extent the current run is at, `(width, rows)`.
    extent: Option<(u32, u32)>,
    /// Whole frames in a row at that extent.
    run: u32,
    /// What the snapshot says, as last published.
    mismatch: Option<(u32, u32)>,
}

/// What [`RasterWatch::judge`] decided about one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Judged {
    /// Deliver the frame.
    show: bool,
    /// The snapshot's `raster_mismatch` changed to this.
    changed: Option<Option<(u32, u32)>>,
}

impl RasterWatch {
    /// Judge one finished frame. `whole` is true when every packet of it
    /// arrived and was placed, so its coverage is what the sender sent.
    fn judge(&mut self, whole: bool, cover: Coverage, declared: (u32, u32)) -> Judged {
        let before = self.mismatch;
        let show = if !whole {
            // No evidence either way. Shown while the stream is known
            // good, and withheld while it is suspect: a damaged frame from
            // a short sender is a stale inset with holes in it.
            self.run == 0 && self.mismatch.is_none()
        } else if (cover.width, cover.rows) == declared {
            self.extent = None;
            self.run = 0;
            self.mismatch = None;
            true
        } else {
            let extent = (cover.width, cover.rows);
            if self.extent == Some(extent) {
                self.run = self.run.saturating_add(1);
            } else {
                self.extent = Some(extent);
                self.run = 1;
            }
            if self.run >= RASTER_MISMATCH_AFTER {
                self.mismatch = Some(extent);
            }
            false
        };
        Judged {
            show,
            changed: (self.mismatch != before).then_some(self.mismatch),
        }
    }
}

/// Whether these segments begin at the top-left of the image — the signature
/// of a frame's first packet, and the only evidence available that a session
/// did not join part-way through a frame.
fn starts_at_image_origin(segments: &[SrdSegment]) -> bool {
    segments
        .first()
        .is_some_and(|s| s.row_number == 0 && s.pixel_offset == 0 && !s.field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_read_well_in_diagnostics() {
        assert_eq!(SessionId(3).to_string(), "session-3");
    }

    #[test]
    fn image_origin_is_row_zero_offset_zero_first_field() {
        let at_origin = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 0,
            data: &[],
        };
        assert!(starts_at_image_origin(&[at_origin]));
        assert!(!starts_at_image_origin(&[]));
        assert!(!starts_at_image_origin(&[SrdSegment {
            row_number: 4,
            ..at_origin
        }]));
        assert!(!starts_at_image_origin(&[SrdSegment {
            pixel_offset: 2,
            ..at_origin
        }]));
        assert!(
            !starts_at_image_origin(&[SrdSegment {
                field: true,
                ..at_origin
            }]),
            "the second field of an interlaced frame also starts at row 0"
        );
    }
}
