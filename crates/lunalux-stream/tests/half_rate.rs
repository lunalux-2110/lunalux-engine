//! MV-20: a wall's half rate — a session that keeps one frame in two.
//!
//! The owner's ask: "if we only processed one frame for every 2 maybe it
//! could be more robust". Every packet still arrives (the network is the
//! network), so what a skipped frame may cost is a header parse a packet
//! and nothing else: no buffer, no placement, nothing handed on. And its
//! loss must still be counted, or "lost" would quietly halve.
//!
//! These run a real session on synthetic packets, with the stride set
//! before the first packet is let through, and read both the counters and
//! the frames that came out.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{FlowId, InterfaceSelector, RxPacket, RxStatsSnapshot};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    Engine, FrameIntegrity, PacketSource, ReceiverConfig, SessionStatsSnapshot,
    RASTER_MISMATCH_AFTER,
};
use lunalux_timebase::{MockTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};
use support::ReplaySource;

const DECLARED: (u32, u32) = (64, 8);
const SMALLER: (u32, u32) = (32, 6);
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x4d56_0020;
const TICKS_PER_FRAME: u32 = 1500;
/// One declared row per packet, so a frame is `DECLARED.1` packets.
const PAYLOAD_BUDGET: usize = 175;
const PACKET_INTERVAL: Duration = Duration::from_micros(50);

fn config() -> ReceiverConfig {
    ReceiverConfig {
        name: "half-rate".to_string(),
        bind: SocketAddrV4::new(Ipv4Addr::new(239, 1, 1, 20), 5004),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: Some(PAYLOAD_TYPE),
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width: DECLARED.0,
        height: DECLARED.1,
        frame_rate: Rational::new(60, 1),
        // Room for every frame a run delivers: these tests count frames,
        // and a reader slower than the session (the-brain's gate) must not
        // turn the count into one of evictions.
        frame_pool_frames: 72,
        frame_queue_capacity: 64,
        packet_pool_buffers: 64,
        packet_buffer_bytes: 512,
        packet_queue_capacity: 256,
        declared_max_udp: None,
    }
}

/// Builds one stream frame by frame. Each frame's pixels are its number,
/// so a delivered frame says which one it was.
struct Sender {
    frame: u32,
    sequence: u32,
    packets: Vec<Vec<u8>>,
}

impl Sender {
    fn new() -> Self {
        Self {
            frame: 0,
            sequence: 0,
            packets: Vec::new(),
        }
    }

    fn send(&mut self, raster: (u32, u32), count: u32) -> &mut Self {
        for _ in 0..count {
            let packets = self.frame_at(raster);
            self.packets.extend(packets);
        }
        self
    }

    /// One frame at `raster` with its middle packet lost on the way.
    fn send_lossy(&mut self, raster: (u32, u32)) -> &mut Self {
        let mut packets = self.frame_at(raster);
        packets.remove(packets.len() / 2);
        self.packets.extend(packets);
        self
    }

    fn frame_at(&mut self, (width, height): (u32, u32)) -> Vec<Vec<u8>> {
        let fill = self.frame as u8;
        let pixels = vec![fill; scanline::frame_bytes(width, height).expect("valid geometry")];
        let mut packetizer =
            Packetizer::new(width, height, false, &pixels, PAYLOAD_BUDGET).expect("packetizer");
        let mut payload = [0u8; PAYLOAD_BUDGET];
        let mut packets = Vec::new();
        while let Some(built) = packetizer
            .next_into(self.sequence, &mut payload)
            .expect("payload fits its budget")
        {
            let header = RtpHeader {
                marker: built.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: self.sequence as u16,
                timestamp: 90_000 + self.frame * TICKS_PER_FRAME,
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let mut packet = vec![0u8; 1500];
            let len =
                st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                    .expect("RTP packet fits");
            packet.truncate(len);
            packets.push(packet);
            self.sequence = self.sequence.wrapping_add(1);
        }
        self.frame += 1;
        packets
    }
}

/// A source that hands out nothing until it is opened, so the stride is
/// in force before the session sees its first packet.
struct Gated {
    inner: ReplaySource,
    open: Arc<AtomicBool>,
}

impl PacketSource for Gated {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if !self.open.load(Ordering::Acquire) {
            return None;
        }
        self.inner.try_recv()
    }
    fn is_running(&self) -> bool {
        !self.open.load(Ordering::Acquire) || self.inner.is_running()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        self.inner.stats_snapshot()
    }
}

/// A delivered frame: which frame of the stream it was, and how whole.
struct Shown {
    frame: u8,
    index: u64,
    integrity: FrameIntegrity,
}

struct Run {
    stats: SessionStatsSnapshot,
    shown: Vec<Shown>,
}

fn run(sender: &Sender, stride: u32) -> Run {
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let open = Arc::new(AtomicBool::new(false));
    let source = Gated {
        inner: ReplaySource::new(
            Arc::new(sender.packets.clone()),
            Arc::clone(&clock),
            PACKET_INTERVAL,
            FlowId(0),
        ),
        open: Arc::clone(&open),
    };
    let receiver = engine
        .add_receiver_with_source(config(), source, FlowId(0))
        .expect("session starts");
    receiver.set_frame_stride(stride);
    open.store(true, Ordering::Release);

    let mut shown = Vec::new();
    let mut look = |frame: lunalux_stream::VideoFrame| {
        shown.push(Shown {
            frame: frame.data[0],
            index: frame.index,
            integrity: frame.integrity,
        });
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match receiver.frames().recv_timeout(Duration::from_millis(20)) {
            Some(frame) => look(frame),
            None => {
                if !receiver.frames().is_connected() {
                    while let Some(frame) = receiver.frames().try_recv() {
                        look(frame);
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "the replay stalled");
            }
        }
    }
    let stats = engine.stop_session(receiver.id()).expect("was running");
    Run { stats, shown }
}

/// Packets in one frame at the declared raster: one row each.
const PACKETS_PER_FRAME: u64 = DECLARED.1 as u64;

/// Half rate: every other frame is shown, the rest are counted and never
/// placed, and nothing about the stream reads as a fault.
#[test]
fn half_rate_shows_every_other_frame_and_places_nothing_of_the_rest() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 21); // 0 to 20
    let run = run(&sender, 2);
    let s = run.stats;

    let frames: Vec<u8> = run.shown.iter().map(|shown| shown.frame).collect();
    assert_eq!(
        frames,
        (0..=20).step_by(2).collect::<Vec<u8>>(),
        "every other frame, starting with the first"
    );
    assert!(
        run.shown
            .windows(2)
            .all(|pair| pair[1].index == pair[0].index + 2),
        "a kept frame's index says how far along the stream it is, so the gap reads as the \
         stride and the rate stays the stream's"
    );
    assert!(run
        .shown
        .iter()
        .all(|shown| shown.integrity == FrameIntegrity::Complete));

    assert_eq!(s.frames_skipped_rate, 10, "{s:#?}");
    assert_eq!(s.packets_skipped_rate, 10 * PACKETS_PER_FRAME, "{s:#?}");
    assert_eq!(s.packets_placed, 11 * PACKETS_PER_FRAME, "{s:#?}");
    assert_eq!(s.frame_stride, 2);
    assert_eq!(
        s.frames_dropped(),
        0,
        "a frame skipped on purpose is not a drop: {s:#?}"
    );
    assert_eq!(s.packets_lost, 0, "{s:#?}");
    assert_eq!(s.frames_damaged, 0, "{s:#?}");
    assert_eq!(s.placement_errors, 0, "{s:#?}");
}

/// Full rate is untouched: stride 1 shows every frame and skips none.
#[test]
fn full_rate_skips_nothing() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 11);
    let run = run(&sender, 1);
    assert_eq!(run.shown.len(), 11);
    assert_eq!(run.stats.frames_skipped_rate, 0);
    assert_eq!(run.stats.packets_skipped_rate, 0);
    assert_eq!(run.stats.frame_stride, 1);
}

/// "Loss accounting still sees every packet, so 'lost' stays honest": a
/// packet missing from a frame the session skipped is counted lost, and
/// damages nothing that is shown.
#[test]
fn loss_in_a_skipped_frame_is_still_counted() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 3); // 0, 1, 2
    sender.send_lossy(DECLARED); // 3: skipped at half rate
    sender.send(DECLARED, 3); // 4, 5, 6
    sender.send_lossy(DECLARED); // 7: skipped
    sender.send(DECLARED, 2); // 8, 9
    let run = run(&sender, 2);
    let s = run.stats;

    assert_eq!(
        s.packets_lost, 2,
        "both holes, in frames nobody placed: {s:#?}"
    );
    assert_eq!(s.loss_events, 2, "{s:#?}");
    assert_eq!(
        s.frames_damaged, 0,
        "every frame shown was whole — the holes were in skipped ones: {s:#?}"
    );
    assert_eq!(
        run.shown
            .iter()
            .map(|shown| shown.frame)
            .collect::<Vec<_>>(),
        vec![0, 2, 4, 6, 8]
    );
}

/// And a hole in a frame that *is* kept damages that frame, as ever.
#[test]
fn loss_in_a_kept_frame_damages_it() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 4); // 0..=3
    sender.send_lossy(DECLARED); // 4: kept at half rate
    sender.send(DECLARED, 3); // 5, 6, 7
    let run = run(&sender, 2);
    assert_eq!(run.stats.packets_lost, 1);
    assert_eq!(run.stats.frames_damaged, 1);
    let four = run
        .shown
        .iter()
        .find(|shown| shown.frame == 4)
        .expect("kept");
    assert_eq!(
        four.integrity,
        FrameIntegrity::Damaged { missing_packets: 1 }
    );
}

/// MV-16's note for this brief: a frame dropped early must never pass for
/// a short one. A whole stream at the declared raster, at half rate, is
/// never called a mismatch — the skipped frames placed nothing, and are
/// not judged.
#[test]
fn a_skipped_frame_never_passes_for_a_short_one() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 4 * RASTER_MISMATCH_AFTER + 1);
    let s = run(&sender, 2).stats;
    assert_eq!(s.raster_mismatch, None, "{s:#?}");
    assert_eq!(s.frames_dropped_raster_mismatch, 0, "{s:#?}");
}

/// And a really short sender is still caught at half rate, from the kept
/// frames alone: none shown, and named.
#[test]
fn a_short_sender_is_still_named_at_half_rate() {
    let mut sender = Sender::new();
    sender.send(DECLARED, 2);
    sender.send(SMALLER, 2 * RASTER_MISMATCH_AFTER + 2);
    let run = run(&sender, 2);
    let s = run.stats;
    assert_eq!(s.raster_mismatch, Some(SMALLER), "{s:#?}");
    assert!(
        run.shown.iter().all(|shown| shown.frame < 2),
        "no short frame shown: {:?}",
        run.shown
            .iter()
            .map(|shown| shown.frame)
            .collect::<Vec<_>>()
    );
}
