//! One sender's video and audio, measured against each other over a real
//! socket — the M5-01b acceptance.
//!
//! Everything in the chain is the real thing: the sender packetizes both
//! essences onto one media clock and emits a Sender Report for each, the
//! reports go out on the control ports, an [`RtcpReceiverSession`] reads
//! them, two independent media sessions deliver the essences, and
//! [`AvSync`] puts the two RTP timelines on one axis and says how far
//! apart they are. Nothing is mocked and nothing is shared between the two
//! essences except the clock and the socket layer — which is the point.
//!
//! # What the number means, and what it does not
//!
//! The skew is the difference between the two essences' *delays*: how long
//! after the instant a packet claims to be from it reached us. Positive is
//! audio late. See `lunalux_stream::avsync`'s module docs for why both
//! clock epochs cancel out of that subtraction, which is what makes the
//! measurement possible at all with no PTP anywhere.
//!
//! On loopback the network contributes almost nothing, so what this
//! actually measures is **the sender's own relative timing of its two
//! essences**. That is the useful thing to pin down first: a skew that
//! appears on a real network can then be attributed to the network,
//! because this says what the sender contributed.
//!
//! # Running the acceptance case
//!
//! ```text
//! cargo test --release -p lunalux-stream --test av_sync_loopback -- --ignored --nocapture
//! ```

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioReceiverConfig, AudioSessionStatsSnapshot, AudioSource, AvSync, AvSyncSnapshot, Engine,
    PairingBasis, ReceiverConfig, RtcpReceiverConfig, RtcpStatsSnapshot, SenderConfig,
    SenderStatsSnapshot, SessionStatsSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::audio::AudioFormat;
use st2110_core::format::{Colorimetry, VideoFormat};

/// The brief's acceptance duration — and the project's cap on any run a
/// session starts unattended, which is the same number.
///
/// The warm-up is *inside* it, not on top of it: a 45 s measurement after
/// a 2.5 s warm-up would be a 47.5 s run, and the cap is on the run.
const ACCEPTANCE_SECS: u64 = 45;

/// How long a measurement ignores before it starts counting.
///
/// Two things have to have happened: the media sessions' join transients
/// have to be over (frame-model.md's lifecycle rule — M4-15 measured ours
/// at 3–5 ms plus IGMP), and at least one Sender Report has to have arrived
/// for *each* essence. Statistics are reset at the end of it rather than
/// samples being filtered, so the mean is a mean of steady state and says
/// so — and the warm-up's own mean is reported beside it, because a figure
/// that moves a lot between the two has not settled.
///
/// The always-on tests shorten the Sender Report interval so this can be a
/// second rather than three; the acceptance run uses the shipped default
/// and waits for it.
const WARMUP: Duration = Duration::from_millis(1_000);
const ACCEPTANCE_WARMUP: Duration = Duration::from_millis(2_500);

/// Sender Report interval for the always-on tests: four a second instead of
/// the shipped one, purely so a CI run does not spend three seconds waiting
/// for its first pair of reports. It changes what is *measured* not at all —
/// a report states a clock reading, and stating it more often does not make
/// the reading different — and it exercises the reader harder.
const FAST_RTCP_INTERVAL_NS: u64 = 250_000_000;

/// How long the consumer keeps draining after the sender stops.
const SETTLE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// The tone, transcribed from the golden vectors' sidecar
// ---------------------------------------------------------------------

/// The same waveform `st2110-core`'s golden vectors pin and
/// `lunalux-pattern` generates, written here rather than imported for the
/// reason `audio_loopback.rs` states: a generator taken from the sender
/// would make this a test of whether the code equals itself.
#[derive(Clone, Copy)]
struct Tone {
    sample_rate: u32,
    channels: u16,
    full_scale: f64,
}

impl Tone {
    fn new(format: &AudioFormat) -> Self {
        Self {
            sample_rate: format.sample_rate,
            channels: format.channels,
            full_scale: format.sample.full_scale() as f64,
        }
    }
}

impl AudioSource for Tone {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        let channels = self.channels as usize;
        for (frame, chunk) in samples.chunks_mut(channels).enumerate() {
            let n = ((at + frame as u64) % u64::from(self.sample_rate)) as f64;
            let phase = 2.0 * std::f64::consts::PI * 1000.0 * n / f64::from(self.sample_rate);
            let value = (0.5 * self.full_scale * phase.sin()).round() as i32;
            for (c, slot) in chunk.iter_mut().enumerate() {
                *slot = if c % 2 == 0 { value } else { -value };
            }
        }
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

/// A run of consecutive free UDP ports. The sender wants four at fixed
/// offsets from the first (video RTP, video RTCP, audio RTP, audio RTCP).
fn free_port_run(count: u16) -> u16 {
    for _ in 0..64 {
        let probe =
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind probe socket");
        let port = probe.local_addr().expect("probe has an address").port();
        drop(probe);
        if port.checked_add(count).is_none() {
            continue;
        }
        let all_free = (0..count).all(|offset| {
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + offset)).is_ok()
        });
        if all_free {
            return port;
        }
    }
    panic!("no run of {count} free ports on this host");
}

struct Run {
    tx: SenderStatsSnapshot,
    video: SessionStatsSnapshot,
    audio: AudioSessionStatsSnapshot,
    rtcp: RtcpStatsSnapshot,
    /// The measurement over steady state, after [`WARMUP`].
    sync: AvSyncSnapshot,
    /// The same measurement including the warm-up, for comparison: a
    /// figure that moves a lot between the two is a figure that has not
    /// settled.
    whole_run: AvSyncSnapshot,
    seconds: f64,
    sdp: String,
}

/// One run: a sender with both essences on loopback, two media receivers
/// and an RTCP receiver configured from the sender's own description, and
/// the skew between them measured for `duration` after the warm-up.
fn run_loopback(
    width: u32,
    height: u32,
    duration: Duration,
    warmup: Duration,
    rtcp_interval_ns: u64,
) -> Run {
    let port = free_port_run(4);
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        width,
        height,
        Rational::new(60, 1),
    )
    .expect("a sendable stream")
    .with_name("av-sync-loopback")
    .with_default_audio()
    .with_rtcp_interval_ns(rtcp_interval_ns);

    let format = config.audio.as_ref().expect("configured").format;
    let queue_capacity = config.frame_queue_capacity;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_sender_with_audio(config, Box::new(Tone::new(&format)))
        .expect("sender starts");
    let sdp = sender.sdp();

    let parsed = lunalux_sdp::parse(&sdp).expect("our own SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "the sender's own description warns our own parser: {:?}\n{sdp}",
        parsed.warnings
    );

    // Everything the receive side knows comes out of this one file — which
    // is what makes this a test of the *description* as much as of the
    // code: a wrong `a=rtcp:` port, a wrong clock rate or a missing
    // `mediaclk` would show up here as no measurement rather than as a
    // wrong one.
    let video_config =
        ReceiverConfig::from_stream_description(&parsed.description).expect("video receivable");
    let audio_config = AudioReceiverConfig::from_stream_description(&parsed.description)
        .expect("audio receivable");
    let rtcp_config = RtcpReceiverConfig::from_stream_description(&parsed.description)
        .expect("the description is readable")
        .expect("both essences declare a control port");
    assert_eq!(rtcp_config.streams.len(), 2, "{sdp}");

    let video = engine.add_receiver(video_config).expect("video receiver");
    let audio = engine
        .add_audio_receiver(audio_config)
        .expect("audio receiver");
    let mut rtcp = engine
        .add_rtcp_receiver(rtcp_config)
        .expect("rtcp receiver binds both control ports");

    let mut sync = AvSync::from_stream_description(&parsed.description)
        .expect("a description with both essences");

    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let (whole_run, steady) = std::thread::scope(|scope| {
        // The video essence needs a producer; the audio essence is pulled
        // from its generator by the session thread and needs none.
        let producer = scope.spawn(|| {
            let mut number = 0u64;
            while !stop.load(Ordering::Acquire) {
                let Some(mut buf) = sender.acquire() else {
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                };
                buf.fill_mut().fill((number % 251) as u8 + 1);
                while sender.queued() >= queue_capacity {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                sender.submit(buf);
                number += 1;
            }
        });

        let mut warmed = false;
        let mut whole_run = sync.snapshot();
        while started.elapsed() < warmup + duration {
            if !warmed && started.elapsed() >= warmup {
                whole_run = sync.snapshot();
                sync.reset_statistics();
                warmed = true;
            }
            rtcp.drain_into(&mut sync);
            while let Some(frame) = video.frames().try_recv() {
                sync.note_video(&frame);
            }
            while let Some(packet) = audio.audio().try_recv() {
                sync.note_audio(&packet);
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        stop.store(true, Ordering::Release);
        producer.join().expect("the producer finished");
        (whole_run, sync.snapshot())
    });

    let seconds = started.elapsed().as_secs_f64();

    // Stop the sender first, then drain, so packets in flight are counted
    // where they belong rather than as loss.
    let tx = engine.stop_sender(sender.id()).expect("sender was running");
    let settle = Instant::now();
    while settle.elapsed() < SETTLE {
        while video.frames().try_recv().is_some() {}
        while audio.audio().try_recv().is_some() {}
        std::thread::sleep(Duration::from_millis(5));
    }
    let rtcp_stats = rtcp.stats();
    let video_stats = engine.stop_session(video.id()).expect("video was running");
    let audio_stats = engine
        .stop_audio_session(audio.id())
        .expect("audio was running");

    Run {
        tx,
        video: video_stats,
        audio: audio_stats,
        rtcp: rtcp_stats,
        sync: steady,
        whole_run,
        seconds,
        sdp,
    }
}

fn report(label: &str, run: &Run) {
    let profile = if cfg!(debug_assertions) {
        "debug (NOT a measurement)"
    } else {
        "release"
    };
    println!("\n=== {label} — {:.1} s, {profile} ===", run.seconds);
    println!("  {}", run.sync);
    println!(
        "  skew      last {:?} ms  mean {:?} ms  declared {:.3} ms  unaccounted {:?} ns",
        run.sync.skew_ms(),
        run.sync.mean_ms(),
        run.sync.expected_ns as f64 / 1e6,
        run.sync.departure_ns(),
    );
    println!(
        "  skew      min {:?} ns  max {:?} ns  samples {}",
        run.sync.min_ns, run.sync.max_ns, run.sync.samples
    );
    println!(
        "  warm-up   mean {:?} ms over {} samples (steady state excludes this)",
        run.whole_run.mean_ms(),
        run.whole_run.samples
    );
    println!(
        "  rtcp      reports video {} audio {}  no-report {}  parse-errors {}  rx-drops {}",
        run.rtcp.reports_video,
        run.rtcp.reports_audio,
        run.rtcp.packets_without_report,
        run.rtcp.parse_errors,
        run.rtcp.rx.drops()
    );
    println!(
        "  sender    queued {}  drops {}  late {}  rtcp {}/{} dropped",
        run.tx.packets_queued,
        run.tx.packets_dropped(),
        run.tx.tx.packets_late,
        run.tx.rtcp_reports,
        run.tx.rtcp_dropped
    );
    println!(
        "  video     frames {}  damaged {}  lost {}  rx-drops {}",
        run.video.frames_completed,
        run.video.frames_damaged,
        run.video.packets_lost,
        run.video.rx.drops()
    );
    println!(
        "  audio     packets {}  lost(net) {}  payload-errors {}  rx-drops {}",
        run.audio.packets_delivered,
        run.audio.packets_lost_net(),
        run.audio.payload_errors,
        run.audio.rx.drops()
    );
}

/// Everything that must be true of a clean two-essence run, in one place so
/// the short case and the acceptance case cannot drift apart.
fn assert_clean(run: &Run) {
    assert!(!run.tx.has_unexplained_drops(), "{:#?}", run.tx);
    assert_eq!(run.tx.rtcp_dropped, 0, "{:#?}", run.tx);

    assert_eq!(run.audio.packets_lost_net(), 0, "{:#?}", run.audio);
    assert_eq!(run.audio.payload_errors, 0, "{:#?}", run.audio);
    assert!(!run.audio.has_unexplained_drops(), "{:#?}", run.audio);

    // frame-model.md's ratified reading of "is this stream healthy", spelled
    // out because `SessionStatsSnapshot` deliberately has no opinion —
    // Probe's exit-code policy is the reference, and this is it applied.
    assert_eq!(run.video.packets_lost, 0, "{:#?}", run.video);
    assert_eq!(run.video.frames_damaged, 0, "{:#?}", run.video);
    assert_eq!(run.video.frames_dropped_no_buffer, 0, "{:#?}", run.video);
    assert_eq!(run.video.sequence_resyncs, 0, "{:#?}", run.video);
    assert_eq!(run.video.placement_errors, 0, "{:#?}", run.video);
    assert_eq!(run.video.rx.drops(), 0, "{:#?}", run.video);

    assert_eq!(run.rtcp.parse_errors, 0, "{:#?}", run.rtcp);
    assert!(!run.rtcp.has_unexplained_drops(), "{:#?}", run.rtcp);
    assert!(
        run.rtcp.reports_video > 0,
        "no video SR read: {:#?}",
        run.rtcp
    );
    assert!(
        run.rtcp.reports_audio > 0,
        "no audio SR read: {:#?}",
        run.rtcp
    );
}

/// How far the measurement may sit from what the sender's own description
/// accounts for.
///
/// The expected skew is not zero and `AvSync` knows why: a 2110-30 packet's
/// RTP timestamp is the instant of its **first** sample, no sender can emit
/// a millisecond of audio before that millisecond exists, and our
/// description declares `a=ptime:1` and no `TROFF`. So one packet time of
/// audio lead-in is what the sender has *said* it does, and
/// `AvSyncSnapshot::departure_ns` is the part of the measurement it has
/// not — which is the only part that could be a sync fault.
///
/// The 500 µs allowance is for the measurement, not for the stream. On the
/// Darwin BPF receive path an `rx_time` is the timebase read once per read
/// batch (M3-04), so a sparse flow's stamps sit later than a dense flow's
/// by up to the poll cadence, and pairing a 1 ms audio flow with a
/// multi-hundred-packet-per-frame video flow puts that difference straight
/// into the skew. The always-on cases use a raster small enough that both
/// taps are sparse; see the SESSION-NOTES for the measured progression.
const SKEW_TOLERANCE_NS: i64 = 500_000;

fn assert_in_sync(run: &Run) {
    let s = &run.sync;
    assert_eq!(
        s.basis,
        Some(PairingBasis::SenderReports),
        "the reports were read but not used: {s:#?}"
    );
    assert!(s.samples > 100, "too few measurements: {s:#?}");
    assert_eq!(
        s.expected_ns, 1_000_000,
        "a=ptime:1 with no TROFF is one packet time of declared lead-in: {s:#?}"
    );

    let departure = s.departure_ns().expect("a basis means a measurement");
    assert!(
        departure.abs() <= SKEW_TOLERANCE_NS,
        "{departure} ns of the measured skew is not accounted for by the description, over the \
         {SKEW_TOLERANCE_NS} ns this run allows: {s:#?}"
    );
}

// ---------------------------------------------------------------------
// The always-on case
// ---------------------------------------------------------------------

/// The whole chain in a few seconds: the same code path as the acceptance
/// run, at a length CI can afford on every commit.
#[test]
fn a_senders_two_essences_are_measured_against_each_other() {
    let run = run_loopback(64, 4, Duration::from_secs(2), WARMUP, FAST_RTCP_INTERVAL_NS);
    report("64x4p60 + L24 tone, skew via Sender Reports", &run);
    assert_clean(&run);
    assert_in_sync(&run);

    // The description is what a receiver on another machine is handed, and
    // it is where every input to this measurement came from.
    assert_eq!(
        run.sdp.matches("a=mediaclk:direct=0").count(),
        2,
        "{}",
        run.sdp
    );
    assert_eq!(run.sdp.matches("a=rtcp:").count(), 2, "{}", run.sdp);
}

/// The same measurement with the Sender Reports thrown away, so the
/// `mediaclk` fallback is exercised against a sender we know the answer
/// for. The two bases must agree — that is the whole claim the fallback
/// makes.
#[test]
fn the_mediaclk_fallback_measures_the_same_stream_the_same_way() {
    let run = run_loopback(64, 4, Duration::from_secs(2), WARMUP, FAST_RTCP_INTERVAL_NS);
    report("64x4p60 + L24 tone, skew via Sender Reports", &run);
    assert_clean(&run);
    let with_reports = run.sync.mean_ns.expect("a measurement");

    // Re-run the pairing offline is not possible — the arrival stamps are
    // gone with the frames — so this runs a second stream and compares the
    // two means. They are measurements of the same sender doing the same
    // thing, so they must agree to well inside the tolerance.
    let fallback = run_fallback(Duration::from_secs(2), WARMUP);
    println!(
        "\n  via sender reports {with_reports} ns   via mediaclk {fallback} ns   difference {} ns",
        fallback - with_reports
    );
    assert!(
        (fallback - with_reports).abs() <= SKEW_TOLERANCE_NS,
        "the two bases disagree: {with_reports} ns vs {fallback} ns"
    );
}

/// The same run, with no RTCP session at all: [`AvSync`] must fall back to
/// the shared `mediaclk` the description declares.
fn run_fallback(duration: Duration, warmup: Duration) -> i64 {
    let port = free_port_run(4);
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        64,
        4,
        Rational::new(60, 1),
    )
    .expect("a sendable stream")
    .with_name("av-sync-mediaclk")
    .with_default_audio()
    // No control ports at all: this is the sender the fallback exists for.
    .with_rtcp_port(None);

    let format = config.audio.as_ref().expect("configured").format;
    let queue_capacity = config.frame_queue_capacity;
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_sender_with_audio(config, Box::new(Tone::new(&format)))
        .expect("sender starts");
    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("parses");

    let video = engine
        .add_receiver(ReceiverConfig::from_stream_description(&parsed.description).unwrap())
        .expect("video receiver");
    let audio = engine
        .add_audio_receiver(
            AudioReceiverConfig::from_stream_description(&parsed.description).unwrap(),
        )
        .expect("audio receiver");
    let mut sync =
        AvSync::from_stream_description(&parsed.description).expect("both essences declared");

    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let snapshot = std::thread::scope(|scope| {
        let producer = scope.spawn(|| {
            let mut number = 0u64;
            while !stop.load(Ordering::Acquire) {
                let Some(mut buf) = sender.acquire() else {
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                };
                buf.fill_mut().fill((number % 251) as u8 + 1);
                while sender.queued() >= queue_capacity {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                sender.submit(buf);
                number += 1;
            }
        });
        let mut warmed = false;
        while started.elapsed() < warmup + duration {
            if !warmed && started.elapsed() >= warmup {
                sync.reset_statistics();
                warmed = true;
            }
            while let Some(frame) = video.frames().try_recv() {
                sync.note_video(&frame);
            }
            while let Some(packet) = audio.audio().try_recv() {
                sync.note_audio(&packet);
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        stop.store(true, Ordering::Release);
        producer.join().expect("the producer finished");
        sync.snapshot()
    });
    engine.shutdown();

    assert_eq!(
        snapshot.basis,
        Some(PairingBasis::MediaClk),
        "a sender with no RTCP must be paired by its description: {snapshot:#?}"
    );
    assert_eq!(snapshot.video_reports, 0, "{snapshot:#?}");
    snapshot.mean_ns.expect("a measurement")
}

// ---------------------------------------------------------------------
// The acceptance run
// ---------------------------------------------------------------------

/// The M5-01b acceptance: 45 s of video and audio from one sender, skew
/// measured through the Sender Reports, zero loss on either essence.
#[test]
#[ignore = "takes 45 s; run in --release for the acceptance record"]
fn the_acceptance_run_is_forty_five_seconds_of_measured_sync() {
    let run = run_loopback(
        1920,
        1080,
        Duration::from_secs(ACCEPTANCE_SECS) - ACCEPTANCE_WARMUP,
        ACCEPTANCE_WARMUP,
        lunalux_stream::DEFAULT_RTCP_INTERVAL_NS,
    );
    report("M5-01b acceptance: 1080p60 + L24 tone on loopback", &run);
    assert_clean(&run);
    assert_in_sync(&run);
    assert!(
        run.rtcp.reports_video >= ACCEPTANCE_SECS - 5,
        "Sender Reports are not arriving at the declared interval: {:#?}",
        run.rtcp
    );

    let s = &run.sync;
    println!(
        "\nACCEPTANCE: {} skew samples over {:.1} s, mean {:.3} ms ({:.3} ms of it declared, \
         {:.3} ms unaccounted), range {:.3}..{:.3} ms, \
         {} video frames and {} audio packets, 0 lost on either essence",
        s.samples,
        run.seconds,
        s.mean_ns.unwrap() as f64 / 1e6,
        s.expected_ns as f64 / 1e6,
        s.departure_ns().unwrap() as f64 / 1e6,
        s.min_ns.unwrap() as f64 / 1e6,
        s.max_ns.unwrap() as f64 / 1e6,
        run.video.frames_completed,
        run.audio.packets_delivered,
    );
}
