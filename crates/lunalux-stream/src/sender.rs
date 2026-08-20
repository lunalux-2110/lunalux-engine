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
use lunalux_timebase::{MediaTime, TimeBase};
use st2110_core::rtp::{self, RtpHeader, FIXED_HEADER_LEN, MAX_CSRC};
use st2110_core::scanline::Packetizer;
use st2110_core::VIDEO_RTP_CLOCK_HZ;

use crate::error::StreamError;
use crate::frame::{FrameBuf, FramePool};
use crate::queue::FrameReceiver;
use crate::rtcp::{self, SenderReport};
use crate::sender_config::SenderConfig;
use crate::sender_stats::{SenderStats, SenderStatsSnapshot};
use crate::session::SessionId;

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
        timebase: Arc<dyn TimeBase>,
    ) -> Result<(Self, SenderHandles), StreamError> {
        config.validate()?;

        let mut socket_config = TxSocketConfig::unicast(config.destination)
            .with_interface(config.interface.clone())
            .with_ttl(config.ttl)
            .with_multicast_loop(config.multicast_loop);
        socket_config.destination = config.destination;
        let media = TxSocket::open(&socket_config)?;
        let local_addr = media.local_addr();

        // RTCP rides the same TX thread as flow 1 rather than growing a
        // thread and a socket layer of its own: it is one small datagram a
        // second, it wants the same interface and TTL, and the pacer's
        // queue keeps it in departure order with the media it describes.
        let mut sockets = vec![media];
        if let Some(port) = config.rtcp_port {
            let mut rtcp_config = socket_config.clone();
            rtcp_config.destination = std::net::SocketAddrV4::new(*config.destination.ip(), port);
            sockets.push(TxSocket::open(&rtcp_config)?);
        }

        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let mut tx_config = TxConfig::new(config.packet_queue_capacity);
        if let Some(ns) = config.burst_period_ns {
            tx_config = tx_config.with_burst_period_ns(ns);
        }
        let tx = spawn_tx(sockets, pool, Arc::clone(&timebase), &tx_config)?;

        let frame_pool = FramePool::for_geometry(
            &config.format,
            config.width,
            config.height,
            config.frame_pool_frames,
        )?;
        let (frames_tx, frames_rx) = crate::queue::channel(config.frame_queue_capacity)?;

        let stats = Arc::new(SenderStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();
        let cname = rtcp::cname_for(config.ssrc, *local_addr.ip());
        let send_path = tx.send_path();
        let tx_reservation = tx.thread_reservation();

        let core = Core {
            frames: frames_rx,
            tx,
            timebase,
            stats: Arc::clone(&stats),
            cname,
            schedule: Schedule::new(&config),
            config,
            ext_seq: 0,
            frame_index: 0,
            epoch: None,
            next_report: None,
            offered: 0,
            rtp_packets: 0,
            rtp_octets: 0,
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

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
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
    pub(crate) send_path: lunalux_net::SendPath,
    pub(crate) tx_reservation: Option<ThreadReservation>,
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

// =====================================================================
// The session thread
// =====================================================================

/// Everything one sender thread owns.
struct Core {
    frames: FrameReceiver,
    tx: TxSender,
    timebase: Arc<dyn TimeBase>,
    stats: Arc<SenderStats>,
    config: SenderConfig,
    schedule: Schedule,
    cname: String,
    /// The 32-bit extended sequence number M3-01 documented: its low half
    /// is the RTP sequence number, its high half the 2110-20 payload's
    /// extended sequence number. Incremented once per media packet and
    /// allowed to wrap, which is the only continuous thing it can do.
    ext_seq: u32,
    frame_index: u64,
    /// Fixed when the first frame is submitted; `None` before that.
    epoch: Option<MediaTime>,
    next_report: Option<MediaTime>,
    /// Every packet this session has successfully handed to the TX
    /// thread, media and RTCP alike. Teardown waits for the TX counters
    /// to reach it — see [`Core::drain_transmit`].
    offered: u64,
    rtp_packets: u32,
    rtp_octets: u32,
}

/// The sender thread body.
fn run(mut core: Core, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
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
        let Some(frame) = core.frames.recv_timeout(SUBMIT_POLL) else {
            // Nothing to send. If the producer has gone entirely, so have
            // we; otherwise keep the grid honest and wait.
            if !core.frames.is_connected() {
                break;
            }
            core.publish_tx_stats();
            continue;
        };
        core.send_frame(frame.data);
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

    /// Sleep until the next frame's slot is within the lookahead, and
    /// report whether the caller should go round again rather than take a
    /// frame now.
    ///
    /// Before the first frame there is no grid to wait on, so this always
    /// says "go ahead": the first submission is what defines the epoch.
    fn wait_for_slot(&mut self, stop: &AtomicBool) -> bool {
        let Some(epoch) = self.epoch else {
            return false;
        };
        let at = epoch.0 + self.schedule.frame_offset_ns(self.frame_index);
        let ahead = at - self.timebase.now().0 - self.lookahead_ns();
        if ahead <= 0 {
            return false;
        }
        // Capped, so the stop flag is still noticed promptly at low frame
        // rates.
        let nap = (ahead as u64).min(SUBMIT_POLL.as_nanos() as u64);
        if !stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_nanos(nap));
        }
        true
    }

    /// Packetize one frame onto the grid and hand it to the pacer.
    fn send_frame(&mut self, data: FrameBuf) {
        let now = self.timebase.now();
        let epoch = *self.epoch.get_or_insert_with(|| {
            // The first frame defines the grid, a little in the future so
            // that its own first packet is not already late.
            MediaTime(now.0 + STARTUP_LEAD.as_nanos() as i64)
        });

        // Which slot this frame belongs in. Normally the next one; after a
        // producer stall, the first slot still ahead of us — the grid does
        // not slide, so the media clock stays exact and a receiver sees
        // missing frames rather than a rate change.
        let mut index = self.frame_index;
        let mut at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        if at.0 < now.0 {
            let behind = (now.0 - at.0) as u128;
            let period = self.schedule.period_ns.max(1) as u128;
            let skip = (behind.div_ceil(period)) as u64;
            self.stats.slots_skipped(skip);
            index += skip;
            at = MediaTime(epoch.0 + self.schedule.frame_offset_ns(index));
        }
        self.frame_index = index + 1;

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

        while !packetizer.is_done() {
            let offset = packetizer.bytes_emitted();
            let Some(mut buf) = self.acquire_packet() else {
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
                let built = match packetizer.next_into((ext_seq >> 16) as u16, &mut tail[..budget])
                {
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
            let packet = TxPacket {
                data: buf,
                depart: self.schedule.depart(at, offset),
                flow: FlowId(0),
            };
            let bytes = packet.data.len();
            if self.queue(packet) {
                self.stats.packets_queued(1);
                self.stats.payload_bytes(built.len as u64);
                self.rtp_packets = self.rtp_packets.wrapping_add(1);
                self.rtp_octets = self.rtp_octets.wrapping_add(built.len as u32);
                let _ = bytes;
            } else {
                self.stats.packets_dropped_queue_full(1);
                return;
            }
        }
        self.stats.frames_sent(1);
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

        let report = SenderReport {
            ssrc: self.config.ssrc,
            // The pair is taken at one instant, which is the entire
            // content of the message: *this* reading of our reference
            // clock is *this* reading of our media clock.
            ntp_time: rtcp::ntp_from_media_time(now),
            rtp_time: self.schedule.rtp_time_at(epoch, now),
            packet_count: self.rtp_packets,
            octet_count: self.rtp_octets,
        };

        let Some(mut buf) = self.acquire_packet() else {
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
        let queued = self.queue(TxPacket {
            data: buf,
            depart: frame_at,
            flow,
        });
        if queued {
            self.stats.rtcp_reports(1);
        } else {
            self.stats.rtcp_dropped(1);
        }
    }

    /// Which TX flow RTCP goes out on, or `None` when it is switched off.
    /// Flow 1 is the second socket handed to `spawn_tx` — see `spawn`.
    fn rtcp_flow(&self) -> Option<FlowId> {
        self.config.rtcp_port.map(|_| FlowId(1))
    }

    /// Take a packet buffer, waiting out a briefly empty pool.
    fn acquire_packet(&mut self) -> Option<PoolBuf> {
        for _ in 0..BACKPRESSURE_BUDGET {
            if let Some(buf) = self.tx.acquire() {
                return Some(buf);
            }
            if !self.tx.is_running() {
                return None;
            }
            thread::sleep(BACKPRESSURE_WAIT);
        }
        None
    }

    /// Hand one packet to the pacer, waiting out a briefly full queue.
    ///
    /// This is where a sender is rate-limited, and deliberately so: the TX
    /// queue holds a bounded lookahead, the pacer drains it on the
    /// schedule the packets themselves carry, and so this loop runs at
    /// exactly the media rate without anything having to time it.
    fn queue(&mut self, packet: TxPacket) -> bool {
        let mut packet = packet;
        for _ in 0..BACKPRESSURE_BUDGET {
            match self.tx.try_send(packet) {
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
    use crate::sender_config::SenderConfig;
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
}
