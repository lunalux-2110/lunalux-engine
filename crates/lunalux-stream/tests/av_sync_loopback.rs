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

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_ports::free_ports;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioReceiverConfig, AudioSessionStatsSnapshot, AudioSource, AvSync, AvSyncSnapshot, Engine,
    PairingBasis, ReceiverConfig, RtcpReceiverConfig, RtcpStatsSnapshot, SenderConfig,
    SenderStatsSnapshot, SessionStatsSnapshot,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::audio::AudioFormat;
use st2110_core::format::{Colorimetry, VideoFormat};

/// Sets the stop flag when dropped, so a panic inside `thread::scope` still
/// stops the producer: the scope joins every thread before it re-raises a
/// panic, and a producer nobody stops is a test that never ends (TEST-07:
/// `c_abi_audio` held a gate for 17 minutes at 102 % CPU that way).
struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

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

/// TEST-04: `the_mediaclk_fallback_measures_the_same_stream_the_same_way`'s
/// own warm-up. It is already isolated by `.config/nextest.toml`'s
/// `threads-required` — reserving every test-thread before it starts — but
/// that reservation cannot preempt a neighbour still finishing as it opens,
/// only stop new ones from joining. This gives that boundary strictly more
/// room to clear before statistics reset, at double [`WARMUP`]'s cost
/// (extra ~1s, this test only) rather than by loosening what it accepts.
const MEDIACLK_FALLBACK_WARMUP: Duration = Duration::from_millis(2_000);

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

/// How far a second [`AvSync`], fed exactly the same packets but never shown
/// a Sender Report, disagreed with the one reading the reports.
///
/// The disagreement is taken packet by packet, over steady state, so
/// nothing about the network or the scheduler is in it: both see the same
/// RTP timestamp and the same arrival stamp, and differ only in how they
/// turn the timestamp into a sender instant.
#[derive(Debug, Clone, Copy)]
struct Agreement {
    /// The basis the second one paired by — `MediaClk`, if the fallback
    /// engaged at all.
    basis: Option<PairingBasis>,
    /// The worst `|fallback skew − Sender Report skew|` seen, ns.
    worst_ns: i64,
    /// How many packets both had a skew for.
    samples: u64,
}

impl Agreement {
    fn new() -> Self {
        Self {
            basis: None,
            worst_ns: 0,
            samples: 0,
        }
    }

    fn observe(&mut self, reports: &AvSync, fallback: &AvSync) {
        let (reports, fallback) = (reports.snapshot(), fallback.snapshot());
        self.basis = fallback.basis;
        if reports.basis != Some(PairingBasis::SenderReports) {
            return;
        }
        if let (Some(by_reports), Some(by_fallback)) = (reports.skew_ns, fallback.skew_ns) {
            self.worst_ns = self.worst_ns.max((by_fallback - by_reports).abs());
            self.samples += 1;
        }
    }
}

/// A description rewritten before a second [`AvSync`] reads it: the
/// identity for the honest fallback, a lie for a fault it must catch.
type Rewrite<'a> = &'a dyn Fn(&str) -> String;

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
    /// One per rewrite `run_loopback` was given, in order.
    fallbacks: Vec<Agreement>,
    seconds: f64,
    sdp: String,
}

/// One run: a sender with both essences on loopback, two media receivers
/// and an RTCP receiver configured from the sender's own description, and
/// the skew between them measured for `duration` after the warm-up.
///
/// Each of `fallbacks` gets an [`AvSync`] of its own, built from the
/// description as that rewrite leaves it, fed every packet the main one is
/// fed and never a Sender Report — so it pairs by `mediaclk`, and its
/// [`Agreement`] with the main one is measured on the same packets.
fn run_loopback(
    width: u32,
    height: u32,
    duration: Duration,
    warmup: Duration,
    rtcp_interval_ns: u64,
    fallbacks: &[Rewrite],
) -> Run {
    let port = free_ports(4);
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
    let mut seconds: Vec<(AvSync, Agreement)> = fallbacks
        .iter()
        .map(|rewrite| {
            let told = lunalux_sdp::parse(&rewrite(&sdp)).expect("the rewrite still parses");
            (
                AvSync::from_stream_description(&told.description).expect("both essences"),
                Agreement::new(),
            )
        })
        .collect();

    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let (whole_run, steady) = std::thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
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
                for (fallback, agreement) in &mut seconds {
                    fallback.note_video(&frame);
                    if warmed {
                        agreement.observe(&sync, fallback);
                    }
                }
            }
            while let Some(packet) = audio.audio().try_recv() {
                sync.note_audio(&packet);
                for (fallback, agreement) in &mut seconds {
                    fallback.note_audio(&packet);
                    if warmed {
                        agreement.observe(&sync, fallback);
                    }
                }
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        stop.store(true, Ordering::Release);
        producer.join().expect("the producer finished");
        (whole_run, sync.snapshot())
    });

    let elapsed = started.elapsed().as_secs_f64();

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
        fallbacks: seconds
            .into_iter()
            .map(|(_, agreement)| agreement)
            .collect(),
        seconds: elapsed,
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
    let run = run_loopback(
        64,
        4,
        Duration::from_secs(2),
        WARMUP,
        FAST_RTCP_INTERVAL_NS,
        &[],
    );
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

/// How far the `mediaclk` fallback may disagree with the Sender Reports
/// about the same packet — the property the fallback exists to have.
///
/// Both are fed the same RTP timestamp and the same arrival stamp, so
/// arrival jitter, the scheduler and the socket layer cancel exactly and
/// are not in this number at all. What is left is each basis's own
/// arithmetic for "which sender instant is this timestamp": a report's NTP
/// reading against the media clock at the moment the report was made,
/// versus the description's `direct=` offset. On a sender that states both
/// honestly they differ by how far apart the report took its two readings,
/// and by nothing else.
///
/// What that leaves, measured (TEST-01, prawnstar): 13–19 µs worst over
/// ~2 100 packets, and it is two things, both stated rather than tuned:
///
/// - **An RTP timestamp is an integer.** A report's `rtp_time` is the
///   media clock floored to a tick — 11.1 µs of video at 90 kHz, 20.8 µs
///   of audio at 48 kHz — while its NTP reading is nanoseconds. So the
///   report basis can place each essence up to one tick off where
///   `direct=` places it: 32 µs together, at most, on any machine.
/// - **The reports' reference clock is the wallclock** (ADR 0014), which
///   NTP slews against the media clock. Between one essence's report and
///   the other's (at most one report interval, 250 ms here) that moves the
///   two bases apart by the slew rate times the interval: a few µs at the
///   few ppm a disciplined clock usually runs, 125 µs at NTP's 500 ppm
///   ceiling.
///
/// 100 µs covers the first in full and the second up to ~270 ppm, on any
/// OS — the same bound on macOS and Linux, because neither term is about
/// the scheduler. And it is 10x inside the smallest fault the check has to
/// catch: one audio packet's worth of offset is 1 ms, one video frame's
/// 16.7 ms (see the test).
///
/// It was not always this small. The sender used to take a report's NTP
/// reading afresh but its RTP time from a `now` read earlier in the send
/// loop, which added 34 µs on an idle Mac and more on a loaded one; that is
/// fixed in `sender.rs` (`Core::report_instant`), and was found by this
/// comparison.
///
/// Before TEST-01 this compared two *separate* 2 s streams — two
/// independent real-time measurements, each good to a few hundred µs —
/// against the 500 µs that bounds *one* of them, and failed about one run
/// in three on the-brain and under load on a Mac (the means landed 580–650
/// µs apart), with every other counter clean. That was the scheduler, not
/// the fallback.
const BASIS_AGREEMENT_NS: i64 = 100_000;

/// One video frame at 60 fps in the 90 kHz media clock, and one audio
/// packet at 1 ms in the 48 kHz one: the size of the two faults the
/// agreement check has to catch.
const ONE_FRAME_TICKS: u32 = 1_500;
const ONE_PACKET_TICKS: u32 = 48;

/// A description whose `m=` section of `kind` declares its `direct=` offset
/// `ticks` later than the sender actually uses — a fallback reading it puts
/// every packet of that essence at the wrong instant.
fn offset_lie(sdp: &str, kind: &str, ticks: u32) -> String {
    let mut out = String::new();
    let mut in_kind = false;
    for line in sdp.split_inclusive('\n') {
        if let Some(media) = line.strip_prefix("m=") {
            in_kind = media.starts_with(kind);
        }
        if in_kind && line.starts_with("a=mediaclk:direct=0") {
            out.push_str(&line.replacen("direct=0", &format!("direct={ticks}"), 1));
        } else {
            out.push_str(line);
        }
    }
    assert_ne!(
        out, sdp,
        "the {kind} section declares no direct=0 to lie about"
    );
    out
}

/// The `mediaclk` fallback puts every packet at the same sender instant
/// the Sender Reports do — measured on the *same* packets, in one run — and
/// a fallback told a wrong offset is caught.
///
/// Three fallbacks ride along with one stream: the honest one, and two fed
/// a description that lies about one essence's `direct=` offset — video by
/// one frame, audio by one packet, the two sizes of mistake a broken
/// fallback would make. The first must agree with the reports to within
/// [`BASIS_AGREEMENT_NS`]; the other two must disagree by their lie, so the
/// check is known to bite.
#[test]
fn the_mediaclk_fallback_measures_the_same_stream_the_same_way() {
    let honest = |sdp: &str| sdp.to_string();
    let video_a_frame_off = |sdp: &str| offset_lie(sdp, "video", ONE_FRAME_TICKS);
    let audio_a_packet_off = |sdp: &str| offset_lie(sdp, "audio", ONE_PACKET_TICKS);
    let run = run_loopback(
        64,
        4,
        Duration::from_secs(2),
        MEDIACLK_FALLBACK_WARMUP,
        FAST_RTCP_INTERVAL_NS,
        &[&honest, &video_a_frame_off, &audio_a_packet_off],
    );
    report("64x4p60 + L24 tone, skew via Sender Reports", &run);
    assert_clean(&run);
    assert_eq!(run.sync.basis, Some(PairingBasis::SenderReports));

    let [agreed, frame_off, packet_off] = [run.fallbacks[0], run.fallbacks[1], run.fallbacks[2]];
    println!(
        "\n  fallback vs sender reports, same packets: honest {} ns worst over {} packets | \
         video a frame off {} ns | audio a packet off {} ns",
        agreed.worst_ns, agreed.samples, frame_off.worst_ns, packet_off.worst_ns
    );
    for agreement in [agreed, frame_off, packet_off] {
        assert_eq!(
            agreement.basis,
            Some(PairingBasis::MediaClk),
            "{agreement:?}"
        );
        assert!(
            agreement.samples > 100,
            "too few packets compared: {agreement:?}"
        );
    }
    assert!(
        agreed.worst_ns <= BASIS_AGREEMENT_NS,
        "the two bases put the same packet {} ns apart, over the {BASIS_AGREEMENT_NS} ns they \
         may: {agreed:?}",
        agreed.worst_ns
    );

    // The check bites: each lie shows up as itself. A frame is 16.7 ms and
    // a packet 1 ms; each must land within the same bound of its size.
    let frame_ns = i64::from(ONE_FRAME_TICKS) * 1_000_000_000 / 90_000;
    let packet_ns = i64::from(ONE_PACKET_TICKS) * 1_000_000_000 / 48_000;
    for (lie, size) in [(frame_off, frame_ns), (packet_off, packet_ns)] {
        assert!(
            lie.worst_ns > BASIS_AGREEMENT_NS && (lie.worst_ns - size).abs() <= BASIS_AGREEMENT_NS,
            "a fallback told an offset {size} ns wrong was not caught as {size} ns wrong: {lie:?}"
        );
    }
}

/// A sender that emits no RTCP at all — the one the fallback exists for —
/// is paired by its description.
///
/// What this adds to the test above is only that the fallback *engages*:
/// with no control port declared and no report ever arriving, [`AvSync`]
/// pairs by `mediaclk` and measures. Its accuracy is the test above's claim
/// (same packets, same instants as the reports) together with
/// [`a_senders_two_essences_are_measured_against_each_other`]'s (the reports
/// against the description) — not a second real-time run compared with a
/// first, which is what flaked.
#[test]
fn a_sender_with_no_rtcp_is_paired_by_its_description() {
    let snapshot = run_fallback(Duration::from_secs(2), WARMUP);
    println!("\n  no RTCP: {snapshot}");
    assert!(
        snapshot.samples > 100,
        "too few measurements: {snapshot:#?}"
    );
    assert!(snapshot.mean_ns.is_some(), "{snapshot:#?}");
}

/// The same run, with no RTCP session at all: [`AvSync`] must fall back to
/// the shared `mediaclk` the description declares.
fn run_fallback(duration: Duration, warmup: Duration) -> AvSyncSnapshot {
    let port = free_ports(4);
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
        let _stop_on_unwind = StopOnDrop(&stop);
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
    snapshot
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
        &[],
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
