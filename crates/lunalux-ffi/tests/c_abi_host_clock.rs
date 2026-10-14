//! **OBS-05: a consumer sending on the machine's PTP clock.**
//!
//! ADR 0030 §7 says every tool reads the one clock this machine's PTP
//! service keeps locked and runs no follower of its own. The OBS plugin is
//! the second repository to depend on that contract
//! (`interfaces/ptp-shared-clock.md`), and it reaches it through this ABI
//! — so what the ABI does with a locked clock, an unlocked one, a stale
//! one and no clock at all is the whole of whether OBS audio can be
//! embedded on a converter.
//!
//! These write a region of their own with `lunalux-ptp-clock`'s writer
//! rather than needing a PTP service, a grandmaster or a network: the
//! contract is the region, so the region is what a test should exercise.
//! Each one points `LUNALUX_PTP_CLOCK` at a path of its own, so nothing
//! here can touch the developer's real clock.

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::ptr;

use lunalux_ffi::*;
use lunalux_ptp_clock::region::{LockState, PublishedClock};
use lunalux_ptp_clock::ClockWriter;

/// The bench's own grandmaster, so what these assert is the string a real
/// SDP carries.
const BENCH_GM: [u8; 8] = [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74];
const BENCH_GM_SPELLED: &str = "7C-2E-0D-FF-FE-1B-A4-74";

fn last_error() -> String {
    // SAFETY: the pointer is this thread's error slot, valid until the
    // next call on this thread.
    unsafe { CStr::from_ptr(lunalux_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// A region of this test's own, and the environment pointed at it.
fn own_region(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-obs05-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for this test");
    let path = dir.join("ptp-clock.v1");
    // SAFETY (edition 2021): these tests are serialised by `ENV`, below.
    std::env::set_var("LUNALUX_PTP_CLOCK", &path);
    path
}

/// `set_var` is process-wide; the tests that use it take this first.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A writer publishing a clock in whatever state the caller wants.
fn publish(path: &std::path::Path, state: LockState, ever_locked: bool) -> ClockWriter {
    let writer = ClockWriter::create_at(path, 127).expect("claim a clock of our own");
    let host = lunalux_timebase::SystemTimeBase::new();
    let raw = {
        use lunalux_timebase::TimeBase;
        host.raw_clock_ns().expect("a real raw clock")
    };
    writer.publish(&PublishedClock {
        anchor_raw_ns: raw,
        // A plausible grandmaster time: the bench's own is an arbitrary
        // timescale counting from when it booted.
        anchor_ptp_ns: 108_090_000_000_000,
        freq_ppb: 2_940.0,
        error_ns: 25_400,
        heartbeat_raw_ns: raw,
        state,
        steps: 1,
        ever_locked,
        grandmaster: Some(BENCH_GM),
        domain: 127,
        // The bench's reference box stamps in its NIC (PTP-06); a Mac
        // publishing this region would say `Software`. Neither changes
        // what an FFI consumer does with the clock — which is the point
        // of asserting one of them here.
        mechanism: lunalux_ptp_clock::Mechanism::Hardware,
        writer_pid: 0,
    });
    writer
}

/// The config the OBS output builds for its embed carve, as C sees it.
struct Plan {
    destination: CString,
    audio_destination: CString,
    name: CString,
}

impl Plan {
    fn new() -> Plan {
        Plan {
            destination: CString::new("127.0.0.1:5204").expect("no interior NUL"),
            audio_destination: CString::new("127.0.0.1:5206").expect("no interior NUL"),
            name: CString::new("obs-05").expect("no interior NUL"),
        }
    }

    fn config(&self) -> LlSenderConfig {
        LlSenderConfig {
            name: self.name.as_ptr(),
            destination: self.destination.as_ptr(),
            interface: ptr::null(),
            width: 1280,
            height: 720,
            fps_num: 60,
            fps_den: 1,
            colorimetry: LlColorimetry::Bt709,
            ttl: 0,
            multicast_loop: 0,
            audio_destination: self.audio_destination.as_ptr(),
            // The shape a Blackmagic converter actually embeds.
            audio_channels: 16,
            audio_packet_time_us: 125,
            codec: ptr::null(),
            codec_dir: ptr::null(),
            bpp_x1000: 0,
            frames: LL_FRAMES_PGROUPS,
            frame_queue_frames: 0,
            audio_ring_ms: 0,
            audio_only: 0,
            payload_budget: 0,
            take: 0,
            continue_from: std::ptr::null(),
        }
    }
}

fn describe(engine: *const LlEngine, config: &LlSenderConfig) -> String {
    // SAFETY: a null-or-live engine and one readable config whose strings
    // are NUL-terminated.
    let described = unsafe { lunalux_sender_describe(engine, config, LlEssence::All) };
    assert!(!described.is_null(), "{}", last_error());
    // SAFETY: a string this library returned, read before it is freed.
    let text = unsafe { CStr::from_ptr(described) }
        .to_str()
        .expect("utf-8")
        .to_string();
    // SAFETY: the pointer describe returned, freed exactly once.
    unsafe { lunalux_string_free(described) };
    text
}

/// **The whole of OBS-05's machine half, in one test.** With this
/// machine's PTP service locked, a sender built the way the OBS output
/// builds one declares the grandmaster by name *and* carries the 16ch /
/// 125 µs essence — and the converter needs both (PTP-02 and AUD-01: a
/// locked `ts-refclk:ptp` clock **and** the native shape; neither alone
/// is sufficient).
#[test]
fn a_locked_host_clock_gives_obs_the_recipe_the_converter_needs() {
    let _guard = env_lock();
    let path = own_region("locked");
    let writer = publish(&path, LockState::Locked, true);

    let engine = lunalux_engine_new_on_host_clock();
    assert!(!engine.is_null(), "{}", last_error());

    let plan = Plan::new();
    let sdp = describe(engine, &plan.config());

    // The clock half.
    assert!(
        sdp.contains(&format!(
            "a=ts-refclk:ptp=IEEE1588-2008:{BENCH_GM_SPELLED}:127"
        )),
        "the SDP does not name the grandmaster:\n{sdp}"
    );
    assert!(
        sdp.contains("a=mediaclk:direct=0"),
        "the RTP timeline is not anchored to the reference clock:\n{sdp}"
    );
    assert!(
        !sdp.contains("localmac"),
        "the SDP still claims a free-running clock somewhere:\n{sdp}"
    );
    // The shape half.
    assert!(
        sdp.contains("L24/48000/16"),
        "not the 16-channel carve:\n{sdp}"
    );
    assert!(sdp.contains("a=ptime:0.125"), "not 125 us packets:\n{sdp}");

    // SAFETY: a live handle, freed once.
    unsafe { lunalux_engine_free(engine) };
    drop(writer);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A service that is running but has not locked declares `localmac`,
/// because a lock we do not have is never declared (ADR 0027 §5). The
/// engine still opens — the service is there and may lock in a moment —
/// and the honesty is in what the SDP says, not in a refusal.
#[test]
fn a_service_that_has_not_locked_yet_still_says_localmac() {
    let _guard = env_lock();
    let path = own_region("acquiring");
    let writer = publish(&path, LockState::Unlocked, false);

    let engine = lunalux_engine_new_on_host_clock();
    assert!(
        !engine.is_null(),
        "an unlocked service is still a service: {}",
        last_error()
    );

    let plan = Plan::new();
    let sdp = describe(engine, &plan.config());
    assert!(
        sdp.contains("a=ts-refclk:localmac"),
        "an unlocked clock was declared as PTP:\n{sdp}"
    );
    assert!(
        !sdp.contains("ts-refclk:ptp"),
        "an unlocked clock was declared as PTP:\n{sdp}"
    );
    // And the shape is unaffected: the carve is a separate decision from
    // the clock, which is the whole reason the converter needed both.
    assert!(sdp.contains("L24/48000/16"), "{sdp}");

    // SAFETY: a live handle, freed once.
    unsafe { lunalux_engine_free(engine) };
    drop(writer);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// A region left behind by a service that was killed still maps and still
/// carries its last estimate. Sending on it would declare a lock to a
/// grandmaster nobody is talking to any more, so the engine refuses and
/// the consumer falls back to the system clock and says so.
#[test]
fn a_stale_region_is_refused_rather_than_sent_on() {
    let _guard = env_lock();
    let path = own_region("stale");
    let writer = ClockWriter::create_at(&path, 127).expect("claim a clock of our own");
    let raw = {
        use lunalux_timebase::TimeBase;
        lunalux_timebase::SystemTimeBase::new()
            .raw_clock_ns()
            .expect("a real raw clock")
    };
    let stale_by = lunalux_ptp_clock::STALE_AFTER + std::time::Duration::from_secs(1);
    writer.publish(&PublishedClock {
        anchor_raw_ns: raw,
        anchor_ptp_ns: 108_090_000_000_000,
        freq_ppb: 0.0,
        error_ns: 25_400,
        heartbeat_raw_ns: raw.saturating_sub(stale_by.as_nanos() as u64),
        state: LockState::Locked,
        steps: 1,
        ever_locked: true,
        grandmaster: Some(BENCH_GM),
        domain: 127,
        // The bench's reference box stamps in its NIC (PTP-06); a Mac
        // publishing this region would say `Software`. Neither changes
        // what an FFI consumer does with the clock — which is the point
        // of asserting one of them here.
        mechanism: lunalux_ptp_clock::Mechanism::Hardware,
        writer_pid: 0,
    });

    let engine = lunalux_engine_new_on_host_clock();
    assert!(
        engine.is_null(),
        "a dead service's last estimate was accepted as a clock"
    );
    let said = last_error();
    assert!(!said.is_empty(), "a refusal with no sentence in it");

    drop(writer);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// The fallback a consumer is expected to take, end to end: with no
/// service at all the host-clock engine refuses, the ordinary one works,
/// and what it describes is honestly free-running.
#[test]
fn with_no_service_a_consumer_falls_back_and_says_localmac() {
    let _guard = env_lock();
    let path = own_region("absent");
    let _ = std::fs::remove_file(&path);

    let engine = lunalux_engine_new_on_host_clock();
    assert!(
        engine.is_null(),
        "a clock was claimed with no service running"
    );
    assert!(last_error().contains("not running"), "{}", last_error());

    let engine = lunalux_engine_new();
    assert!(!engine.is_null(), "{}", last_error());
    let plan = Plan::new();
    let sdp = describe(engine, &plan.config());
    assert!(sdp.contains("a=ts-refclk:localmac"), "{sdp}");
    // Still the carve the operator chose: the shape survives the clock
    // being absent, which is what lets somebody set a converter up before
    // switching PTP on.
    assert!(sdp.contains("L24/48000/16"), "{sdp}");
    assert!(sdp.contains("a=ptime:0.125"), "{sdp}");

    // SAFETY: a live handle, freed once.
    unsafe { lunalux_engine_free(engine) };
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
