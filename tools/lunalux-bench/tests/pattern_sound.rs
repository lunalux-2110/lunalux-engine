//! P-10: a pattern row's sound comes and goes without its picture.
//!
//! Bench day 3 (2026-10-10): unticking Tone and pressing Apply blacked the
//! picture out for half a second, and ticking it again never brought an
//! audio sender back — not after Apply, not after Stop and Start. Now a
//! row's tone is a `lunalux-pattern tone` of its own and an audio sender of
//! its own on the node, in the picture's session, and Tone on or off moves
//! only that.
//!
//! No socket and no generator: a fake launcher stands in for
//! `lunalux-pattern`, writes the transport files the real one writes, and
//! keeps track of which of its processes are still alive.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::demo::{
    ArrivalBudget, DemoPhase, DemoRequest, PatternRequest, ToneRequest, ToneShape,
};
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

/// One `lunalux-pattern` this test started: its command line, and whether
/// it is still running.
struct Launch {
    args: Vec<String>,
    alive: Arc<AtomicBool>,
}

impl Launch {
    fn is_sound(&self) -> bool {
        self.args.first().map(String::as_str) == Some("tone")
    }
    fn is_picture(&self) -> bool {
        !self.is_sound() && !self.args.iter().any(|a| a == "--sdp-only")
    }
}

type Launches = Arc<Mutex<Vec<Launch>>>;

struct FakeLauncher(Launches);

struct FakeProcess(Arc<AtomicBool>);

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        if self.0.load(Ordering::SeqCst) {
            ProcessState::Running
        } else {
            ProcessState::Exited { code: None }
        }
    }
    fn kill(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter()
        .zip(args.iter().skip(1))
        .find(|(given, _)| *given == flag)
        .map(|(_, value)| value)
}

/// What `lunalux-pattern` writes: a picture (with its own `m=audio` under
/// `--with-tone`), or under `tone` the sound alone, each with a session id
/// of its own as two real processes would have.
fn sdp_for(args: &[String]) -> String {
    let (group, port) = arg(args, "--dest")
        .and_then(|dest| dest.split_once(':'))
        .map(|(group, port)| (group.to_string(), port.parse::<u16>().unwrap()))
        .expect("--dest group:port");
    let channels = if args.iter().any(|a| a == "--channels") {
        16
    } else {
        2
    };
    let audio = |port: u16| {
        format!(
            "m=audio {port} RTP/AVP 97\r\nc=IN IP4 {group}/64\r\n\
             a=rtpmap:97 L24/48000/{channels}\r\na=ptime:1\r\na=mediaclk:direct=0\r\n"
        )
    };
    if args.first().map(String::as_str) == Some("tone") {
        return format!(
            "v=0\r\no=- 222 1 IN IP4 127.0.0.1\r\ns=tone\r\nt=0 0\r\n{}",
            audio(port)
        );
    }
    let mut sdp = format!(
        "v=0\r\no=- 111 1 IN IP4 127.0.0.1\r\ns=Pattern 1\r\nt=0 0\r\n\
         m=video {port} RTP/AVP 96\r\nc=IN IP4 {group}/64\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
         exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
         a=mediaclk:direct=0\r\n"
    );
    if args.iter().any(|a| a == "--with-tone") {
        sdp.push_str(&audio(port + 2));
    }
    sdp
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        let alive = Arc::new(AtomicBool::new(true));
        if binary == Binary::Pattern {
            if let Some(out) = arg(args, "--sdp-out") {
                let _ = std::fs::write(out, sdp_for(args));
            }
            self.0.lock().unwrap().push(Launch {
                args: args.to_vec(),
                alive: Arc::clone(&alive),
            });
        }
        Ok(Box::new(FakeProcess(alive)))
    }
}

fn start(directory: &Path) -> (Arc<App>, Launches) {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    config.network.interface = Some(
        lunalux_net::list_interfaces()
            .expect("enumerate interfaces")
            .into_iter()
            .find(|i| i.flags.is_loopback)
            .expect("a loopback interface")
            .name,
    );
    config.send.groups = lunalux_config::MulticastRange {
        first_group: std::net::Ipv4Addr::new(239, 44, 10, 1),
        last_group: std::net::Ipv4Addr::new(239, 44, 10, 2),
        port: lunalux_ports::free_port(),
    };
    let launches: Launches = Arc::default();
    let quick = ArrivalBudget {
        sample: Duration::from_millis(50),
        attempts: 1,
    };
    let app = App::new_with_launcher_and_demo_arrival_budget(
        config,
        directory.join("config.toml"),
        Arc::new(FakeLauncher(Arc::clone(&launches))),
        quick,
    );
    (app, launches)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-bench-p10-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

fn grid(tone: Option<ToneRequest>) -> DemoRequest {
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
        tone,
    }
}

fn tone(shape: ToneShape) -> Option<ToneRequest> {
    Some(ToneRequest {
        ident: false,
        shape,
        antiphase: false,
    })
}

/// Every sender this machine's node advertises, as `(label, transport
/// file)`, read the way a controller reads them.
fn advertised(app: &App) -> Vec<(String, String)> {
    let node = app.node();
    let version = node.api_versions().last().unwrap();
    let list: Value =
        serde_json::from_str(&node.read(&format!("/x-nmos/node/{version}/senders")).body).unwrap();
    list.as_array()
        .unwrap()
        .iter()
        .map(|sender| {
            let href = sender["manifest_href"].as_str().unwrap();
            (
                sender["label"].as_str().unwrap().to_string(),
                node.read(&href[href.find("/x-manifest").unwrap()..]).body,
            )
        })
        .collect()
}

fn origin(sdp: &str) -> &str {
    sdp.lines()
        .find(|line| line.starts_with("o="))
        .unwrap_or("")
}

fn live(launches: &Launches, which: fn(&Launch) -> bool) -> usize {
    launches
        .lock()
        .unwrap()
        .iter()
        .filter(|launch| which(launch) && launch.alive.load(Ordering::SeqCst))
        .count()
}

fn pictures_started(launches: &Launches) -> usize {
    launches
        .lock()
        .unwrap()
        .iter()
        .filter(|launch| launch.is_picture())
        .count()
}

fn wait_live(app: &App) {
    until("the row to be sending", || {
        app.demo_state(0)
            .is_some_and(|state| state.phase == DemoPhase::Live)
    });
}

/// The row's sound is on the wire and on the node: one tone running, an
/// audio sender `…/Audio` whose file is the sound alone in the picture's
/// session, and the picture's own file carrying no sound.
fn assert_sound_on(app: &App, launches: &Launches, step: &str) {
    until(&format!("{step}: the sound sender"), || {
        advertised(app)
            .iter()
            .any(|(label, _)| label.ends_with("Pattern 1/Audio"))
    });
    assert_eq!(
        live(launches, Launch::is_sound),
        1,
        "{step}: one tone sends"
    );
    let senders = advertised(app);
    let (_, picture) = senders
        .iter()
        .find(|(label, _)| label.ends_with(" · Pattern 1"))
        .expect("the row's picture is advertised");
    let (_, sound) = senders
        .iter()
        .find(|(label, _)| label.ends_with("Pattern 1/Audio"))
        .unwrap();
    assert!(
        sound.contains("m=audio") && !sound.contains("m=video"),
        "{step}: the sound sender carries the sound alone:\n{sound}"
    );
    assert!(
        !picture.contains("m=audio"),
        "{step}: the picture sender carries the picture alone:\n{picture}"
    );
    assert_eq!(
        origin(sound),
        origin(picture),
        "{step}: picture and sound are one session, which is what pairs them (N-16)"
    );
}

fn assert_sound_off(app: &App, launches: &Launches, step: &str) {
    until(
        &format!("{step}: the sound sender to leave the node"),
        || {
            !advertised(app)
                .iter()
                .any(|(label, _)| label.ends_with("Pattern 1/Audio"))
        },
    );
    assert_eq!(live(launches, Launch::is_sound), 0, "{step}: no tone sends");
}

/// The brief's cycle: off, on, off, on, stop, start, on — the audio sender
/// exists and sends each time it should, and the picture is never
/// restarted by a change of sound alone.
#[test]
fn tone_off_and_on_moves_only_the_sound_every_time_stop_and_start_included() {
    let dir = scratch("cycle");
    let (app, launches) = start(&dir);

    app.apply_demo(0, grid(tone(ToneShape::Standard)))
        .expect("the row starts with its sound");
    wait_live(&app);
    assert_sound_on(&app, &launches, "started with Tone");
    assert_eq!(pictures_started(&launches), 1);
    assert_eq!(live(&launches, Launch::is_picture), 1);

    for (step, on) in [("off", false), ("on", true), ("off", false), ("on", true)] {
        let request = grid(if on { tone(ToneShape::Standard) } else { None });
        app.apply_demo(0, request.clone())
            .unwrap_or_else(|e| panic!("Tone {step}: {e}"));
        if on {
            assert_sound_on(&app, &launches, step);
        } else {
            assert_sound_off(&app, &launches, step);
        }
        assert_eq!(
            pictures_started(&launches),
            1,
            "Tone {step} restarted the picture"
        );
        assert_eq!(live(&launches, Launch::is_picture), 1, "Tone {step}");
        assert_eq!(
            app.demo_state(0).unwrap().request,
            request,
            "the row says what it is sending now"
        );
    }

    app.stop_demo(0);
    assert_eq!(live(&launches, Launch::is_picture), 0);
    assert_sound_off(&app, &launches, "stopped");

    app.apply_demo(0, grid(None)).expect("started again");
    wait_live(&app);
    assert_sound_off(&app, &launches, "started without Tone");
    app.apply_demo(0, grid(tone(ToneShape::Standard)))
        .expect("Tone on after Stop and Start");
    assert_sound_on(&app, &launches, "on after Stop and Start");
    assert_eq!(pictures_started(&launches), 2, "one restart: the Start");

    // And a Start with Tone already ticked brings it with the picture.
    app.stop_demo(0);
    assert_sound_off(&app, &launches, "stopped again");
    app.apply_demo(0, grid(tone(ToneShape::Standard)))
        .expect("started with Tone");
    wait_live(&app);
    assert_sound_on(&app, &launches, "started again with Tone");

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A new shape is the sound restarted in it — still not the picture.
#[test]
fn a_new_shape_of_the_sound_restarts_only_the_sound() {
    let dir = scratch("shape");
    let (app, launches) = start(&dir);
    app.apply_demo(0, grid(tone(ToneShape::Standard)))
        .expect("started");
    wait_live(&app);
    assert_sound_on(&app, &launches, "stereo");

    app.apply_demo(0, grid(tone(ToneShape::Embed)))
        .expect("SDI embed");
    until("the 16-channel sound on the node", || {
        advertised(&app)
            .iter()
            .any(|(label, sdp)| label.ends_with("/Audio") && sdp.contains("L24/48000/16"))
    });
    assert_sound_on(&app, &launches, "embed");
    assert_eq!(pictures_started(&launches), 1);
    let sounds: Vec<Vec<String>> = launches
        .lock()
        .unwrap()
        .iter()
        .filter(|launch| launch.is_sound())
        .map(|launch| launch.args.clone())
        .collect();
    assert_eq!(sounds.len(), 2);
    let last = sounds.last().unwrap();
    assert_eq!(arg(last, "--channels").map(String::as_str), Some("16"));
    assert!(
        last.iter().any(|a| a == "--in-phase"),
        "in phase, as --with-tone was"
    );

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sound that belongs to its picture — the channel ident, whose numeral
/// blinks with each beep — stays in the picture's process, and is still an
/// audio sender of its own on the node.
#[test]
fn the_channel_ident_stays_with_its_picture_and_is_still_its_own_sender() {
    let dir = scratch("ident");
    let (app, launches) = start(&dir);
    let ident = grid(Some(ToneRequest {
        ident: true,
        shape: ToneShape::Embed,
        antiphase: false,
    }));
    app.apply_demo(0, ident).expect("started");
    wait_live(&app);
    until("the ident's sound sender", || {
        advertised(&app)
            .iter()
            .any(|(label, _)| label.ends_with("Pattern 1/Audio"))
    });
    assert_eq!(live(&launches, Launch::is_sound), 0, "no separate tone");
    let picture = launches
        .lock()
        .unwrap()
        .iter()
        .find(|launch| launch.is_picture())
        .map(|launch| launch.args.clone())
        .unwrap();
    assert!(picture.iter().any(|a| a == "--tone-ident"));
    let senders = advertised(&app);
    let picture_sdp = &senders
        .iter()
        .find(|(label, _)| label.ends_with(" · Pattern 1"))
        .unwrap()
        .1;
    assert!(!picture_sdp.contains("m=audio"));

    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A row keeps what it is set to — the pattern kind included — through its
/// Stop and a restart of LunaLux (bench day 3.5: back as colour bars).
#[test]
fn a_stopped_row_keeps_its_settings_across_a_restart() {
    let dir = scratch("settings");
    let set = grid(tone(ToneShape::Embed));
    {
        let (app, _launches) = start(&dir);
        app.apply_demo(0, set.clone()).expect("started");
        wait_live(&app);
        app.stop_demo(0);
        assert_eq!(app.row_settings("Pattern 1"), Some(set.clone()));
    }
    let (app, launches) = start(&dir);
    assert_eq!(
        app.row_settings("Pattern 1"),
        Some(set),
        "the next launch knows the grid, not the defaults"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        pictures_started(&launches),
        0,
        "a stopped row stays stopped"
    );
    drop(app);
    let _ = std::fs::remove_dir_all(&dir);
}
