//! Our 2110-30 sender into our 2110-30 receiver, over a real socket.
//!
//! The M5-01a acceptance: a tone goes out of `Engine::add_sender_with_audio`
//! and comes back out of `AudioReceiver::audio()`, and every sample of it is
//! the sample that was sent. Deliberately the *whole* path — sample
//! generation, packing, RTP, the M4-01 burst pacer, loopback, the RX thread,
//! sequence accounting, and delivery — with three things being asserted and
//! worth keeping apart:
//!
//! - **Samples.** Every packet that arrives must carry exactly the audio the
//!   generator produced for its position. The tone is a pure function of
//!   absolute sample frame, so the consumer can recompute what *should* be
//!   in a packet from that packet's own RTP timestamp and compare. Nothing
//!   is taken on trust from the sender's side of the process.
//! - **The declaration.** The receiver is configured from the *sender's own
//!   generated SDP*, so a mistake in what the sender says about itself is a
//!   mistake in what the receiver does. For 2110-30 that is a sharper test
//!   than for video: channel count and packet time appear nowhere in the
//!   packets, so a wrong `a=rtpmap` produces plausible-looking audio at the
//!   wrong rate rather than an error.
//! - **The counters.** Zero lost, zero damaged, nothing unexplained, on both
//!   sides — which is the acceptance criterion in the brief, stated as the
//!   numbers rather than as an impression.
//!
//! # Running the acceptance case
//!
//! It is `#[ignore]`d because it takes [`ACCEPTANCE_SECS`]. **Always in
//! `--release`** — the report prints its build profile so a debug number can
//! never be mistaken for a measurement.
//!
//! ```text
//! cargo test --release -p lunalux-stream --test audio_loopback -- --ignored --nocapture
//! ```

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_ports::free_ports;
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioConfig, AudioReceiverConfig, AudioSessionStatsSnapshot, AudioSource, Engine, SenderConfig,
    SenderStatsSnapshot,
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

/// The brief's acceptance duration for the loopback tone, inside the
/// project's 45-second cap on any run a session starts.
const ACCEPTANCE_SECS: u64 = 30;

/// How long the consumer keeps draining after the sender stops, so packets
/// in flight are counted where they belong.
const SETTLE: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------
// The tone, as a pure function of position
// ---------------------------------------------------------------------

/// A 1 kHz sine at half of digital full scale, channel 1 in antiphase —
/// the same waveform `st2110-core`'s golden vectors pin, and the same one
/// `lunalux-pattern`'s `tone` generates.
///
/// It is written twice on purpose: once here, and once in the tool. A
/// generator the test imported from the sender would be a test of nothing
/// but whether the code equals itself. This one is transcribed from the
/// formula in `crates/st2110-core/tests/vectors/README.md`, which is the
/// specification both implementations answer to.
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

    /// Channel 0's sample at absolute sample frame `at`.
    ///
    /// Reduced modulo the sample rate before the sine, which is exact for a
    /// whole number of hertz: 1000 cycles fit into 48 000 samples with
    /// nothing left over, so the phase at `at` and at `at % 48_000` are the
    /// same phase — and an f64 sine of a number that never exceeds 2π·1000
    /// keeps every bit of its precision however long the stream runs.
    fn at(&self, at: u64) -> i32 {
        let n = (at % u64::from(self.sample_rate)) as f64;
        let phase = 2.0 * std::f64::consts::PI * 1000.0 * n / f64::from(self.sample_rate);
        (0.5 * self.full_scale * phase.sin()).round() as i32
    }

    /// What a packet beginning at `at` must contain, interleaved.
    fn expect_into(&self, at: u64, samples: &mut [i32]) {
        let channels = self.channels as usize;
        for (frame, chunk) in samples.chunks_mut(channels).enumerate() {
            let value = self.at(at + frame as u64);
            for (c, slot) in chunk.iter_mut().enumerate() {
                *slot = if c % 2 == 0 { value } else { -value };
            }
        }
    }
}

impl AudioSource for Tone {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        self.expect_into(at, samples);
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

/// Bind a plain socket so datagrams sent there are not refused.
///
/// Loopback unicast is unforgiving in a way a multicast group is not: a
/// closed port answers with ICMP port unreachable, and the sender's
/// connected socket reports that as a failed `send` on its next packet. A
/// test that sends RTCP to a port nobody holds is measuring the absence of
/// a listener, not the sender.
fn bind_sink(port: u16) -> UdpSocket {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("the port is free")
}

/// Everything both ends have to say once a run is over.
fn report(
    label: &str,
    seconds: f64,
    tx: &SenderStatsSnapshot,
    rx: &AudioSessionStatsSnapshot,
    verified: u64,
) {
    let profile = if cfg!(debug_assertions) {
        "debug (NOT a measurement)"
    } else {
        "release"
    };
    println!("\n=== {label} — {seconds:.1} s, {profile} ===");
    println!(
        "  sender    packets queued {}  payload {} B  drops {}  rtcp {}",
        tx.packets_queued,
        tx.payload_bytes,
        tx.packets_dropped(),
        tx.rtcp_reports
    );
    println!(
        "  sender    late {} (max {} ns)  send-errors {}",
        tx.tx.packets_late, tx.tx.late_ns_max, tx.tx.drops_send_error
    );
    println!(
        "  receiver  delivered {}  verified {verified}  audio {:.3} s",
        rx.packets_delivered,
        rx.delivered_ns(48_000) as f64 / 1e9
    );
    println!(
        "  receiver  lost {} (net {})  recovered {}  reordered {}  duplicates {}",
        rx.packets_lost,
        rx.packets_lost_net(),
        rx.packets_recovered,
        rx.packets_reordered,
        rx.packets_duplicate
    );
    println!(
        "  receiver  payload-errors {}  parse-errors {}  no-buffer {}  consumer-drops {}  \
         rx-drops {}",
        rx.payload_errors,
        rx.parse_errors_rtp,
        rx.packets_dropped_no_buffer,
        rx.packets_dropped_consumer,
        rx.rx.drops()
    );
    println!(
        "  receiver  join-loss {}  resyncs {}  latency p50 {:?} p99 {:?}",
        rx.packets_lost_at_join, rx.sequence_resyncs, rx.latency.p50_ns, rx.latency.p99_ns
    );
}

struct Run {
    tx: SenderStatsSnapshot,
    rx: AudioSessionStatsSnapshot,
    /// Packets whose samples were recomputed from their own RTP timestamp
    /// and found identical.
    verified: u64,
    /// Packets whose RTP timestamp was exactly the previous one plus its
    /// sample count.
    contiguous: u64,
    sdp: String,
    seconds: f64,
}

/// One run: start a sender with an audio essence, configure an audio
/// receiver from the sender's own SDP, and verify every packet that comes
/// back for `duration`.
/// One second of 1 ms packets queued for the consumer, and a pool that can
/// fill that queue with the session still holding buffers of its own.
const LOOPBACK_QUEUE_PACKETS: usize = 1000;
const LOOPBACK_POOL_PACKETS: usize = 2 * LOOPBACK_QUEUE_PACKETS;

fn run_loopback(config: SenderConfig, duration: Duration) -> Run {
    let format = config.audio.as_ref().expect("an audio essence").format;
    // The offset the description declares as `a=mediaclk:direct=`, so the
    // consumer can turn a packet's RTP timestamp back into the absolute
    // sample frame the generator was asked about. That round trip — from
    // what the sender *said* rather than from what the sender *did* — is
    // the point of configuring the receiver from the SDP.
    let rtp_offset = config.audio.as_ref().expect("an audio essence").rtp_offset;
    let tone = Tone::new(&format);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    // The sender first. An audio-only sender starts emitting as soon as its
    // thread runs — there is no first frame to wait for — so the receiver
    // will see the stream a few packets in, which is exactly the join
    // transient `packets_lost_at_join` exists for.
    let sender = engine
        .add_sender_with_audio(config, Box::new(tone))
        .expect("sender starts");
    let sdp = sender.sdp();

    // Somebody has to be listening on every RTCP port — see `bind_sink`.
    let _video_rtcp = sender.rtcp_port().map(bind_sink);
    let _audio_rtcp = sender.audio().and_then(|a| a.rtcp_port).map(bind_sink);

    let parsed = lunalux_sdp::parse(&sdp).expect("our own SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "the sender's own description warns our own parser: {:?}\n{sdp}",
        parsed.warnings
    );
    let receiver_config = AudioReceiverConfig::from_stream_description(&parsed.description)
        .expect("what we send, we can receive")
        // A second of queue rather than the default 128 ms (TEST-05). The
        // consumer below is this test's own thread, the one thread in the
        // run at ordinary priority — the sender, its pacer and the receive
        // session all hold real-time reservations — and it verifies every
        // sample against the generator in a debug build. Starved past
        // 128 ms on a loaded machine, the newest-wins queue evicts a packet
        // and the run reads as broken audio when the wire was perfect. The
        // default is right for a real consumer and is the product's own
        // business; this test is about the audio, sample for sample.
        .with_audio_buffers(LOOPBACK_POOL_PACKETS, LOOPBACK_QUEUE_PACKETS);
    let receiver = engine
        .add_audio_receiver(receiver_config)
        .expect("receiver binds and starts");

    let sender_id = sender.id();
    let started = Instant::now();
    let mut expected = vec![0i32; format.channels as usize * 64];
    let mut got = vec![0i32; expected.len()];
    let mut verified = 0u64;
    let mut contiguous = 0u64;
    let mut previous_end: Option<u32> = None;

    let mut check = |frame: &lunalux_stream::AudioFrame,
                     verified: &mut u64,
                     contiguous: &mut u64,
                     previous_end: &mut Option<u32>| {
        let samples = frame.samples();
        assert!(
            samples <= expected.len(),
            "packet larger than any configured"
        );
        // The position this packet claims, read off its own RTP timestamp
        // against the stream's declared offset — nothing from the sender's
        // side of the process is used here.
        let at = u64::from(frame.rtp_time.wrapping_sub(rtp_offset));
        tone.expect_into(at, &mut expected[..samples]);
        frame
            .unpack_into(&mut got[..samples])
            .expect("a delivered packet unpacks");
        assert_eq!(
            got[..samples],
            expected[..samples],
            "packet at rtp {} is not the audio the generator made for it",
            frame.rtp_time
        );
        *verified += 1;
        if let Some(end) = previous_end {
            if *end == frame.rtp_time {
                *contiguous += 1;
            }
        }
        *previous_end = Some(frame.rtp_time_end());
    };

    while started.elapsed() < duration {
        let Some(frame) = receiver.audio().recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        check(&frame, &mut verified, &mut contiguous, &mut previous_end);
    }
    let seconds = started.elapsed().as_secs_f64();

    // Stop the sender before draining, so anything still in flight is
    // counted where it belongs rather than as loss.
    let tx = engine.stop_sender(sender_id).expect("sender was running");
    let settle = Instant::now();
    while settle.elapsed() < SETTLE {
        let Some(frame) = receiver.audio().recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        check(&frame, &mut verified, &mut contiguous, &mut previous_end);
    }
    let rx = engine
        .stop_audio_session(receiver.id())
        .expect("receiver was running");

    Run {
        tx,
        rx,
        verified,
        contiguous,
        sdp,
        seconds,
    }
}

fn audio_only_config(port: u16) -> SenderConfig {
    SenderConfig::audio_only(AudioConfig::new(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        port,
    )))
    .expect("an L24 48 kHz stereo tone is sendable")
    .with_name("loopback-tone")
}

/// Everything that must be true of a clean audio run, in one place so the
/// short case and the acceptance case cannot drift apart.
fn assert_clean(run: &Run, min_packets: u64) {
    let tx = &run.tx;
    assert_eq!(tx.packets_dropped(), 0, "{tx:#?}");
    assert_eq!(tx.packetize_errors, 0, "{tx:#?}");
    assert_eq!(tx.rtcp_dropped, 0, "{tx:#?}");
    assert!(!tx.has_unexplained_drops(), "{tx:#?}");

    let rx = &run.rx;
    assert!(
        rx.packets_delivered >= min_packets,
        "too little audio arrived: {rx:#?}"
    );
    assert_eq!(rx.packets_lost_net(), 0, "{rx:#?}");
    assert_eq!(rx.payload_errors, 0, "{rx:#?}");
    assert_eq!(rx.parse_errors_rtp, 0, "{rx:#?}");
    assert_eq!(rx.packets_dropped_no_buffer, 0, "{rx:#?}");
    assert_eq!(rx.packets_duplicate, 0, "{rx:#?}");
    assert_eq!(rx.sequence_resyncs, 0, "{rx:#?}");
    assert_eq!(rx.rx.drops(), 0, "{rx:#?}");
    assert_eq!(rx.rx.truncated, 0, "{rx:#?}");
    assert!(!rx.has_unexplained_drops(), "{rx:#?}");

    // Every delivered packet was checked against the generator, and every
    // one after the first followed its predecessor without a gap.
    assert_eq!(run.verified, rx.packets_delivered, "{rx:#?}");
    assert_eq!(
        run.contiguous,
        rx.packets_delivered.saturating_sub(1),
        "the delivered audio is not one continuous stretch: {rx:#?}"
    );
}

// ---------------------------------------------------------------------
// The always-on case
// ---------------------------------------------------------------------

/// A tone, end to end, in two seconds: the same code path as the
/// acceptance run, at a length CI can afford on every commit.
#[test]
fn an_audio_sender_feeds_an_audio_receiver_sample_for_sample() {
    let port = free_ports(4);
    let run = run_loopback(audio_only_config(port), Duration::from_secs(2));
    report(
        "2110-30 L24/48k/2ch loopback tone",
        run.seconds,
        &run.tx,
        &run.rx,
        run.verified,
    );

    // 1 ms packets for two seconds; allow generously for the join.
    assert_clean(&run, 1500);
    assert!(
        run.tx.rtcp_reports >= 1,
        "no Sender Report went out for the audio essence: {:#?}",
        run.tx
    );
    // The declaration is what a receiver on another machine would be
    // handed, and for 2110-30 it is very nearly everything.
    assert!(run.sdp.contains("a=rtpmap:97 L24/48000/2"), "{}", run.sdp);
    assert!(run.sdp.contains("a=ptime:1"), "{}", run.sdp);
    assert!(!run.sdp.contains("m=video"), "{}", run.sdp);
}

/// L16, because the only difference between the two formats is the byte
/// packing and that is exactly the sort of thing that is right in unit
/// tests and wrong on a wire.
#[test]
fn an_l16_essence_round_trips_too() {
    let port = free_ports(4);
    let format = AudioFormat::new(st2110_core::audio::SampleFormat::L16, 48_000, 2)
        .expect("a sendable format");
    let config = SenderConfig::audio_only(
        AudioConfig::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).with_format(format),
    )
    .expect("sendable")
    .with_name("loopback-tone-l16");

    let run = run_loopback(config, Duration::from_secs(2));
    report(
        "2110-30 L16/48k/2ch loopback tone",
        run.seconds,
        &run.tx,
        &run.rx,
        run.verified,
    );
    assert_clean(&run, 1500);
    assert!(run.sdp.contains("a=rtpmap:97 L16/48000/2"), "{}", run.sdp);
    // 48 stereo L16 sample frames is 192 bytes, not 288.
    let mean_payload = run.tx.payload_bytes / run.tx.packets_queued.max(1);
    assert_eq!(mean_payload, 192, "{:#?}", run.tx);
}

/// Video and audio from one sender, on one media clock. Phase 1 does not
/// measure the skew between them — that is M5-01b's, and it needs the RTCP
/// Sender Report reader — but it does assert the arrangement works: both
/// essences on the wire at once, both receivable from one description,
/// neither one's packets disturbing the other's.
#[test]
fn a_sender_emits_both_essences_from_one_description() {
    let port = free_ports(4);
    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        64,
        4,
        Rational::new(60, 1),
    )
    .expect("a small stream is sendable")
    .with_name("loopback-av")
    .with_default_audio();

    let format = config.audio.as_ref().expect("configured").format;
    let tone = Tone::new(&format);
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let queue_capacity = config.frame_queue_capacity;
    let sender = engine
        .add_sender_with_audio(config, Box::new(tone))
        .expect("sender starts");
    let sdp = sender.sdp();
    let _video_rtcp = sender.rtcp_port().map(bind_sink);
    let _audio_rtcp = sender.audio().and_then(|a| a.rtcp_port).map(bind_sink);

    let parsed = lunalux_sdp::parse(&sdp).expect("our own SDP parses");
    assert!(parsed.warnings.is_empty(), "{:?}\n{sdp}", parsed.warnings);
    let video_config = lunalux_stream::ReceiverConfig::from_stream_description(&parsed.description)
        .expect("the video half is receivable");
    let audio_config = AudioReceiverConfig::from_stream_description(&parsed.description)
        .expect("and so is the audio half");
    let video = engine.add_receiver(video_config).expect("video receiver");
    let audio = engine
        .add_audio_receiver(audio_config)
        .expect("audio receiver");

    // A producer for the video essence: the audio essence has none by
    // design, and a sender with no frames would emit no video at all — the
    // audio would still flow, which is correct and is not what this test is
    // about.
    let started = Instant::now();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (video_frames, audio_packets) = std::thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        let producer = scope.spawn(|| {
            let mut number = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                let Some(mut buf) = sender.acquire() else {
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                };
                buf.fill_mut().fill((number % 251) as u8 + 1);
                while sender.queued() >= queue_capacity {
                    if stop.load(std::sync::atomic::Ordering::Acquire) {
                        return number;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                sender.submit(buf);
                number += 1;
            }
            number
        });

        let mut video_frames = 0u64;
        let mut audio_packets = 0u64;
        while started.elapsed() < Duration::from_secs(3) {
            while video.frames().try_recv().is_some() {
                video_frames += 1;
            }
            while audio.audio().try_recv().is_some() {
                audio_packets += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        producer.join().expect("the producer finished");
        (video_frames, audio_packets)
    });

    let sender_stats = engine
        .stop_sender(sender.id())
        .expect("the sender was running");
    let video_stats = engine
        .stop_session(video.id())
        .expect("the video receiver was running");
    let audio_stats = engine
        .stop_audio_session(audio.id())
        .expect("the audio receiver was running");

    println!("\n=== 64x4p60 + L24 tone, one sender ===");
    println!("  video frames {video_frames}  audio packets {audio_packets}");
    println!("  sender {sender_stats:#?}");
    println!("  video  {video_stats:#?}");
    println!("  audio  {audio_stats:#?}");

    assert!(
        video_frames > 30,
        "the video essence stopped: {video_stats:#?}"
    );
    assert!(
        audio_packets > 1000,
        "the audio essence stopped: {audio_stats:#?}"
    );
    assert!(!sender_stats.has_unexplained_drops(), "{sender_stats:#?}");
    assert_eq!(audio_stats.packets_lost_net(), 0, "{audio_stats:#?}");
    assert_eq!(audio_stats.payload_errors, 0, "{audio_stats:#?}");
    assert!(!audio_stats.has_unexplained_drops(), "{audio_stats:#?}");
    assert_eq!(video_stats.packets_lost, 0, "{video_stats:#?}");
    assert_eq!(video_stats.frames_damaged, 0, "{video_stats:#?}");

    // The two essences are declared as one description with one reference
    // clock, which is the arrangement M5-01b's pairing will read.
    assert_eq!(parsed.description.media.len(), 2, "{sdp}");
    assert_eq!(sdp.matches("a=mediaclk:direct=0").count(), 2, "{sdp}");
}

// ---------------------------------------------------------------------
// The acceptance run
// ---------------------------------------------------------------------

/// The M5-01a acceptance, in full: a 2110-30 tone sent and received on
/// loopback for 30 seconds, zero lost, zero damaged, stats clean.
#[test]
#[ignore = "takes 30 s; run in --release for the acceptance record"]
fn the_acceptance_run_is_thirty_seconds_of_clean_tone() {
    let port = free_ports(4);
    let run = run_loopback(
        audio_only_config(port),
        Duration::from_secs(ACCEPTANCE_SECS),
    );
    report(
        "M5-01a acceptance: 30 s 2110-30 tone on loopback",
        run.seconds,
        &run.tx,
        &run.rx,
        run.verified,
    );

    // 1000 packets a second; allow for the join and for the machine.
    assert_clean(&run, ACCEPTANCE_SECS * 950);
    assert!(
        run.tx.rtcp_reports >= ACCEPTANCE_SECS - 2,
        "Sender Reports are not arriving at the declared interval: {:#?}",
        run.tx
    );
    println!(
        "\nACCEPTANCE: {} packets, {:.3} s of audio, 0 lost, 0 damaged, {} verified sample-for-sample",
        run.rx.packets_delivered,
        run.rx.delivered_ns(48_000) as f64 / 1e9,
        run.verified
    );
}
