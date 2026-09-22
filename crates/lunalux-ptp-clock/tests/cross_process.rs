//! The acceptance this crate exists for: **two processes, one clock**.
//!
//! Everything in `region.rs`'s own tests is one process reading a page it
//! wrote, which proves the protocol and not the premise. The premise is
//! that a page written by the machine's PTP service means the same thing
//! inside a sender that maps it — and that rests on two facts a
//! single-process test cannot reach:
//!
//! 1. `MAP_SHARED` really does put the writer's stores in the reader's
//!    address space, atomics and ordering intact across the boundary.
//! 2. The **raw host clock is host-wide**, so an anchor instant written
//!    by one process is an instant the other can measure against. That is
//!    `mach_absolute_time` on macOS and `CLOCK_MONOTONIC_RAW` on Linux,
//!    and if it were ever per-process every RTP timestamp a migrated
//!    sender writes would be wrong by the difference, silently.
//!
//! The writer is this same test binary, re-executed as `writer_child`
//! (ignored by default, so an ordinary run never starts one) with
//! `LUNALUX_PTP_CLOCK` pointed at a region of its own — never the
//! developer's real clock.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use lunalux_ptp_clock::region::{LockState, PublishedClock};
use lunalux_ptp_clock::{ClockError, ClockWriter, HostClock, Mechanism, REGION_ENV};
use lunalux_timebase::{ClockState, TimeBase};

/// The grandmaster the bench actually has, so the identity under test is
/// the one an SDP will print.
const BENCH_GM: [u8; 8] = [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74];

/// A +10 ppm rate, so `estimate` is exercised rather than trivially
/// equal to its anchor.
const FREQ_PPB: f64 = 10_000.0;

/// Every reading the child publishes obeys this, so a torn read — an
/// anchor from one update against a frequency or identity from the next —
/// is detectable by arithmetic rather than by luck.
fn expected_ptp_ns(anchor_raw_ns: u64) -> i64 {
    anchor_raw_ns as i64 * 2
}

// ----------------------------------------------------------------- child

/// The writer half, run as its own process by the tests below.
///
/// Ignored, so `cargo test` never starts one by itself; the parent runs
/// it explicitly with `--ignored --exact writer_child`.
#[test]
#[ignore]
fn writer_child() {
    let path = std::env::var_os(REGION_ENV).expect("the parent names the region");
    let path = PathBuf::from(path);
    let stop = stop_path(&path);
    let writer = ClockWriter::create_at(&path, 127).expect("the child claims the clock");
    let host = lunalux_timebase::SystemTimeBase::new();

    // A hard ceiling so a parent that failed cannot leave a process
    // behind, well inside the project's 45 s cap for anything attended.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut published: u64 = 0;
    while Instant::now() < deadline && !stop.exists() {
        let raw = host.raw_clock_ns().expect("a real raw clock");
        writer.publish(&PublishedClock {
            anchor_raw_ns: raw,
            anchor_ptp_ns: expected_ptp_ns(raw),
            freq_ppb: FREQ_PPB,
            error_ns: 52_800,
            heartbeat_raw_ns: raw,
            state: LockState::Locked,
            steps: 1,
            ever_locked: true,
            grandmaster: Some(BENCH_GM),
            domain: 127,
            mechanism: Mechanism::Hardware,
            writer_pid: 0,
        });
        published += 1;
        // Faster than the real follower's eight a second, so the parent's
        // reads land inside updates often enough to be a real test of the
        // sequence lock rather than of an idle page.
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(published > 0);
    // Dropping the writer retires and unlinks the region — the parent
    // asserts that from the other side.
}

fn stop_path(region: &Path) -> PathBuf {
    region.with_extension("stop")
}

/// Starts the writer child on `path` and waits until its clock is
/// readable.
fn start_writer(path: &Path) -> (Child, HostClock) {
    let child = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "writer_child", "--ignored", "--nocapture"])
        .env(REGION_ENV, path)
        .spawn()
        .expect("re-exec this test binary as the writer");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match HostClock::open_at(path) {
            Ok(clock) if clock.read().is_ok() => return (child, clock),
            Ok(_) | Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(_) => panic!("the child's region never carried a live reading"),
            Err(e) => panic!("the child's region never appeared: {e}"),
        }
    }
}

fn stop_writer(path: &Path, mut child: Child) {
    std::fs::write(stop_path(path), b"stop").expect("ask the child to stop");
    let status = child.wait().expect("the child exits");
    assert!(status.success(), "the writer child failed: {status}");
}

fn region_in(dir: &Path) -> PathBuf {
    dir.join("ptp-clock.v1")
}

/// A directory of this test's own, so nothing here can touch the
/// developer's real clock at `~/Library/Caches/LunaLux`.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-ptp-clock-{}-{}-{name}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("a directory for this test");
    dir
}

// ---------------------------------------------------------------- tests

/// **The brief's acceptance, in one test**: a writer in one process and a
/// reader in another agree on the clock, under the sequence lock,
/// including a torn-read retry — and the anchor the writer publishes is
/// an instant the reader's own raw clock can measure against.
#[test]
fn two_processes_agree_on_one_clock_under_the_seqlock() {
    let dir = temp_dir("agree");
    let path = region_in(&dir);
    let (child, clock) = start_writer(&path);
    let host = lunalux_timebase::SystemTimeBase::new();

    let mut readings = 0u32;
    let mut with_a_grandmaster = 0u32;
    let deadline = Instant::now() + Duration::from_secs(5);
    while readings < 20_000 && Instant::now() < deadline {
        let published = clock.read().expect("the child is publishing");
        // The invariant: a torn read would mix an anchor with the wrong
        // ptp time, frequency or identity.
        assert_eq!(
            published.anchor_ptp_ns,
            expected_ptp_ns(published.anchor_raw_ns),
            "torn read across the process boundary: {published:?}"
        );
        assert_eq!(published.freq_ppb, FREQ_PPB);
        assert_eq!(published.grandmaster, Some(BENCH_GM));
        assert_eq!(published.domain, 127);
        // PTP-06: the mechanism crosses the boundary too, so a reader
        // holding the clock knows what precision it may claim without
        // asking the control channel — and it must never tear into one
        // of the other two values while it does.
        assert_eq!(published.mechanism, Mechanism::Hardware);
        assert!(published.is_locked());
        if published.grandmaster.is_some() {
            with_a_grandmaster += 1;
        }

        // Fact 2: the anchor is an instant on *this* process's raw clock
        // too. The child stamped it a moment ago, so it must be in the
        // recent past — never in the future, never a different epoch.
        let now_raw = host.raw_clock_ns().expect("a real raw clock");
        assert!(
            published.anchor_raw_ns <= now_raw,
            "the writer's anchor is in this reader's future — the raw clock \
             is not host-wide ({} > {})",
            published.anchor_raw_ns,
            now_raw
        );
        assert!(
            now_raw - published.anchor_raw_ns < 5_000_000_000,
            "the writer's anchor is {} ns old — the two processes are not \
             reading the same raw clock",
            now_raw - published.anchor_raw_ns
        );
        readings += 1;
    }
    assert_eq!(readings, 20_000, "the reader did not get its reads in");
    assert_eq!(with_a_grandmaster, readings);

    // And the timebase over it is the grandmaster's clock, named.
    let timebase = clock.timebase();
    let quality = timebase.quality();
    assert_eq!(quality.state, ClockState::Locked);
    let gm = quality
        .grandmaster
        .expect("a locked host clock names its master");
    assert_eq!(gm.identity, "7C-2E-0D-FF-FE-1B-A4-74");
    assert_eq!(gm.domain, Some(127));
    assert_eq!(quality.est_error, Some(Duration::from_nanos(52_800)));

    // `now()` is the child's affine map evaluated in this process.
    let raw = timebase.raw_clock_ns().expect("a real raw clock");
    let media = timebase.now();
    let published = timebase.clock().read().expect("still publishing");
    let drift = (media.0 - published.estimate(raw)).abs();
    assert!(
        drift < 50_000_000,
        "this process's now() disagrees with the published estimate by {drift} ns"
    );

    stop_writer(&path, child);
    let _ = std::fs::remove_dir_all(&dir);
}

/// PTP off is the **absence of a region**, not a flag in one: a service
/// that quits takes its clock with it, and a reader that already held the
/// mapping finds out.
#[test]
fn a_service_that_quits_takes_its_clock_with_it() {
    let dir = temp_dir("quits");
    let path = region_in(&dir);
    let (child, clock) = start_writer(&path);
    assert!(clock.read().is_ok());

    stop_writer(&path, child);

    // The file is gone…
    assert!(!path.exists(), "the region outlived its service");
    // …and a reader that still holds the mapping — whose pages outlive
    // the unlink — is told, rather than coasting on a clock nobody
    // disciplines any more.
    let after = clock.read();
    assert!(
        matches!(after, Err(ClockError::NotRunning { .. })),
        "a retired region still read as a clock: {after:?}"
    );
    assert!(clock.read().unwrap_err().is_off());

    // And opening afresh is the everyday "PTP is off" answer.
    let reopened = HostClock::open_at(&path);
    assert!(matches!(reopened, Err(ClockError::NotRunning { .. })));
    let _ = std::fs::remove_dir_all(&dir);
}

/// **ADR 0030 §1, enforced rather than assumed.** A second service on one
/// machine must refuse, because two followers are two PTP ports on the
/// network.
#[test]
fn a_second_service_on_one_machine_refuses_to_start() {
    let dir = temp_dir("second");
    let path = region_in(&dir);
    let (child, _clock) = start_writer(&path);

    let second = ClockWriter::create_at(&path, 127);
    match second {
        Err(ClockError::AlreadyPublishing { writer_pid, .. }) => {
            assert_eq!(
                writer_pid,
                Some(child.id()),
                "the refusal should name the process that holds the clock"
            );
        }
        Err(other) => panic!("wrong refusal: {other}"),
        Ok(_) => panic!("two PTP services claimed one machine's clock"),
    }

    stop_writer(&path, child);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A service that died without unlinking leaves its region behind. The
/// reader must call that stale — *there was a clock here and there is no
/// longer one* — rather than serve its last reading as current.
#[test]
fn a_region_nobody_is_writing_reads_as_stale() {
    let dir = temp_dir("stale");
    let path = region_in(&dir);
    let writer = ClockWriter::create_at(&path, 127).expect("claim the clock");
    let host = lunalux_timebase::SystemTimeBase::new();
    let raw = host.raw_clock_ns().expect("a real raw clock");

    // A heartbeat from well before the staleness bound — what a crashed
    // service leaves behind, without waiting for real seconds to pass.
    let stale_by = lunalux_ptp_clock::STALE_AFTER + Duration::from_secs(1);
    writer.publish(&PublishedClock {
        anchor_raw_ns: raw,
        anchor_ptp_ns: expected_ptp_ns(raw),
        freq_ppb: FREQ_PPB,
        error_ns: 52_800,
        heartbeat_raw_ns: raw.saturating_sub(stale_by.as_nanos() as u64),
        state: LockState::Locked,
        steps: 1,
        ever_locked: true,
        grandmaster: Some(BENCH_GM),
        domain: 127,
        mechanism: Mechanism::Hardware,
        writer_pid: 0,
    });

    let clock = HostClock::open_at(&path).expect("the region is there");
    match clock.read() {
        Err(ClockError::Stale { age, .. }) => {
            assert!(age > lunalux_ptp_clock::STALE_AFTER, "age was {age:?}");
            assert!(
                !clock.read().unwrap_err().is_off(),
                "stale is a fault, not a setting"
            );
        }
        other => panic!("a silent region did not read as stale: {other:?}"),
    }

    // The hot path still coasts rather than stepping — a session already
    // anchored to grandmaster time must not become something else.
    assert!(clock.coasting().is_ok());
    let timebase = clock.timebase();
    assert_eq!(
        timebase.quality().state,
        ClockState::Holdover,
        "a clock nobody is disciplining any more is in holdover"
    );
    assert!(timebase.quality().grandmaster.is_some());

    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A heartbeat *ahead* of the raw clock means the region outlived a
/// reboot — the raw clock counts from boot on both platforms, so a fresh
/// boot's reading is smaller than yesterday's heartbeat.
#[test]
fn a_region_that_outlived_a_reboot_reads_as_stale() {
    let dir = temp_dir("reboot");
    let path = region_in(&dir);
    let writer = ClockWriter::create_at(&path, 127).expect("claim the clock");
    let host = lunalux_timebase::SystemTimeBase::new();
    let raw = host.raw_clock_ns().expect("a real raw clock");

    writer.publish(&PublishedClock {
        anchor_raw_ns: raw,
        anchor_ptp_ns: expected_ptp_ns(raw),
        freq_ppb: FREQ_PPB,
        error_ns: 52_800,
        // An hour in the future: impossible on a monotonic clock unless
        // the clock restarted underneath the file.
        heartbeat_raw_ns: raw + 3_600_000_000_000,
        state: LockState::Locked,
        steps: 1,
        ever_locked: true,
        grandmaster: Some(BENCH_GM),
        domain: 127,
        mechanism: Mechanism::Hardware,
        writer_pid: 0,
    });

    let clock = HostClock::open_at(&path).expect("the region is there");
    assert!(matches!(clock.read(), Err(ClockError::Stale { .. })));

    drop(writer);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The region is per user and the file is private to it. A clock another
/// user could write is a clock that can lie to your sender.
#[test]
fn the_region_and_its_directory_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("private").join("nested");
    let path = region_in(&dir);
    let writer = ClockWriter::create_at(&path, 127).expect("claim the clock");

    let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600, "the region is readable by another user");
    let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "the region's directory is not private");

    drop(writer);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

/// The hot path keeps its shape after the service goes away.
///
/// `now()` is called per packet, so it must build no error value even in
/// the branch where there is no clock — a sender that outlives its PTP
/// service would otherwise allocate a `PathBuf` for every packet of the
/// rest of its life. This checks the behaviour that rule produces: after
/// a clean stop, `now()` still answers, still runs forward, and reports
/// itself free-running rather than pretending.
#[test]
fn the_hot_path_still_answers_after_the_service_goes() {
    let dir = temp_dir("after");
    let path = region_in(&dir);
    let (child, clock) = start_writer(&path);
    let timebase = clock.timebase();

    let locked = timebase.now();
    assert_eq!(timebase.quality().state, ClockState::Locked);

    stop_writer(&path, child);

    // Still answers, still running forward from where it was, and still
    // grandmaster time — *not* the raw host clock, which is a different
    // epoch entirely. On this bench that fallback would move the media
    // clock backwards by about a month.
    let after = timebase.now();
    assert!(after >= locked, "the media clock went backwards");
    assert!(
        after.0 - locked.0 < 5_000_000_000,
        "the media clock jumped {} ns when the service went — it stepped \
         rather than coasted",
        after.0 - locked.0
    );
    // Nobody is disciplining it any more, and that is what holdover
    // means. It keeps naming the master, because it is still that
    // master's clock coasting — what it must never say is `Locked`.
    let quality = timebase.quality();
    assert_eq!(quality.state, ClockState::Holdover);
    assert!(quality.grandmaster.is_some());
    assert!(
        quality.source.contains("stopped"),
        "the source should say the service has gone: {}",
        quality.source
    );
    // Thousands of calls on the degraded path, which is the shape a real
    // sender would take: 60 frames a second of packets, forever.
    let mut previous = after;
    for _ in 0..10_000 {
        let now = timebase.now();
        assert!(now >= previous);
        previous = now;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
