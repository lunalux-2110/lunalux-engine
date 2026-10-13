//! R-43: quitting the engine, every way it can be quit.
//!
//! - "Quit LunaLux" asks first when anything is on air, so the engine says
//!   what that is: [`App::on_air`], served in `/api/v1/status`.
//! - `systemctl stop` — every upgrade and every removal of the .deb — and
//!   Ctrl-C quit the way `/api/v1/shutdown` does. Before R-43 they killed the
//!   engine outright, and it never left the NMOS registry (LX-12).

mod support;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_bench::app::App;
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};
use support::{free_port, wait_until};

const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=Camera 4\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.4/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

/// A window that is always open, so a Watch stays on the air.
struct Window;

impl LaunchedProcess for Window {
    fn poll(&mut self) -> ProcessState {
        ProcessState::Running
    }
    fn kill(&mut self) {}
}

struct Windows;

impl ProcessLauncher for Windows {
    fn spawn(
        &self,
        _binary: Binary,
        _args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        Ok(Box::new(Window))
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-quit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(directory: &Path) -> lunalux_config::Config {
    let mut config = lunalux_config::Config::default();
    config.bench.results = directory.join("results");
    config.streams.directory = directory.join("streams");
    config
}

#[test]
fn on_air_names_what_quitting_would_stop_and_nothing_when_nothing_is_on() {
    let directory = temp_dir("on-air");
    let app = App::new_with_launcher(
        config(&directory),
        directory.join("config.toml"),
        Arc::new(Windows),
    );
    assert!(app.on_air().is_empty(), "a fresh engine has nothing on air");

    // The engine's own viewer window — a Watch — closes with it (P-03), so
    // it is on the air as far as quitting goes. LunaLux Viewer's windows
    // are their own application's since V-06, and are not counted.
    app.start_watch_sdp(None, SDP).unwrap();
    let on_air = app.on_air();
    assert_eq!(on_air.receiving, ["Camera 4"], "the channel being watched");
    assert!(on_air.sending.is_empty());
    assert!(!on_air.is_empty());

    app.stop_watch("Camera 4").unwrap();
    assert!(app.on_air().is_empty(), "a stopped Watch is off the air");
}

/// The real binary, a real signal. About a second: the engine has to be up
/// before there is anything to quit cleanly.
#[cfg(unix)]
#[test]
fn sigterm_is_a_clean_quit_not_a_kill() {
    let directory = temp_dir("sigterm");
    let mut config = config(&directory);
    // Off the network: a node on loopback is not advertised, and the one
    // registry it may register with is a port nothing answers on.
    config.network.interface = lunalux_net::list_interfaces()
        .unwrap()
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .map(|i| i.name);
    config.registry.address = Some("127.0.0.1".into());
    config.registry.port = free_port();
    config.node.port = free_port();
    let settings = directory.join("config.toml");
    std::fs::write(&settings, config.to_toml()).unwrap();

    let port = free_port();
    let mut engine = Command::new(env!("CARGO_BIN_EXE_lunalux-bench"))
        .arg("--config")
        .arg(&settings)
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let up = wait_until(Duration::from_secs(20), || {
        std::net::TcpStream::connect(("127.0.0.1", port)).ok()
    });
    assert!(up.is_some(), "the engine never served its page");

    // SAFETY: a signal to the child this test started.
    unsafe { libc::kill(engine.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = engine.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the engine did not quit on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    engine
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();

    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM killed the engine instead of quitting it ({status}): {said}"
    );
    assert!(
        said.contains("SIGTERM — leaving the NMOS registry"),
        "the engine did not say it quit cleanly: {said}"
    );
}
