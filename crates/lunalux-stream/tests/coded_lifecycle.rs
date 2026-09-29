//! **C-07's claim: a compressed session knows the difference between
//! starting, stopping, and going wrong.**
//!
//! ```text
//!   CodedSender ──▶ lo0 ──▶ captured datagrams
//!                                  │
//!                     replayed ────┼──── whole          → clean
//!                     through the  ├──── head removed   → the join's cost (one frame)
//!                     real session └──── hole punched   → real loss
//! ```
//!
//! The three runs use **the same captured stream**, so nothing but which
//! datagrams are handed over can account for the difference in the
//! counters. That is the property the brief asks for in one sentence —
//! *"the two must move independently"* — and it is the one an exit code
//! built on these numbers stands or falls by. Before C-07 all three runs
//! reported the same thing: `units_lost`, a number that could not tell a
//! receiver arriving mid-frame apart from a cable fault, so every clean
//! run failed on the first frame of every stream it ever joined (C-06).
//!
//! Replayed rather than received live, through
//! `add_coded_receiver_with_source` — the seam that runs the real session
//! code with no network under it — because a hole punched in a list is
//! exact and a hole induced on loopback is a hope.

mod support;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    CodedReceiverConfig, CodedSenderConfig, CodedSessionStatsSnapshot, Delivery, Engine,
    PacketSource,
};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{PGROUP_BYTES, PGROUP_PIXELS};

/// Small on purpose: the null codec compresses nothing, so every frame is
/// the whole raster on the wire. This keeps a whole run inside a couple of
/// seconds while still cutting each frame into many packets and many
/// units.
const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const RATE: u32 = 30;
/// C-01's boundary: the null codec's 1500-byte units do not fit, so every
/// one is split and the block-continuation path is exercised.
const PAYLOAD_BUDGET: usize = 1200;
/// Enough frames that "the middle" is unambiguously past the join.
const FRAMES: u64 = 12;

// ---------------------------------------------------------------------
// One captured compressed stream
// ---------------------------------------------------------------------

fn frame_bytes(phase: u64) -> Vec<u8> {
    let row = WIDTH as usize / PGROUP_PIXELS * PGROUP_BYTES;
    (0..row * HEIGHT as usize)
        .map(|i| (i as u64).wrapping_mul(7).wrapping_add(phase * 31) as u8)
        .collect()
}

/// Run a real compressed sender at a socket and keep every datagram it
/// emits, plus the SDP it generated.
///
/// The sender is *paced* (ST 2110-21), so a tight read loop keeps up with
/// it comfortably at this geometry — which is what makes the capture a
/// faithful copy rather than a sample. The clean run below asserts zero
/// loss, so a capture that did drop something fails loudly instead of
/// quietly weakening every case.
fn capture(plugin: &CodecPlugin) -> (String, Vec<Vec<u8>>) {
    let port = free_port();
    let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .expect("the capture socket binds");
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("a read timeout");

    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "coded lifecycle".to_string();
    config.payload_budget = PAYLOAD_BUDGET;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, plugin)
        .expect("a compressed sender starts");
    let sdp = sender.sdp();

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let producer = thread::Builder::new()
        .name("coded-lifecycle-producer".to_string())
        .spawn(move || {
            let mut phase = 0u64;
            while !producer_stop.load(Ordering::Acquire) {
                let Some(mut buf) = sender.acquire() else {
                    thread::sleep(Duration::from_micros(200));
                    continue;
                };
                let picture = frame_bytes(phase);
                buf[..picture.len()].copy_from_slice(&picture);
                if sender.submit(buf) == Delivery::NoConsumer {
                    break;
                }
                phase += 1;
                while sender.queued() >= 2 && !producer_stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_micros(200));
                }
            }
        })
        .expect("the producer thread starts");

    // Read until enough whole frames have gone by. The marker bit closes a
    // frame, so counting markers counts frames without parsing anything
    // else.
    let mut datagrams: Vec<Vec<u8>> = Vec::new();
    let mut frames_seen = 0u64;
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(20);
    while frames_seen < FRAMES && Instant::now() < deadline {
        let Ok(len) = socket.recv(&mut buf) else {
            continue;
        };
        if st2110_core::rtp::parse(&buf[..len]).is_ok_and(|p| p.header.marker) {
            frames_seen += 1;
        }
        datagrams.push(buf[..len].to_vec());
    }

    stop.store(true, Ordering::Release);
    let _ = producer.join();
    engine.shutdown();

    assert!(
        frames_seen >= FRAMES,
        "captured only {frames_seen} frames of {FRAMES} — the sender did not keep up"
    );
    (sdp, datagrams)
}

// ---------------------------------------------------------------------
// Replaying a chosen subset through the real session
// ---------------------------------------------------------------------

struct Replay {
    packets: VecDeque<RxPacket>,
    /// What this source reports about the layer below it (C-08).
    ///
    /// A real source's is the RX thread's own tally — pool exhaustion, a
    /// full queue, and the kernel tap's drops, which happen before the RX
    /// thread ever sees the packets. A replay has none of its own, so it
    /// reports whatever the test wants a source to have reported, which
    /// is the seam the session's mirroring is proved at.
    rx: RxStatsSnapshot,
    /// Nothing is handed over until this is set, so a test can configure
    /// the session (MV-20's stride) before its first packet.
    open: Arc<AtomicBool>,
}

impl PacketSource for Replay {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if !self.open.load(Ordering::Acquire) {
            return None;
        }
        self.packets.pop_front()
    }
    fn is_running(&self) -> bool {
        !self.open.load(Ordering::Acquire) || !self.packets.is_empty()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        self.rx
    }
    fn queued(&self) -> usize {
        self.packets.len()
    }
}

/// Hand `datagrams` to a real compressed session and read its final
/// counters.
fn replay(plugin: &CodecPlugin, sdp: &str, datagrams: &[Vec<u8>]) -> CodedSessionStatsSnapshot {
    replay_with_source_stats(plugin, sdp, datagrams, RxStatsSnapshot::default())
}

/// The same, keeping one frame in `stride` from the first packet (MV-20).
fn replay_at_stride(
    plugin: &CodecPlugin,
    sdp: &str,
    datagrams: &[Vec<u8>],
    stride: u32,
) -> CodedSessionStatsSnapshot {
    replay_inner(plugin, sdp, datagrams, RxStatsSnapshot::default(), stride)
}

/// The same, with the packet source reporting counters of its own.
fn replay_with_source_stats(
    plugin: &CodecPlugin,
    sdp: &str,
    datagrams: &[Vec<u8>],
    rx: RxStatsSnapshot,
) -> CodedSessionStatsSnapshot {
    replay_inner(plugin, sdp, datagrams, rx, 1)
}

fn replay_inner(
    plugin: &CodecPlugin,
    sdp: &str,
    datagrams: &[Vec<u8>],
    rx: RxStatsSnapshot,
    stride: u32,
) -> CodedSessionStatsSnapshot {
    let parsed = lunalux_sdp::parse(sdp).expect("the sender's SDP parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    // Room for everything: a frame dropped for want of a buffer is a
    // different counter and would muddy what these runs are about.
    config.frame_pool_frames = 16;
    config.frame_queue_capacity = 16;

    let pool = BufferPool::new(datagrams.len().max(1), 2048).expect("one buffer per datagram");
    let mut packets = VecDeque::with_capacity(datagrams.len());
    for (index, datagram) in datagrams.iter().enumerate() {
        let mut data = pool.acquire().expect("one buffer per datagram");
        data.fill_mut()[..datagram.len()].copy_from_slice(datagram);
        data.set_len(datagram.len());
        packets.push_back(RxPacket {
            data,
            rx_time: MediaTime(index as i64 * 100_000),
            flow: FlowId(0),
        });
    }

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let open = Arc::new(AtomicBool::new(false));
    let source = Replay {
        packets,
        rx,
        open: Arc::clone(&open),
    };
    let receiver = engine
        .add_coded_receiver_with_source(config, source, FlowId(0), plugin)
        .expect("a compressed session starts");
    receiver.set_frame_stride(stride);
    open.store(true, Ordering::Release);
    let stats = receiver.stats_handle();
    let queue = receiver.into_frames();

    // Drain so the delivery queue never backs up, until the source has run
    // dry and the session has flushed and stopped.
    let deadline = Instant::now() + Duration::from_secs(20);
    while queue.is_connected() && Instant::now() < deadline {
        while queue.try_recv().is_some() {}
        thread::sleep(Duration::from_millis(2));
    }
    while queue.try_recv().is_some() {}
    engine.shutdown();
    stats.snapshot()
}

fn codec() -> (support::CodecDir, CodecPlugin) {
    let dir = support::CodecDir::with_null("null");
    let plugin = CodecRegistry::load_dir(dir.path())
        .expect("the staged codec directory loads")
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    (dir, plugin)
}

/// Where the first marker bit is: the last datagram of the first frame.
fn first_frame_end(datagrams: &[Vec<u8>]) -> usize {
    datagrams
        .iter()
        .position(|d| st2110_core::rtp::parse(d).is_ok_and(|p| p.header.marker))
        .expect("the capture contains a whole frame")
}

/// The first datagram of the first frame that starts a coded unit other
/// than unit 0 — where a receiver lands when it joins between two units.
fn first_later_unit_start(datagrams: &[Vec<u8>], first_end: usize) -> usize {
    datagrams[..first_end]
        .iter()
        .position(|d| {
            let rtp = st2110_core::rtp::parse(d).expect("the capture is RTP");
            let payload = st2110_core::coded::parse(rtp.payload).expect("and -22");
            payload.header.unit_start && payload.header.unit > 0
        })
        .expect("the first frame is more than one unit")
}

// ---------------------------------------------------------------------
// The three runs
// ---------------------------------------------------------------------

/// **TEST-03: the join that looked whole.** A receiver that joins exactly
/// between two coded units sees nothing wrong: every unit it receives is
/// whole, and the sequence numbers prove no gap. Before TEST-03 that frame
/// was decoded, its leading units left to the codec's fill, and delivered
/// `Complete` — `latency_pair` caught it as a grey-topped frame, about one
/// join in twelve on the-brain (TEST-02). The -22 header says which unit a
/// payload is, so the session can see that the frame's first payload is not
/// unit 0's start, and drops the frame as the -20 session does.
#[test]
fn a_join_between_two_units_drops_that_frame_instead_of_calling_it_complete() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let first_end = first_frame_end(&datagrams);
    let whole = replay(&plugin, &sdp, &datagrams);

    let boundary = first_later_unit_start(&datagrams, first_end);
    let joined = replay(&plugin, &sdp, &datagrams[boundary..]);
    assert_eq!(joined.frames_dropped_partial_start, 1, "{joined:?}");
    assert_eq!(
        joined.frames_delivered,
        whole.frames_delivered - 1,
        "the frame it joined is not delivered at all, and every later one is: \
         {joined:?} against {whole:?}"
    );
    assert_eq!(joined.frames_damaged, 0, "{joined:?}");
    assert_eq!(
        joined.packets_lost_at_join, 0,
        "nothing was missing after it: {joined:?}"
    );
    assert!(
        !joined.has_unexplained_drops(),
        "a join is a lifecycle artifact, not a health problem: {joined:?}"
    );
}

#[test]
fn the_join_the_stop_and_real_loss_are_three_different_numbers() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let first_end = first_frame_end(&datagrams);

    // --- 1. The whole stream, from its first packet -------------------
    //
    // Nothing was missed, so nothing is lost anywhere. This is the run
    // that proves the capture is faithful: every assertion below is about
    // a difference from this one.
    let whole = replay(&plugin, &sdp, &datagrams);
    assert_eq!(whole.packets_lost, 0, "{whole:?}");
    assert_eq!(whole.units_lost, 0, "{whole:?}");
    assert_eq!(whole.packets_lost_at_join, 0, "{whole:?}");
    assert_eq!(
        whole.frames_dropped_partial_start, 0,
        "a replay that starts at a frame's first packet starts at unit 0: {whole:?}"
    );
    assert_eq!(
        whole.units_lost_at_join, 0,
        "a replay that starts at the first packet of a frame never joined mid-frame: {whole:?}"
    );
    assert!(whole.frames_delivered > 0, "{whole:?}");
    assert!(
        !whole.has_unexplained_drops(),
        "a complete stream is a healthy one: {whole:?}"
    );

    // --- 2. The same stream, joined mid-frame -------------------------
    //
    // Exactly what a receiver does when it is pointed at a stream that is
    // already running: the head of the frame in flight went past before it
    // existed. Since TEST-03 that frame is dropped whole at its start, as
    // the -20 session drops one (`frames_dropped_partial_start`), instead
    // of being decoded with its missing units charged to the join and
    // delivered `Complete` over the decoder's fill. So the join costs
    // exactly that one frame, named as the join's, and no unit at all:
    // none of the dropped frame's units is ever opened.
    let joined_late = replay(&plugin, &sdp, &datagrams[first_end / 2..]);
    assert_eq!(
        joined_late.frames_dropped_partial_start, 1,
        "joining mid-frame must cost the frame it joined, named as the join's: {joined_late:?}"
    );
    assert_eq!(
        joined_late.frames_delivered,
        whole.frames_delivered - 1,
        "and only that frame: {joined_late:?} against {whole:?}"
    );
    assert_eq!(
        joined_late.units_lost_at_join, 0,
        "a frame dropped at its start opens no unit to lose: {joined_late:?}"
    );
    assert_eq!(
        joined_late.units_lost, 0,
        "and nothing may reach the health counter: {joined_late:?}"
    );
    assert!(
        !joined_late.has_unexplained_drops(),
        "a session that only paid to join is a clean session: {joined_late:?}"
    );
    assert!(
        joined_late.frames_delivered > 0,
        "the stream still arrives after the join: {joined_late:?}"
    );

    // --- 3. The same stream, with a hole punched after the join -------
    //
    // A run of datagrams removed from the *middle*, well past the first
    // clean frame, so the session has long since finished joining. This
    // is a cable fault, and it must look like nothing else.
    let hole_at = first_end + 1 + (datagrams.len() - first_end) / 2;
    let mut punched: Vec<Vec<u8>> = Vec::with_capacity(datagrams.len());
    punched.extend_from_slice(&datagrams[..hole_at]);
    punched.extend_from_slice(&datagrams[hole_at + 3..]);
    let lossy = replay(&plugin, &sdp, &punched);

    assert!(
        lossy.packets_lost > 0,
        "three datagrams removed mid-stream must be counted lost: {lossy:?}"
    );
    assert!(
        lossy.units_lost > 0,
        "and the units they belonged to must be abandoned under the health counter: {lossy:?}"
    );
    assert!(
        lossy.has_unexplained_drops(),
        "real mid-stream loss must fail a health check: {lossy:?}"
    );

    // **The independence claim, stated as an assertion.** The hole is
    // past the join, so the join's figures are exactly what the
    // never-joined-late run reported — unmoved by loss that happened
    // afterwards.
    assert_eq!(
        lossy.units_lost_at_join, whole.units_lost_at_join,
        "mid-stream loss moved the join's figures: {lossy:?}"
    );
    assert_eq!(
        lossy.packets_lost_at_join, whole.packets_lost_at_join,
        "mid-stream loss moved the join's figures: {lossy:?}"
    );

    eprintln!(
        "  whole:  units_lost {} (at_join {}), packets_lost {} (at_join {}), damaged {} (at_teardown {})",
        whole.units_lost,
        whole.units_lost_at_join,
        whole.packets_lost,
        whole.packets_lost_at_join,
        whole.frames_damaged,
        whole.frames_damaged_at_teardown,
    );
    eprintln!(
        "  joined late: units_lost {} (at_join {}), packets_lost {} (at_join {})",
        joined_late.units_lost,
        joined_late.units_lost_at_join,
        joined_late.packets_lost,
        joined_late.packets_lost_at_join,
    );
    eprintln!(
        "  hole punched: units_lost {} (at_join {}), packets_lost {} (at_join {})",
        lossy.units_lost, lossy.units_lost_at_join, lossy.packets_lost, lossy.packets_lost_at_join,
    );
}

/// **The stop is counted as the stop.** The source runs dry mid-frame, the
/// session flushes what it had, and the frame it delivers flagged is a
/// lifecycle artifact rather than damage — frame-model.md policy 7, the
/// same line the -20 path draws with the same field name.
#[test]
fn the_frame_in_flight_at_teardown_is_not_counted_as_damage() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let first_end = first_frame_end(&datagrams);

    // Cut in the middle of a later frame, so there is certainly something
    // in flight when the source runs dry.
    let cut = first_end + 1 + (datagrams.len() - first_end) / 2;
    let stats = replay(&plugin, &sdp, &datagrams[..cut]);

    assert_eq!(
        stats.frames_damaged_at_teardown, 1,
        "the one frame in flight at teardown is flushed and counted as the stop: {stats:?}"
    );
    assert_eq!(
        stats.frames_damaged, 0,
        "and it is not counted as damage — stopping is not a stream being unhealthy: {stats:?}"
    );
    assert!(
        !stats.has_unexplained_drops(),
        "a session that only joined and stopped is clean: {stats:?}"
    );
}

/// **A compressed run finally says where the packets went** (C-08).
///
/// Loss that happens *below* the session — in the kernel tap's buffer,
/// in an exhausted pool, in a full queue — was invisible on a compressed
/// run until now. It was never hidden: the sequence numbers prove those
/// packets never arrived, so they show up as `packets_lost` either way.
/// But it was **unattributed**, and "this machine could not keep up" and
/// "the wire lost them" have completely different fixes.
///
/// The source is the seam: a session's job is to mirror what its packet
/// source reports, and a real source's kernel-tap count comes from the
/// RX thread. So the test gives the source counters and asks whether the
/// session carried them.
#[test]
fn a_coded_session_reports_what_its_packet_source_lost() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);

    // A tap that lost packets in the kernel before the RX thread could
    // read them, plus a pool that ran dry — the two the -20 path fails a
    // run on, and the two a compressed run could not see.
    let source_lost = RxStatsSnapshot {
        packets: 4096,
        bytes: 1_000_000,
        drops_bpf_kernel: 37,
        drops_pool_exhausted: 5,
        ..RxStatsSnapshot::default()
    };
    let stats = replay_with_source_stats(&plugin, &sdp, &datagrams, source_lost);

    assert_eq!(
        stats.rx.drops_bpf_kernel, 37,
        "kernel-tap drops must reach a compressed session's snapshot: {stats:?}"
    );
    assert_eq!(stats.rx.drops_pool_exhausted, 5, "{stats:?}");
    assert_eq!(stats.rx.packets, 4096, "{stats:?}");

    // And the stream itself was perfect — which is the point. The two
    // accounts are separate, so "the wire was clean but this machine
    // dropped 37 in the tap" is now a sentence the numbers can say.
    assert_eq!(stats.packets_lost, 0, "{stats:?}");
    assert_eq!(stats.units_lost, 0, "{stats:?}");
}

/// And a source that lost nothing reports nothing, so a clean run does
/// not carry counters a reader has to know to ignore.
#[test]
fn a_clean_coded_run_reports_an_empty_source_account() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let stats = replay(&plugin, &sdp, &datagrams);
    assert_eq!(stats.rx, RxStatsSnapshot::default(), "{stats:?}");
}

// ---------------------------------------------------------------------
// MV-08: a tile recovers from a loss burst on its own
// ---------------------------------------------------------------------

/// One whole, marked, single-packet -22 datagram at `ext_seq` — MV-08's
/// interloper: a second sender's own last packet before an operator kills
/// it, valid on the wire and decodable, matching `like`'s payload type and
/// SSRC so the receiver has no other reason to refuse it.
///
/// The coded bytes are the null codec's own tiny packet format (offset +
/// declared length + body, `lunalux-codec-null`'s `decode_packet`), not
/// garbage: an ill-formed one would be refused and counted as
/// `units_refused` instead of decoded, which would test the codec's
/// bounds-checking rather than MV-08's fix.
fn interloper_datagram(like: &[u8], ext_seq: u32, rtp_timestamp: u32) -> Vec<u8> {
    let rtp = st2110_core::rtp::parse(like).expect("the capture is RTP");
    let coded_header = st2110_core::coded::CodedHeader::whole_unit((ext_seq >> 16) as u16, 0, true);

    let mut coded_body = [0u8; 16];
    coded_body[4..8].copy_from_slice(&8u32.to_le_bytes()); // declared = 8, offset = 0

    let mut payload_buf = [0u8; 64];
    let payload_len = st2110_core::coded::build_into(&mut payload_buf, &coded_header, &coded_body)
        .expect("the payload builds");

    let rtp_header = st2110_core::rtp::RtpHeader {
        marker: true,
        payload_type: rtp.header.payload_type,
        sequence_number: ext_seq as u16,
        timestamp: rtp_timestamp,
        ssrc: rtp.header.ssrc,
        csrc: [0; st2110_core::rtp::MAX_CSRC],
        csrc_count: 0,
        extension: None,
        padding_len: None,
    };
    let mut datagram = vec![0u8; 128];
    let len = st2110_core::rtp::build_into(
        &mut datagram,
        &rtp_header,
        None,
        &payload_buf[..payload_len],
    )
    .expect("the datagram builds");
    datagram.truncate(len);
    datagram
}

/// A [`PacketSource`] that hands over `phase1` immediately and withholds
/// `phase2` until `release_phase2_after` — the real bench shape MV-08's
/// fix is timed against: packets that keep the session's source "still
/// running" (so its drain loop never gives up and exits) without any of
/// them advancing the frame lifecycle, for long enough that
/// `coded_session::STALL_TIMEOUT` must fire before anything in `phase2`
/// can ever be placed.
struct StallReplay {
    phase1: VecDeque<RxPacket>,
    phase2: VecDeque<RxPacket>,
    release_phase2_after: Instant,
}

impl PacketSource for StallReplay {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if let Some(packet) = self.phase1.pop_front() {
            return Some(packet);
        }
        if Instant::now() < self.release_phase2_after {
            return None;
        }
        self.phase2.pop_front()
    }
    fn is_running(&self) -> bool {
        !self.phase1.is_empty() || !self.phase2.is_empty()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot::default()
    }
    fn queued(&self) -> usize {
        self.phase1.len() + self.phase2.len()
    }
}

/// [`replay_with_source_stats`]'s shape, but through [`StallReplay`]
/// instead of a flat list: `datagrams[..split]` arrive at once,
/// `datagrams[split..]` only after a real wall-clock delay comfortably
/// past `STALL_TIMEOUT`.
fn replay_with_stall(
    plugin: &CodecPlugin,
    sdp: &str,
    datagrams: &[Vec<u8>],
    split: usize,
) -> CodedSessionStatsSnapshot {
    let parsed = lunalux_sdp::parse(sdp).expect("the sender's SDP parses");
    let mut config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    config.frame_pool_frames = 16;
    config.frame_queue_capacity = 16;

    let pool = BufferPool::new(datagrams.len().max(1), 2048).expect("one buffer per datagram");
    let mut phase1 = VecDeque::new();
    let mut phase2 = VecDeque::new();
    for (index, datagram) in datagrams.iter().enumerate() {
        let mut data = pool.acquire().expect("one buffer per datagram");
        data.fill_mut()[..datagram.len()].copy_from_slice(datagram);
        data.set_len(datagram.len());
        let packet = RxPacket {
            data,
            rx_time: MediaTime(index as i64 * 100_000),
            flow: FlowId(0),
        };
        if index < split {
            phase1.push_back(packet);
        } else {
            phase2.push_back(packet);
        }
    }

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let source = StallReplay {
        phase1,
        phase2,
        // Comfortably past `coded_session::STALL_TIMEOUT` (500ms), so the
        // watchdog has fired well before phase 2 arrives — the assertion
        // is that phase 2 gets placed *at all*, not a race against it.
        release_phase2_after: Instant::now() + Duration::from_millis(800),
    };
    let receiver = engine
        .add_coded_receiver_with_source(config, source, FlowId(0), plugin)
        .expect("a compressed session starts");
    let stats = receiver.stats_handle();
    let queue = receiver.into_frames();

    let deadline = Instant::now() + Duration::from_secs(5);
    while queue.is_connected() && Instant::now() < deadline {
        while queue.try_recv().is_some() {}
        thread::sleep(Duration::from_millis(2));
    }
    while queue.try_recv().is_some() {}
    engine.shutdown();
    stats.snapshot()
}

/// **MV-08's reproduction and acceptance.** A second sender's packet
/// leaves the frame lifecycle's sequence tracking pinned to a number
/// close enough to the real stream's own — inside the reassembler's
/// reorder window — that on the bench every packet the real sender went
/// on to send read as a straggler forever: 60 frames delivered, then
/// nothing, `packets_lost` stuck at 0, and the tile needed the receiver
/// restarted. This is that shape, built exactly rather than hoped for: one
/// whole real frame, one interloper packet 2 000 sequence numbers ahead
/// (comfortably under the reassembler's 4096-packet reorder window, so
/// nothing here is the *other*, already-handled kind of resync), then a
/// real wall-clock gap, then the rest of the real capture. Without
/// `coded_session::Core::check_stall` forcing
/// [`FrameAssembler::force_resync`](st2110_core::reassemble::FrameAssembler::force_resync),
/// nothing after the interloper's packet is ever placed and this session
/// delivers exactly the one frame it had before the interloper arrived.
#[test]
fn a_tile_recovers_from_a_stall_left_by_an_interloper_that_stopped() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let first_end = first_frame_end(&datagrams);

    let last_of_first_frame = &datagrams[first_end];
    let last_rtp = st2110_core::rtp::parse(last_of_first_frame).expect("the capture is RTP");
    let last_coded = st2110_core::coded::parse(last_rtp.payload).expect("and -22");
    let real_highest = st2110_core::reassemble::ext_seq(
        last_coded.header.ext_seq_num,
        last_rtp.header.sequence_number,
    );

    let interloper_ext_seq = real_highest.wrapping_add(2_000);
    let interloper = interloper_datagram(
        last_of_first_frame,
        interloper_ext_seq,
        last_rtp.header.timestamp.wrapping_add(90_000),
    );

    let mut packets: Vec<Vec<u8>> = datagrams[..=first_end].to_vec();
    packets.push(interloper);
    packets.extend(datagrams[first_end + 1..].iter().cloned());
    let split = first_end + 2; // the first real frame, plus the interloper's packet

    let recovered = replay_with_stall(&plugin, &sdp, &packets, split);
    assert!(
        recovered.sequence_resyncs > 0,
        "the watchdog must have forced a resync: {recovered:?}"
    );
    assert!(
        recovered.frames_delivered > 1,
        "frames must resume once the stall is forced open, not stay wedged at the one frame \
         before the interloper: {recovered:?}"
    );
}

/// **MV-20: half rate on a compressed stream.** Every other frame is
/// never decoded — its payloads reach neither the unit assembler nor the
/// decoder — and nothing about the stream reads as a fault. A hole in a
/// skipped frame is still counted lost, and costs no unit and no damage:
/// nothing was going to be decoded from it.
#[test]
fn half_rate_decodes_every_other_frame_and_still_counts_every_loss() {
    let (_dir, plugin) = codec();
    let (sdp, datagrams) = capture(&plugin);
    let first_end = first_frame_end(&datagrams);

    let whole = replay(&plugin, &sdp, &datagrams);
    let half = replay_at_stride(&plugin, &sdp, &datagrams, 2);
    assert_eq!(half.frame_stride, 2);
    assert!(half.frames_skipped_rate > 0, "{half:?}");
    assert_eq!(
        half.frames_delivered + half.frames_skipped_rate,
        whole.frames_delivered,
        "every frame was either decoded or skipped on purpose: {half:?} against {whole:?}"
    );
    assert!(
        half.frames_delivered.abs_diff(half.frames_skipped_rate) <= 1,
        "one in two: {half:?}"
    );
    assert_eq!(
        half.packets_placed + half.packets_skipped_rate,
        whole.packets_placed,
        "a skipped frame's packets are counted, not placed: {half:?}"
    );
    assert!(
        half.units_decoded < whole.units_decoded,
        "the decoder never hears of a skipped frame: {half:?} against {whole:?}"
    );
    assert!(
        !half.has_unexplained_drops(),
        "skipping is not a fault: {half:?}"
    );

    // A hole in the second frame, which half rate skips.
    let second_end = first_end
        + 1
        + datagrams[first_end + 1..]
            .iter()
            .position(|d| st2110_core::rtp::parse(d).is_ok_and(|p| p.header.marker))
            .expect("a second whole frame");
    let hole = (first_end + 1 + second_end) / 2;
    let mut holed = datagrams.clone();
    holed.remove(hole);
    let lossy = replay_at_stride(&plugin, &sdp, &holed, 2);
    assert_eq!(
        lossy.packets_lost, 1,
        "loss in a skipped frame is still loss: {lossy:?}"
    );
    assert_eq!(
        lossy.units_lost, 0,
        "no unit of it was assembled: {lossy:?}"
    );
    assert_eq!(
        lossy.frames_damaged, 0,
        "nothing shown was damaged: {lossy:?}"
    );
    assert_eq!(lossy.frames_delivered, half.frames_delivered, "{lossy:?}");
}
