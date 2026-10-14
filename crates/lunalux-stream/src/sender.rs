//! One sender session: a thread that turns frames into a paced 2110-20
//! flow.
//!
//! ```text
//!   producer ──submit──▶ FrameSender ─▶ sender thread ─▶ TxSender ─▶ wire
//!                        (bounded,          │             (lunalux-net:
//!                         newest-wins)      │              burst pacer)
//!                                           ├─ media clock  (RTP timestamps)
//!                                           ├─ st2110_core::scanline
//!                                           ├─ st2110_core::rtp
//!                                           ├─ crate::rtcp   (Sender Reports)
//!                                           └─ SenderStats
//! ```
//!
//! The mirror of [`crate::session`], and it owns its resources the same
//! way: one thread, one frame pool, one packet pool, one TX queue, no
//! shared mutable state with any other session. Nothing here allocates
//! after startup.
//!
//! # The media clock
//!
//! This is an IPMX-style asynchronous sender (ADR 0006/0010): its media
//! clock is free-running and honestly declared, never PTP. Concretely,
//! frame `i` of a session is defined to happen at
//!
//! ```text
//!   t(i)   = epoch + i × 10^9 × den / num    nanoseconds of media time
//!   rtp(i) = offset + i × 90000 × den / num  90 kHz ticks
//! ```
//!
//! with `num/den` the exact rational frame rate and `epoch` fixed when the
//! *first* frame is submitted. Both are computed from the frame index in
//! 128-bit arithmetic rather than accumulated, so neither drifts, and both
//! come from the same rational, so `a=mediaclk:direct=<offset>` is a true
//! statement about the stream and not a formality.
//!
//! One consequence is worth stating because it is a policy, not an
//! accident: when a producer is late, the sender **skips a slot on the
//! grid** rather than sliding the grid. A receiver then sees a missing
//! frame, which is true, instead of a rate change, which is not — and the
//! rate estimator on the other end keeps its baseline (ADR 0010
//! decision 1) instead of resetting every time the source hiccups.
//!
//! # Departure times: the gapped model
//!
//! Packets are not spread across the whole frame period. A 2110-20 sender
//! emits during the *active* part of the raster and is quiet through
//! blanking, so the packet carrying byte `b` of a frame departs at
//! `t(i) + active_window × b / frame_bytes`, where `active_window` is
//! `frame period × height / total_lines`. What happens to those targets
//! afterwards is `lunalux-net`'s business: it paces per burst, never per
//! packet (ADR 0008), and counts what left late rather than claiming
//! nothing did.
//!
//! # Two essences, one clock, one queue
//!
//! A sender with an audio essence emits both from **one thread and one
//! epoch**. That is the point rather than an economy: video frame `i`
//! happens at `epoch + i × frame period` and audio packet `j` happens at
//! `epoch + j × ptime`, so the two RTP timelines are functions of the same
//! number and cannot drift apart however long the session runs. `pattern
//! bars --with-tone` is that arrangement, and `a=mediaclk:direct=` on both
//! `m=` sections is that fact written down.
//!
//! The audio samples are *pulled* from an [`AudioSource`] rather than
//! pushed through a queue, for the same reason — see that module. The
//! session asks for the samples at absolute sample frame `at`, derived from
//! the epoch, and a generator that is a pure function of `at` is aligned by
//! construction.
//!
//! # Sound built per packet, as late as it can leave on time (LAT-03)
//!
//! The samples an audio packet carries leave their source when the packet
//! is built, so every moment between building it and its departure is age
//! the sound picks up for nothing — and for a host pushing into a ring
//! (OBS's output) it is age the ring's level does not show. Until LAT-03
//! this thread built the audio due before each video packet as it
//! packetized a frame, a frame period ahead of that frame's slot: about
//! 20 ms at 1080p60 (OBS-19 measured it).
//!
//! Now each audio packet is built [`AudioAhead`] before its departure —
//! a burst period, plus however late this thread has lately been to build
//! one, so it is in the queue for the boundary that carries it — wherever the thread is: waiting for a slot, waiting for a
//! frame, packetizing one, or waiting on a full queue. The video essence
//! still queues a frame ahead, and the TX queue's contract is
//! non-decreasing departures (packet-model.md), so a packet built just in
//! time cannot go behind it: a sender with both essences gives its sound
//! the TX thread's **just-in-time lane**, which the TX thread merges with
//! the main queue by departure each burst. An audio-only sender has
//! nothing queued ahead of its sound and uses the one queue. Each lane's
//! departures are clamped to be non-decreasing on their own ([`Core::queue`],
//! [`Core::queue_audio`]), so the contract is structurally true and not
//! merely argued.
//!
//! # When a frame is taken (LAT-03)
//!
//! [`TakeMode::Queued`], the default, takes the oldest frame waiting one
//! frame period before its slot: every frame goes out, in order.
//! [`TakeMode::Live`] takes the **newest** waiting at the slot less the
//! lead this sender measures it needs ([`LeadNeeded`]: the slowest recent
//! time from taking a frame to queueing its first packet, plus a margin),
//! and counts the older ones as `frames_superseded`. Three things keep
//! that honest against a real producer:
//!
//! - **A deadline.** A frame that arrives after the take's moment is
//!   still taken, up to the last moment the slot can be met; after that
//!   the slot goes by empty (counted as skipped) and the frame waits for
//!   the next take, where a newer one can pass it. Committing it to the
//!   next slot instead would leave the stream a frame later for good — the
//!   backlog a live take exists to shed.
//! - **The producer's phase.** The grid never slides, so a producer on its
//!   own clock lands its frames at a phase against the slots set at start.
//!   [`LivePhase`] follows that phase and how early and late frames land
//!   around it, and moves the take's moment off it: a moment inside the
//!   producer's wander would catch some frames and miss others, a frame
//!   lost at each miss. When the frames land too close to the deadline,
//!   they go out a slot later, deliberately and steadily.
//! - **Room at start.** A live take watches the producer's first
//!   [`LIVE_START_FRAMES`](crate::take::LIVE_START_FRAMES) frames without
//!   sending them ([`LiveStart`]; counted as passed over) and puts the grid
//!   the startup lead and [`LIVE_JITTER_ROOM`](crate::take::LIVE_JITTER_ROOM)
//!   after where most of them land (their median) — not after the first,
//!   which a producer may hand over off its cadence (OBS's came early), nor
//!   the latest, which one late start-up frame can push a period on
//!   (OBS-20). That room is the figure a live take's stages 5 and 6 come to
//!   once settled.
//!
//! # RTCP to a destination nobody is listening on
//!
//! The Sender Report socket is `connect`ed like the media one, so on a
//! *unicast* destination — a point-to-point link, or a loopback test — a
//! host with nothing bound to the RTCP port answers with ICMP port
//! unreachable and the next `send` fails with `ECONNREFUSED`. That shows
//! up as [`TxStatsSnapshot::drops_send_error`]
//! (lunalux_net::TxStatsSnapshot::drops_send_error), which is exactly
//! right: we held a packet and it never reached the wire. It does not
//! arise on a multicast group, which is where 2110 flows live and where
//! nothing refuses anything.
//!
//! # Teardown
//!
//! The sender-side mirror of reassembly policy 7. A frame that is
//! mid-packetization when the session is told to stop is **finished**, not
//! truncated: the cost is bounded by one frame period, and the alternative
//! is deliberately putting a torn frame on the wire. Frames still waiting
//! in the submit queue are dropped. Both are counted, and both are
//! lifecycle artifacts rather than health signals (frame-model.md), so
//! neither shows up in [`SenderStatsSnapshot::frames_dropped`]. The thread
//! then waits for the packets it has already queued to actually depart
//! before it lets the TX thread stop, so a clean shutdown loses nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lunalux_net::{
    reserve_realtime, spawn_tx, BufferPool, FlowId, PoolBuf, ThreadReservation, TxConfig, TxPacket,
    TxSender, TxSocket, TxSocketConfig,
};
use lunalux_timebase::{ClockQuality, MediaTime, TimeBase};
use st2110_core::audio;
use st2110_core::rtp::{self, RtpHeader, FIXED_HEADER_LEN, MAX_CSRC};
use st2110_core::scanline::Packetizer;
use st2110_core::VIDEO_RTP_CLOCK_HZ;

use crate::audio_source::AudioSource;
use crate::error::StreamError;
use crate::frame::{FrameBuf, FramePool};
use crate::handover::{FrameHandOver, Queueing};
use crate::queue::FrameReceiver;
use crate::rtcp::{self, SenderReport};
use crate::sender_config::{AudioConfig, SenderConfig, TakeMode};
use crate::sender_stats::{SenderStats, SenderStatsSnapshot};
use crate::session::SessionId;
use crate::steady_clock::SteadyClock;
use crate::take::{live_jitter_room, AudioAhead, LeadNeeded, LivePhase, LiveStart, LIVE_GUARD};

/// How long the thread waits for a frame before looking at the clock and
/// the stop flag again. Short against a frame period; long enough that an
/// idle sender is not a spinning core.
const SUBMIT_POLL: Duration = Duration::from_millis(2);

/// How long to back off when the TX queue is full or the packet pool is
/// empty.
///
/// A sleep rather than a spin, deliberately: ADR 0009 clause 2 measured
/// the scheduler punishing a real-time thread that never blocks within its
/// period, and this thread has a reservation. 100 µs is a tenth of the
/// default burst period, so a queue the pacer is draining frees a slot
/// well within one wait.
const BACKPRESSURE_WAIT: Duration = Duration::from_micros(100);

/// How long to keep retrying one packet before giving up on it and
/// counting it. ~50 ms: far beyond any burst period, far short of a
/// stall a caller would rather hear about as a drop than as a hang.
const BACKPRESSURE_BUDGET: usize = 500;

/// How far ahead of its departure time the first frame is scheduled, so
/// that the very first packet of a session is not already late.
const STARTUP_LEAD: Duration = Duration::from_millis(2);

/// The floor on how far ahead of the media clock this thread will work.
///
/// The bound itself is one frame period (see [`Core::lookahead_ns`]) —
/// long enough that a whole frame can be packetized and queued before its
/// first packet is due, short enough that a frame is never stale by the
/// time it goes out. This floor covers rates fast enough that one period
/// is shorter than a few burst boundaries.
///
/// It exists at all because the TX queue is **not** a time bound. Its
/// depth is a packet count, so at 1080p60 it happens to hold about two
/// frames' worth and at 64x4 it holds four thousand — the same code would
/// pace correctly at one geometry and run a minute ahead of itself at
/// another. Bounding the work in *time* makes the sender behave the same
/// way at every geometry, which is what a media clock is for.
const MIN_LOOKAHEAD_NS: u64 = 2_000_000;

/// The ceiling on how long teardown waits for already-queued packets to
/// depart, however slow the stream is.
///
/// The wait itself is derived from the schedule ([`Core::drain_timeout`]),
/// because how long the tail of a stream takes to leave is a property of
/// its frame rate. This bounds a TX thread that has stopped draining
/// altogether.
const MAX_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Slots in the TX thread's just-in-time lane, for a sender carrying sound
/// beside its picture (LAT-03). Sound is built about a burst period
/// before it leaves, so the lane holds a few packets at most; this is room
/// for a 125 µs packet time and a thread that has fallen behind.
const JIT_LANE_PACKETS: usize = 256;

/// How many video packets go by between looks at the clock for sound due
/// (LAT-03). A 1080p frame is ~4,300 packets packetized in a few
/// milliseconds, so this is a look every few tens of microseconds — one
/// clock read per 32 packets, never one a packet.
const AUDIO_CHECK_PACKETS: usize = 32;

/// The shortest wait this thread takes for sound due, so a packet it could
/// not build (no buffer) is retried rather than spun on.
const MIN_AUDIO_NAP: Duration = Duration::from_micros(50);

/// How often the sender thread's reservation assumes it wants CPU, and how
/// much it asks for within that period.
///
/// The same 500 µs / 100 µs shape as the receive session thread (M2-06,
/// M2-10) and for the same reason: a reservation on this platform is a
/// floor on CPU share, not a wakeup timer. The precise timing on this path
/// belongs to the TX thread's own reservation; what this thread needs is
/// simply not to be starved beside it, which is exactly the asymmetry that
/// cost M2-10 its last 0.078%.
const RESERVATION_PERIOD: Duration = Duration::from_micros(500);
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(100);

/// A running sender session. Dropping it stops the session and joins its
/// thread; every buffer the session owned is released by the time drop
/// returns.
#[derive(Debug)]
pub struct SenderSession {
    id: SessionId,
    name: String,
    stats: Arc<SenderStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
}

impl SenderSession {
    /// Open the sockets `config` describes and start a sender session on
    /// them.
    ///
    /// Failures a human can fix — no such interface, a destination that
    /// will not open, a payload budget that cannot carry the geometry —
    /// come back here, synchronously, before any thread is spawned.
    pub(crate) fn spawn(
        id: SessionId,
        config: SenderConfig,
        audio_source: Box<dyn AudioSource>,
        timebase: Arc<dyn TimeBase>,
        // `clock_at_start` is what the clock said at session start — the
        // *same* reading the caller used to build this sender's SDP,
        // passed in rather than re-read here. Two reads of a live clock
        // can disagree, and if they do, the file says `ts-refclk:ptp`
        // while the grid was anchored free-running (or the reverse). That
        // is precisely the shape of bug OBS-FIX-03 found — a prediction
        // and an authority computing one fact from two inputs — so there
        // is one input.
        clock_at_start: ClockQuality,
    ) -> Result<(Self, SenderHandles), StreamError> {
        config.validate()?;

        let socket_config = TxSocketConfig::unicast(config.destination)
            .with_interface(config.interface.clone())
            .with_ttl(config.ttl)
            .with_multicast_loop(config.multicast_loop);
        // OBS-22: a flow going on from an earlier session asks for the
        // source port it left from; its RTCP takes any.
        let open_to = |destination: std::net::SocketAddrV4,
                       source_port: u16|
         -> Result<TxSocket, StreamError> {
            let mut this = socket_config.clone();
            this.destination = destination;
            this.source_port = source_port;
            Ok(TxSocket::open(&this)?)
        };
        let port_of = |continues: Option<crate::Continuity>| continues.map_or(0, |c| c.source_port);

        // One socket per flow, in a fixed order: video media, video RTCP,
        // audio media, audio RTCP — each one present only if that essence
        // is. RTCP rides the same TX thread rather than growing a thread
        // and a socket layer of its own: it is one small datagram a second,
        // it wants the same interface and TTL, and the pacer's queue keeps
        // it in departure order with the media it describes. The audio
        // essence rides it for the same reasons, plus one more: sharing the
        // queue is what keeps the two essences' departures in one order.
        let mut sockets: Vec<TxSocket> = Vec::with_capacity(4);
        let mut flows = Flows::default();
        if config.send_video {
            flows.video = Some(FlowId(sockets.len() as u16));
            sockets.push(open_to(config.destination, port_of(config.continues))?);
            if let Some(port) = config.rtcp_port {
                flows.video_rtcp = Some(FlowId(sockets.len() as u16));
                sockets.push(open_to(
                    std::net::SocketAddrV4::new(*config.destination.ip(), port),
                    0,
                )?);
            }
        }
        if let Some(audio) = &config.audio {
            flows.audio = Some(FlowId(sockets.len() as u16));
            sockets.push(open_to(audio.destination, port_of(audio.continues))?);
            if let Some(port) = audio.rtcp_port {
                flows.audio_rtcp = Some(FlowId(sockets.len() as u16));
                sockets.push(open_to(
                    std::net::SocketAddrV4::new(*audio.destination.ip(), port),
                    0,
                )?);
            }
        }
        let local_addr = sockets
            .first()
            .map(TxSocket::local_addr)
            .ok_or(StreamError::NoEssences)?;
        let audio_local_addr = flows
            .audio
            .and_then(|flow| sockets.get(usize::from(flow.0)))
            .map(TxSocket::local_addr);

        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let mut tx_config = TxConfig::new(config.packet_queue_capacity);
        if let Some(ns) = config.burst_period_ns {
            tx_config = tx_config.with_burst_period_ns(ns);
        }
        // Sound beside a picture gets its own lane, so it can be built just
        // before it leaves without waiting behind a frame queued ahead.
        if config.send_video && config.audio.is_some() {
            tx_config = tx_config.with_jit_lane(JIT_LANE_PACKETS);
        }
        let audio_ahead = AudioAhead::new(
            tx_config.burst_period_ns,
            config.frame_period_ns().max(MIN_LOOKAHEAD_NS) as i64,
        );
        // The TX thread and the session thread each see the timebase with
        // its steps taken out, so a clock that locks or steps under a
        // running session moves neither the grid nor anything already
        // queued (N-15; see `crate::steady_clock`).
        let tx_clock: Arc<dyn TimeBase> = Arc::new(SteadyClock::new(Arc::clone(&timebase)));
        let tx = spawn_tx(sockets, pool, tx_clock, &tx_config)?;

        let frame_pool = FramePool::for_geometry(
            &config.format,
            config.width,
            config.height,
            config.frame_pool_frames,
        )?;
        let (frames_tx, frames_rx) = crate::queue::channel(config.frame_queue_capacity)?;

        let stats = Arc::new(SenderStats::default());
        // OBS-22: where each flow's sequence starts — where an earlier
        // session's left off, when this one goes on from it.
        let first_ext_seq = config.continues.map_or(0, |c| c.next_sequence);
        stats.set_next_sequence(first_ext_seq);
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();
        let cname = rtcp::cname_for(config.ssrc, *local_addr.ip());
        let send_path = tx.send_path();
        let tx_reservation = tx.thread_reservation();

        // Built here, where a failure is still something a caller can be
        // told about, and where its scratch buffer is allocated once for
        // the life of the session.
        let audio = match (&config.audio, flows.audio) {
            (Some(audio), Some(flow)) => Some(AudioEssence::new(
                audio.clone(),
                flow,
                flows.audio_rtcp,
                audio_source,
                rtcp::cname_for(audio.ssrc, *local_addr.ip()),
            )?),
            _ => None,
        };
        if let Some(audio) = &audio {
            stats.set_audio_next_sequence(audio.sequence_number);
        }

        // Decided before `config` moves into the core below.
        let media_clock_referenced =
            crate::sender_config::rtp_is_clock_time(&clock_at_start, config.rtp_from_clock);
        let schedule = Schedule::new(&config);
        let core = Core {
            frames: frames_rx,
            tx,
            timebase: SteadyClock::new(timebase),
            steps_seen: 0,
            stats: Arc::clone(&stats),
            cname,
            schedule,
            flows,
            audio,
            config,
            ext_seq: first_ext_seq,
            frame_index: 0,
            epoch: None,
            // A disciplined clock means the RTP timeline is the reference
            // clock's, not this session's — and so does a sender asked to
            // stamp from the clock regardless (OBS-10). Captured here,
            // from the caller's single reading, and never re-read.
            media_clock_referenced,
            next_report: None,
            offered: 0,
            rtp_packets: 0,
            rtp_octets: 0,
            last_depart: MediaTime(i64::MIN),
            audio_last_depart: MediaTime(i64::MIN),
            backpressure_ns: 0,
            lead_needed: LeadNeeded::default(),
            live: LivePhase::new(schedule.period_ns),
            live_start: LiveStart::default(),
            live_passed: 0,
            live_ahead_ns: 0,
            audio_ahead,
            next_audio_build: MediaTime(i64::MIN),
        };

        let thread_stop = Arc::clone(&stop);
        // The same startup rendezvous the RX and TX threads use, so
        // `thread_policy` is exact from the moment `spawn` returns rather
        // than eventually-correct.
        let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-sender-{}", id.0))
            .spawn(move || {
                let _ = policy_tx.send(reserve_realtime(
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
            SenderHandles {
                frames: frames_tx,
                pool: frame_pool,
                local_addr,
                audio_local_addr,
                send_path,
                tx_reservation,
            },
        ))
    }

    /// This session's identity within its engine.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The name from the configuration.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now.
    pub fn stats(&self) -> SenderStatsSnapshot {
        self.stats.snapshot()
    }

    /// The live counters, shareable with a monitoring thread. They outlive
    /// the session, so a final read after teardown still works.
    pub fn stats_handle(&self) -> Arc<SenderStats> {
        Arc::clone(&self.stats)
    }

    /// The real-time reservation actually in force on this session's
    /// thread, read back from the kernel rather than echoed from the
    /// request (ADR 0009/0011).
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// Whether the sender thread is still running.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop the session and wait for its thread, returning the final
    /// counters. The frame in flight is finished first — see the module
    /// docs on teardown.
    pub fn stop(mut self) -> SenderStatsSnapshot {
        self.stop_and_join();
        self.stats.snapshot()
    }

    /// Tell this session to stop, without waiting for it.
    ///
    /// The half of teardown that costs nothing. Dropping a session — or
    /// [`stop`](Self::stop) — raises this flag and then *waits*, and the
    /// waiting is the expensive part: the frame in flight is finished,
    /// [`Core::drain_transmit`] waits for the pacer to hand over
    /// everything it was given, and the TX thread is shut down. Around
    /// 35 ms, measured at P-04.
    ///
    /// Several senders torn down one at a time therefore cost the sum of
    /// those waits. Raising every flag first — which is all this does —
    /// lets them overlap, so N senders cost about what one costs. See
    /// [`Engine::shutdown`](crate::Engine::shutdown), which is the caller
    /// this exists for.
    ///
    /// Nothing else changes: a session told to stop this way still
    /// finishes the frame it was sending and still publishes its final
    /// counters, and the join still happens — later, on drop.
    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn stop_and_join(&mut self) {
        self.signal_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SenderSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// What the engine keeps on the caller's side of a sender session.
pub(crate) struct SenderHandles {
    pub(crate) frames: crate::queue::FrameSender,
    pub(crate) pool: FramePool,
    pub(crate) local_addr: std::net::SocketAddrV4,
    /// The audio flow's own socket, when there is one (OBS-22).
    pub(crate) audio_local_addr: Option<std::net::SocketAddrV4>,
    pub(crate) send_path: lunalux_net::SendPath,
    pub(crate) tx_reservation: Option<ThreadReservation>,
}

// =====================================================================
// Essences and flows
// =====================================================================

/// Which TX flow each essence's media and RTCP go out on.
///
/// Assigned in [`SenderSession::spawn`] from what is actually configured,
/// rather than fixed by convention, because an audio-only sender has no
/// video flow to number from. A video-only sender still comes out as
/// flow 0 media, flow 1 RTCP, exactly as M4-02 wired it.
#[derive(Debug, Clone, Copy, Default)]
struct Flows {
    video: Option<FlowId>,
    video_rtcp: Option<FlowId>,
    audio: Option<FlowId>,
    audio_rtcp: Option<FlowId>,
}

/// Everything the audio essence of one sender session owns.
///
/// The audio counterpart of the video path's `Packetizer` + `Schedule` +
/// report state, in one place because there is much less of it: a 2110-30
/// packet has no payload header, so "packetizing" is generating samples and
/// packing them, and the schedule is one multiplication.
struct AudioEssence {
    config: AudioConfig,
    flow: FlowId,
    rtcp_flow: Option<FlowId>,
    source: Box<dyn AudioSource>,
    /// Sample frames per packet, and therefore the RTP timestamp step.
    samples_per_packet: u32,
    payload_bytes: usize,
    /// Interleaved sample scratch, allocated once at session start and
    /// reused for every packet — the hot-path rule, applied to the one
    /// buffer this path needs that is not a pool buffer.
    scratch: Vec<i32>,
    /// The next packet's index on the audio grid.
    index: u64,
    sequence_number: u16,
    cname: String,
    next_report: Option<MediaTime>,
    rtp_packets: u32,
    rtp_octets: u32,
}

impl AudioEssence {
    fn new(
        config: AudioConfig,
        flow: FlowId,
        rtcp_flow: Option<FlowId>,
        source: Box<dyn AudioSource>,
        cname: String,
    ) -> Result<Self, StreamError> {
        let samples_per_packet = config
            .format
            .samples_per_ptime(config.ptime_ns)
            .map_err(|source| crate::error::ConfigError::UnsendableAudio { source })?;
        let payload_bytes = config.format.payload_bytes(samples_per_packet);
        let scratch = vec![0i32; samples_per_packet as usize * config.format.channels as usize];
        // Where in sequence space this essence starts is arbitrary and
        // must not be zero-by-default for every session on a host: a
        // receiver that sees two streams start at 0 within a second of
        // each other has no way to tell an SSRC collision from a restart.
        // Derived from the SSRC, which is itself derived from the
        // destination — unless this flow goes on from an earlier
        // session's (OBS-22).
        let sequence_number = match config.continues {
            Some(continues) => continues.next_sequence as u16,
            None => (config.ssrc >> 16) as u16,
        };
        Ok(Self {
            config,
            flow,
            rtcp_flow,
            source,
            samples_per_packet,
            payload_bytes,
            scratch,
            index: 0,
            sequence_number,
            cname,
            next_report: None,
            rtp_packets: 0,
            rtp_octets: 0,
        })
    }

    /// When packet `index` departs, relative to the session epoch.
    ///
    /// The **end** of the sample window it carries, not the start: packet
    /// `j` holds the samples of `[j·ptime, (j+1)·ptime)`, and a sender
    /// cannot put a sample on the wire before the instant that sample
    /// exists. So a 1 ms packet leaves one packet time after the audio it
    /// describes began — which is also why an audio flow's RTP timestamp
    /// is always a packet time behind the clock when it is read live.
    ///
    /// Computed from the sample count in 128-bit arithmetic rather than
    /// from `ptime_ns`, so a packet time that does not divide a nanosecond
    /// evenly still lands exactly where the sample clock says.
    fn depart_offset_ns(&self, index: u64) -> i64 {
        let samples = (index + 1) as u128 * u128::from(self.samples_per_packet);
        ((samples * 1_000_000_000) / u128::from(self.config.format.sample_rate.max(1))) as i64
    }

    /// The RTP timestamp of packet `index`: this essence's declared offset
    /// plus the sample frames before it. Wrapping is correct and expected.
    fn rtp_time(&self, index: u64) -> u32 {
        let ticks = index.wrapping_mul(u64::from(self.samples_per_packet));
        self.config.rtp_offset.wrapping_add(ticks as u32)
    }

    /// The media clock read at an arbitrary instant — what an RTCP Sender
    /// Report's RTP field needs.
    fn rtp_time_at(&self, epoch: MediaTime, now: MediaTime) -> u32 {
        let elapsed = now.0.saturating_sub(epoch.0).max(0) as u128;
        let ticks = (elapsed * u128::from(self.config.format.sample_rate)) / 1_000_000_000;
        self.config.rtp_offset.wrapping_add(ticks as u32)
    }

    /// The first sample frame packet `index` carries, counted from the
    /// epoch — the position an [`AudioSource`] is asked about.
    fn first_sample(&self, index: u64) -> u64 {
        index.wrapping_mul(u64::from(self.samples_per_packet))
    }
}

impl AudioEssence {
    /// Pack this packet's scratch samples into the datagram body.
    fn pack_into(&self, out: &mut [u8]) -> Result<usize, audio::AudioError> {
        audio::pack(&self.config.format, &self.scratch, out)
    }
}

impl std::fmt::Debug for AudioEssence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn AudioSource` is not Debug (a generator is not data).
        f.debug_struct("AudioEssence")
            .field("destination", &self.config.destination)
            .field("format", &self.config.format)
            .field("samples_per_packet", &self.samples_per_packet)
            .field("index", &self.index)
            .finish()
    }
}

// =====================================================================
// The media clock and the departure schedule
// =====================================================================

/// The exact rational arithmetic behind frame instants, RTP timestamps and
/// departure times. Nothing here accumulates: every value is a function of
/// the frame index.
#[derive(Debug, Clone, Copy)]
struct Schedule {
    /// Frame rate numerator and denominator (frames per second).
    num: u128,
    den: u128,
    /// Nanoseconds of the frame period this sender puts packets in.
    active_window_ns: u128,
    /// Bytes in one frame — the denominator of a packet's position.
    frame_bytes: u128,
    period_ns: u64,
    rtp_offset: u32,
}

impl Schedule {
    fn new(config: &SenderConfig) -> Self {
        Self {
            num: config.frame_rate.num.max(1) as u128,
            den: config.frame_rate.den.max(1) as u128,
            active_window_ns: config.active_window_ns() as u128,
            frame_bytes: config.frame_bytes().max(1) as u128,
            period_ns: config.frame_period_ns(),
            rtp_offset: config.rtp_offset,
        }
    }

    /// When frame `index` happens, relative to the session's epoch.
    fn frame_offset_ns(&self, index: u64) -> i64 {
        ((index as u128 * 1_000_000_000 * self.den) / self.num) as i64
    }

    /// The last frame index whose instant is at or before `elapsed_ns`
    /// after the epoch; zero before it.
    fn index_at(&self, elapsed_ns: i64) -> u64 {
        match elapsed_ns {
            ..=0 => 0,
            ns => ((ns as u128 * self.num) / (1_000_000_000 * self.den)) as u64,
        }
    }

    /// The RTP timestamp of frame `index`. Wrapping is correct and
    /// expected: an RTP timestamp is 32 bits and a stream outlives them.
    fn rtp_time(&self, index: u64) -> u32 {
        let ticks = (index as u128 * u128::from(VIDEO_RTP_CLOCK_HZ) * self.den) / self.num;
        self.rtp_offset.wrapping_add(ticks as u32)
    }

    /// When the packet carrying frame byte `offset` should depart, given
    /// the frame's own instant. The gapped model: position in the image
    /// maps linearly onto the active window.
    fn depart(&self, frame_at: MediaTime, offset: usize) -> MediaTime {
        let within = (self.active_window_ns * offset as u128) / self.frame_bytes;
        MediaTime(frame_at.0.saturating_add(within as i64))
    }

    /// The media clock, read at an arbitrary instant rather than on a
    /// frame boundary — what an RTCP Sender Report's RTP field needs.
    fn rtp_time_at(&self, epoch: MediaTime, now: MediaTime) -> u32 {
        let elapsed = now.0.saturating_sub(epoch.0).max(0) as u128;
        let ticks = (elapsed * u128::from(VIDEO_RTP_CLOCK_HZ)) / 1_000_000_000;
        self.rtp_offset.wrapping_add(ticks as u32)
    }
}

/// The RTP timestamp that a reference-clock instant maps to.
///
/// ST 2110-10's rule, and the arithmetic is the whole of it:
/// `rtp = floor(t x rate / 10^9) mod 2^32`, with `t` nanoseconds on the
/// reference clock's own timescale. Two devices locked to one grandmaster
/// compute the same number for the same instant without exchanging
/// anything, which is what "traceable" buys.
///
/// Euclidean division so that a negative instant — which a grandmaster on
/// an arbitrary timescale could in principle hand us — floors rather than
/// truncating toward zero, keeping the map monotonic across the origin.
pub(crate) fn rtp_offset_for_epoch(epoch: MediaTime, rate_hz: u32) -> u32 {
    let ticks = (epoch.0 as i128 * i128::from(rate_hz)).div_euclid(1_000_000_000);
    ticks.rem_euclid(1i128 << 32) as u32
}

// =====================================================================
// The session thread
// =====================================================================

/// Everything one sender thread owns.
struct Core {
    frames: FrameReceiver,
    tx: TxSender,
    timebase: SteadyClock,
    /// How many clock steps this session has re-anchored for.
    steps_seen: u64,
    stats: Arc<SenderStats>,
    config: SenderConfig,
    schedule: Schedule,
    flows: Flows,
    /// The audio essence, or `None` for a video-only sender.
    audio: Option<AudioEssence>,
    cname: String,
    /// The 32-bit extended sequence number M3-01 documented: its low half
    /// is the RTP sequence number, its high half the 2110-20 payload's
    /// extended sequence number. Incremented once per media packet and
    /// allowed to wrap, which is the only continuous thing it can do.
    ext_seq: u32,
    frame_index: u64,
    /// Fixed when the first frame is submitted; `None` before that.
    epoch: Option<MediaTime>,
    /// Whether this session's RTP timeline is anchored to the reference
    /// clock rather than to its own epoch — decided once, from the same
    /// clock reading the SDP was built from.
    ///
    /// True means `rtp(t) = t x rate` with `t` grandmaster time, which is
    /// exactly what this session's `a=mediaclk:direct=0` and
    /// `a=ts-refclk:ptp=` promise a receiver.
    media_clock_referenced: bool,
    next_report: Option<MediaTime>,
    /// Every packet this session has successfully handed to the TX
    /// thread, media and RTCP alike. Teardown waits for the TX counters
    /// to reach it — see [`Core::drain_transmit`].
    offered: u64,
    rtp_packets: u32,
    rtp_octets: u32,
    /// The departure of the last packet on the main queue, so its
    /// non-decreasing-order contract holds by construction. See
    /// [`Core::queue`].
    last_depart: MediaTime,
    /// The same for the just-in-time lane, which carries the sound of a
    /// sender with both essences (LAT-03). See [`Core::queue_audio`].
    audio_last_depart: MediaTime,
    /// Time spent waiting on a full queue or an empty pool since the
    /// current frame was taken (MV-22).
    backpressure_ns: u64,
    /// How long before its slot a frame must be taken to go out whole: a
    /// live take's moment (LAT-03).
    lead_needed: LeadNeeded,
    /// Where a live producer's frames land against the slots (LAT-03).
    live: LivePhase,
    /// A live take's first frames, watched to place its grid (LAT-03).
    live_start: LiveStart,
    /// Slots a live take let go by empty since its last frame (OBS-20).
    live_passed: u64,
    /// How long before its slot a live take takes the next frame, chosen
    /// once a pass from `lead_needed` and `live`.
    live_ahead_ns: i64,
    /// How long before its departure an audio packet is built (LAT-03).
    audio_ahead: AudioAhead,
    /// When the next audio packet is due to be built. `i64::MIN` until the
    /// first is.
    next_audio_build: MediaTime,
}

/// The sender thread body.
fn run(mut core: Core, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        // Sound first, every pass: each packet is due to be built a moment
        // before it leaves, on its own grid, whatever the picture is doing.
        // Every wait below ends in time for the next one (`Core::poll`).
        core.emit_audio_due();
        core.refresh_live();

        // An audio-only sender has no frames and no grid to wait on; the
        // audio schedule above is its whole schedule.
        if !core.config.send_video {
            core.publish_tx_stats();
            if !core.frames.is_connected() && core.audio.is_none() {
                break;
            }
            if !stop.load(Ordering::Acquire) {
                thread::sleep(core.poll(SUBMIT_POLL));
            }
            continue;
        }

        // Do not take a frame before it is nearly time to send it. Two
        // things fall out of waiting here rather than after: the media
        // clock, not the queue depth, is what governs the rate; and the
        // frame that goes out is the freshest one the producer has, since
        // a newer submission can still displace an older one in the queue
        // while this thread is waiting.
        if core.wait_for_slot(&stop) {
            core.publish_tx_stats();
            continue;
        }
        let timeout = core.poll(SUBMIT_POLL);
        let taken = match core.config.take {
            TakeMode::Queued => core
                .frames
                .recv_timeout_waited(timeout)
                .map(|taken| (taken, 0)),
            TakeMode::Live => core
                .frames
                .recv_latest_timeout_waited(core.live_wait(timeout)),
        };
        let Some((taken, superseded)) = taken else {
            // Nothing to send. If the producer has gone entirely, so have
            // we; otherwise keep the grid honest and wait.
            if !core.frames.is_connected() {
                break;
            }
            if core.config.take == TakeMode::Live {
                core.pass_live_slot();
            }
            core.publish_tx_stats();
            continue;
        };
        if superseded > 0 {
            core.stats.frames_superseded(superseded as u64);
        }
        let queueing = Queueing::of_parts(taken.waited, taken.behind);
        if core.config.take == TakeMode::Live {
            if core.epoch.is_none() {
                // Watched, not sent: it places the grid.
                core.start_live(taken.waited);
                core.stats.frames_superseded(1);
                continue;
            }
            core.note_arrival(taken.waited);
            core.count_live_passes();
        }
        core.send_frame(taken.frame.data, queueing);
        core.publish_tx_stats();
        // Policy: a frame that was in flight when the stop flag went up is
        // finished, not truncated, and counted as the lifecycle artifact
        // it is.
        if stop.load(Ordering::Acquire) {
            core.stats.frames_sent_at_teardown(1);
            break;
        }
    }

    // Whatever is left queued never becomes a frame on the wire.
    while let Some(_frame) = core.frames.try_recv() {
        core.stats.frames_dropped_at_teardown(1);
    }
    core.drain_transmit();

    // Stop the TX thread from here rather than letting the handle's drop
    // do it, so the counters this session publishes are the *final* ones:
    // a packet the pacer was still holding becomes `drops_shutdown`
    // during this call, and a mirror refreshed beforehand would never
    // show it.
    let Core { tx, stats, .. } = core;
    stats.set_pacer(tx.pacer_snapshot());
    stats.set_tx(tx.shutdown());
}

impl Core {
    /// How far ahead of the media clock this thread is willing to work.
    fn lookahead_ns(&self) -> i64 {
        self.schedule.period_ns.max(MIN_LOOKAHEAD_NS) as i64
    }

    /// How long before its slot the next frame is taken (LAT-03): one
    /// lookahead for a queued take, the lead this sender needs for a live
    /// one.
    fn take_ahead_ns(&self) -> i64 {
        match self.config.take {
            TakeMode::Queued => self.lookahead_ns(),
            TakeMode::Live => self.live_ahead_ns,
        }
    }

    /// Choose a live take's moment for this pass: as late as the next slot
    /// allows, unless that is where the producer's frames land
    /// ([`LivePhase`]).
    fn refresh_live(&mut self) {
        if self.config.take == TakeMode::Live {
            let needed = self.lead_needed.live_take_ns(self.schedule.period_ns, 0);
            self.live_ahead_ns = self.live.take_ahead_ns(needed);
        }
    }

    /// One of a live take's first frames, which had waited `waited`: once
    /// enough have landed, the grid goes [`LIVE_JITTER_ROOM`](crate::take::LIVE_JITTER_ROOM) and the
    /// startup lead after where they land ([`LiveStart`]).
    fn start_live(&mut self, waited: Duration) {
        let now = self.timebase.now().0;
        let landed = now - waited.as_nanos().min(i64::MAX as u128) as i64;
        let room = (STARTUP_LEAD + live_jitter_room()).as_nanos() as i64;
        if let Some(epoch) = self.live_start.observe(
            landed,
            now,
            self.schedule.period_ns,
            room,
            STARTUP_LEAD.as_nanos() as i64,
        ) {
            let epoch = MediaTime(epoch);
            self.anchor(epoch);
            self.epoch = Some(epoch);
        }
    }

    /// A live take took a frame that had waited `waited`: where it landed
    /// against the slots, for [`LivePhase`].
    fn note_arrival(&mut self, waited: Duration) {
        let Some(epoch) = self.epoch else {
            return;
        };
        let landed = self.timebase.now().0 - waited.as_nanos().min(i64::MAX as u128) as i64;
        let since = landed - epoch.0;
        let slot = self.schedule.index_at(since);
        self.live
            .observe(since - self.schedule.frame_offset_ns(slot));
    }

    /// The last moment a live take waits for the next slot's frame: the slot
    /// less the lead this sender needs, or a guard after the take's moment
    /// if that is sooner (LAT-03). `None` before the first frame, which
    /// defines the grid.
    fn live_deadline(&self) -> Option<i64> {
        let epoch = self.epoch?;
        // A guard past the take's moment, never past what the slot allows:
        // a later frame is past where the producer's frames land.
        let ahead = self
            .lead_needed
            .needed_ns(self.schedule.period_ns)
            .max(self.live_ahead_ns - LIVE_GUARD.as_nanos() as i64);
        Some(epoch.0 + self.schedule.frame_offset_ns(self.frame_index) - ahead)
    }

    /// `cap`, or less: a live take waits for a frame only until its slot's
    /// deadline ([`Self::live_deadline`]). A frame that comes later waits in
    /// the queue for the next slot's take, where a newer one can still
    /// pass it — rather than being committed to that slot now and leaving
    /// the stream a frame later for good.
    fn live_wait(&self, cap: Duration) -> Duration {
        match self.live_deadline() {
            Some(deadline) => {
                let left = deadline - self.timebase.now().0;
                cap.min(Duration::from_nanos(left.max(0) as u64))
            }
            None => cap,
        }
    }

    /// A live take found nothing by its slot's deadline: the slot goes by
    /// empty, counted as the producer's, and the next take is for the slot
    /// after it.
    fn pass_live_slot(&mut self) {
        if self
            .live_deadline()
            .is_some_and(|deadline| self.timebase.now().0 >= deadline)
        {
            self.live_passed += 1;
            self.frame_index += 1;
        }
    }

    /// The slots a live take let go by empty, counted now that a frame is
    /// going out after them (OBS-20) — as a queued take counts the slots it
    /// skips when the next frame arrives. Counted as they went by, a
    /// producer that had stopped was charged a skip a slot until teardown.
    fn count_live_passes(&mut self) {
        if self.live_passed > 0 {
            self.stats.slots_skipped(self.live_passed);
            self.live_passed = 0;
        }
    }

    /// `cap`, or less: long enough to wait for a frame or a slot, short
    /// enough to be back when the next audio packet is due to be built
    /// (LAT-03).
    fn poll(&self, cap: Duration) -> Duration {
        if self.audio.is_none() || self.epoch.is_none() {
            return cap;
        }
        let until = self
            .next_audio_build
            .0
            .saturating_sub(self.timebase.now().0);
        Duration::from_nanos(until.max(0) as u64).clamp(MIN_AUDIO_NAP, cap.max(MIN_AUDIO_NAP))
    }

    /// Sleep until the next frame's slot is within the lookahead, and
    /// report whether the caller should go round again rather than take a
    /// frame now.
    ///
    /// Before the first frame there is no grid to wait on, so this always
    /// says "go ahead": the first submission is what defines the epoch.
    /// Put this session's RTP timelines on the reference clock, if they
    /// are to be the clock's time (`media_clock_referenced`), at the epoch
    /// the first thing sent defines.
    ///
    /// ST 2110-10's media clock: the RTP timestamp *is* the reference
    /// clock's time in ticks, so the timeline has no session-relative
    /// component at all. Anchoring it here is what makes
    /// `a=mediaclk:direct=0` true — and what lets a receiver locked to the
    /// same grandmaster put our samples on its own timeline, which is the
    /// whole reason the converter would embed our audio.
    ///
    /// `epoch` is on this session's steady clock; the RTP timeline is the
    /// reference clock's own, so the steps the steady clock has absorbed
    /// are added back here.
    fn anchor(&mut self, epoch: MediaTime) {
        if !self.media_clock_referenced {
            return;
        }
        let epoch = MediaTime(epoch.0.saturating_add(self.timebase.correction_ns()));
        self.schedule.rtp_offset = rtp_offset_for_epoch(epoch, VIDEO_RTP_CLOCK_HZ);
        if let Some(audio) = &mut self.audio {
            audio.config.rtp_offset = rtp_offset_for_epoch(epoch, audio.config.format.sample_rate);
        }
    }

    /// Re-anchor after the clock stepped under this session.
    ///
    /// The grid needs nothing — it is on the steady clock, which ran
    /// straight through the step. A session whose RTP timestamps are the
    /// reference clock's time does: it re-derives them from the clock as
    /// it now reads, so a receiver on the same grandmaster sees the
    /// timeline it expects from the next packet on.
    fn follow_steps(&mut self) {
        let steps = self.timebase.steps();
        if steps == self.steps_seen {
            return;
        }
        self.steps_seen = steps;
        if let Some(epoch) = self.epoch {
            self.anchor(epoch);
        }
    }

    fn wait_for_slot(&mut self, stop: &AtomicBool) -> bool {
        let Some(epoch) = self.epoch else {
            return false;
        };
        let at = epoch.0 + self.schedule.frame_offset_ns(self.frame_index);
        let ahead = at - self.timebase.now().0 - self.take_ahead_ns();
        if ahead <= 0 {
            return false;
        }
        // Capped, so the stop flag is still noticed promptly at low frame
        // rates, and so the next audio packet is built on time.
        let nap = (ahead as u64).min(self.poll(SUBMIT_POLL).as_nanos() as u64);
        if !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_nanos(nap));
        }
        true
    }

    /// Packetize one frame onto the grid and hand it to the pacer.
    fn send_frame(&mut self, data: FrameBuf, queueing: Queueing) {
        let now = self.timebase.now();
        self.follow_steps();
        let epoch = match self.epoch {
            Some(epoch) => epoch,
            None => {
                // The first frame defines the grid, a little in the future
                // so that its own first packet is not already late — and for
                // a live take with room for the producer's wander too, since
                // the grid never slides (LAT-03).
                let lead = match self.config.take {
                    TakeMode::Queued => STARTUP_LEAD,
                    TakeMode::Live => STARTUP_LEAD + live_jitter_room(),
                };
                let epoch = MediaTime(now.0 + lead.as_nanos() as i64);
                self.anchor(epoch);
                self.epoch = Some(epoch);
                epoch
            }
        };

        // Which slot this frame belongs in. Normally the next one; after a
        // producer stall, the first slot still ahead of us — the grid does
        // not slide, so the media clock stays exact and a receiver sees
        // missing frames rather than a rate change.
        let mut index = self.frame_index;
        let mut at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        let after_slot = at.0 < now.0;
        if after_slot {
            let behind = (now.0 - at.0) as u128;
            let period = self.schedule.period_ns.max(1) as u128;
            let skip = (behind.div_ceil(period)) as u64;
            self.stats.slots_skipped(skip);
            index += skip;
            at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        }
        self.frame_index = index + 1;
        self.backpressure_ns = 0;
        let mut first_behind_ns = None;
        let mut last_depart = at;

        let rtp_time = self.schedule.rtp_time(index);
        self.maybe_report(epoch, at, now);

        let mut packetizer = match Packetizer::new(
            self.config.width,
            self.config.height,
            false,
            &data,
            self.config.payload_budget,
        ) {
            Ok(p) => p,
            Err(_) => {
                // Validated at configuration time, so this is a bug rather
                // than an input problem — counted, never a panic on a
                // session thread.
                self.stats.packetize_errors(1);
                return;
            }
        };

        let mut built_packets = 0usize;
        while !packetizer.is_done() {
            let offset = packetizer.bytes_emitted();
            let depart = self.schedule.depart(at, offset);
            // Sound keeps its own time while a frame is packetized (LAT-03):
            // a look at the clock every few dozen packets, never before the
            // frame's first.
            if built_packets > 0 && built_packets.is_multiple_of(AUDIO_CHECK_PACKETS) {
                self.audio_tick();
            }
            built_packets += 1;
            let Some(mut buf) = self.acquire_packet(true) else {
                self.stats.packets_dropped_no_buffer(1);
                return;
            };
            let ext_seq = self.ext_seq;
            let built = {
                let bytes = buf.fill_mut();
                let (head, tail) = bytes.split_at_mut(FIXED_HEADER_LEN);
                let budget = self.config.payload_budget.min(tail.len());
                // Payload straight into the datagram's body, so the
                // packetizer's output is never copied twice: at 259k
                // packets a second the second copy would be another
                // 300 MB/s for nothing.
                let built = match packetizer.next_into(ext_seq, &mut tail[..budget]) {
                    Ok(Some(built)) => built,
                    Ok(None) => break,
                    Err(_) => {
                        self.stats.packetize_errors(1);
                        return;
                    }
                };
                let header = RtpHeader {
                    marker: built.is_last,
                    payload_type: self.config.payload_type,
                    sequence_number: ext_seq as u16,
                    timestamp: rtp_time,
                    ssrc: self.config.ssrc,
                    csrc: [0; MAX_CSRC],
                    csrc_count: 0,
                    extension: None,
                    padding_len: None,
                };
                // An empty payload writes the header alone, which is
                // exactly what is wanted here — the payload is already in
                // place behind it.
                if rtp::build_into(head, &header, None, &[]).is_err() {
                    self.stats.packetize_errors(1);
                    return;
                }
                built
            };
            buf.set_len(FIXED_HEADER_LEN + built.len);

            self.ext_seq = self.ext_seq.wrapping_add(1);
            self.stats.set_next_sequence(self.ext_seq);
            let packet = TxPacket {
                data: buf,
                depart,
                flow: self.flows.video.unwrap_or(FlowId(0)),
            };
            let bytes = packet.data.len();
            if self.queue(packet, true) {
                self.stats.packets_queued(1);
                self.stats.payload_bytes(built.len as u64);
                self.rtp_packets = self.rtp_packets.wrapping_add(1);
                self.rtp_octets = self.rtp_octets.wrapping_add(built.len as u32);
                let _ = bytes;
                if first_behind_ns.is_none() {
                    let queued = self.timebase.now().0;
                    first_behind_ns = Some(queued - depart.0);
                    // What a live take needs in hand (LAT-03).
                    self.lead_needed.observe(queued - now.0);
                }
                last_depart = depart;
            } else {
                self.stats.packets_dropped_queue_full(1);
                return;
            }
        }
        self.stats.frames_sent(1);
        // MV-22: when this frame reached us against its slot, and whether
        // its packets were queued before they were due. Two clock reads a
        // frame beyond the one above.
        self.stats.handover_record(
            FrameHandOver {
                lead_ns: at.0 - now.0,
                after_slot,
                first_behind_ns: first_behind_ns.unwrap_or(i64::MIN),
                last_behind_ns: self.timebase.now().0 - last_depart.0,
                backpressure_ns: self.backpressure_ns,
                backlog: queueing.behind,
                queued_ns: queueing.waited_ns,
            },
            self.tx.late_threshold_ns(),
        );
    }

    /// The NTP field for a Sender Report taken at `now`.
    ///
    /// ADR 0014: a timebase with a wallclock puts a real date here, which
    /// is what lets a *third party* align our stream against someone
    /// else's; a timebase without one falls back to M4-02's honest
    /// behaviour — our own reference clock, in NTP's format, with the
    /// arbitrary epoch `ts-refclk:localmac` already declares. Both are
    /// enough to align our two essences with each other, which needs only
    /// that they agree (ADR 0014, consequences).
    ///
    /// Read beside a fresh media-clock reading by [`Core::report_instant`],
    /// never against a `now` taken earlier in the loop — see there. The
    /// exposure that remains is the other way round: a
    /// wallclock is NTP-disciplined and therefore steps, so a step landing
    /// between this essence's report and the other essence's shows up as a
    /// transient in measured A/V skew. That is the price ADR 0014 accepted
    /// for third-party alignability, and `crate::avsync` reports extremes
    /// beside the latest reading so a step reads as an outlier rather than
    /// as a silent bias.
    fn ntp_at(&self, now: MediaTime) -> u64 {
        match self.timebase.wallclock_ns() {
            Some(unix_ns) => rtcp::ntp_from_unix_ns(unix_ns),
            None => rtcp::ntp_from_media_time(now),
        }
    }

    /// One instant for a Sender Report: a media-clock reading and the
    /// reference-clock reading taken right beside it.
    ///
    /// A report's whole content is "*this* reading of our reference clock
    /// is *this* reading of our media clock", so the two must be read
    /// together. Until TEST-01 the media side was the `now` read at the top
    /// of the send loop and the reference side was read afresh here, after
    /// whatever the loop had done in between — 34 µs on an idle Mac, more
    /// on a loaded one, and different for each report. Every receiver
    /// pairing our essences by Sender Report carried that error, and a
    /// receiver pairing by `mediaclk` did not, which is how it was found.
    fn report_instant(&self) -> (u64, MediaTime) {
        let at = self.timebase.now();
        (self.ntp_at(at), at)
    }

    /// Emit a Sender Report if one is due, ahead of the frame it precedes.
    ///
    /// Queued with the frame's own departure time so the TX queue's
    /// non-decreasing-departure rule holds, and built into a pooled buffer
    /// like everything else — a control-plane packet is still a packet.
    fn maybe_report(&mut self, epoch: MediaTime, frame_at: MediaTime, now: MediaTime) {
        let Some(flow) = self.rtcp_flow() else {
            return;
        };
        // A report with zero packets and zero octets is a legal RTCP
        // packet and a useless one: RFC 3550's sender info describes what
        // has been sent, and nothing has. Hold the first report until the
        // first frame is on its way.
        if self.rtp_packets == 0 {
            self.next_report = Some(now);
            return;
        }
        let due = *self.next_report.get_or_insert(now);
        if now.0 < due.0 {
            return;
        }
        self.next_report = Some(MediaTime(
            due.0
                .saturating_add(self.config.rtcp_interval_ns.max(1) as i64)
                .max(now.0),
        ));

        // The pair is taken at one instant, which is the entire content of
        // the message: *this* reading of our reference clock is *this*
        // reading of our media clock.
        let (ntp_time, at) = self.report_instant();
        let report = SenderReport {
            ssrc: self.config.ssrc,
            ntp_time,
            rtp_time: self.schedule.rtp_time_at(epoch, at),
            packet_count: self.rtp_packets,
            octet_count: self.rtp_octets,
        };

        let Some(mut buf) = self.acquire_packet(false) else {
            self.stats.rtcp_dropped(1);
            return;
        };
        let len = {
            let bytes = buf.fill_mut();
            match rtcp::build_sender_report(bytes, &report, &self.cname) {
                Ok(len) => len,
                Err(_) => {
                    self.stats.rtcp_dropped(1);
                    return;
                }
            }
        };
        buf.set_len(len);
        let queued = self.queue(
            TxPacket {
                data: buf,
                depart: frame_at,
                flow,
            },
            false,
        );
        if queued {
            self.stats.rtcp_reports(1);
        } else {
            self.stats.rtcp_dropped(1);
        }
    }

    /// Which TX flow the video essence's RTCP goes out on, or `None` when
    /// it is switched off. Assigned in `spawn` — see [`Flows`].
    fn rtcp_flow(&self) -> Option<FlowId> {
        self.flows.video_rtcp
    }

    // -----------------------------------------------------------------
    // The audio essence
    // -----------------------------------------------------------------

    /// Build whatever audio is due, if any: one clock read when none is
    /// (LAT-03). For the places a frame is being packetized or a queue
    /// waited on, where the thread is not between passes of its loop.
    fn audio_tick(&mut self) {
        if self.audio.is_none() || self.timebase.now().0 < self.next_audio_build.0 {
            return;
        }
        self.emit_audio_due();
    }

    /// Build and queue every audio packet due to be built by now — each one
    /// [`AudioAhead`] before its departure (LAT-03).
    fn emit_audio_due(&mut self) {
        if self.audio.is_none() {
            return;
        }
        let now = self.timebase.now();
        self.follow_steps();
        // An audio-only sender has no first frame to define its epoch, so
        // the first pass with something to send defines it — a little in
        // the future, exactly as the first frame does, so the first packet
        // is not already late.
        let epoch = match self.epoch {
            Some(epoch) => epoch,
            None if !self.config.send_video => {
                let epoch = MediaTime(now.0 + STARTUP_LEAD.as_nanos() as i64);
                // Anchored exactly as a first frame anchors a sender with
                // video. Before OBS-10 this arm did not, so an audio-only
                // sender on a locked clock declared `mediaclk:direct=0`
                // over a session-relative timeline.
                self.anchor(epoch);
                *self.epoch.insert(epoch)
            }
            // With a video essence, the first frame defines the epoch and
            // audio starts from the same one. Until then there is nothing
            // for either essence to be relative to.
            None => return,
        };
        let ahead = self.audio_ahead.ahead_ns();
        let until = MediaTime(now.0.saturating_add(ahead));
        if let Some(next) = self.next_audio_depart(epoch) {
            if next.0 <= until.0 {
                // How late this thread came to the first packet due: what
                // the next ones are built earlier by.
                self.audio_ahead.observe(now.0 - (next.0 - ahead));
            }
        }
        self.emit_audio_until(epoch, until);
        self.maybe_audio_report(epoch, now);
        if let Some(next) = self.next_audio_depart(epoch) {
            self.next_audio_build = MediaTime(next.0.saturating_sub(self.audio_ahead.ahead_ns()));
        }
    }

    /// When the next audio packet departs.
    fn next_audio_depart(&self, epoch: MediaTime) -> Option<MediaTime> {
        let audio = self.audio.as_ref()?;
        Some(MediaTime(
            epoch.0.saturating_add(audio.depart_offset_ns(audio.index)),
        ))
    }

    /// Queue audio packets whose departure is at or before `until`.
    fn emit_audio_until(&mut self, epoch: MediaTime, until: MediaTime) {
        while self.audio.is_some() {
            let Some(audio) = self.audio.as_ref() else {
                return;
            };
            let depart = MediaTime(epoch.0.saturating_add(audio.depart_offset_ns(audio.index)));
            if depart.0 > until.0 {
                return;
            }
            if !self.send_audio_packet(depart) {
                return;
            }
        }
    }

    /// Build and queue one audio packet. Returns false if the session
    /// should stop trying (no buffer, or the queue would not take it).
    fn send_audio_packet(&mut self, depart: MediaTime) -> bool {
        // OBS-19: how long before it departs this packet's samples leave
        // their source — for a host's ring, time its level does not show.
        let built = self.timebase.now();
        self.stats
            .audio_lead(depart.0.saturating_sub(built.0).max(0) as u64);
        let Some(mut buf) = self.acquire_packet(false) else {
            self.stats.packets_dropped_no_buffer(1);
            return false;
        };
        let Some(audio) = self.audio.as_mut() else {
            return false;
        };

        // Samples first, into the scratch that was allocated with the
        // session. The generator is asked about an absolute position, so
        // it stays in step with the video essence however long this runs.
        let at = audio.first_sample(audio.index);
        audio.source.fill(at, &mut audio.scratch);

        let header = RtpHeader {
            // ST 2110-30 has no frame boundary, so there is nothing for the
            // marker bit to mean. RFC 3551 reserves it for the first packet
            // after a silence suppression gap, which this sender never
            // takes.
            marker: false,
            payload_type: audio.config.payload_type,
            sequence_number: audio.sequence_number,
            timestamp: audio.rtp_time(audio.index),
            ssrc: audio.config.ssrc,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let payload_bytes = audio.payload_bytes;
        let built = {
            let bytes = buf.fill_mut();
            if bytes.len() < FIXED_HEADER_LEN + payload_bytes {
                // Validated at configuration time, so this is a bug rather
                // than an input problem — counted, never a panic on a
                // session thread.
                self.stats.packetize_errors(1);
                return false;
            }
            let (head, tail) = bytes.split_at_mut(FIXED_HEADER_LEN);
            // Packed straight into the datagram's body, like the video
            // path's payload: no second copy.
            if audio.pack_into(&mut tail[..payload_bytes]).is_err() {
                self.stats.packetize_errors(1);
                return false;
            }
            if rtp::build_into(head, &header, None, &[]).is_err() {
                self.stats.packetize_errors(1);
                return false;
            }
            payload_bytes
        };
        buf.set_len(FIXED_HEADER_LEN + built);

        audio.index += 1;
        audio.sequence_number = audio.sequence_number.wrapping_add(1);
        self.stats.set_audio_next_sequence(audio.sequence_number);
        audio.rtp_packets = audio.rtp_packets.wrapping_add(1);
        audio.rtp_octets = audio.rtp_octets.wrapping_add(built as u32);
        let flow = audio.flow;

        if self.queue_audio(TxPacket {
            data: buf,
            depart,
            flow,
        }) {
            self.stats.packets_queued(1);
            self.stats.payload_bytes(built as u64);
            true
        } else {
            self.stats.packets_dropped_queue_full(1);
            false
        }
    }

    /// Emit a Sender Report for the audio essence if one is due.
    ///
    /// Its own report, its own SSRC, its own clock: RFC 3550's sender info
    /// describes one synchronisation source, and the pair of reports is
    /// precisely what lets a receiver put the two essences on one timeline
    /// (ADR 0010 decision 2, and M5-01b's input).
    fn maybe_audio_report(&mut self, epoch: MediaTime, now: MediaTime) {
        let Some(audio) = self.audio.as_ref() else {
            return;
        };
        let Some(flow) = audio.rtcp_flow else {
            return;
        };
        // A report with nothing sent is a legal RTCP packet and a useless
        // one — the same judgement the video path makes.
        if audio.rtp_packets == 0 {
            if let Some(audio) = self.audio.as_mut() {
                audio.next_report = Some(now);
            }
            return;
        }
        let due = audio.next_report.unwrap_or(now);
        if now.0 < due.0 {
            if let Some(audio) = self.audio.as_mut() {
                audio.next_report.get_or_insert(now);
            }
            return;
        }
        let interval = self.config.rtcp_interval_ns.max(1) as i64;
        let (ntp_time, at) = self.report_instant();
        let report = SenderReport {
            ssrc: audio.config.ssrc,
            ntp_time,
            rtp_time: audio.rtp_time_at(epoch, at),
            packet_count: audio.rtp_packets,
            octet_count: audio.rtp_octets,
        };
        if let Some(audio) = self.audio.as_mut() {
            audio.next_report = Some(MediaTime(due.0.saturating_add(interval).max(now.0)));
        }

        let Some(mut buf) = self.acquire_packet(false) else {
            self.stats.rtcp_dropped(1);
            return;
        };
        let cname = match self.audio.as_ref() {
            Some(audio) => audio.cname.clone(),
            None => return,
        };
        let len = {
            let bytes = buf.fill_mut();
            match rtcp::build_sender_report(bytes, &report, &cname) {
                Ok(len) => len,
                Err(_) => {
                    self.stats.rtcp_dropped(1);
                    return;
                }
            }
        };
        buf.set_len(len);
        // At the audio's last departure rather than at `now`: a Sender
        // Report is due *now*, and the queue's order is what decides when
        // it actually leaves. Queueing it beside the audio already
        // scheduled keeps it adjacent to the media it describes.
        let depart = self.audio_queue_last_depart().max(now);
        if self.queue_audio(TxPacket {
            data: buf,
            depart,
            flow,
        }) {
            self.stats.rtcp_reports(1);
        } else {
            self.stats.rtcp_dropped(1);
        }
    }

    /// Take a packet buffer, waiting out a briefly empty pool. A video
    /// packet's wait (`tick_audio`) still builds the sound that comes due
    /// meanwhile (LAT-03); a packet of the sound's own does not recurse.
    fn acquire_packet(&mut self, tick_audio: bool) -> Option<PoolBuf> {
        if let Some(buf) = self.tx.acquire() {
            return Some(buf);
        }
        let waited = std::time::Instant::now();
        let mut got = None;
        for _ in 0..BACKPRESSURE_BUDGET {
            if !self.tx.is_running() {
                break;
            }
            thread::sleep(BACKPRESSURE_WAIT);
            if tick_audio {
                self.audio_tick();
            }
            if let Some(buf) = self.tx.acquire() {
                got = Some(buf);
                break;
            }
        }
        self.backpressure_ns += waited.elapsed().as_nanos() as u64;
        got
    }

    /// Hand one packet to the pacer, waiting out a briefly full queue.
    ///
    /// This is where a sender is rate-limited, and deliberately so: the TX
    /// queue holds a bounded lookahead, the pacer drains it on the
    /// schedule the packets themselves carry, and so this loop runs at
    /// exactly the media rate without anything having to time it.
    ///
    /// A video packet's wait (`tick_audio`) still builds the sound that
    /// comes due meanwhile (LAT-03).
    fn queue(&mut self, packet: TxPacket, tick_audio: bool) -> bool {
        let mut packet = packet;
        // packet-model.md's departure contract: queue in non-decreasing
        // `depart` order, because the TX thread stops at the first packet
        // that is not yet due. A clamp here makes the contract structurally
        // true instead of an argument that has to keep being right — an
        // audio-only sender's report beside its packets, a skipped slot.
        // The cost when it ever binds is one packet leaving with the one
        // ahead of it rather than before it.
        if packet.depart.0 < self.last_depart.0 {
            packet.depart = self.last_depart;
        }
        self.last_depart = packet.depart;
        let mut waited = None;
        let mut sent = false;
        for _ in 0..BACKPRESSURE_BUDGET {
            match self.tx.try_send(packet) {
                Ok(()) => {
                    self.offered += 1;
                    sent = true;
                    break;
                }
                Err(returned) => {
                    if !self.tx.is_running() {
                        break;
                    }
                    packet = returned;
                    waited.get_or_insert_with(std::time::Instant::now);
                    thread::sleep(BACKPRESSURE_WAIT);
                    if tick_audio {
                        self.audio_tick();
                    }
                }
            }
        }
        if let Some(waited) = waited {
            self.backpressure_ns += waited.elapsed().as_nanos() as u64;
        }
        sent
    }

    /// Hand one packet of the sound essence to the pacer (LAT-03): on the
    /// just-in-time lane when there is one — a sender with a picture queued
    /// ahead — and on the one queue otherwise.
    ///
    /// The lane's own departures are clamped to be non-decreasing, for
    /// [`Self::queue`]'s reason. The lane never waits long: it holds
    /// [`JIT_LANE_PACKETS`] and sound is built moments before it leaves.
    fn queue_audio(&mut self, packet: TxPacket) -> bool {
        if !self.tx.has_jit_lane() {
            return self.queue(packet, false);
        }
        let mut packet = packet;
        if packet.depart.0 < self.audio_last_depart.0 {
            packet.depart = self.audio_last_depart;
        }
        self.audio_last_depart = packet.depart;
        for _ in 0..BACKPRESSURE_BUDGET {
            match self.tx.try_send_jit(packet) {
                Ok(()) => {
                    self.offered += 1;
                    return true;
                }
                Err(returned) => {
                    if !self.tx.is_running() {
                        return false;
                    }
                    packet = returned;
                    thread::sleep(BACKPRESSURE_WAIT);
                }
            }
        }
        false
    }

    /// The departure of the sound's last packet, on whichever queue it
    /// takes.
    fn audio_queue_last_depart(&self) -> MediaTime {
        match self.tx.has_jit_lane() {
            true => self.audio_last_depart,
            false => self.last_depart,
        }
    }

    /// How long the tail of this stream can legitimately take to leave.
    ///
    /// Two frame periods, plus slack. One because this thread works up to
    /// [`Core::lookahead_ns`] — one period — ahead of the media clock, so
    /// the last frame queued may not be due yet; a second because that
    /// frame's own packets are spread across its active window.
    fn drain_timeout(&self) -> Duration {
        Duration::from_nanos(self.schedule.period_ns.saturating_mul(2))
            .saturating_add(Duration::from_millis(100))
            .min(MAX_DRAIN_TIMEOUT)
    }

    /// Wait for packets already queued to actually depart, so a clean stop
    /// loses nothing. Bounded: a TX thread that has stopped draining must
    /// not hold teardown open.
    ///
    /// The condition is the TX counters *balancing*, not the queue
    /// emptying. M4-01's contract is explicit that they are different
    /// things: the pacer takes a packet off the queue as soon as it looks
    /// at it and holds it until its departure time, so `queued() == 0`
    /// can be true a whole frame period before the last datagram is on
    /// the wire — and shutting down in that window would abandon it.
    fn drain_transmit(&mut self) {
        let deadline = std::time::Instant::now() + self.drain_timeout();
        while self.tx.is_running() && self.tx.stats_snapshot().accepted() < self.offered {
            if std::time::Instant::now() >= deadline {
                break;
            }
            thread::sleep(BACKPRESSURE_WAIT);
        }
    }

    fn publish_tx_stats(&self) {
        self.stats.set_tx(self.tx.stats_snapshot());
        self.stats.set_pacer(self.tx.pacer_snapshot());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sender_config::{AudioConfig, SenderConfig};
    use lunalux_sdp::model::Rational;
    use st2110_core::format::{Colorimetry, VideoFormat};

    fn schedule(width: u32, height: u32, rate: Rational) -> Schedule {
        let config = SenderConfig::new(
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 5004),
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            width,
            height,
            rate,
        )
        .expect("sendable");
        Schedule::new(&config)
    }

    /// The media clock is the point of the whole module: exact, derived
    /// from the index rather than accumulated, and identical in both of
    /// its expressions.
    #[test]
    fn the_media_clock_is_exact_at_an_integer_rate() {
        let s = schedule(1920, 1080, Rational::new(60, 1));
        assert_eq!(s.rtp_time(0), 0);
        assert_eq!(s.rtp_time(1), 1500, "90000/60 ticks per frame");
        assert_eq!(s.rtp_time(60), 90_000, "one second, one 90 kHz second");
        assert_eq!(s.frame_offset_ns(60), 1_000_000_000);

        // An hour in, still exact: nothing accumulated a rounding error.
        assert_eq!(s.rtp_time(216_000), 90_000 * 3600);
        assert_eq!(s.frame_offset_ns(216_000), 3_600 * 1_000_000_000);
    }

    /// 60000/1001 is where an accumulating implementation goes wrong, so
    /// it is where the exactness is worth checking hardest.
    #[test]
    fn the_media_clock_is_exact_at_a_1001_rate() {
        let s = schedule(1920, 1080, Rational::new(60_000, 1001));
        // 90000 × 1001 / 60000 = 1501.5 ticks per frame, so consecutive
        // frames alternate 1501/1502 and every second frame is exact.
        assert_eq!(s.rtp_time(0), 0);
        assert_eq!(s.rtp_time(1), 1501);
        assert_eq!(s.rtp_time(2), 3003);
        assert_eq!(s.rtp_time(2 * 60_000), 90_000 * 2 * 1001);

        // And an hour of it lands where the rational says, to the tick.
        let hour_frames = 60_000u64 * 3600 / 1001;
        let expected = (hour_frames as u128 * 90_000 * 1001 / 60_000) as u32;
        assert_eq!(s.rtp_time(hour_frames), expected);
    }

    /// The RTP timestamp read at an arbitrary instant (what a Sender
    /// Report carries) has to agree with the one read on a frame boundary
    /// — otherwise `mediaclk:direct` is a claim about two different
    /// clocks.
    #[test]
    fn the_report_clock_and_the_frame_clock_are_the_same_clock() {
        let s = schedule(1920, 1080, Rational::new(60, 1));
        let epoch = MediaTime(1_000_000_000);
        for index in [0u64, 1, 59, 60, 601] {
            let at = MediaTime(epoch.0 + s.frame_offset_ns(index));
            let on_boundary = s.rtp_time(index);
            let read_live = s.rtp_time_at(epoch, at);
            assert!(
                on_boundary.wrapping_sub(read_live) <= 1
                    || read_live.wrapping_sub(on_boundary) <= 1,
                "frame {index}: boundary {on_boundary} vs live {read_live}"
            );
        }
    }

    /// The gapped model in one assertion: the first packet leaves at the
    /// frame's instant, the last one before the active window closes, and
    /// the rest are spread linearly by position in the image.
    #[test]
    fn departures_spread_across_the_active_window_and_stop() {
        let s = schedule(1920, 1080, Rational::new(60, 1));
        let at = MediaTime(1_000_000);
        let frame_bytes = s.frame_bytes as usize;

        assert_eq!(s.depart(at, 0), at, "the first packet leaves on time");
        let middle = s.depart(at, frame_bytes / 2);
        assert_eq!(middle.0 - at.0, (s.active_window_ns / 2) as i64);
        let last = s.depart(at, frame_bytes - 1200);
        assert!(
            last.0 - at.0 < s.active_window_ns as i64,
            "the last packet is inside the active window"
        );
        // And the active window really is shorter than the period: this
        // is a gapped sender, not a linear one.
        assert!(
            s.active_window_ns < s.period_ns as u128,
            "1080 of 1125 lines: {} vs {}",
            s.active_window_ns,
            s.period_ns
        );
    }

    /// A geometry with no standard blanking interval spreads across the
    /// whole period rather than inventing one.
    #[test]
    fn a_nonstandard_raster_spreads_across_the_whole_period() {
        let s = schedule(64, 4, Rational::new(60, 1));
        assert_eq!(s.active_window_ns, s.period_ns as u128);
    }

    // -----------------------------------------------------------------
    // The audio essence's own clock
    // -----------------------------------------------------------------

    fn essence(config: AudioConfig) -> AudioEssence {
        AudioEssence::new(
            config,
            FlowId(2),
            Some(FlowId(3)),
            Box::new(crate::Silence),
            "cname".to_string(),
        )
        .expect("a sendable audio essence")
    }

    fn default_essence() -> AudioEssence {
        essence(AudioConfig::new(std::net::SocketAddrV4::new(
            std::net::Ipv4Addr::LOCALHOST,
            5006,
        )))
    }

    /// The audio media clock, like the video one: exact, derived from the
    /// packet index rather than accumulated.
    #[test]
    fn the_audio_media_clock_is_exact() {
        let a = default_essence();
        assert_eq!(a.samples_per_packet, 48, "1 ms at 48 kHz");
        assert_eq!(a.rtp_time(0), 0);
        assert_eq!(a.rtp_time(1), 48);
        assert_eq!(a.rtp_time(1000), 48_000, "one second, one 48 kHz second");

        // An hour in, still exactly on the sample: nothing accumulated.
        let hour = 3_600_000u64;
        assert_eq!(a.rtp_time(hour), (hour * 48) as u32);
        assert_eq!(a.depart_offset_ns(hour - 1), 3_600 * 1_000_000_000);
    }

    /// A packet leaves at the *end* of the window it carries, because a
    /// sender cannot put a sample on the wire before that sample exists.
    #[test]
    fn an_audio_packet_departs_after_the_audio_it_carries() {
        let a = default_essence();
        assert_eq!(a.depart_offset_ns(0), 1_000_000, "the first ms, one ms in");
        assert_eq!(a.depart_offset_ns(1), 2_000_000);
        assert_eq!(a.first_sample(0), 0);
        assert_eq!(a.first_sample(3), 144);
    }

    /// The other standard packet time, and a format where the sample count
    /// per packet is not the round number it usually is.
    #[test]
    fn a_125us_packet_time_lands_on_whole_samples() {
        let a = essence(
            AudioConfig::new(std::net::SocketAddrV4::new(
                std::net::Ipv4Addr::LOCALHOST,
                5006,
            ))
            .with_ptime_ns(125_000),
        );
        assert_eq!(a.samples_per_packet, 6);
        assert_eq!(a.rtp_time(8), 48, "eight packets is one millisecond");
        assert_eq!(a.depart_offset_ns(7), 1_000_000);
    }

    /// The point of one epoch for two essences, asserted rather than
    /// asserted-in-prose: a video frame and the audio packet covering the
    /// same instant have RTP timestamps that map to the same media time.
    #[test]
    fn the_two_essences_are_two_readings_of_one_clock() {
        let video = schedule(1920, 1080, Rational::new(60, 1));
        let a = default_essence();
        // One second after the epoch.
        let second = 1_000_000_000i64;
        let video_frames = 60u64;
        let audio_packets = 1000u64;
        assert_eq!(video.frame_offset_ns(video_frames), second);
        assert_eq!(a.depart_offset_ns(audio_packets - 1), second);
        // And each essence's own timestamp is one second of its own clock.
        assert_eq!(video.rtp_time(video_frames), VIDEO_RTP_CLOCK_HZ);
        assert_eq!(a.rtp_time(audio_packets), 48_000);
    }

    /// The report clock and the packet clock have to be the same clock, or
    /// `a=mediaclk:direct` is a claim about two different ones.
    #[test]
    fn the_audio_report_clock_and_the_packet_clock_agree() {
        let a = default_essence();
        let epoch = MediaTime(5_000_000_000);
        for index in [0u64, 1, 999, 1000, 60_001] {
            let at = MediaTime(epoch.0 + a.depart_offset_ns(index));
            // Read live at the packet's departure, which is one packet
            // time after the samples it carries began.
            let live = a.rtp_time_at(epoch, at);
            let on_grid = a.rtp_time(index + 1);
            assert_eq!(
                live, on_grid,
                "packet {index}: live {live} vs grid {on_grid}"
            );
        }
    }

    /// Two essences of one sender must not share an SSRC: a Sender Report
    /// identifies which synchronisation source it describes, and two
    /// reports with one SSRC describe nothing.
    #[test]
    fn the_two_essences_have_different_identities() {
        let config = SenderConfig::new(
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 5004),
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            64,
            4,
            Rational::new(60, 1),
        )
        .expect("sendable")
        .with_default_audio();
        let audio = config.audio.as_ref().expect("configured");
        assert_ne!(config.ssrc, audio.ssrc);
        assert_ne!(config.payload_type, audio.payload_type);
        assert_ne!(config.destination.port(), audio.destination.port());
        assert_ne!(config.rtcp_port, audio.rtcp_port);
    }
}
