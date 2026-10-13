//! N-15, Bench's half: a row declares the clock it runs on, and says so
//! when it is not sending.
//!
//! Measured on the bench (2026-09-27): Bench relaunched with PTP on, and
//! N-11 restarted Pattern 1 50 ms later — before the follower had locked —
//! so it declared `ts-refclk:localmac` for the rest of its life, and when
//! its rate went to 0 it was still advertised as sending.
//!
//! The clock here is a real region, published by the test the way the
//! node service's follower publishes it, at a path of this binary's own
//! (`LUNALUX_PTP_CLOCK`, the region's documented override). The tests
//! share that one path, so they take turns.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use lunalux_bench::app::App;
use lunalux_bench::demo::{ArrivalBudget, DemoPhase, DemoRequest, PatternRequest};
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};
use lunalux_ptp_clock::{ClockWriter, LockState, Mechanism, PublishedClock};
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// The grandmaster the pretend follower is locked to.
const GM: [u8; 8] = [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74];

fn sdp(ptp: bool) -> String {
    let clock = if ptp {
        "a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127"
    } else {
        "a=ts-refclk:localmac=64-4B-F0-14-1F-50"
    };
    format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=Pattern 1\r\nt=0 0\r\n\
         m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.4/64\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
         {clock}\r\na=mediaclk:direct=0\r\n"
    )
}

/// One test at a time: they share the region.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    static REGION: OnceLock<PathBuf> = OnceLock::new();
    let guard = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    REGION.get_or_init(|| {
        let path = std::env::temp_dir()
            .join(format!("lunalux-n15-{}", std::process::id()))
            .join("ptp-clock.v1");
        std::env::set_var(lunalux_ptp_clock::REGION_ENV, &path);
        path
    });
    guard
}

/// A follower's region, which the test locks and unlocks, with the
/// heartbeat a live service keeps.
struct TestClock {
    writer: Arc<ClockWriter>,
    stop: Arc<AtomicBool>,
    beating: Option<std::thread::JoinHandle<()>>,
}

impl TestClock {
    fn unlocked() -> TestClock {
        let writer =
            Arc::new(ClockWriter::create(127).expect("the test's region can be published"));
        writer.publish(&PublishedClock {
            heartbeat_raw_ns: raw(),
            ..PublishedClock::free_running(127)
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (beating, stopping) = (Arc::clone(&writer), Arc::clone(&stop));
        let beating = std::thread::spawn(move || {
            while !stopping.load(Ordering::Relaxed) {
                beating.beat(raw());
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        TestClock {
            writer,
            stop,
            beating: Some(beating),
        }
    }

    fn lock(&self) {
        let now = raw();
        self.writer.publish(&PublishedClock {
            anchor_raw_ns: now,
            anchor_ptp_ns: 24_031_000_000_000,
            freq_ppb: 0.0,
            error_ns: 200,
            heartbeat_raw_ns: now,
            state: LockState::Locked,
            steps: 1,
            ever_locked: true,
            grandmaster: Some(GM),
            domain: 127,
            mechanism: Mechanism::Software,
            writer_pid: 0,
        });
    }
}

impl Drop for TestClock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The thread holds the writer too; the region is only retired
        // (and free for the next test) once both have let go.
        if let Some(beating) = self.beating.take() {
            let _ = beating.join();
        }
    }
}

fn raw() -> u64 {
    SystemTimeBase::new().raw_clock_ns().expect("a raw clock")
}

#[derive(Default)]
struct Launched {
    /// Each `lunalux-pattern`'s command line, in launch order.
    patterns: Vec<Vec<String>>,
    /// The last generator's stdout, so a test can speak for it.
    stdout: Option<LineSink>,
}

struct FakeLauncher(Arc<Mutex<Launched>>);

struct FakeProcess;

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        ProcessState::Running
    }
    fn kill(&mut self) {}
}

fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter()
        .zip(args.iter().skip(1))
        .find(|(given, _)| *given == flag)
        .map(|(_, value)| value)
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        if binary == Binary::Pattern {
            // What `lunalux-pattern` does first: write the stream it is
            // sending, declaring the clock `--ptp` gave it.
            if let Some(out) = arg(args, "--sdp-out") {
                let _ = std::fs::write(out, sdp(args.iter().any(|a| a == "--ptp")));
            }
            let mut launched = self.0.lock().unwrap();
            launched.patterns.push(args.to_vec());
            launched.stdout = Some(on_stdout);
        }
        Ok(Box::new(FakeProcess))
    }
}

fn start(directory: &Path, ptp: bool) -> (Arc<App>, Arc<Mutex<Launched>>) {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    config.ptp.enabled = ptp;
    config.network.interface = Some(
        lunalux_net::list_interfaces()
            .expect("enumerate interfaces")
            .into_iter()
            .find(|i| i.flags.is_loopback)
            .expect("a loopback interface")
            .name,
    );
    config.send.groups = lunalux_config::MulticastRange {
        first_group: std::net::Ipv4Addr::new(127, 0, 0, 1),
        last_group: std::net::Ipv4Addr::new(127, 0, 0, 2),
        port: lunalux_ports::free_port(),
    };
    let launched = Arc::new(Mutex::new(Launched::default()));
    // Nothing comes back over loopback from a fake generator, so one
    // short look is all the arrival check needs to say so.
    let quick = ArrivalBudget {
        sample: Duration::from_millis(50),
        attempts: 1,
    };
    let app = App::new_with_launcher_and_demo_arrival_budget(
        config,
        directory.join("config.toml"),
        Arc::new(FakeLauncher(Arc::clone(&launched))),
        quick,
    );
    (app, launched)
}

/// The owner's repro: the 720p grid, not the page's 1080p bars.
fn grid_720p() -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Grid {
            pitch: Some(64),
            scroll: Some(3),
        },
        width: 1280,
        height: 720,
        rate: 60,
        moving: false,
        use_anyway: false,
        destination: None,
        channel: String::new(),
        watch: false,
        large_packets: false,
        tone: None,
    }
}

/// The picture half of a command line — everything before the per-run
/// paths, which differ every launch.
fn picture(args: &[String]) -> Vec<String> {
    args.iter()
        .take_while(|arg| *arg != "--dest")
        .filter(|arg| *arg != "--ptp" && *arg != "--ptp-wait" && *arg != "2")
        .cloned()
        .collect()
}

fn on_ptp(args: &[String]) -> bool {
    args.iter().any(|a| a == "--ptp")
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-bench-n15-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn log_says(app: &App, words: &str) -> bool {
    app.demo_state(0)
        .is_some_and(|state| state.log.iter().any(|line| line.contains(words)))
}

/// **The bench day, fixed at its cause.** Bench comes back while its
/// follower is still acquiring; the row it restarts waits for the lock
/// rather than declaring `localmac`, and then starts on PTP with the
/// picture the operator chose.
#[test]
fn a_restarted_row_waits_for_the_clock_it_will_declare() {
    let _turn = one_at_a_time();
    let dir = scratch("waits");

    let clock = TestClock::unlocked();
    clock.lock();
    let (first, launched) = start(&dir, true);
    first.start_demo(0, grid_720p()).expect("row 1 starts");
    until("the first Bench's row", || {
        launched.lock().unwrap().patterns.len() == 1
    });
    let asked = picture(&launched.lock().unwrap().patterns[0]);
    assert!(on_ptp(&launched.lock().unwrap().patterns[0]));
    for state in first.node().sender_states() {
        first.node().sender_transmitting(&state.key, false);
    }
    drop(first);

    // Quit and relaunch: the follower starts again with Bench and has not
    // locked yet.
    drop(clock);
    let clock = TestClock::unlocked();
    let (second, launched) = start(&dir, true);
    second.reconcile_receivers();
    until("the row to say it is waiting for the clock", || {
        second
            .demo_state(0)
            .is_some_and(|state| state.message.contains("PTP clock to lock"))
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        launched.lock().unwrap().patterns.is_empty(),
        "the row started before the clock it declares had locked"
    );

    clock.lock();
    until("the row to start once the clock locked", || {
        launched.lock().unwrap().patterns.len() == 1
    });
    let args = launched.lock().unwrap().patterns[0].clone();
    assert!(on_ptp(&args), "started on PTP: {args:?}");
    assert_eq!(
        picture(&args),
        asked,
        "the operator's picture, not the default"
    );
    drop(second);
    drop(clock);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The wait is bounded: a clock that does not lock gets a free-running
/// stream that says so — and when the clock does lock, the row restarts
/// itself on PTP with its own request, through Apply.
#[test]
fn a_row_that_started_free_running_restarts_on_ptp_when_the_clock_locks() {
    let _turn = one_at_a_time();
    let dir = scratch("follows");

    let clock = TestClock::unlocked();
    let (app, launched) = start(&dir, true);
    app.set_ptp_lock_wait(Duration::from_millis(300));
    app.start_demo(0, grid_720p()).expect("row 1 starts");
    until("the row to start free-running", || {
        launched.lock().unwrap().patterns.len() == 1
    });
    let first = launched.lock().unwrap().patterns[0].clone();
    assert!(!on_ptp(&first), "no lock, no --ptp: {first:?}");
    until("the row to be live", || {
        app.demo_state(0)
            .is_some_and(|s| s.phase == DemoPhase::Live)
    });
    assert!(
        log_says(&app, "sending free-running"),
        "{:?}",
        app.demo_state(0).map(|s| s.log)
    );

    // Still unlocked: nothing to follow.
    app.follow_host_clock();
    assert_eq!(launched.lock().unwrap().patterns.len(), 1);

    clock.lock();
    app.follow_host_clock();
    until("the row to restart on PTP", || {
        launched.lock().unwrap().patterns.len() == 2
    });
    let second = launched.lock().unwrap().patterns[1].clone();
    assert!(on_ptp(&second), "restarted on PTP: {second:?}");
    assert_eq!(picture(&second), picture(&first), "with its own request");
    until("the restarted row to be live on PTP", || {
        app.demo_state(0).is_some_and(|s| {
            s.phase == DemoPhase::Live && s.sdp.as_deref().is_some_and(|f| f.contains("ptp="))
        })
    });
    assert_eq!(app.demo_state(0).unwrap().request, grid_720p());

    // And once on PTP it stays put.
    app.follow_host_clock();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(launched.lock().unwrap().patterns.len(), 2);
    drop(app);
    drop(clock);
    let _ = std::fs::remove_dir_all(&dir);
}

fn stats(elapsed_s: f64, payload_bytes: u64) -> String {
    format!(
        "{{\"elapsed_s\":{elapsed_s},\"frames_sent\":1,\"frames_dropped\":0,\"slots_skipped\":0,\
         \"packets_queued\":1,\"payload_bytes\":{payload_bytes},\"tx_packets\":1,\"tx_drops\":0,\
         \"tx_packets_late\":0,\"rtcp_reports\":0,\"rtcp_dropped\":0}}"
    )
}

fn transmitting(app: &App) -> bool {
    let key = app.sender_row(0).expect("row 1").key;
    app.node()
        .sender_states()
        .iter()
        .any(|state| state.key == key && state.transmitting)
}

/// **A sender that stops sending is not "sending".** The generator is
/// alive; its bytes stop; within two seconds of its own clock the row
/// says why and the node stops advertising it. Bytes again, and it is
/// sending again.
#[test]
fn a_row_whose_bytes_stop_is_not_advertised_as_sending() {
    let _turn = one_at_a_time();
    let dir = scratch("stalls");
    let (app, launched) = start(&dir, false);
    app.start_demo(0, grid_720p()).expect("row 1 starts");
    until("the row to be live", || {
        app.demo_state(0)
            .is_some_and(|s| s.phase == DemoPhase::Live)
    });
    assert!(
        transmitting(&app),
        "{:?}\n{:?}",
        app.demo_state(0).map(|s| s.log),
        app.node()
            .sender_states()
            .iter()
            .map(|s| (s.key.clone(), s.transmitting))
            .collect::<Vec<_>>()
    );
    let say = launched
        .lock()
        .unwrap()
        .stdout
        .clone()
        .expect("a generator");

    say(stats(1.0, 1_000));
    say(stats(2.0, 2_000));
    std::thread::sleep(Duration::from_millis(900));
    assert!(app.demo_state(0).unwrap().not_sending.is_none());
    say(stats(3.0, 2_000));
    say(stats(4.0, 2_000));
    until("the row to say it is not sending", || {
        app.demo_state(0).unwrap().not_sending.is_some()
    });
    assert!(!transmitting(&app), "the node still says it is sending");

    say(stats(5.0, 3_000));
    until("the row to be sending again", || {
        app.demo_state(0).unwrap().not_sending.is_none()
    });
    assert!(transmitting(&app));
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
