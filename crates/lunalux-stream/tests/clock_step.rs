//! N-15: a sender survives the clock stepping under it.
//!
//! Measured on the bench (2026-09-27): a pattern started before the host's
//! PTP follower locked sent at 1.17 Gb/s for ~4 s, and when the lock
//! stepped the host clock the sender's rate went to 0 with the process
//! alive. The host PTP clock reads the raw host clock until its first lock
//! and grandmaster time after it — a month *backwards* on that bench — so
//! a sender anchored before the lock waited for a deadline on a timeline
//! the clock had left.
//!
//! These tests run a real sender into loopback on a real clock that a
//! test can step, and hold it to keeping its cadence through the step
//! either way — video frames *and* the audio grid, which stepped forward
//! would otherwise owe a month of packets at line rate.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{Chroma, CodecPlugin};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{AudioConfig, CodedSenderConfig, Delivery, Engine, SenderConfig};
use lunalux_timebase::{
    ClockQuality, ClockState, GrandmasterId, MediaTime, SystemTimeBase, TimeBase,
};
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

/// What the bench's step looked like: raw host clock (~3.0e15 ns) to
/// grandmaster time (~1.1e14 ns).
const A_MONTH_NS: i64 = 2_900_000_000_000_000;

/// The host clock plus an offset the test moves — the host PTP clock at
/// its first lock, or a follower stepping. `raw_clock_ns` is the host's
/// and never steps, exactly like `lunalux_ptp_clock::HostTimeBase`.
struct SteppableClock {
    host: SystemTimeBase,
    offset: AtomicI64,
    locked: bool,
}

impl SteppableClock {
    fn new(locked: bool) -> Arc<SteppableClock> {
        Arc::new(SteppableClock {
            host: SystemTimeBase::new(),
            // A grandmaster's arbitrary timescale, as PTP-01 measured it.
            offset: AtomicI64::new(if locked { 24_031_000_000_000 } else { 0 }),
            locked,
        })
    }

    fn step(&self, ns: i64) {
        self.offset.fetch_add(ns, Ordering::Relaxed);
    }
}

impl TimeBase for SteppableClock {
    fn now(&self) -> MediaTime {
        MediaTime(self.host.now().0 + self.offset.load(Ordering::Relaxed))
    }

    fn quality(&self) -> ClockQuality {
        if !self.locked {
            return ClockQuality::free_running("test-host");
        }
        ClockQuality {
            state: ClockState::Locked,
            est_error: Some(Duration::from_micros(50)),
            source: "test-grandmaster".to_string(),
            grandmaster: Some(GrandmasterId {
                version: "IEEE1588-2008".to_string(),
                identity: "7C-2E-0D-FF-FE-1B-A4-74".to_string(),
                domain: Some(127),
            }),
        }
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        self.host.raw_clock_ns()
    }
}

/// One RTP packet as it arrived.
#[derive(Clone, Copy)]
struct Seen {
    at: Instant,
    marker: bool,
    timestamp: u32,
    /// The test clock's reading as the packet was taken off the socket.
    clock_ns: i64,
}

/// Every RTP packet a loopback port receives, until told to stop.
struct Capture {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Capture {
    fn start(clock: Arc<SteppableClock>) -> Capture {
        let port = free_port();
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
            .expect("the port is free");
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("a read timeout");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_seen, thread_stop) = (Arc::clone(&seen), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !thread_stop.load(Ordering::Acquire) {
                let Ok(n) = socket.recv(&mut buf) else {
                    continue;
                };
                if n < 12 {
                    continue;
                }
                let packet = Seen {
                    at: Instant::now(),
                    marker: buf[1] & 0x80 != 0,
                    timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
                    clock_ns: clock.now().0,
                };
                thread_seen.lock().unwrap().push(packet);
            }
        });
        Capture {
            port,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn addr(&self) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port)
    }

    fn finish(mut self) -> Vec<Seen> {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("the capture thread");
        }
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

/// What a run saw, with the instant the clock was stepped.
struct Run {
    video: Vec<Seen>,
    audio: Vec<Seen>,
    stepped_at: Instant,
}

impl Run {
    /// Packets in `[stepped_at + from, stepped_at + to)`.
    fn after<'a>(&self, packets: &'a [Seen], from: Duration, to: Duration) -> Vec<&'a Seen> {
        let (lo, hi) = (self.stepped_at + from, self.stepped_at + to);
        packets.iter().filter(|p| p.at >= lo && p.at < hi).collect()
    }
}

/// Run a 60 fps sender (with a 1 ms audio essence when `audio`) for a
/// moment, step `clock` by `step_ns`, and keep running for `after`.
fn run_through_a_step(
    clock: Arc<SteppableClock>,
    step_ns: i64,
    audio: bool,
    after: Duration,
) -> Run {
    let video_sink = Capture::start(Arc::clone(&clock));
    let audio_sink = Capture::start(Arc::clone(&clock));

    let mut config = SenderConfig::new(
        video_sink.addr(),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        320,
        180,
        Rational::new(60, 1),
    )
    .expect("a 4:2:2 10-bit stream is sendable")
    .with_name("clock-step")
    .with_rtcp_port(None)
    .with_local_mac(Some([0x64, 0x4b, 0xf0, 0x14, 0x1f, 0x50]));
    if audio {
        config = config.with_audio(AudioConfig::new(audio_sink.addr()).with_rtcp_port(None));
    }

    let timebase: Arc<dyn TimeBase> = clock.clone();
    let mut engine = Engine::new(timebase);
    let sender = engine.add_sender(config).expect("sender starts");

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let stepped_at = thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        scope.spawn(move || {
            while !producer_stop.load(Ordering::Acquire) {
                let Some(buf) = sender.acquire() else {
                    thread::sleep(Duration::from_micros(200));
                    continue;
                };
                if matches!(sender.submit(buf), Delivery::NoConsumer) {
                    break;
                }
                thread::sleep(Duration::from_millis(8));
            }
        });
        thread::sleep(Duration::from_millis(400));
        clock.step(step_ns);
        let stepped_at = Instant::now();
        thread::sleep(after);
        stop.store(true, Ordering::Release);
        stepped_at
    });
    engine.shutdown();
    Run {
        video: video_sink.finish(),
        audio: audio_sink.finish(),
        stepped_at,
    }
}

fn frames(packets: &[&Seen]) -> usize {
    packets.iter().filter(|p| p.marker).count()
}

/// The ST 2110-10 map from a reference-clock instant to an RTP timestamp,
/// written out independently of the implementation.
fn expected_rtp(media_ns: i64, rate_hz: i64) -> u32 {
    ((media_ns as i128 * rate_hz as i128).div_euclid(1_000_000_000)).rem_euclid(1i128 << 32) as u32
}

fn ticks_apart(a: u32, b: u32) -> i64 {
    let delta = (a as i64 - b as i64).rem_euclid(1i64 << 32);
    delta.min((1i64 << 32) - delta)
}

/// **The bench's failure.** Free-running, then the clock jumps a month
/// back — the host PTP clock's first lock. Before N-15 the sender waited
/// for a frame slot a month away and sent nothing more.
#[test]
fn a_sender_keeps_its_cadence_when_the_clock_steps_back_a_month() {
    let clock = SteppableClock::new(false);
    let run = run_through_a_step(clock, -A_MONTH_NS, true, Duration::from_millis(700));

    // Half a second, starting 100 ms after the step: 30 frames at 60 fps
    // and 500 audio packets at 1 ms. The margins are for a loaded
    // machine; a stalled sender scores zero.
    let window = (Duration::from_millis(100), Duration::from_millis(600));
    let video = run.after(&run.video, window.0, window.1);
    let audio = run.after(&run.audio, window.0, window.1);
    assert!(
        frames(&video) >= 20,
        "{} frames in the half second after the clock stepped back",
        frames(&video)
    );
    assert!(
        (300..=700).contains(&audio.len()),
        "{} audio packets in the half second after the clock stepped back",
        audio.len()
    );
}

/// The other direction. Stepped forward, a grid anchored on the old
/// timeline owes a month of audio, and would try to send it.
#[test]
fn a_sender_does_not_catch_up_a_clock_that_steps_forward() {
    let clock = SteppableClock::new(false);
    let run = run_through_a_step(clock, A_MONTH_NS, true, Duration::from_millis(700));

    let window = (Duration::from_millis(100), Duration::from_millis(600));
    let video = run.after(&run.video, window.0, window.1);
    let audio = run.after(&run.audio, window.0, window.1);
    assert!(frames(&video) >= 20, "{} frames", frames(&video));
    assert!(
        (300..=700).contains(&audio.len()),
        "{} audio packets in half a second: a 1 ms essence sends 500",
        audio.len()
    );
    // And no burst right at the step either.
    let burst = run.after(&run.audio, Duration::ZERO, Duration::from_millis(100));
    assert!(
        burst.len() <= 200,
        "{} audio packets in the step's first 100 ms",
        burst.len()
    );
}

/// A sender whose RTP timestamps *are* the reference clock's time (PTP
/// locked, `mediaclk:direct=0`) keeps its cadence through a follower's
/// step and re-derives its timestamps from the clock as it now reads —
/// a receiver on the same grandmaster places the next frame correctly.
#[test]
fn a_locked_sender_re_anchors_its_rtp_to_the_stepped_clock() {
    let clock = SteppableClock::new(true);
    let run = run_through_a_step(clock, -5_000_000_000, false, Duration::from_millis(600));

    let video = run.after(
        &run.video,
        Duration::from_millis(100),
        Duration::from_millis(600),
    );
    assert!(
        frames(&video) >= 20,
        "{} frames after the step",
        frames(&video)
    );
    let first = video
        .iter()
        .find(|p| p.marker)
        .expect("a frame after the step");
    // Within a sixth of a second of the clock's own reading as it
    // arrived; left on the old timeline it would be 5 s (450 000 ticks)
    // out.
    let expected = expected_rtp(first.clock_ns, 90_000);
    let off = ticks_apart(first.timestamp, expected);
    assert!(
        off < 15_000,
        "RTP {} is {off} ticks from the clock's {expected}",
        first.timestamp
    );
}

/// The compressed sender (PyroWave from OBS, through the null codec here)
/// has its own grid and its own TX thread, and survives the same step.
#[test]
fn a_compressed_sender_keeps_its_cadence_when_the_clock_steps_back() {
    let clock = SteppableClock::new(false);
    let sink = Capture::start(Arc::clone(&clock));
    let mut config = CodedSenderConfig::new(
        sink.addr(),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        320,
        64,
        Rational::new(60, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "clock-step coded".to_string();
    config.chroma = Chroma::Yuv444;
    config.payload_budget = 1200;
    config.packet_buffer_bytes = 1500;
    config.local_mac = Some([0x64, 0x4b, 0xf0, 0x14, 0x1f, 0x50]);

    let plugin = CodecPlugin::load(&support::null_codec_path()).expect("the null codec loads");
    let timebase: Arc<dyn TimeBase> = clock.clone();
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(config, &plugin)
        .expect("the compressed sender starts");

    let stop = AtomicBool::new(false);
    let stepped_at = thread::scope(|scope| {
        let _stop_on_unwind = StopOnDrop(&stop);
        let stop = &stop;
        scope.spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match sender.acquire() {
                    Some(buf) => {
                        sender.submit(buf);
                    }
                    None => thread::sleep(Duration::from_micros(200)),
                }
                thread::sleep(Duration::from_millis(8));
            }
        });
        thread::sleep(Duration::from_millis(400));
        clock.step(-A_MONTH_NS);
        let stepped_at = Instant::now();
        thread::sleep(Duration::from_millis(700));
        stop.store(true, Ordering::Release);
        stepped_at
    });
    engine.shutdown();
    let run = Run {
        video: sink.finish(),
        audio: Vec::new(),
        stepped_at,
    };

    let after = run.after(
        &run.video,
        Duration::from_millis(100),
        Duration::from_millis(600),
    );
    let mut stamps: Vec<u32> = after.iter().map(|p| p.timestamp).collect();
    stamps.dedup();
    assert!(
        stamps.len() >= 20,
        "{} coded frames in the half second after the clock stepped back",
        stamps.len()
    );
}
