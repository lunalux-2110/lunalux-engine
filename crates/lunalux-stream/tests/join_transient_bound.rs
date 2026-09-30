//! M4-15's bound on the joining state.
//!
//! `oracle_replay.rs` proves the join transient can span more than the one
//! frame policy 6 already drops — but its fixture is five frames, nowhere
//! near enough to run the transient past its bound and prove the *other*
//! half of the policy: a stream that never produces one clean frame must
//! not get to hide real, ongoing loss behind "still joining" forever. This
//! generates its own synthetic stream so it can run for as many frames as
//! that needs.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{FlowId, InterfaceSelector};
use lunalux_sdp::model::Rational;
use lunalux_stream::{Engine, FrameIntegrity, ReceiverConfig};
use lunalux_timebase::{MockTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};
use support::ReplaySource;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 4;
const PAYLOAD_TYPE: u8 = 96;
const SSRC: u32 = 0x4315_0064;
const TICKS_PER_FRAME: u32 = 1500;
const FIRST_TIMESTAMP: u32 = 90_000;
/// One packet per row: 2 bytes of extended sequence number + a 6-byte SRD
/// header + 160 bytes of row leaves too little left for a second header
/// plus a pixel group, same budget `live_loopback.rs` uses for the same
/// geometry.
const PAYLOAD_BUDGET: usize = 175;
const PACKET_INTERVAL: Duration = Duration::from_micros(50);

/// However many frames `MAX_JOINING_FRAMES` (`session.rs`, private) allows:
/// this run has to comfortably clear it in both directions without pinning
/// the exact private constant down, so it never needs updating in lockstep
/// with a tuning change there.
const FRAMES: u32 = 100;

fn config() -> ReceiverConfig {
    ReceiverConfig {
        name: "join-bound".to_string(),
        bind: SocketAddrV4::new(Ipv4Addr::new(239, 1, 1, 1), 5004),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: Some(PAYLOAD_TYPE),
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width: WIDTH,
        height: HEIGHT,
        frame_rate: Rational::new(60, 1),
        frame_pool_frames: 8,
        frame_queue_capacity: 4,
        packet_pool_buffers: 64,
        packet_buffer_bytes: 512,
        packet_queue_capacity: 256,
        declared_max_udp: None,
    }
}

/// One synthetic frame's packets: one per scan row, marker on the last.
/// Content is irrelevant here — this test is about accounting, not pixels.
fn packets_for_frame(frame: u32, sequence: &mut u32) -> Vec<Vec<u8>> {
    let pixels = vec![0u8; scanline::frame_bytes(WIDTH, HEIGHT).expect("valid geometry")];
    let mut packetizer =
        Packetizer::new(WIDTH, HEIGHT, false, &pixels, PAYLOAD_BUDGET).expect("packetizer");
    let mut payload = [0u8; PAYLOAD_BUDGET];
    let mut packets = Vec::new();
    while let Some(built) = packetizer
        .next_into(*sequence, &mut payload)
        .expect("payload fits its budget")
    {
        let header = RtpHeader {
            marker: built.is_last,
            payload_type: PAYLOAD_TYPE,
            sequence_number: *sequence as u16,
            timestamp: FIRST_TIMESTAMP + frame * TICKS_PER_FRAME,
            ssrc: SSRC,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let mut packet = vec![0u8; 1500];
        let len = st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
            .expect("RTP packet fits");
        packet.truncate(len);
        packets.push(packet);
        *sequence = sequence.wrapping_add(1);
    }
    packets
}

/// `FRAMES` frames, each missing its own first (row-0) packet: every one of
/// them fails `starts_at_image_origin`, so a session that never stopped
/// "joining" would abandon every single one of them forever.
fn stream_that_never_starts_at_origin() -> Vec<Vec<u8>> {
    let mut sequence = 0u32;
    let mut payloads = Vec::new();
    for frame in 0..FRAMES {
        let mut packets = packets_for_frame(frame, &mut sequence);
        packets.remove(0);
        payloads.extend(packets);
    }
    payloads
}

#[test]
fn ongoing_loss_past_the_bound_is_counted_as_loss_not_swallowed() {
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let source = ReplaySource::new(
        Arc::new(stream_that_never_starts_at_origin()),
        Arc::clone(&clock),
        PACKET_INTERVAL,
        FlowId(0),
    );
    let receiver = engine
        .add_receiver_with_source(config(), source, FlowId(0))
        .expect("session starts");

    let mut damaged_delivered = 0u64;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match receiver.frames().recv_timeout(Duration::from_millis(20)) {
            Some(frame) => {
                assert_eq!(
                    frame.integrity,
                    FrameIntegrity::Damaged { missing_packets: 1 },
                    "every frame here is missing exactly its own row 0"
                );
                damaged_delivered += 1;
            }
            None => {
                if !receiver.frames().is_connected() {
                    while receiver.frames().try_recv().is_some() {
                        damaged_delivered += 1;
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "the replay stalled");
            }
        }
    }
    let stats = engine.stop_session(receiver.id()).expect("was running");

    // Never one clean frame in `FRAMES` tries: every one of them is a
    // casualty of "still joining" until the bound gives up on that ever
    // resolving.
    assert_eq!(stats.frames_completed, 0);

    // The bound tripped: some frames were absorbed as the join's cost, and
    // — the property this test exists to prove — some later ones were not,
    // landing in the ordinary health counters instead.
    assert!(
        stats.frames_dropped_partial_start > 0,
        "no frame was ever treated as still joining: {stats:#?}"
    );
    assert!(
        stats.frames_dropped_partial_start < FRAMES as u64,
        "every frame was absorbed as the join's cost — the bound never tripped: {stats:#?}"
    );
    assert!(
        stats.frames_damaged > 0,
        "loss that outlasted the join must still count as damage: {stats:#?}"
    );
    assert!(
        stats.packets_lost > 0,
        "loss that outlasted the join must still count as loss: {stats:#?}"
    );

    // Conserved: every frame is exactly one of "still joining", "counted for
    // real", or the one frame in flight when the source ran dry. Every frame
    // here is damaged (each is short its own row 0), so per the reassembler's
    // own delivery-timing policy none of them closes on its own marker —
    // each waits for the *next* frame's first packet to confirm no straggler
    // is coming, which the true last frame never gets; teardown flushes it
    // instead (policy 7, already correct, out of scope here — M4-15 is only
    // about the frames that policy did not already cover).
    assert_eq!(
        stats.frames_dropped_partial_start
            + stats.frames_damaged
            + stats.frames_damaged_at_teardown,
        FRAMES as u64,
        "{stats:#?}"
    );
    // Every frame here fails `starts_at_image_origin` (its own row 0 is the
    // one packet missing), so none of them is ever the "started clean, but
    // damaged elsewhere" case `frames_damaged_at_join` exists for — that
    // shape is `oracle_replay.rs`'s job to prove. Here, a join-phase frame
    // is abandoned outright (never delivered) and a past-the-bound one is
    // delivered damaged, so what got delivered is exactly `frames_damaged`
    // plus the one frame teardown flushed.
    assert_eq!(stats.frames_damaged_at_join, 0, "{stats:#?}");
    // The synthetic source hands packets to the session far faster than
    // this thread's `recv_timeout` polling loop can keep up (there is no
    // real pacing here, only a mock clock), so the bounded delivery queue
    // legitimately evicts some of what was sent before this test reads it
    // — `frames_dropped_consumer` already accounts for exactly that.
    assert_eq!(
        stats.frames_damaged + stats.frames_damaged_at_teardown,
        damaged_delivered + stats.frames_dropped_consumer,
        "{stats:#?}"
    );
    // One missing packet — its own row 0 — per frame, except the very first
    // the assembler ever saw: nothing proves what came before that one, so
    // ratified policy charges it no gap at all (frame-model.md: "nothing
    // proves what preceded a mid-stream join").
    assert_eq!(
        stats.packets_lost_at_join + stats.packets_lost,
        FRAMES as u64 - 1,
        "{stats:#?}"
    );

    engine.shutdown();
}
