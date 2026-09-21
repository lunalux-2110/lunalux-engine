//! PTP-02's acceptance, without a grandmaster in the room: does a sender
//! on a disciplined clock actually put *grandmaster time* in its RTP
//! timestamps, and say so in its SDP?
//!
//! The question matters because it is invisible from inside. A sender
//! whose media clock is anchored to its own session epoch and one whose
//! media clock is anchored to the grandmaster emit packets that look
//! identical — same rate, same spacing, same everything — and differ only
//! in the *value* of the RTP timestamp. A receiver locked to that same
//! grandmaster is the only thing that notices, and what it does about it
//! is refuse to embed the audio (NMOS-FIX-02). So the value is asserted
//! here, against a clock whose grandmaster time this test chooses.
//!
//! The stand-in timebase reports `Locked` and names a grandmaster on an
//! **arbitrary timescale ~24 031 s from its epoch** — not a round number,
//! and not TAI. That is the house grandmaster PTP-01 measured (ARB, a
//! converter's free-running oscillator), and it is the case that breaks a
//! sender which quietly assumes the reference clock's epoch is its own.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use lunalux_sdp::model::Rational;
use lunalux_stream::{Delivery, Engine, SenderConfig};
use lunalux_timebase::{
    ClockQuality, ClockState, GrandmasterId, MediaTime, SystemTimeBase, TimeBase,
};
use st2110_core::format::{Colorimetry, VideoFormat};

/// Where the pretend grandmaster's timescale sits: about 6 h 40 m from its
/// own epoch, which is what PTP-01 read off the bench converter.
const GM_EPOCH_NS: i64 = 24_031_000_000_000;

const VIDEO_RATE_HZ: i64 = 90_000;

/// A real clock wearing a grandmaster's timescale.
///
/// Everything about it is the host clock — it ticks at the host's rate and
/// `raw_clock_ns` is the host's — except that `now()` is shifted onto the
/// grandmaster's epoch and `quality()` says it is disciplined. That is
/// exactly the shape `lunalux_ptp::service::PtpTimeBase` has once it
/// locks, and it lets a sender run at real speed without a network.
struct FakeGrandmaster {
    host: SystemTimeBase,
    locked: bool,
}

impl FakeGrandmaster {
    fn locked() -> Self {
        Self {
            host: SystemTimeBase::new(),
            locked: true,
        }
    }

    fn free_running() -> Self {
        Self {
            host: SystemTimeBase::new(),
            locked: false,
        }
    }

    fn grandmaster() -> GrandmasterId {
        GrandmasterId {
            version: "IEEE1588-2008".to_string(),
            identity: "7C-2E-0D-FF-FE-1B-A4-74".to_string(),
            domain: Some(127),
        }
    }
}

impl TimeBase for FakeGrandmaster {
    fn now(&self) -> MediaTime {
        if self.locked {
            MediaTime(self.host.now().0 + GM_EPOCH_NS)
        } else {
            self.host.now()
        }
    }

    fn quality(&self) -> ClockQuality {
        if self.locked {
            ClockQuality {
                state: ClockState::Locked,
                est_error: Some(Duration::from_micros(50)),
                source: "test-grandmaster".to_string(),
                grandmaster: Some(Self::grandmaster()),
            }
        } else {
            ClockQuality::free_running("test-host")
        }
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        self.host.raw_clock_ns()
    }
}

/// The RTP timestamp a reference-clock instant maps to — ST 2110-10's
/// rule, written out independently of the implementation it is checking.
fn expected_rtp(media_ns: i64, rate_hz: i64) -> u32 {
    ((media_ns as i128 * rate_hz as i128).div_euclid(1_000_000_000)).rem_euclid(1i128 << 32) as u32
}

fn free_port() -> u16 {
    let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind probe");
    let port = probe.local_addr().expect("probe address").port();
    drop(probe);
    port
}

/// Runs a sender on `timebase` into a loopback socket and returns the
/// first video RTP timestamp seen, with the SDP it advertised.
fn first_rtp_timestamp(timebase: Arc<dyn TimeBase>) -> (u32, String, i64) {
    let port = free_port();
    let sink =
        UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).expect("the port is free");
    sink.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");

    let config = SenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        // Small geometry: this test is about one 32-bit number, not throughput.
        320,
        180,
        Rational::new(60, 1),
    )
    .expect("a 4:2:2 10-bit stream is sendable")
    .with_name("ptp-media-clock")
    .with_local_mac(Some([0x64, 0x4b, 0xf0, 0x14, 0x1f, 0x50]));

    let mut engine = Engine::new(Arc::clone(&timebase));
    let sender = engine.add_sender(config).expect("sender starts");
    let sdp = sender.sdp();

    let stop = Arc::new(AtomicBool::new(false));
    let producer_stop = Arc::clone(&stop);
    let result = thread::scope(|scope| {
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

        let mut buf = [0u8; 2048];
        let got = sink.recv(&mut buf);
        // Read the clock as close to the packet as possible: the
        // assertion below is that the timestamp describes *now* on the
        // grandmaster's timescale, so the comparison instant matters.
        let at = timebase.now().0;
        stop.store(true, Ordering::Release);
        let n = got.expect("a packet arrives within 5 s");
        assert!(n >= 12, "an RTP packet is at least a header");
        // RTP header: timestamp is octets 4..8, big-endian.
        let ts = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        (ts, at)
    });
    engine.shutdown();
    (result.0, sdp, result.1)
}

/// **The acceptance.** On a disciplined clock, the RTP timestamp is the
/// grandmaster's time in 90 kHz ticks — so a receiver locked to the same
/// grandmaster can place our samples on its own timeline without being
/// told anything else.
#[test]
fn a_ptp_locked_sender_timestamps_in_grandmaster_time() {
    let timebase: Arc<dyn TimeBase> = Arc::new(FakeGrandmaster::locked());
    let (ts, sdp, at) = first_rtp_timestamp(Arc::clone(&timebase));

    let expected = expected_rtp(at, VIDEO_RATE_HZ);
    // The first packet describes a frame within a couple of frame periods
    // of the reading above — the sender starts its grid slightly ahead of
    // now, and a packet takes time to arrive. Two frames at 60 fps is
    // 3000 ticks; allow a generous 15 000 (a sixth of a second) because
    // the assertion that matters is a *scale* one.
    let slack = 15_000i64;
    let delta = (ts as i64 - expected as i64).rem_euclid(1i64 << 32);
    let delta = delta.min((1i64 << 32) - delta);
    assert!(
        delta < slack,
        "RTP timestamp {ts} is {delta} ticks from grandmaster time {expected}.\n\
         A sender anchored to its own session epoch would sit about {} ticks away.\n\
         SDP:\n{sdp}",
        expected_rtp(GM_EPOCH_NS, VIDEO_RATE_HZ)
    );

    // And the file says so, on the essence and in the media clock.
    assert!(
        sdp.contains("a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127"),
        "{sdp}"
    );
    assert!(sdp.contains("a=mediaclk:direct=0"), "{sdp}");
    assert!(!sdp.contains("ts-refclk:localmac"), "{sdp}");
}

/// The regression guard: with no discipline, nothing changes. RTP starts
/// near zero on the session's own epoch, the file says `localmac`, and
/// every existing receiver and fixture sees what it always saw.
#[test]
fn a_free_running_sender_is_unchanged_by_any_of_this() {
    let timebase: Arc<dyn TimeBase> = Arc::new(FakeGrandmaster::free_running());
    let (ts, sdp, _at) = first_rtp_timestamp(timebase);

    assert!(
        ts < 90_000,
        "a free-running sender's first RTP timestamp is near its own epoch, was {ts}"
    );
    assert!(
        sdp.contains("a=ts-refclk:localmac=64-4B-F0-14-1F-50"),
        "{sdp}"
    );
    assert!(sdp.contains("a=mediaclk:direct=0"), "{sdp}");
    // `ts-refclk:ptp`, not a bare "ptp" — the session name in this test
    // contains the letters, which is exactly the sort of thing a loose
    // substring assertion gets wrong.
    assert!(!sdp.contains("ts-refclk:ptp"), "{sdp}");
}

/// The arithmetic on its own, including the wrap and the arbitrary
/// timescale — because every RTP timestamp in a locked session is this
/// function and nothing else.
#[test]
fn the_reference_clock_to_rtp_map_is_st2110_10s() {
    // One second of grandmaster time is one 90 kHz second.
    assert_eq!(expected_rtp(1_000_000_000, VIDEO_RATE_HZ), 90_000);
    assert_eq!(expected_rtp(0, VIDEO_RATE_HZ), 0);
    // 48 kHz audio on the same instant, the pairing that keeps two
    // essences of one sender alignable.
    assert_eq!(expected_rtp(1_000_000_000, 48_000), 48_000);
    // The bench grandmaster's actual timescale, which is not round.
    // 24 031 s x 90 kHz, which is inside 32 bits and so needs no wrap —
    // spelled as the product rather than as a literal so the arithmetic
    // is visible.
    assert_eq!(expected_rtp(GM_EPOCH_NS, VIDEO_RATE_HZ), 24_031 * 90_000);
    // And it wraps rather than saturating: a 32-bit timestamp lasts
    // about 13 h 15 m at 90 kHz and a stream outlives it.
    let just_past_wrap = (1i64 << 32) + 5;
    let ns = just_past_wrap * 1_000_000_000 / VIDEO_RATE_HZ;
    assert!(expected_rtp(ns, VIDEO_RATE_HZ) < 1_000);
}
