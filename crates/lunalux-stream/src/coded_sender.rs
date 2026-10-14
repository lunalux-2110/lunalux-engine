//! One compressed sender session: a thread that turns frames into a paced
//! ST 2110-22 flow.
//!
//! ```text
//!   producer ──submit──▶ FrameSender ─▶ sender thread ─▶ TxSender ─▶ wire
//!                        (bounded,          │             (lunalux-net:
//!                         newest-wins)      │              burst pacer)
//!                                           ├─ media clock      (RTP timestamps)
//!                                           ├─ Encoder          (the plugin)
//!                                           ├─ coded::UnitPacketizer
//!                                           ├─ rtp::build_into  (headers, marker)
//!                                           └─ CodedSenderStats
//! ```
//!
//! # Two producer entries, one session
//!
//! `acquire()` → fill → `submit()` is unchanged (app-family invariant 2),
//! but what a producer fills is now one of two shapes, chosen once when
//! the session is configured ([`crate::ProducerFrames`]):
//!
//! - **Packed** — a `FrameBuf` of ST 2110-20 wire bytes, which the session
//!   unpacks into planar samples before `encode_begin` because ruling 8
//!   says pgroups never cross the codec boundary. The pass is timed and
//!   reported on its own, never folded into encode time.
//! - **Planar** — three planes the producer wrote itself, handed to
//!   `encode_begin` as they are. **Nothing converts and nothing stages**:
//!   when the producer's chroma matches the codec's configuration (MV-02
//!   composes 4:4:4 against a 4:4:4 codec) the planes are `IOSurface`s and
//!   the plugin reads them on the GPU. The unpack counter stays at zero,
//!   which is how an operator can tell which path a run actually took.
//!
//! # What is different from a 2110-20 sender, and what is not
//!
//! **Not different:** the media clock, the grid, the gapped departure
//! model, newest-wins submission, the skip-a-slot policy when a producer
//! is late, finishing the in-flight frame at teardown. ADR 0026 decision 2
//! says "-21 shaping is unchanged in kind", and this module is what that
//! sentence means in code.
//!
//! **Different, and only this:** the number of packets in a frame is not a
//! constant. An uncompressed 1080p frame is always 4147 packets; a
//! compressed one is however many the picture cost this time. So the grid
//! is built per frame, from a count the encoder reports *before* any
//! packet goes out — which is exactly why the ABI's encode is two calls
//! (`encode_begin` → count, then `encode_take` per packet) rather than
//! one.
//!
//! # And one thing C-01 measured that the format has to survive
//!
//! A codec's packet may be **larger than the packet boundary anybody asked
//! for** — 1592 bytes against a 1200-byte request, on a test pattern. So
//! the count that matters for the grid is not the encoder's packet count
//! but the number of *datagrams* those packets become, which this session
//! works out by asking [`UnitPacketizer`] before it sends any of them.
//! `units_split` in the counters is that path being exercised.
//!
//! # A slot the frame can still meet whole (MV-25)
//!
//! An uncompressed sender's first packet can leave the moment a frame
//! arrives. This one's cannot: the frame is encoded first, and that takes
//! milliseconds (PyroWave 1080p on the-brain: ~2.3 ms mean at default
//! clocks, 10.8 ms worst). A producer that hands frames over just in time
//! — the wall, whose passes run on the display's clock rather than this
//! grid's, so their phase against the slots drifts — sometimes hands one
//! over with less lead than that, and the frame's first packets are queued
//! after they were due. LX-14's five minutes on the-brain: 683 of 17,926
//! frames.
//!
//! **The rule:** a frame whose lead to its slot is less than the lead this
//! session needs takes the next slot instead, whole and on time, and is
//! counted as `slots_deferred`. The lead it needs is the slowest recent
//! time from taking a frame to queueing its first packet ([`LeadNeeded`]:
//! any slower frame raises it at once; each faster one lowers it an eighth
//! of the way, so a spike is ~90 % forgotten in 17 frames), plus
//! [`LEAD_MARGIN`](crate::take::LEAD_MARGIN), and never more than half a frame period — a frame with
//! half a period in hand is never moved.
//!
//! **What it costs:** one frame period of latency on the frame that moved,
//! and one slot with nothing on the wire. The frames after it arrive a
//! period before their slots and wait in the queue, so the stream carries
//! that period until the producer's phase drifts back round; across the
//! drift, every frame's lead lies between the lead needed and one period
//! plus it, where before it lay between zero and one period. A producer
//! with frames queued ahead (a pattern) is never deferred. For a producer
//! slower than the grid, the empty slot is the one its drift would have
//! skipped anyway, a few milliseconds sooner; for a frame that came late
//! by jitter, it is a slot that would otherwise have carried that frame
//! partly late.
//!
//! The first frame is encoded before its grid is placed, so it needs no
//! estimate to be on time.
//!
//! # A live take (LAT-03)
//!
//! [`TakeMode::Live`](crate::TakeMode::Live) takes the newest frame
//! waiting at the slot less that same lead (and a little slack for the
//! wakeup), instead of the oldest one a frame period ahead, and counts the
//! frames it passed over as `frames_superseded`. Taken at that moment, a
//! frame always has the lead the rule asks for; one that arrives after it
//! is taken when it arrives, and the rule decides its slot as before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecFrame, CodecPlugin, Encoder};

use crate::planar_frame::{PlanarFrame, PlanarFramePool};
use crate::planar_stage::{PlanarStage, StageView};
use lunalux_net::{
    reserve_realtime, spawn_tx, BufferPool, FlowId, PoolBuf, ThreadReservation, TxConfig, TxPacket,
    TxSender, TxSocket, TxSocketConfig,
};
use lunalux_timebase::{ClockQuality, MediaTime, TimeBase};
use st2110_core::coded::{self, UnitPacketizer};
use st2110_core::rtp::{self, RtpHeader, FIXED_HEADER_LEN, MAX_CSRC};
use st2110_core::VIDEO_RTP_CLOCK_HZ;

use crate::coded_config::{CodedSenderConfig, ProducerFrames};
use crate::coded_stats::{CodedSenderStats, CodedSenderStatsSnapshot};
use crate::error::StreamError;
use crate::frame::{FrameBuf, FramePool};
use crate::handover::{FrameHandOver, Queueing};
use crate::queue::{FrameReceiver, FrameSender};
use crate::session::SessionId;
use crate::steady_clock::SteadyClock;
use crate::take::{live_jitter_room, LeadNeeded, LivePhase, LiveStart, LIVE_GUARD};
use crate::TakeMode;

/// How long the thread waits for a frame before looking at the clock and
/// the stop flag again. The same value the uncompressed sender uses, for
/// the same reason.
const SUBMIT_POLL: Duration = Duration::from_millis(2);

/// The least a coded live take's grid leaves between where the producer's
/// frames land and a whole period before their slot (OBS-20): room for the
/// wakeup and a frame landing a little early. See `Core::live_room_ns`.
const LIVE_GRID_SPARE: Duration = Duration::from_millis(2);

/// How long to back off when the TX queue is full or the packet pool is
/// empty. A sleep rather than a spin (ADR 0009 clause 2).
const BACKOFF: Duration = Duration::from_micros(200);

/// How many backoffs before a packet is given up on: ~50 ms, the
/// uncompressed sender's budget.
///
/// It was eight — 1.6 ms — and that was a bug with a symptom far from its
/// cause (MV-22, was MV-21). The session thread queues a frame up to one
/// period ahead of its slot, so it routinely waits for the pacer to send
/// the previous frame's packets before this one's fit; at 30 fps, or at 4K
/// where a frame outgrows the pool, that wait is longer than 1.6 ms. The
/// thread then gave up on the frame part-way through — the rest of it never
/// left, and the frame was never counted as sent. A 45-minute 4K run read
/// "210 frames sent" over 17,984 submitted. Waiting on the pacer is this
/// thread's rate limit, not a fault: only a pacer that has stopped draining
/// altogether should cost a packet.
const BACKOFF_BUDGET: usize = 250;

/// How far into the future the first frame's grid is placed, so its own
/// first packet is not already late. Counted from the end of that frame's
/// encode (MV-25), so the encode is not part of it.
const STARTUP_LEAD: Duration = Duration::from_millis(2);

const RESERVATION_PERIOD: Duration = Duration::from_micros(500);
/// More than the uncompressed sender's 100 µs: this thread also runs an
/// encoder, and C-01 measured that at 1.45–2.31 ms per 1080p frame. A
/// reservation is a floor on CPU share and declaring less than is used
/// takes capacity from every other real-time thread (ADR 0009 clause 2),
/// so it is declared at what an encoding sender actually costs.
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(400);

/// A running compressed sender session. Dropping it stops the session and
/// joins its thread.
#[derive(Debug)]
pub struct CodedSenderSession {
    id: SessionId,
    name: String,
    stats: Arc<CodedSenderStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
}

/// What [`CodedSenderSession::spawn`] hands back to the engine.
pub(crate) struct CodedSenderHandles {
    /// The producer's end, in whichever shape this session was configured
    /// for. Exactly one arm is ever built.
    pub(crate) frames: ProducerSide,
    pub(crate) local_addr: std::net::SocketAddrV4,
}

/// The producer's half of a session's frame handoff.
#[derive(Debug)]
pub(crate) enum ProducerSide {
    Packed {
        frames: FrameSender,
        pool: FramePool,
    },
    Planar {
        frames: FrameSender<PlanarFrame>,
        pool: PlanarFramePool,
    },
}

impl CodedSenderSession {
    /// Open the socket `config` describes and start a compressed sender
    /// on it, encoding with `plugin`.
    ///
    /// Everything a human can fix comes back here, synchronously, before
    /// any thread is spawned: a bad configuration, a socket that will not
    /// open, and — the one that is new — a codec that will not take this
    /// configuration, reported in the codec's own words.
    pub(crate) fn spawn(
        id: SessionId,
        config: CodedSenderConfig,
        plugin: &CodecPlugin,
        timebase: Arc<dyn TimeBase>,
        // The one reading of the clock the caller also builds this
        // sender's SDP from — the rule `SenderSession::spawn` states, for
        // the reason it states (OBS-FIX-03): the file and the grid must
        // not derive one fact from two readings.
        clock_at_start: &ClockQuality,
    ) -> Result<(Self, CodedSenderHandles), StreamError> {
        config.validate()?;
        let media_clock_referenced =
            crate::sender_config::rtp_is_clock_time(clock_at_start, config.rtp_from_clock);

        // The encoder first: a codec that refuses this geometry should be
        // heard before a socket is opened, not after.
        let encoder = plugin
            .encoder(config.codec_config())
            .map_err(|source| StreamError::Codec { source })?;

        // OBS-22: going on from an earlier session, it asks for the source
        // port that one left from.
        let socket = TxSocket::open(
            &TxSocketConfig::unicast(config.destination)
                .with_interface(config.interface.clone())
                .with_ttl(config.ttl)
                .with_multicast_loop(config.multicast_loop)
                .with_source_port(config.continues.map_or(0, |c| c.source_port)),
        )?;
        let local_addr = socket.local_addr();

        let (pool_buffers, queue_capacity) = packets_in_flight(&config);
        let pool = BufferPool::new(pool_buffers, config.packet_buffer_bytes)?;
        let mut tx_config = TxConfig::new(queue_capacity);
        if let Some(ns) = config.burst_period_ns {
            tx_config = tx_config.with_burst_period_ns(ns);
        }
        // Each thread sees the timebase with its steps taken out — the
        // uncompressed sender's arrangement (N-15, `crate::steady_clock`).
        let tx_clock: Arc<dyn TimeBase> = Arc::new(SteadyClock::new(Arc::clone(&timebase)));
        let tx = spawn_tx(vec![socket], pool, tx_clock, &tx_config)?;

        let stats = Arc::new(CodedSenderStats::default());
        let first_ext_seq = config.continues.map_or(0, |c| c.next_sequence);
        stats.set_next_sequence(first_ext_seq);
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();

        // The chroma the frames a producer submits are in, and whether the
        // codec was configured for it. Every allocation below turns on
        // these two, and both are asked of the config rather than assumed
        // — which is ruling 1 in the one place getting it wrong costs a
        // refused frame on every frame.
        let planar_chroma = config
            .frame_planar_chroma()
            .ok_or(StreamError::InvalidFramePool {
                reason: "4:2:0 frames: ADR 0026 decision 4 carries 4:4:4, never 4:2:0",
            })?;
        let matched = config.codec_takes_frame_chroma();

        // Allocated here, where a failure is a session that does not start,
        // rather than on the frame path where it would be a stream that
        // stops. Whether the planes got surfaces is recorded rather than
        // assumed — the system can refuse the allocation.
        let (intake, producer, planar_bytes) = match config.producer {
            ProducerFrames::Packed => {
                let pool = FramePool::for_geometry(
                    &config.format,
                    config.width,
                    config.height,
                    config.frame_pool_frames,
                )?;
                let (frames_tx, frames_rx) = crate::queue::channel(config.frame_queue_capacity)?;
                let stage = PlanarStage::new(config.width, config.height, planar_chroma, matched)?;
                let bytes = stage.total_bytes();
                stats.stage_is_surface(stage.is_surface());
                (
                    Intake::Packed {
                        frames: frames_rx,
                        stage,
                    },
                    ProducerSide::Packed {
                        frames: frames_tx,
                        pool,
                    },
                    bytes,
                )
            }
            ProducerFrames::Planar { .. } | ProducerFrames::GpuPlanar { .. } => {
                // LX-11: a GPU producer on Linux gets dma-bufs when the
                // codec takes GPU frames in this chroma — the only frames a
                // Linux compositor can write and a plugin can encode with
                // nothing staged. Refused dma-bufs fall back to host planes,
                // which `surface_path` then reports, as a refused IOSurface
                // does on a Mac.
                #[cfg(target_os = "linux")]
                let gpu = matches!(config.producer, ProducerFrames::GpuPlanar { .. })
                    && matched
                    && plugin.info().accepts_surface();
                #[cfg(not(target_os = "linux"))]
                let gpu = false;
                let pool = match gpu {
                    true => PlanarFramePool::gpu_resident(
                        config.width,
                        config.height,
                        planar_chroma,
                        config.frame_pool_frames,
                    )
                    .ok(),
                    false => None,
                };
                let pool = match pool {
                    Some(pool) => pool,
                    None => PlanarFramePool::new(
                        config.width,
                        config.height,
                        planar_chroma,
                        matched,
                        config.frame_pool_frames,
                    )?,
                };
                let (frames_tx, frames_rx) =
                    crate::queue::channel::<PlanarFrame>(config.frame_queue_capacity)?;
                let bytes = pool
                    .acquire()
                    .map(|frame| frame.total_bytes())
                    .unwrap_or_else(|| pool.geometry().total_bytes());
                stats.stage_is_surface(pool.is_surface());
                (
                    Intake::Planar { frames: frames_rx },
                    ProducerSide::Planar {
                        frames: frames_tx,
                        pool,
                    },
                    bytes,
                )
            }
        };

        let schedule = Schedule::new(&config);
        let core = Core {
            intake,
            tx,
            timebase: SteadyClock::new(timebase),
            steps_seen: 0,
            stats: Arc::clone(&stats),
            encoder,
            // Allocated here, where a failure is a session that does not
            // start, rather than on the frame path where it would be a
            // stream that stops.
            coded: vec![0u8; coded_scratch_bytes(planar_bytes)],
            units: Vec::with_capacity(4096),
            schedule,
            config,
            ext_seq: first_ext_seq,
            frame_index: 0,
            epoch: None,
            lead_needed: LeadNeeded::default(),
            live: LivePhase::new(schedule.period_ns),
            live_start: LiveStart::default(),
            live_passed: 0,
            live_ahead_ns: 0,
            media_clock_referenced,
        };

        let thread_stop = Arc::clone(&stop);
        let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-coded-sender-{}", id.0))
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
            CodedSenderHandles {
                frames: producer,
                local_addr,
            },
        ))
    }

    /// This session's identity within its engine.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, which is also its SDP session name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now.
    pub fn stats(&self) -> CodedSenderStatsSnapshot {
        self.stats.snapshot()
    }

    /// A handle on the counters that keeps working after the session is
    /// torn down.
    pub fn stats_handle(&self) -> Arc<CodedSenderStats> {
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
    pub fn stop(mut self) -> CodedSenderStatsSnapshot {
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

impl Drop for CodedSenderSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Bytes of scratch for one frame's whole coded output.
///
/// Sized for the worst codec this engine can be asked to carry, which is
/// the **null codec** — an identity codec whose "compressed" frame is the
/// frame plus a header per packet. So the ceiling is the uncompressed
/// frame with room to spare rather than anything a real codec would use;
/// a 1080p PyroWave frame at 4 bpp is about a fortieth of it. One
/// allocation per session, never grown (packet-model.md rule 1).
///
/// **The frame in question is the PLANAR one** (ruling 8), not the packed
/// one a producer submits. Those are different sizes — 1080p 4:2:2 is
/// 5,184,000 bytes packed and 8,294,400 planar, because 10-bit samples
/// cross the codec boundary in 16 bits (ruling 3) — and an identity codec
/// handed the planar frame emits the planar size. Sizing this from the
/// packed frame left the scratch a third short, which showed up as every
/// frame being refused with the counters reading zero rather than as
/// anything naming a buffer.
fn coded_scratch_bytes(planar_bytes: usize) -> usize {
    planar_bytes + planar_bytes / 4 + 64 * 1024
}

/// The exact rational arithmetic behind frame instants, RTP timestamps and
/// departure times. Nothing accumulates: every value is a function of the
/// frame index.
#[derive(Debug, Clone, Copy)]
struct Schedule {
    num: u128,
    den: u128,
    active_window_ns: u128,
    period_ns: u64,
    rtp_offset: u32,
}

impl Schedule {
    fn new(config: &CodedSenderConfig) -> Self {
        Self {
            num: config.frame_rate.num.max(1) as u128,
            den: config.frame_rate.den.max(1) as u128,
            active_window_ns: config.active_window_ns() as u128,
            period_ns: config.frame_period_ns(),
            rtp_offset: config.rtp_offset,
        }
    }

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

    fn rtp_time(&self, index: u64) -> u32 {
        let ticks = (index as u128 * u128::from(VIDEO_RTP_CLOCK_HZ) * self.den) / self.num;
        self.rtp_offset.wrapping_add(ticks as u32)
    }

    /// When packet `n` of `total` departs, given the frame's instant.
    ///
    /// The gapped model, with the one change a compressed essence forces:
    /// an uncompressed sender maps a packet's position *in the image* onto
    /// the active window, because bytes and rows are the same thing there.
    /// Coded bytes have no position in the image, so a compressed sender
    /// spreads its packets evenly across the same window — which is what
    /// makes `total` have to be known before the first one leaves.
    fn depart(&self, frame_at: MediaTime, n: usize, total: usize) -> MediaTime {
        let total = total.max(1) as u128;
        let within = (self.active_window_ns * n as u128) / total;
        MediaTime(frame_at.0.saturating_add(within as i64))
    }
}

/// Where this session's frames come from, and what it has to do to one
/// before the encoder sees it.
///
/// Fixed for the session's whole life: the two arms allocate different
/// pools and hand out different frames, so a session that could be either
/// would be two sessions wearing one name.
enum Intake {
    /// Packed wire bytes, unpacked into `stage` once per frame.
    ///
    /// **Ruling 8**: pgroups never cross the codec boundary, so every
    /// packed frame a producer submits is unpacked before `encode_begin`
    /// and the codec is handed planar samples. See
    /// [`crate::planar_stage`].
    Packed {
        frames: FrameReceiver,
        stage: PlanarStage,
    },
    /// Planar samples the producer wrote itself. There is no stage here
    /// because the frame *is* one — the producer filled it in place, and
    /// the encoder reads the same planes it wrote.
    Planar { frames: FrameReceiver<PlanarFrame> },
}

/// One frame, as it arrived.
enum Arrived {
    Packed(FrameBuf),
    Planar(PlanarFrame),
}

/// Everything one compressed sender thread owns.
struct Core {
    intake: Intake,
    tx: TxSender,
    timebase: SteadyClock,
    /// How many clock steps this session has re-anchored for.
    steps_seen: u64,
    stats: Arc<CodedSenderStats>,
    config: CodedSenderConfig,
    schedule: Schedule,
    encoder: Encoder,
    /// One frame's whole coded output, allocated once.
    coded: Vec<u8>,
    /// `(offset, len)` of each coded unit within `coded`, allocated once.
    units: Vec<(usize, usize)>,
    ext_seq: u32,
    frame_index: u64,
    epoch: Option<MediaTime>,
    /// How much lead a frame needs to go out whole in its slot (MV-25).
    lead_needed: LeadNeeded,
    /// Where a live producer's frames land against the slots (LAT-03).
    live: LivePhase,
    /// A live take's first frames, watched to place its grid (LAT-03).
    live_start: LiveStart,
    /// Slots a live take let go by empty since its last frame (OBS-20).
    live_passed: u64,
    /// How long before its slot a live take takes the next frame, chosen
    /// once a pass.
    live_ahead_ns: i64,
    /// Whether the RTP timeline is the reference clock's time in ticks
    /// rather than this session's (OBS-10) — the uncompressed sender's
    /// field of the same name, decided the same way.
    media_clock_referenced: bool,
}

/// The sender thread body.
fn run(mut core: Core, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        core.refresh_live();
        if core.wait_for_slot(&stop) {
            continue;
        }
        let timeout = match core.config.take {
            TakeMode::Queued => SUBMIT_POLL,
            TakeMode::Live => core.live_wait(SUBMIT_POLL),
        };
        match core.intake.recv(timeout, core.config.take) {
            Waited::Frame(frame, queueing, superseded) => {
                if superseded > 0 {
                    core.stats.frames_superseded(superseded as u64);
                }
                if core.config.take == TakeMode::Live {
                    if core.epoch.is_none() {
                        // Watched, not sent: it places the grid.
                        core.start_live(queueing.waited_ns);
                        core.stats.frames_superseded(1);
                        continue;
                    }
                    core.note_arrival(queueing.waited_ns);
                    core.count_live_passes();
                }
                core.send_frame(frame, queueing)
            }
            Waited::Nothing => {
                if core.config.take == TakeMode::Live {
                    core.pass_live_slot();
                }
                // Idle, and the pacer is still sending what the last frame
                // queued: refresh the mirror here too, or a producer that
                // stops leaves its counters a frame behind until teardown.
                core.stats.set_tx(core.tx.stats_snapshot());
                continue;
            }
            Waited::Disconnected => break,
        }
        // Policy: a frame in flight when the stop flag went up is
        // finished, not truncated, and counted as the lifecycle artifact
        // it is (frame-model.md).
        if stop.load(Ordering::Acquire) {
            core.stats.frames_sent_at_teardown(1);
            break;
        }
    }

    core.stats
        .frames_dropped_at_teardown(core.intake.discard_queued());
    core.drain_transmit();
    // Stopped from here so the mirrored counters are the final ones — the
    // uncompressed sender's rule, for its reason: a packet the pacer was
    // still holding becomes `drops_shutdown` during this call.
    let Core { tx, stats, .. } = core;
    stats.set_tx(tx.shutdown());
}

/// What one wait on the frame queue produced.
enum Waited {
    /// A frame, how it waited in the queue (LAT-02), and how many older
    /// frames a live take passed over for it (LAT-03).
    Frame(Arrived, Queueing, usize),
    /// The poll timed out with the producer still attached.
    Nothing,
    /// The producer is gone and nothing more will arrive.
    Disconnected,
}

/// One wait on a frame queue, for whichever take this session makes: the
/// oldest frame for a queued take, the newest for a live one (LAT-03).
fn take_from<T>(
    frames: &FrameReceiver<T>,
    timeout: Duration,
    take: TakeMode,
) -> Option<(crate::queue::Taken<T>, usize)> {
    match take {
        TakeMode::Queued => frames.recv_timeout_waited(timeout).map(|taken| (taken, 0)),
        TakeMode::Live => frames.recv_latest_timeout_waited(timeout),
    }
}

impl Intake {
    fn recv(&mut self, timeout: Duration, take: TakeMode) -> Waited {
        match self {
            Intake::Packed { frames, .. } => match take_from(frames, timeout, take) {
                Some((taken, superseded)) => Waited::Frame(
                    Arrived::Packed(taken.frame.data),
                    Queueing::of_parts(taken.waited, taken.behind),
                    superseded,
                ),
                None if !frames.is_connected() => Waited::Disconnected,
                None => Waited::Nothing,
            },
            Intake::Planar { frames } => match take_from(frames, timeout, take) {
                Some((taken, superseded)) => Waited::Frame(
                    Arrived::Planar(taken.frame),
                    Queueing::of_parts(taken.waited, taken.behind),
                    superseded,
                ),
                None if !frames.is_connected() => Waited::Disconnected,
                None => Waited::Nothing,
            },
        }
    }

    /// Throw away whatever is still queued at teardown, and say how much.
    fn discard_queued(&mut self) -> u64 {
        let mut dropped = 0;
        match self {
            Intake::Packed { frames, .. } => {
                while frames.try_recv().is_some() {
                    dropped += 1;
                }
            }
            Intake::Planar { frames } => {
                while frames.try_recv().is_some() {
                    dropped += 1;
                }
            }
        }
        dropped
    }
}

impl Core {
    fn lookahead_ns(&self) -> i64 {
        self.schedule.period_ns.max(1_000_000) as i64
    }

    /// What makes the description's `a=mediaclk:direct=0` true when it
    /// says so: the RTP timestamp is the reference clock's time in ticks,
    /// with nothing session-relative in it — exactly as the uncompressed
    /// sender anchors (OBS-10). `epoch` is on the steady clock, so the
    /// steps it absorbed are added back; called again after each step.
    fn anchor(&mut self, epoch: MediaTime) {
        if self.media_clock_referenced {
            let epoch = MediaTime(epoch.0.saturating_add(self.timebase.correction_ns()));
            self.schedule.rtp_offset =
                crate::sender::rtp_offset_for_epoch(epoch, VIDEO_RTP_CLOCK_HZ);
        }
    }

    /// How long before its slot the next frame is taken (LAT-03): one
    /// lookahead for a queued take; for a live one, the lead MV-25's rule
    /// asks of it, so it is never deferred for being taken late.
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
            // Before a frame has measured its encode, the most MV-25 would
            // ever ask: half a period.
            let unknown = (self.schedule.period_ns / 2) as i64;
            let needed = self
                .lead_needed
                .live_take_ns(self.schedule.period_ns, unknown);
            self.live_ahead_ns = self.live.take_ahead_ns(needed);
        }
    }

    /// How far ahead of its slot a live take's grid puts the producer's
    /// frames: half a period (the most lead MV-25 asks) and the room — but
    /// never within [`LIVE_GRID_SPARE`] of a whole period (OBS-20). Past
    /// that the frames land at the previous slot's deadline instead: a
    /// 12 ms room did that, and cost 303 slots in a 41 s run.
    fn live_room_ns(&self) -> i64 {
        let period = self.schedule.period_ns as i64;
        (period / 2 + live_jitter_room().as_nanos() as i64)
            .min(period - LIVE_GRID_SPARE.as_nanos() as i64)
    }

    /// One of a live take's first frames, which had waited `waited_ns`:
    /// once enough have landed, the grid goes half a period and
    /// [`LIVE_JITTER_ROOM`](crate::take::LIVE_JITTER_ROOM) after where they land — room for any lead
    /// MV-25's rule asks ([`LiveStart`]).
    fn start_live(&mut self, waited_ns: u64) {
        let now = self.timebase.now().0;
        let landed = now - waited_ns.min(i64::MAX as u64) as i64;
        let room = self.live_room_ns();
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

    /// A live take took a frame that had waited `waited_ns`: where it
    /// landed against the slots, for [`LivePhase`].
    fn note_arrival(&mut self, waited_ns: u64) {
        let Some(epoch) = self.epoch else {
            return;
        };
        let landed = self.timebase.now().0 - waited_ns.min(i64::MAX as u64) as i64;
        let since = landed - epoch.0;
        let slot = self.schedule.index_at(since);
        self.live
            .observe(since - self.schedule.frame_offset_ns(slot));
    }

    /// The last moment a live take waits for the next slot's frame: the slot
    /// less the lead MV-25's rule asks, or a guard after the take's moment
    /// if that is sooner (LAT-03). `None` before the first frame.
    fn live_deadline(&self) -> Option<i64> {
        let epoch = self.epoch?;
        let ahead = self
            .lead_needed
            .needed_ns(self.schedule.period_ns)
            .max(self.live_ahead_ns - LIVE_GUARD.as_nanos() as i64);
        Some(epoch.0 + self.schedule.frame_offset_ns(self.frame_index) - ahead)
    }

    /// `cap`, or less: a live take waits for a frame only until its slot's
    /// deadline. A later frame waits in the queue for the next slot's take,
    /// where a newer one can still pass it, instead of being deferred into
    /// that slot now — which would leave the stream a frame later for good.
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
    /// empty, counted as the producer's.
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
    /// going out after them (OBS-20), as the uncompressed sender counts
    /// them: never for a producer that has stopped.
    fn count_live_passes(&mut self) {
        if self.live_passed > 0 {
            self.stats.slots_skipped(self.live_passed);
            self.live_passed = 0;
        }
    }

    /// Sleep until the next frame's slot is within the take's reach.
    fn wait_for_slot(&mut self, stop: &AtomicBool) -> bool {
        let Some(epoch) = self.epoch else {
            return false;
        };
        let at = epoch.0 + self.schedule.frame_offset_ns(self.frame_index);
        let ahead = at - self.timebase.now().0 - self.take_ahead_ns();
        if ahead <= 0 {
            return false;
        }
        let nap = (ahead as u64).min(SUBMIT_POLL.as_nanos() as u64);
        if !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_nanos(nap));
        }
        true
    }

    /// Encode one frame, packetize it onto the grid, hand it to the pacer.
    fn send_frame(&mut self, arrived: Arrived, queueing: Queueing) {
        let now = self.timebase.now();
        let steps = self.timebase.steps();
        // MV-25: the first frame is encoded before its grid is placed, so
        // the startup lead is counted from a frame that is ready to leave.
        // Every later frame is encoded after its slot is chosen, because
        // choosing it is what needs the lead.
        let first = self.epoch.is_none();
        if first && !self.encode(&arrived) {
            self.stats.frame_dropped_encode();
            return;
        }
        let epoch = match self.epoch {
            Some(epoch) => {
                if steps != self.steps_seen {
                    self.anchor(epoch);
                }
                epoch
            }
            None => {
                let mut epoch = self.timebase.now().0 + STARTUP_LEAD.as_nanos() as i64;
                // A live take's grid leaves room for the lead later frames
                // will need — MV-25 never asks more than half a period — and
                // for the producer's wander, since the grid never slides
                // (LAT-03).
                if self.config.take == TakeMode::Live {
                    let room = self.live_room_ns();
                    epoch = epoch.max(now.0 + room);
                }
                let epoch = MediaTime(epoch);
                self.anchor(epoch);
                *self.epoch.insert(epoch)
            }
        };
        self.steps_seen = steps;

        // Which slot this frame belongs in: normally the next, and after a
        // producer stall the first one still ahead of us. The grid does
        // not slide — a receiver sees missing frames, which is true,
        // rather than a rate change, which is not.
        let mut index = self.frame_index;
        let mut at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        let after_slot = at.0 < now.0;
        if after_slot {
            let behind = (now.0 - at.0) as u128;
            let period = self.schedule.period_ns.max(1) as u128;
            let skip = behind.div_ceil(period) as u64;
            self.stats.slots_skipped(skip);
            index += skip;
            at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        }
        // MV-25: a slot this frame cannot meet whole is left empty, and the
        // frame goes out in the next one, on time. See the module docs.
        if !first && at.0 - now.0 < self.lead_needed.needed_ns(self.schedule.period_ns) {
            self.stats.slot_deferred();
            index += 1;
            at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        }
        self.frame_index = index + 1;
        let rtp_time = self.schedule.rtp_time(index);
        let mut waited_ns = 0u64;
        let mut first_behind_ns = None;
        let mut last_depart = at;

        if !first && !self.encode(&arrived) {
            self.stats.frame_dropped_encode();
            return;
        }

        // The number the ST 2110-21 grid is built from, known before a
        // single packet leaves — ADR 0026 decision 2. It is the count of
        // *datagrams*, not of coded units, because a unit bigger than the
        // payload budget becomes more than one (C-01's 1592 bytes).
        let per_packet = self.config.payload_budget - coded::HEADER_LEN;
        let total_packets: usize = self
            .units
            .iter()
            .map(|(_, len)| len.div_ceil(per_packet))
            .sum();
        if total_packets == 0 {
            self.stats.frame_dropped_encode();
            return;
        }

        let mut packet_index = 0usize;
        let unit_count = self.units.len();
        for unit_ordinal in 0..unit_count {
            let (offset, len) = self.units[unit_ordinal];
            let last_unit = unit_ordinal + 1 == unit_count;
            let fragments = len.div_ceil(per_packet);
            self.stats.coded_unit(len, fragments);

            // The borrow has to end before `queue` takes `&mut self`, so
            // each fragment is built into a pooled buffer inside this
            // scope and queued outside it.
            let mut packetizer = match UnitPacketizer::new(
                unit_ordinal as u16,
                &self.coded[offset..offset + len],
                self.config.payload_budget,
            ) {
                Ok(p) => p,
                Err(_) => {
                    self.stats.packetize_error();
                    return;
                }
            };

            while !packetizer.is_done() {
                // `self.tx` and `self.coded` are disjoint fields, so the
                // packetizer's borrow of the latter can stand while the
                // former is used. Free functions rather than methods for
                // exactly that reason: `&mut self` here would borrow the
                // buffer the packetizer is reading.
                let Some(mut buf) = acquire_packet(&self.tx, &mut waited_ns) else {
                    self.stats.packet_dropped_no_buffer();
                    return;
                };
                let ext_seq = self.ext_seq;
                let built = {
                    let bytes = buf.fill_mut();
                    let (head, tail) = bytes.split_at_mut(FIXED_HEADER_LEN);
                    let budget = self.config.payload_budget.min(tail.len());
                    // Payload straight into the datagram's body, so the
                    // coded bytes are copied once out of the encoder and
                    // never again.
                    // The whole counter, one `>> 16` shorter than it used
                    // to be: the packetizer splits it into the payload
                    // header's high half itself (T-02's rider), the same
                    // way the raw sender hands `ext_seq` straight over.
                    let built = match packetizer.next_into(ext_seq, last_unit, &mut tail[..budget])
                    {
                        Ok(Some(built)) => built,
                        Ok(None) => break,
                        Err(_) => {
                            self.stats.packetize_error();
                            return;
                        }
                    };
                    let header = RtpHeader {
                        // The frame's last packet carries the marker, the
                        // same statement its payload's F flag makes.
                        marker: last_unit && packetizer.is_done(),
                        payload_type: self.config.payload_type,
                        sequence_number: ext_seq as u16,
                        timestamp: rtp_time,
                        ssrc: self.config.ssrc,
                        csrc: [0; MAX_CSRC],
                        csrc_count: 0,
                        extension: None,
                        padding_len: None,
                    };
                    if rtp::build_into(head, &header, None, &[]).is_err() {
                        self.stats.packetize_error();
                        return;
                    }
                    built
                };
                buf.set_len(FIXED_HEADER_LEN + built.len);

                self.ext_seq = self.ext_seq.wrapping_add(1);
                self.stats.set_next_sequence(self.ext_seq);
                let depart = self.schedule.depart(at, packet_index, total_packets);
                packet_index += 1;
                let coded_len = built.coded_len;
                if queue(
                    &mut self.tx,
                    TxPacket {
                        data: buf,
                        depart,
                        flow: FlowId(0),
                    },
                    &mut waited_ns,
                ) {
                    self.stats.packet_queued(coded_len);
                    if first_behind_ns.is_none() {
                        let queued = self.timebase.now().0;
                        first_behind_ns = Some(queued - depart.0);
                        self.lead_needed.observe(queued - now.0);
                    }
                    last_depart = depart;
                } else {
                    self.stats.packet_dropped_queue_full();
                    return;
                }
            }
        }
        self.stats.frame_sent();
        // MV-22: the raw sender's hand-over record — lead is taken from
        // before the encode, because the encode is this thread's own
        // share of the lead.
        self.stats.handover_record(
            FrameHandOver {
                lead_ns: at.0 - now.0,
                after_slot,
                first_behind_ns: first_behind_ns.unwrap_or(i64::MIN),
                last_behind_ns: self.timebase.now().0 - last_depart.0,
                backpressure_ns: waited_ns,
                backlog: queueing.behind,
                queued_ns: queueing.waited_ns,
            },
            self.tx.late_threshold_ns(),
        );
        // Once a frame: a dozen relaxed loads and stores against a frame
        // that just cost milliseconds to encode.
        self.stats.set_tx(self.tx.stats_snapshot());
        self.stats.set_pacer(self.tx.pacer_snapshot());
    }

    /// Run the encoder over one frame, filling `coded` and `units`.
    ///
    /// Returns false when the frame could not be encoded, which the caller
    /// counts. Never panics and never allocates: a coded unit that will
    /// not fit the scratch is a counted refusal, because the scratch is a
    /// ceiling this engine chose and a codec exceeding it is something an
    /// operator has to hear about rather than something to grow into.
    fn encode(&mut self, arrived: &Arrived) -> bool {
        // Read out of `self.config` before anything is borrowed mutably;
        // all four are `Copy`.
        //
        // **`chroma` and `depth` here are the FRAME's, not the codec's**
        // (ruling 1): what a codec was configured to produce says nothing
        // about what the samples handed over are. Since ruling 8 those
        // samples are planar either way; what differs between the two
        // producer entries is only who wrote them and in what structure.
        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.frame_chroma(),
            self.config.frame_depth(),
        );

        // **Ruling 8's pass, on the one path that needs it.** A packed
        // producer submits pgroups, because that is `FrameBuf`'s internal
        // currency on the -20 path this engine grew from, and a codec is
        // handed planar samples because pixel packing is -20 wire framing
        // and never the codec's problem. The conversion happens here,
        // once, and is timed on its own — an operator comparing codecs
        // must not be charged the engine's pixel format against the
        // codec's work.
        //
        // A **planar** producer skips all of it: it wrote these planes
        // itself, so there is nothing to convert and the unpack counter
        // stays at zero for the run. That zero is not cosmetic — it is how
        // a panel proves which path a run took, and MV-02's acceptance
        // asserts it rather than assuming it.
        if let Arrived::Packed(data) = arrived {
            let Intake::Packed { stage, .. } = &mut self.intake else {
                return false;
            };
            let began_unpack = Instant::now();
            if !stage.unpack_from(data) {
                return false;
            }
            self.stats
                .unpacked(began_unpack.elapsed().as_nanos() as u64);
        }

        let began = Instant::now();
        let count = {
            // Split borrows: the view borrows whichever planes this frame
            // has, `begin` borrows the encoder, and they are different
            // fields (or, for a planar frame, not a field at all).
            let Self {
                intake, encoder, ..
            } = self;
            // ADR 0025 at the plugin boundary, in its addendum's shape: on
            // Darwin these planes are three IOSurfaces, so the codec takes
            // the frame with no upload of its own — C-04 measured 1.77 ms
            // against 3.25 for exactly that difference. On Linux a GPU
            // producer's planes are three dma-bufs (LX-11) the plugin
            // imports the same way. Otherwise they are three host planes
            // and the same samples.
            let view: StageView<'_> = match (arrived, intake) {
                (Arrived::Packed(_), Intake::Packed { stage, .. }) => stage.read_view(),
                (Arrived::Planar(frame), _) => frame.stage().read_view(),
                // A packed frame on a planar session, or the reverse. The
                // queue's type makes this unconstructible; refusing by
                // name rather than panicking is the house style for a
                // state the types already rule out.
                _ => return false,
            };
            let frame = CodecFrame {
                width,
                height,
                chroma,
                depth,
                storage: view.storage(),
            };
            match encoder.begin(&frame) {
                Ok(count) => count,
                Err(_) => return false,
            }
        };
        self.stats.encoded(began.elapsed().as_nanos() as u64);

        self.units.clear();
        let mut end = 0usize;
        for i in 0..count {
            if end >= self.coded.len() {
                return false;
            }
            let len = match self.encoder.take(i, &mut self.coded[end..]) {
                Ok(len) => len,
                // Includes the "buffer too small" case: the remaining
                // scratch could not hold this packet. Counted as a frame
                // the encoder refused rather than silently short.
                Err(_) => return false,
            };
            if len == 0 {
                continue;
            }
            self.units.push((end, len));
            end += len;
        }
        !self.units.is_empty()
    }

    /// Wait for the packets already queued to reach the wire.
    fn drain_transmit(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline && self.tx.queued() > 0 {
            thread::sleep(BACKOFF);
        }
    }
}

/// The packet pool and TX queue a sender needs: what it was configured
/// with, or room for two frames at its bit rate if that is more.
///
/// Two because the session thread takes a frame up to one period before
/// its slot, while the previous frame's packets are still leaving (MV-22).
/// A pool smaller than that makes the thread wait on the pacer for every
/// frame; a pool smaller than *one* frame — 2,048 buffers against a 4K
/// frame's ~3,000 packets at 4 bpp — means a frame can never be queued
/// ahead of its slot at all. A codec left to its own rate
/// (`bpp_x1000 == 0`) is sized at the working 4 bpp. A quarter over, for a
/// frame that comes in above its target.
fn packets_in_flight(config: &CodedSenderConfig) -> (usize, usize) {
    let bpp_x1000 = match config.bpp_x1000 {
        0 => 4000,
        n => n,
    } as u64;
    let frame_bytes = u64::from(config.width) * u64::from(config.height) * bpp_x1000 / 8 / 1000;
    let per_packet = config
        .payload_budget
        .saturating_sub(coded::HEADER_LEN)
        .max(1) as u64;
    let two_frames = (frame_bytes.div_ceil(per_packet) * 2 * 5 / 4) as usize;
    (
        config.packet_pool_buffers.max(two_frames),
        config.packet_queue_capacity.max(two_frames),
    )
}

/// Take a packet buffer, backing off a few times before giving up.
///
/// A free function rather than a method so that it borrows only the TX
/// sender: the caller is mid-packetization with an immutable borrow of the
/// session's coded scratch alive, and `&mut self` would collide with it.
fn acquire_packet(tx: &TxSender, waited_ns: &mut u64) -> Option<PoolBuf> {
    if let Some(buf) = tx.acquire() {
        return Some(buf);
    }
    let waited = Instant::now();
    let mut got = None;
    for _ in 0..BACKOFF_BUDGET {
        if !tx.is_running() {
            break;
        }
        thread::sleep(BACKOFF);
        if let Some(buf) = tx.acquire() {
            got = Some(buf);
            break;
        }
    }
    *waited_ns += waited.elapsed().as_nanos() as u64;
    got
}

/// Hand one packet to the pacer, backing off a few times before giving up.
/// A free function for the reason [`acquire_packet`] is.
fn queue(tx: &mut TxSender, packet: TxPacket, waited_ns: &mut u64) -> bool {
    let mut packet = packet;
    let mut waited = None;
    let mut sent = false;
    for _ in 0..BACKOFF_BUDGET {
        match tx.try_send(packet) {
            Ok(()) => {
                sent = true;
                break;
            }
            Err(returned) => {
                if !tx.is_running() {
                    break;
                }
                packet = returned;
                waited.get_or_insert_with(Instant::now);
                thread::sleep(BACKOFF);
            }
        }
    }
    if let Some(waited) = waited {
        *waited_ns += waited.elapsed().as_nanos() as u64;
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD_NS: u64 = 16_666_667;
    const MARGIN_NS: i64 = crate::take::LEAD_MARGIN.as_nanos() as i64;

    #[test]
    fn nothing_is_needed_before_the_first_frame() {
        assert_eq!(LeadNeeded::default().needed_ns(PERIOD_NS), 0);
    }

    #[test]
    fn a_slow_frame_raises_the_need_at_once_and_fast_ones_lower_it_slowly() {
        let mut lead = LeadNeeded::default();
        lead.observe(2_300_000);
        assert_eq!(lead.needed_ns(PERIOD_NS), 2_300_000 + MARGIN_NS);
        lead.observe(6_000_000);
        assert_eq!(lead.needed_ns(PERIOD_NS), 6_000_000 + MARGIN_NS);
        lead.observe(2_000_000);
        assert_eq!(lead.needed_ns(PERIOD_NS), 5_500_000 + MARGIN_NS);
        // ~90 % of the spike gone in 17 frames, never below the frames seen.
        for _ in 0..16 {
            lead.observe(2_000_000);
        }
        let needed = lead.needed_ns(PERIOD_NS) - MARGIN_NS;
        assert!((2_000_000..2_450_000).contains(&needed), "{needed}");
    }

    #[test]
    fn a_frame_with_half_a_period_in_hand_is_never_moved() {
        let mut lead = LeadNeeded::default();
        lead.observe(40_000_000);
        assert_eq!(lead.needed_ns(PERIOD_NS), PERIOD_NS as i64 / 2);
    }
}
