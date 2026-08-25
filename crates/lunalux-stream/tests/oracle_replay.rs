//! End-to-end receiver tests with no network and no real time: the oracle
//! pcap fixtures replayed through real sessions.
//!
//! Every packet here came off a Blackmagic 2110 IP Converter (see
//! `fixtures/bmd_1080p60_colorbars.md` for the capture provenance), and every
//! frame here came out of the same session code a live receiver runs — only
//! the packet source and the clock are substituted, through
//! [`lunalux_stream::PacketSource`] and `MockTimeBase`. That makes the results
//! *exact* rather than approximate: given these bytes, these frames and these
//! counters, every run, on every machine.
//!
//! The numbers asserted below are ground truth from the fixture sidecar (5
//! complete frames, 1920x1080, zero loss), not a previous run of this code.

mod support;

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::{
    Engine, FrameIntegrity, LatencySnapshot, RateEstimate, RateState, ReceiverConfig,
    SessionStatsSnapshot, VideoFrame,
};
use lunalux_timebase::{MediaTime, MockTimeBase, TimeBase};
use support::{Capture, FrameFacts, ReplaySource};

const PCAP: &str = "bmd_1080p60_colorbars.pcap";
const SDP: &str = "bmd_1080p60_colorbars.sdp";
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 10, 10, 1);
const PORT: u16 = 5004;

/// From the fixture's `.md` sidecar: the capture was trimmed to exactly five
/// whole frames, starting one packet past a marker so it opens on a clean
/// frame boundary.
const EXPECTED_FRAMES: usize = 5;

/// 1920 px / 480 px per packet = 4 packets per row, 1080 rows.
const PACKETS_PER_FRAME: usize = 4320;

/// The clock step per packet. A 1080p60 frame is 4320 packets in 16.67 ms, so
/// ~3.86 µs a packet is the real cadence; any fixed step would do, since the
/// point is only that the timing is a function of the capture.
const PACKET_INTERVAL: Duration = Duration::from_nanos(3_858);

/// Arrival→delivery latency this replay must produce, exactly. A frame's
/// `arrival` is its *first* packet's stamp and it is delivered when its
/// last packet has been processed, so the gap is the whole frame's worth
/// of packets bar one — a pure function of the capture and the step above,
/// which is what makes it assertable rather than merely plausible.
const EXPECTED_LATENCY_NS: u64 = (PACKETS_PER_FRAME as u64 - 1) * PACKET_INTERVAL.as_nanos() as u64;

/// Standard 100% 8-bar colour bars, left to right — the pattern the hardware
/// generator fed the capture. Textbook RGB values, independent of anything
/// this engine computes.
const EXPECTED_BARS: [(u8, u8, u8); 8] = [
    (255, 255, 255), // white
    (255, 255, 0),   // yellow
    (0, 255, 255),   // cyan
    (0, 255, 0),     // green
    (255, 0, 255),   // magenta
    (255, 0, 0),     // red
    (0, 0, 255),     // blue
    (0, 0, 0),       // black
];

/// The fixture's own SDP, mapped through the real configuration path, with
/// test-sized buffers.
fn config(frames: usize, queue: usize) -> Option<ReceiverConfig> {
    let sdp = String::from_utf8(support::read_fixture(SDP)?).expect("SDP is text");
    let parsed = lunalux_sdp::parse(&sdp).expect("fixture SDP parses");
    let config = ReceiverConfig::from_stream_description(&parsed.description)
        .expect("fixture SDP is receivable")
        .with_frame_buffers(frames, queue);
    Some(config)
}

fn capture() -> Option<Capture> {
    Some(Capture::read(&support::read_fixture(PCAP)?, GROUP, PORT))
}

/// Replay `payloads` through a real session, collecting what came out.
///
/// Returns every delivered frame's facts and the session's final counters,
/// read after the session thread has been joined so they are settled.
fn replay(
    payloads: Vec<Vec<u8>>,
    config: ReceiverConfig,
    mut on_frame: impl FnMut(&VideoFrame),
) -> (Vec<FrameFacts>, SessionStatsSnapshot) {
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let source = ReplaySource::new(
        Arc::new(payloads),
        Arc::clone(&clock),
        PACKET_INTERVAL,
        lunalux_net::FlowId(0),
    );
    let receiver = engine
        .add_receiver_with_source(config, source, lunalux_net::FlowId(0))
        .expect("session starts");

    let mut facts = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match receiver.frames().recv_timeout(Duration::from_millis(20)) {
            Some(frame) => {
                on_frame(&frame);
                facts.push(FrameFacts::of(&frame));
            }
            None => {
                if !receiver.frames().is_connected() {
                    // The session finished; take whatever is still queued.
                    while let Some(frame) = receiver.frames().try_recv() {
                        on_frame(&frame);
                        facts.push(FrameFacts::of(&frame));
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "the replay stalled");
            }
        }
    }
    engine.shutdown();
    (facts, receiver.stats())
}

#[test]
fn the_oracle_capture_delivers_five_complete_frames_with_exact_stats() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(8, 6) else { return };

    let packets = capture.len();
    let markers = capture.marker_indices();
    // Ground truth from the sidecar, re-derived from the bytes: five frames,
    // each ending in a marker packet, 4320 packets each.
    assert_eq!(markers.len(), EXPECTED_FRAMES, "marker packets per capture");
    assert_eq!(packets, EXPECTED_FRAMES * PACKETS_PER_FRAME);
    assert_eq!(
        *markers.last().unwrap(),
        packets - 1,
        "capture ends on a marker"
    );

    let (facts, stats) = replay(capture.payloads, config, |_| {});

    assert_eq!(facts.len(), EXPECTED_FRAMES, "frames delivered");
    for (i, frame) in facts.iter().enumerate() {
        assert_eq!(
            frame.integrity,
            FrameIntegrity::Complete,
            "frame {i}: {frame:?}"
        );
        assert_eq!(frame.index, i as u64, "frames arrive in order, once each");
        assert_eq!((frame.width, frame.height), (1920, 1080));
    }
    // Every frame is one 90 kHz frame period apart: 90000/60 = 1500 ticks.
    for pair in facts.windows(2) {
        assert_eq!(
            pair[1].rtp_time.wrapping_sub(pair[0].rtp_time),
            1500,
            "frame cadence in RTP time"
        );
    }
    // Arrival times come from the mock clock, so they are exact: frame n
    // started at packet n*4320 + 1 of the replay.
    for (i, frame) in facts.iter().enumerate() {
        let packet_number = (i * PACKETS_PER_FRAME + 1) as u32;
        assert_eq!(
            frame.arrival,
            MediaTime(packet_number as i64 * PACKET_INTERVAL.as_nanos() as i64),
            "frame {i} arrival"
        );
    }

    assert_eq!(
        stats,
        SessionStatsSnapshot {
            packets_placed: packets as u64,
            frames_completed: EXPECTED_FRAMES as u64,
            rx: lunalux_net::RxStatsSnapshot {
                packets: packets as u64,
                bytes: stats.rx.bytes,
                ..Default::default()
            },
            // Five frames is a sixteenth of a second: four frame periods
            // of baseline (the SDP's declared rate is what lets all four
            // be counted from the first gap onwards), which is nowhere
            // near enough to publish a ppm figure from — and the
            // estimator says so rather than extrapolating (M3-02).
            rate: RateEstimate {
                state: RateState::Settling,
                baseline_frames: EXPECTED_FRAMES as u64 - 1,
                ..Default::default()
            },
            latency: LatencySnapshot {
                samples: EXPECTED_FRAMES as u64,
                p50_ns: Some(EXPECTED_LATENCY_NS),
                p99_ns: Some(EXPECTED_LATENCY_NS),
                max_ns: Some(EXPECTED_LATENCY_NS),
                mean_ns: Some(EXPECTED_LATENCY_NS),
            },
            ..Default::default()
        },
        "every counter but the byte total is exact; nothing was lost, \
         discarded, late, duplicated or dropped"
    );
    assert!(stats.rx.bytes > 0);
}

#[test]
fn a_replayed_frame_really_is_the_colour_bars_the_generator_sent() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(8, 6) else { return };

    let mut checked = 0usize;
    let (facts, _stats) = replay(capture.payloads, config, |frame| {
        assert!(frame.is_complete());
        check_colour_bars(frame);
        checked += 1;
    });
    assert_eq!(facts.len(), EXPECTED_FRAMES);
    assert_eq!(checked, EXPECTED_FRAMES, "every frame was pixel-checked");
}

/// Decode the middle row of a frame and check the centre pixel of each colour
/// bar. This is the whole path — socket handoff, RTP parse, SRD placement,
/// pool buffer, delivery — proving it produced a picture, not just a byte
/// count.
fn check_colour_bars(frame: &VideoFrame) {
    use st2110_core::convert::{self, Rgb8};
    use st2110_core::pgroup::{self, PixelGroup};

    let row = frame
        .row(frame.height / 2)
        .expect("the middle row is in range");
    let mut pgroups = vec![PixelGroup::default(); frame.width as usize / 2];
    pgroup::unpack(row, &mut pgroups).expect("a full row of pgroups");
    let mut pixels = vec![Rgb8::default(); frame.width as usize];
    convert::pgroups_to_rgb8(&pgroups, &mut pixels);

    let bar_width = frame.width / EXPECTED_BARS.len() as u32;
    for (bar, expected) in EXPECTED_BARS.iter().enumerate() {
        let x = bar_width * bar as u32 + bar_width / 2;
        let px = pixels[x as usize];
        assert_eq!(
            (px.r, px.g, px.b),
            *expected,
            "frame {}: bar {bar} centre pixel",
            frame.index
        );
    }
}

#[test]
fn injected_loss_is_accounted_for_exactly_and_stalls_nothing() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(8, 6) else { return };

    let markers = capture.marker_indices();
    let frame_start = |frame: usize| {
        if frame == 0 {
            0
        } else {
            markers[frame - 1] + 1
        }
    };

    // Three different shapes of loss, in three different frames:
    //   frame 1: one packet from the middle of the picture;
    //   frame 2: its marker packet, so nothing announces the frame's end;
    //   frame 3: two adjacent packets, which is one gap, not two.
    let dropped = vec![
        frame_start(1) + 100,
        markers[2],
        frame_start(3) + 200,
        frame_start(3) + 201,
    ];
    let payloads = capture.without(&dropped);
    assert_eq!(payloads.len(), capture.len() - dropped.len());

    let (facts, stats) = replay(payloads, config, |_| {});

    assert_eq!(
        facts.len(),
        EXPECTED_FRAMES,
        "damaged frames are delivered, not dropped"
    );
    let integrity: Vec<FrameIntegrity> = facts.iter().map(|f| f.integrity).collect();
    assert_eq!(
        integrity,
        vec![
            FrameIntegrity::Complete,
            FrameIntegrity::Damaged { missing_packets: 1 },
            FrameIntegrity::Damaged { missing_packets: 1 },
            FrameIntegrity::Damaged { missing_packets: 2 },
            FrameIntegrity::Complete,
        ],
        "each frame reports exactly the loss injected into it"
    );
    for (i, frame) in facts.iter().enumerate() {
        assert_eq!(frame.index, i as u64, "still in order, still once each");
    }

    assert_eq!(
        stats,
        SessionStatsSnapshot {
            packets_placed: (capture.len() - dropped.len()) as u64,
            packets_lost: 4,
            loss_events: 3,
            last_loss: stats.last_loss,
            frames_completed: 2,
            frames_damaged: 3,
            rx: lunalux_net::RxStatsSnapshot {
                packets: (capture.len() - dropped.len()) as u64,
                bytes: stats.rx.bytes,
                ..Default::default()
            },
            // Checked below instead: injected loss moves the moment each
            // frame is finished by a packet or two, which is a fact about
            // the injection rather than about the counters this assertion
            // is pinning down.
            rate: stats.rate,
            latency: stats.latency,
            ..Default::default()
        },
        "loss is counted once, and nothing else is"
    );
    assert_eq!(
        stats.rate,
        RateEstimate {
            state: RateState::Settling,
            baseline_frames: EXPECTED_FRAMES as u64 - 1,
            ..Default::default()
        },
        "loss is not a media-timeline discontinuity: no resets, and still \
         nowhere near enough baseline to publish a rate"
    );
    assert_eq!(stats.latency.samples, EXPECTED_FRAMES as u64);
    assert_eq!(
        stats.latency.max_ns,
        Some(EXPECTED_LATENCY_NS),
        "the slowest frame still took one frame's worth of packets to arrive"
    );
    let last_loss = stats.last_loss.expect("a loss position is reported");
    assert_eq!(
        last_loss.missing, 2,
        "the last gap was frame 3's adjacent pair"
    );
}

#[test]
fn a_session_that_joins_mid_frame_drops_that_frame_rather_than_lie() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(8, 6) else { return };

    // Start three packets into the first frame: the session's very first
    // packet is then mid-row, and nothing in the sequence numbers can prove
    // what came before it.
    let joined_late: Vec<Vec<u8>> = capture.payloads[3..].to_vec();
    let (facts, stats) = replay(joined_late, config, |frame| {
        assert!(frame.is_complete(), "the frames after the join are whole");
    });

    assert_eq!(
        facts.len(),
        EXPECTED_FRAMES - 1,
        "the partial frame is not delivered"
    );
    assert_eq!(facts[0].index, 1, "frame 0 was assembled, then dropped");
    assert_eq!(stats.frames_dropped_partial_start, 1);
    assert_eq!(stats.frames_completed, 4);
    assert_eq!(stats.frames_damaged, 0);
    assert_eq!(stats.packets_lost, 0, "a mid-frame join is not loss");
    // The abandoned frame's remaining packets are counted, never silent.
    assert_eq!(
        stats.packets_dropped_no_frame,
        (PACKETS_PER_FRAME - 3) as u64
    );
    assert_eq!(
        stats.packets_placed,
        (capture.len() - PACKETS_PER_FRAME) as u64
    );
}

/// M4-15's finding: the join transient can cost more than the one frame
/// policy 6 already drops. Losing frame 0's marker on top of the mid-frame
/// join charges the boundary gap to frame 0's tail (M4-09's rule) and opens
/// frame 1 with an unproven head — a second frame the *same* join transient
/// reaches, which must land in the join counters rather than in
/// `frames_damaged`/`packets_lost`.
#[test]
fn a_join_transient_that_reaches_a_second_frame_costs_neither_health_counter() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(8, 6) else { return };

    let markers = capture.marker_indices();
    let payloads: Vec<Vec<u8>> = capture
        .without(&[markers[0]]) // frame 0's marker, never seen
        .into_iter()
        .skip(3) // and the session itself joins three packets late
        .collect();

    let (facts, stats) = replay(payloads, config, |_| {});

    assert_eq!(
        facts.len(),
        EXPECTED_FRAMES - 1,
        "frame 0 is not delivered, same as ever"
    );
    assert_eq!(stats.frames_dropped_partial_start, 1, "frame 0's own count");
    assert_eq!(facts[0].index, 1, "frame 1 is delivered, flagged");
    assert_eq!(
        facts[0].integrity,
        FrameIntegrity::Damaged { missing_packets: 0 },
        "frame 1's own packets all arrived; only its head is unproven"
    );
    for later in &facts[1..] {
        assert_eq!(
            later.integrity,
            FrameIntegrity::Complete,
            "the join is over by frame 2: {later:?}"
        );
    }

    assert_eq!(
        stats.frames_damaged, 0,
        "frame 1's damage is the join's cost, not the stream's: {stats:#?}"
    );
    assert_eq!(
        stats.packets_lost, 0,
        "the missing marker is the join's cost too: {stats:#?}"
    );
    assert_eq!(
        stats.frames_damaged_at_join, 1,
        "frame 1, and only frame 1: {stats:#?}"
    );
    assert_eq!(
        stats.packets_lost_at_join, 1,
        "frame 0's missing marker packet: {stats:#?}"
    );
    assert_eq!(stats.frames_completed, EXPECTED_FRAMES as u64 - 2);
}

#[test]
fn a_lagging_consumer_costs_only_its_own_session_frames() {
    let Some(capture) = capture() else { return };
    // The attentive session's queue holds more than the whole capture's worth
    // of frames, so nothing it receives can be lost to timing: if it misses a
    // frame, the session dropped it, not the test's scheduling.
    let Some(attentive_config) = config(8, 6) else {
        return;
    };
    // The lagging one holds two frames and reads none.
    let Some(lagging_config) = config(4, 2) else {
        return;
    };

    let payloads = Arc::new(capture.payloads);
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);

    let attentive = engine
        .add_receiver_with_source(
            attentive_config.with_name("attentive"),
            ReplaySource::new(
                Arc::clone(&payloads),
                Arc::clone(&clock),
                PACKET_INTERVAL,
                lunalux_net::FlowId(0),
            ),
            lunalux_net::FlowId(0),
        )
        .expect("session starts");
    // This one never reads a frame. Its queue fills, its pool would empty, and
    // its session must keep receiving anyway.
    let lagging = engine
        .add_receiver_with_source(
            lagging_config.with_name("lagging"),
            ReplaySource::new(
                Arc::clone(&payloads),
                Arc::clone(&clock),
                PACKET_INTERVAL,
                lunalux_net::FlowId(0),
            ),
            lunalux_net::FlowId(0),
        )
        .expect("session starts");
    assert_eq!(engine.session_count(), 2);

    let mut delivered = 0usize;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match attentive.frames().recv_timeout(Duration::from_millis(20)) {
            Some(frame) => {
                assert!(frame.is_complete(), "{:?}", frame.integrity);
                delivered += 1;
            }
            None => {
                if !attentive.frames().is_connected() {
                    while attentive.frames().try_recv().is_some() {
                        delivered += 1;
                    }
                    break;
                }
                assert!(Instant::now() < deadline, "the attentive session stalled");
            }
        }
    }

    // The lagging session is behind by construction; let it finish its replay
    // before reading its counters, so what they show is its own behaviour and
    // not where teardown happened to interrupt it.
    while lagging.frames().is_connected() {
        assert!(
            Instant::now() < deadline,
            "the lagging session never finished"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let stats = engine.shutdown();
    assert_eq!(stats.len(), 2);
    let attentive_stats = attentive.stats();
    let lagging_stats = lagging.stats();

    assert_eq!(
        delivered, EXPECTED_FRAMES,
        "the attentive consumer saw every frame"
    );
    assert_eq!(attentive_stats.frames_dropped(), 0);
    assert_eq!(attentive_stats.frames_completed, EXPECTED_FRAMES as u64);

    // The lagging session assembled every frame too — it never stalled, it
    // just could not deliver — and said so in its counters.
    assert_eq!(lagging_stats.frames_completed, EXPECTED_FRAMES as u64);
    assert_eq!(lagging_stats.packets_placed, payloads.len() as u64);
    assert_eq!(
        lagging_stats.frames_dropped_consumer,
        (EXPECTED_FRAMES - lagging.frames().capacity()) as u64,
        "everything above its queue depth was evicted, newest-wins"
    );
    assert_eq!(
        lagging_stats.packets_lost, 0,
        "a slow consumer is not packet loss"
    );
    // And the frames it did keep are the newest ones.
    let kept: Vec<u64> = std::iter::from_fn(|| lagging.frames().try_recv())
        .map(|f| f.index)
        .collect();
    assert_eq!(kept, vec![3, 4]);
}

#[test]
fn packets_for_another_flow_are_ignored_not_misplaced() {
    let Some(capture) = capture() else { return };
    let Some(config) = config(4, 2) else { return };

    // The source labels its packets flow 1; the session serves flow 0. This is
    // what a shared RX thread looks like from a session's point of view.
    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let payloads = Arc::new(capture.payloads[..PACKETS_PER_FRAME].to_vec());
    let source = ReplaySource::new(
        Arc::clone(&payloads),
        clock,
        PACKET_INTERVAL,
        lunalux_net::FlowId(1),
    );
    let receiver = engine
        .add_receiver_with_source(config, source, lunalux_net::FlowId(0))
        .expect("session starts");

    let deadline = Instant::now() + Duration::from_secs(60);
    while receiver.frames().is_connected() {
        assert!(Instant::now() < deadline, "the session never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
    engine.shutdown();

    let stats = receiver.stats();
    assert!(
        receiver.frames().try_recv().is_none(),
        "no frames from another flow"
    );
    assert_eq!(stats.packets_ignored_flow, PACKETS_PER_FRAME as u64);
    assert_eq!(stats.packets_placed, 0);
    assert_eq!(stats.frames_completed, 0);
}
