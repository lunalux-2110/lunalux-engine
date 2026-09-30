//! MV-16: a stream whose picture is smaller than its description.
//!
//! The bench case: a generator patched as 1080p stops, comes back as 720p,
//! and nothing re-routes it. RFC 4175 carries no frame width, so the
//! session keeps placing 720p rows into its 1080p buffers — all of them
//! arrive, none is out of bounds, and the tile used to show the smaller
//! picture as a stale inset in the corner of the old one.
//!
//! These run a real session on synthetic packets: a declared raster, and a
//! sender that sends it, then a smaller one, then (sometimes) the right one
//! again. Every frame's pixels carry which raster sent them, so "no short
//! frame was ever delivered" is checked on the bytes, not on a counter.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{FlowId, InterfaceSelector};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    Engine, FrameIntegrity, ReceiverConfig, SessionStatsSnapshot, RASTER_MISMATCH_AFTER,
};
use lunalux_timebase::{MockTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};
use support::ReplaySource;

/// The declared raster, and the smaller one the sender switches to.
const DECLARED: (u32, u32) = (64, 8);
const SMALLER: (u32, u32) = (32, 6);
/// What each raster's pixels are filled with.
const DECLARED_BYTE: u8 = 0x11;
const SMALLER_BYTE: u8 = 0x77;

const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x4d56_0016;
const TICKS_PER_FRAME: u32 = 1500;
const FIRST_TIMESTAMP: u32 = 90_000;
/// One declared row per packet (see `join_transient_bound.rs`); a smaller
/// raster's rows are shorter, so it packs two to a packet.
const PAYLOAD_BUDGET: usize = 175;
const PACKET_INTERVAL: Duration = Duration::from_micros(50);

fn config() -> ReceiverConfig {
    ReceiverConfig {
        name: "raster-shortfall".to_string(),
        bind: SocketAddrV4::new(Ipv4Addr::new(239, 1, 1, 16), 5004),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: Some(PAYLOAD_TYPE),
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width: DECLARED.0,
        height: DECLARED.1,
        frame_rate: Rational::new(60, 1),
        frame_pool_frames: 8,
        frame_queue_capacity: 4,
        packet_pool_buffers: 64,
        packet_buffer_bytes: 512,
        packet_queue_capacity: 256,
        declared_max_udp: None,
    }
}

/// A sender building one stream frame by frame, whatever raster each is.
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

    /// `count` frames at `raster`, every one of them whole.
    fn send(&mut self, raster: (u32, u32), count: u32) -> &mut Self {
        for _ in 0..count {
            let packets = self.frame_at(raster);
            self.packets.extend(packets);
        }
        self
    }

    /// `count` frames at `raster`, each missing one packet from its middle.
    fn send_lossy(&mut self, raster: (u32, u32), count: u32) -> &mut Self {
        for _ in 0..count {
            let mut packets = self.frame_at(raster);
            assert!(packets.len() > 2, "a middle packet to lose");
            packets.remove(packets.len() / 2);
            self.packets.extend(packets);
        }
        self
    }

    fn frame_at(&mut self, (width, height): (u32, u32)) -> Vec<Vec<u8>> {
        let fill = if (width, height) == DECLARED {
            DECLARED_BYTE
        } else {
            SMALLER_BYTE
        };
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
                timestamp: FIRST_TIMESTAMP + self.frame * TICKS_PER_FRAME,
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

/// What a run delivered: each frame's integrity, and whether any of its
/// bytes came from the smaller raster.
struct Run {
    stats: SessionStatsSnapshot,
    delivered: Vec<(FrameIntegrity, bool)>,
}

impl Run {
    fn any_inset(&self) -> bool {
        self.delivered.iter().any(|(_, inset)| *inset)
    }
}

fn run(sender: &Sender) -> Run {
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let source = ReplaySource::new(
        Arc::new(sender.packets.clone()),
        Arc::clone(&clock),
        PACKET_INTERVAL,
        FlowId(0),
    );
    let receiver = engine
        .add_receiver_with_source(config(), source, FlowId(0))
        .expect("session starts");

    let mut delivered = Vec::new();
    let mut look = |frame: lunalux_stream::VideoFrame| {
        assert_eq!(
            (frame.width, frame.height),
            DECLARED,
            "a frame always says the raster it was declared"
        );
        let inset = frame.data.contains(&SMALLER_BYTE);
        delivered.push((frame.integrity, inset));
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
    Run { stats, delivered }
}

/// The bench repro, route left alone: the right raster, then the smaller
/// one for good. No frame of it is shown, and the session names what is
/// arriving.
#[test]
fn a_smaller_picture_is_never_shown_and_is_named() {
    let short = RASTER_MISMATCH_AFTER + 5;
    let run = run(Sender::new().send(DECLARED, 5).send(SMALLER, short));
    let s = &run.stats;

    assert!(!run.any_inset(), "a stale inset reached the consumer");
    assert_eq!(s.frames_dropped_raster_mismatch, u64::from(short), "{s:#?}");
    assert_eq!(s.raster_mismatch, Some(SMALLER), "{s:#?}");
    assert_eq!(s.frames_completed, 5, "{s:#?}");
    // Not loss, and not a placement error: every packet arrived and fit.
    assert_eq!(s.packets_lost, 0, "{s:#?}");
    assert_eq!(s.placement_errors, 0, "{s:#?}");
    assert_eq!(s.frames_damaged, 0, "{s:#?}");
}

/// Fewer short frames than it takes to name the mismatch are still never
/// shown: the threshold decides when the reason is given, not whether the
/// inset is.
#[test]
fn a_short_run_is_withheld_before_it_is_named() {
    let short = RASTER_MISMATCH_AFTER - 1;
    let run = run(Sender::new().send(DECLARED, 3).send(SMALLER, short));
    let s = &run.stats;

    assert!(!run.any_inset(), "a stale inset reached the consumer");
    assert_eq!(s.frames_dropped_raster_mismatch, u64::from(short), "{s:#?}");
    assert_eq!(s.raster_mismatch, None, "named too soon: {s:#?}");
}

/// The sender goes back to the raster it was declared: the mismatch clears
/// on its first whole frame, and the picture comes back.
#[test]
fn the_right_raster_again_clears_it() {
    let short = RASTER_MISMATCH_AFTER + 2;
    let run = run(Sender::new()
        .send(DECLARED, 3)
        .send(SMALLER, short)
        .send(DECLARED, 4));
    let s = &run.stats;

    assert!(!run.any_inset(), "a stale inset reached the consumer");
    assert_eq!(s.raster_mismatch, None, "{s:#?}");
    assert_eq!(s.frames_completed, 7, "{s:#?}");
    assert_eq!(s.frames_dropped_raster_mismatch, u64::from(short), "{s:#?}");
}

/// Loss on a stream that is the right size is damage, shown as ever — a
/// frame with a hole in it is not evidence of a smaller raster.
#[test]
fn loss_on_the_right_raster_is_not_a_mismatch() {
    let run = run(Sender::new()
        .send(DECLARED, 2)
        .send_lossy(DECLARED, RASTER_MISMATCH_AFTER + 5)
        .send(DECLARED, 1));
    let s = &run.stats;

    assert_eq!(s.raster_mismatch, None, "{s:#?}");
    assert_eq!(s.frames_dropped_raster_mismatch, 0, "{s:#?}");
    assert_eq!(
        u64::from(RASTER_MISMATCH_AFTER + 5),
        s.frames_damaged,
        "{s:#?}"
    );
}

/// A short sender that is also losing packets: its damaged frames are not
/// shown either once it is known to be short, so a hole cannot sneak the
/// inset through.
#[test]
fn a_short_sender_losing_packets_is_still_never_shown() {
    let run = run(Sender::new()
        .send(DECLARED, 3)
        .send(SMALLER, RASTER_MISMATCH_AFTER)
        .send_lossy(SMALLER, 6));
    let s = &run.stats;

    assert!(!run.any_inset(), "a stale inset reached the consumer");
    assert_eq!(s.raster_mismatch, Some(SMALLER), "{s:#?}");
    assert_eq!(
        s.frames_dropped_raster_mismatch,
        u64::from(RASTER_MISMATCH_AFTER) + 6,
        "{s:#?}"
    );
}
