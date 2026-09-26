//! One audio receiver session: a thread that turns ST 2110-30 packets into
//! delivered audio.
//!
//! ```text
//!   PacketSource ─▶ session thread ─▶ FrameSender<AudioFrame> ─▶ consumer
//!                        │
//!                        ├─ st2110_core::rtp            (parse)
//!                        ├─ st2110_core::audio          (format, loss)
//!                        ├─ FramePool                   (small pooled buffers)
//!                        └─ AudioSessionStats           (counters)
//! ```
//!
//! The mirror of [`crate::session`], and it owns its resources the same
//! way: one thread, one buffer pool, one delivery queue, no shared mutable
//! state with any other session. Nothing here allocates after startup.
//!
//! # Why there is no assembler
//!
//! [`crate::session`] spends most of its length on reassembly, because a
//! video frame is thousands of packets and the interesting question is
//! which of them are here. A 2110-30 packet is self-contained: it is a
//! millisecond of audio, complete or absent, with no header to be short and
//! no marker to be lost. So this thread's whole job is copy, count and
//! hand over — and the *only* place a missing packet can be noticed is the
//! sequence number, which is why `st2110_core::audio::PacketTracker` does
//! the work that `FrameAssembler` does on the other side.
//!
//! One consequence is worth stating because it is a policy and not an
//! oversight: **a missing packet leaves a gap in `rtp_time`, not a
//! millisecond of silence.** Nothing here invents audio to cover a hole.
//! The consumer is told (its `AudioFrame`s stop being contiguous, and
//! `index` jumps) and the counters say how much; concealment is a decision
//! for whoever is going to play it.
//!
//! # The join, and why it is the same policy as video
//!
//! A session that starts mid-stream has no way to know what it missed, and
//! the group join, the tap and the thread do not go live on one instant
//! (M4-15). On the video side that shows up as a partial first frame; here
//! it shows up as nothing at all, because the first packet a session sees
//! is a perfectly good packet whatever came before it. What *can* still
//! happen is loss in the first few packets while the tap settles, so the
//! same lifecycle rule applies: loss detected within the first
//! [`MAX_JOINING_PACKETS`] is `packets_lost_at_join`, not `packets_lost`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lunalux_net::{reserve_receive_thread, FlowId, RxPacket, ThreadReservation};
use lunalux_timebase::{MediaTime, TimeBase};
use st2110_core::audio::{PacketOutcome, PacketTracker};
use st2110_core::rtp;

use crate::audio_config::AudioReceiverConfig;
use crate::audio_frame::AudioFrame;
use crate::audio_stats::{AudioSessionStats, AudioSessionStatsSnapshot};
use crate::error::StreamError;
use crate::frame::FramePool;
use crate::queue::{self, FrameReceiver, FrameSender};
use crate::session::SessionId;
use crate::source::PacketSource;

/// Packets processed before the loop comes up for air to publish counters
/// and check for shutdown. At 1 ms packets this is a third of a second of
/// audio, which would be a long time to wait — but the loop also comes up
/// for air whenever the source runs dry, which on a live 2110-30 flow is
/// roughly every packet. The burst exists for replay, where thousands are
/// waiting at once.
const DRAIN_BURST: usize = 256;

/// How long the thread sleeps when its source has nothing.
///
/// Shorter than one packet time on purpose: an audio flow delivers a packet
/// every millisecond, and a sleep of that order would put a whole packet
/// time of avoidable latency between arrival and delivery. 200 µs is the
/// same figure the video session uses and costs the same nothing.
const IDLE_SLEEP: Duration = Duration::from_micros(200);

/// Packets a session will absorb into the joining state before ordinary
/// health accounting takes over.
///
/// The audio twin of `session::MAX_JOINING_FRAMES`, converted into the unit
/// this session counts in. 64 packets is 64 ms at the standard packet time
/// — comfortably longer than the 3–5 ms M4-15 measured our own setup at,
/// comfortably shorter than the ~48 ms a real IGMP join took, and clearly
/// finite so ongoing real loss can never hide behind "still joining".
pub const MAX_JOINING_PACKETS: u64 = 64;

/// How often the session thread's reservation assumes it wants CPU, and
/// how much it asks for within that period.
///
/// A tenth of the video session's computation share (M2-10 measured that
/// thread at 6.6–8.1% busy for 1080p60), because this one does a
/// thousandth of the packet rate and copies 288 bytes where the other
/// copies five megabytes. Asked for at all, rather than left at ordinary
/// priority, for the M2-10 reason: a thread with no reservation beside
/// threads that have one is the thread a busy machine stops scheduling.
const RESERVATION_PERIOD: Duration = Duration::from_micros(500);
const RESERVATION_COMPUTATION: Duration = Duration::from_micros(10);

/// A running audio receiver session. Dropping it stops the session and
/// joins its thread; every buffer the session owned is released by the time
/// drop returns.
#[derive(Debug)]
pub struct AudioReceiverSession {
    id: SessionId,
    name: String,
    stats: Arc<AudioSessionStats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    thread_policy: Option<ThreadReservation>,
}

impl AudioReceiverSession {
    /// Start a session reading `source`, delivering audio through the
    /// returned queue.
    ///
    /// `flow` selects which of a shared source's flows belongs to this
    /// session; packets from any other flow are counted and ignored.
    pub fn spawn<S: PacketSource + 'static>(
        id: SessionId,
        config: AudioReceiverConfig,
        source: S,
        flow: FlowId,
        timebase: Arc<dyn TimeBase>,
    ) -> Result<(Self, FrameReceiver<AudioFrame>), StreamError> {
        if config.audio_pool_packets <= config.audio_queue_capacity {
            return Err(StreamError::InvalidFramePool {
                reason: "the audio buffer pool must hold more packets than the delivery queue, or \
                         a full queue leaves the session nothing to fill",
            });
        }
        // Sized from the declaration, but not *trusted* to it: the pool
        // buffer is the largest packet this session will accept, and a
        // sender that sends longer ones is a sender we are reading with
        // the wrong description (counted as `payload_errors`, never
        // truncated silently).
        let pool = FramePool::new(config.packet_bytes(), config.audio_pool_packets)?;
        let (tx, rx) = queue::channel(config.audio_queue_capacity)?;

        let stats = Arc::new(AudioSessionStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();

        let core = Core {
            source,
            flow,
            payload_type: config.payload_type,
            timebase,
            tracker: PacketTracker::new(),
            config,
            pool,
            tx,
            stats: Arc::clone(&stats),
            index: 0,
            joining: true,
            packets_seen_while_joining: 0,
            resyncs_seen: 0,
        };

        let thread_stop = Arc::clone(&stop);
        let (policy_tx, policy_rx) = mpsc::sync_channel::<Option<ThreadReservation>>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-audio-{}", id.0))
            .spawn(move || {
                let _ = policy_tx.send(reserve_receive_thread(
                    RESERVATION_PERIOD.as_nanos() as u64,
                    RESERVATION_COMPUTATION.as_nanos() as u64,
                ));
                run(core, thread_stop)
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
    pub fn stats(&self) -> AudioSessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// The live counters, shareable with a monitoring thread. They outlive
    /// the session, so a final read after teardown still works.
    pub fn stats_handle(&self) -> Arc<AudioSessionStats> {
        Arc::clone(&self.stats)
    }

    /// The real-time reservation actually in force on this session's
    /// thread, read back from the kernel rather than echoed from the
    /// request (ADR 0009/0011).
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// Whether the session thread is still running.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop the session and wait for its thread, returning the final
    /// counters.
    pub fn stop(mut self) -> AudioSessionStatsSnapshot {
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

impl Drop for AudioReceiverSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Everything one audio session thread owns.
struct Core<S: PacketSource> {
    source: S,
    flow: FlowId,
    payload_type: Option<u8>,
    /// The engine's clock, read once per delivered packet for the latency
    /// figure.
    timebase: Arc<dyn TimeBase>,
    tracker: PacketTracker,
    config: AudioReceiverConfig,
    pool: FramePool,
    tx: FrameSender<AudioFrame>,
    stats: Arc<AudioSessionStats>,
    index: u64,
    /// True until the join transient is over — see the module docs and
    /// [`MAX_JOINING_PACKETS`].
    joining: bool,
    packets_seen_while_joining: u64,
    resyncs_seen: u64,
}

/// The session thread body. Allocates nothing: every buffer it uses was
/// allocated before it started.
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
        core.publish_source_stats();
        if received == 0 {
            if !core.source.is_running() {
                break;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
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
        // The only structural claim a 2110-30 payload makes. A payload that
        // is not a whole number of sample frames of the declared format is
        // a description we are reading the wrong stream with — not loss,
        // and it gets its own counter for exactly that reason.
        let sample_frames = match self.config.format.sample_frames_in(rtp.payload.len()) {
            Ok(frames) => frames,
            Err(_) => {
                self.stats.payload_errors(1);
                return;
            }
        };

        self.account(rtp.header.sequence_number);
        self.deliver(
            rtp.payload,
            sample_frames,
            rtp.header.timestamp,
            packet.rx_time,
        );
    }

    /// Sequence accounting: the whole of an audio receiver's loss
    /// detection, since nothing in a packet's bytes can say what is
    /// missing.
    fn account(&mut self, sequence_number: u16) {
        let was_joining = self.joining;
        if was_joining {
            self.packets_seen_while_joining += 1;
            if self.packets_seen_while_joining > MAX_JOINING_PACKETS {
                self.joining = false;
            }
        }
        match self.tracker.push(sequence_number) {
            PacketOutcome::InOrder => {}
            PacketOutcome::Lost { missing } => {
                if was_joining {
                    self.stats.packets_lost_at_join(u64::from(missing));
                } else {
                    self.stats.packets_lost(u64::from(missing));
                }
                self.stats.loss_events(1);
            }
            PacketOutcome::Reordered { recovered } => {
                self.stats.packets_reordered(1);
                if recovered {
                    self.stats.packets_recovered(1);
                }
            }
            PacketOutcome::Duplicate => self.stats.packets_duplicate(1),
            PacketOutcome::Resync => {}
        }
        let resyncs = self.tracker.resyncs();
        if resyncs != self.resyncs_seen {
            self.stats.sequence_resyncs(resyncs - self.resyncs_seen);
            self.resyncs_seen = resyncs;
        }
    }

    /// Copy the payload into a pooled buffer and hand it to the consumer.
    ///
    /// A duplicate is still delivered, deliberately: the tracker's job is
    /// to describe the sequence honestly, and a consumer assembling a
    /// timeline keys on `rtp_time`, which makes a repeated packet
    /// idempotent rather than dangerous. What must never happen is a
    /// duplicate arriving *uncounted*, and it does not.
    fn deliver(&mut self, payload: &[u8], sample_frames: u32, rtp_time: u32, arrival: MediaTime) {
        let Some(mut buf) = self.pool.acquire() else {
            // Every buffer is still held by the consumer or the queue.
            // Honest failure: count it, keep receiving.
            self.stats.packets_dropped_no_buffer(1);
            return;
        };
        if payload.len() > buf.capacity() {
            // Longer than the declaration said a packet could be. Refusing
            // it is the same judgement as `payload_errors`: this is not
            // the stream the description describes.
            self.stats.payload_errors(1);
            return;
        }
        buf.fill_mut()[..payload.len()].copy_from_slice(payload);
        buf.set_len(payload.len());

        let frame = AudioFrame {
            format: self.config.format,
            data: buf,
            sample_frames,
            rtp_time,
            arrival,
            index: self.index,
        };
        self.index += 1;

        let delivered_at = self.timebase.now();
        self.stats
            .record_latency_ns(delivered_at.0.saturating_sub(arrival.0).max(0) as u64);
        self.stats.packets_delivered(1);
        self.stats.sample_frames_delivered(u64::from(sample_frames));
        if self.tx.send(frame).dropped_a_frame() {
            self.stats.packets_dropped_consumer(1);
        }
    }

    fn publish_source_stats(&self) {
        self.stats.set_rx(self.source.stats_snapshot());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_config::AudioReceiverConfig;
    use lunalux_net::{BufferPool, RxStatsSnapshot};
    use lunalux_timebase::MockTimeBase;
    use st2110_core::audio::{self, AudioFormat};
    use std::collections::VecDeque;

    /// A packet source that hands over a scripted list once and then says
    /// it has stopped — enough to drive the real session code with no
    /// network and no real time.
    struct Scripted {
        packets: VecDeque<RxPacket>,
    }

    impl PacketSource for Scripted {
        fn try_recv(&mut self) -> Option<RxPacket> {
            self.packets.pop_front()
        }
        fn is_running(&self) -> bool {
            !self.packets.is_empty()
        }
        fn stats_snapshot(&self) -> RxStatsSnapshot {
            RxStatsSnapshot::default()
        }
        fn queued(&self) -> usize {
            self.packets.len()
        }
    }

    fn config() -> AudioReceiverConfig {
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=t\r\nt=0 0\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 127.0.0.1\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n",
        )
        .expect("SDP parses");
        // Left at the defaults (256 buffers, a 128-packet queue) so the
        // consumer in `drive` can lag the session thread for the whole of
        // a scripted run without the newest-wins queue evicting anything:
        // these tests are about what the session *counts*, and an
        // eviction the harness caused would be noise in that.
        AudioReceiverConfig::from_stream_description(&sdp.description).expect("receivable")
    }

    /// Build one 2110-30 datagram carrying a constant sample value, so a
    /// delivered packet can be checked byte for byte. The buffer comes
    /// from a pool for the same reason the real path's does — `RxPacket`
    /// carries a pooled buffer and nothing else.
    fn packet(
        pool: &BufferPool,
        format: &AudioFormat,
        seq: u16,
        rtp_time: u32,
        value: i32,
    ) -> RxPacket {
        let frames = 48u32;
        let samples = vec![value; frames as usize * format.channels as usize];
        let mut payload = vec![0u8; format.payload_bytes(frames)];
        audio::pack(format, &samples, &mut payload).expect("in range");

        let header = rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence_number: seq,
            timestamp: rtp_time,
            ssrc: 7,
            csrc: [0; rtp::MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let mut data = pool.acquire().expect("the pool is deep enough");
        let len = {
            let bytes = data.fill_mut();
            rtp::build_into(bytes, &header, None, &payload).expect("builds")
        };
        data.set_len(len);
        RxPacket {
            data,
            rx_time: MediaTime(1_000 + i64::from(seq)),
            flow: FlowId(0),
        }
    }

    /// A pool deep enough for every packet a test scripts at once.
    fn packet_pool() -> BufferPool {
        BufferPool::new(256, 512).expect("a pool")
    }

    fn drive(packets: Vec<RxPacket>) -> (Vec<AudioFrame>, AudioSessionStatsSnapshot) {
        let source = Scripted {
            packets: packets.into(),
        };
        let clock: Arc<dyn TimeBase> = Arc::new(MockTimeBase::new());
        let (session, rx) =
            AudioReceiverSession::spawn(SessionId(0), config(), source, FlowId(0), clock)
                .expect("session starts");
        let mut out = Vec::new();
        while let Some(frame) = rx.recv_timeout(Duration::from_millis(500)) {
            out.push(frame);
        }
        let stats = session.stop();
        (out, stats)
    }

    /// The clean path: every packet delivered, nothing counted anywhere
    /// else, and the delivered bytes are the bytes that arrived.
    #[test]
    fn a_clean_flow_delivers_every_packet_with_its_own_samples() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let packets: Vec<_> = (0..5)
            .map(|i| packet(&pool, &format, 100 + i as u16, i * 48, 1000 + i as i32))
            .collect();
        let (frames, stats) = drive(packets);

        assert_eq!(frames.len(), 5);
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.index, i as u64);
            assert_eq!(frame.sample_frames, 48);
            assert_eq!(frame.rtp_time, i as u32 * 48);
            let mut samples = vec![0i32; frame.samples()];
            frame.unpack_into(&mut samples).expect("unpacks");
            assert!(
                samples.iter().all(|s| *s == 1000 + i as i32),
                "packet {i} did not arrive with its own samples"
            );
        }
        // Consecutive packets are provably contiguous, which is the
        // property a consumer assembling a timeline depends on.
        for pair in frames.windows(2) {
            assert_eq!(pair[0].rtp_time_end(), pair[1].rtp_time);
        }

        assert_eq!(stats.packets_delivered, 5);
        assert_eq!(stats.sample_frames_delivered, 5 * 48);
        assert_eq!(stats.delivered_ns(48_000), 5_000_000);
        assert!(!stats.has_unexplained_drops(), "{stats:#?}");
    }

    /// Loss detected after the join is the stream's own, and it is charged
    /// with its size.
    #[test]
    fn a_sequence_gap_after_the_join_is_counted_as_loss() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let mut packets: Vec<_> = (0..MAX_JOINING_PACKETS as u16 + 2)
            .map(|i| packet(&pool, &format, i, u32::from(i) * 48, 5))
            .collect();
        // Drop three packets well past the join transient.
        let at = MAX_JOINING_PACKETS as usize + 1;
        packets.truncate(at);
        packets.push(packet(
            &pool,
            &format,
            at as u16 + 3,
            (at as u32 + 3) * 48,
            5,
        ));

        let (_frames, stats) = drive(packets);
        assert_eq!(stats.packets_lost, 3, "{stats:#?}");
        assert_eq!(stats.loss_events, 1);
        assert_eq!(stats.packets_lost_at_join, 0);
        assert!(stats.has_unexplained_drops(), "{stats:#?}");
    }

    /// And loss inside the join transient is a lifecycle artifact, exactly
    /// as it is on the video side.
    #[test]
    fn a_sequence_gap_during_the_join_is_charged_to_the_join() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let packets = vec![
            packet(&pool, &format, 0, 0, 5),
            packet(&pool, &format, 4, 4 * 48, 5),
            packet(&pool, &format, 5, 5 * 48, 5),
        ];
        let (_frames, stats) = drive(packets);
        assert_eq!(stats.packets_lost, 0, "{stats:#?}");
        assert_eq!(stats.packets_lost_at_join, 3);
        assert!(!stats.has_unexplained_drops(), "{stats:#?}");
    }

    /// A payload that is not whole sample frames of the declared format is
    /// a description mismatch, and must not be mistaken for loss.
    #[test]
    fn a_payload_that_does_not_fit_the_declaration_is_counted_not_delivered() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let mut odd = packet(&pool, &format, 0, 0, 5);
        let len = odd.data.len();
        odd.data.set_len(len - 1);
        let (frames, stats) = drive(vec![odd, packet(&pool, &format, 1, 48, 5)]);

        assert_eq!(frames.len(), 1, "only the well-formed packet was delivered");
        assert_eq!(stats.payload_errors, 1);
        assert_eq!(stats.packets_lost, 0, "a short payload is not a gap");
        assert!(stats.has_unexplained_drops(), "{stats:#?}");
    }

    #[test]
    fn a_packet_for_another_payload_type_is_ignored_by_name() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let mut wrong = packet(&pool, &format, 0, 0, 5);
        // Rewrite the payload type in place: byte 1's low seven bits.
        wrong.data.fill_mut()[1] = 96;
        let (frames, stats) = drive(vec![wrong, packet(&pool, &format, 1, 48, 5)]);
        assert_eq!(frames.len(), 1);
        assert_eq!(stats.packets_wrong_payload_type, 1);
    }

    #[test]
    fn a_packet_from_another_flow_is_not_this_sessions_business() {
        let format = AudioFormat::l24_48k_stereo();
        let pool = packet_pool();
        let mut other = packet(&pool, &format, 0, 0, 5);
        other.flow = FlowId(1);
        let (frames, stats) = drive(vec![other, packet(&pool, &format, 1, 48, 5)]);
        assert_eq!(frames.len(), 1);
        assert_eq!(stats.packets_ignored_flow, 1);
        assert!(!stats.has_unexplained_drops(), "another flow is not loss");
    }

    /// A pool that cannot exceed its queue would leave the session nothing
    /// to fill, which is the video side's rule and this side's too.
    #[test]
    fn a_pool_no_larger_than_the_queue_is_refused_before_a_thread_exists() {
        let source = Scripted {
            packets: VecDeque::new(),
        };
        let clock: Arc<dyn TimeBase> = Arc::new(MockTimeBase::new());
        let err = AudioReceiverSession::spawn(
            SessionId(0),
            config().with_audio_buffers(4, 4),
            source,
            FlowId(0),
            clock,
        )
        .expect_err("refused");
        assert!(
            matches!(err, StreamError::InvalidFramePool { .. }),
            "{err:?}"
        );
    }
}
