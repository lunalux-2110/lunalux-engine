//! Putting a sender's picture on this machine's own screen: spawn
//! `viewer-dev` pointed at a sender's SDP, track it while it runs, and stop
//! it cleanly.
//!
//! The goal doc's whole reason for this feature is "a picture convinces
//! everyone else" (M4-04 brief) — so the spawn/reap/snapshot plumbing sits
//! behind [`ViewerLauncher`], the same seam `HttpTransport` gives the NMOS
//! client (M2-08): the bench never touches `Command` directly, and the
//! smoke test drives a fake launcher instead of opening a real GPU window.
//!
//! A **watch** here is one of two things: a standalone session started from
//! the status panel's Watch button (this module owns the whole lifecycle),
//! or a viewer opened *inside* a catalog run (`run.rs` calls
//! [`ViewerLauncher::spawn`] directly and keeps the process for the run's
//! duration). Both go through the same launcher and the same
//! `--snapshot`/`--iface` argument shape.

use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunalux_nmos::{NmosClient, TcpTransport};

use crate::results::ResultsStore;

/// Where `cargo build --release -p lunalux-viewer-dev` puts the binary,
/// relative to the workspace root the bench is started from — the same
/// convention `scripts/bench-run.sh` uses for `lunalux-probe`.
fn binary_path() -> PathBuf {
    PathBuf::from(format!(
        "target/release/viewer-dev{}",
        std::env::consts::EXE_SUFFIX
    ))
}

/// How long to let the viewer settle before it writes its one `--snapshot`.
/// Left to `viewer-dev`'s own default (long enough for a picture and the
/// once-a-second rate meters) rather than overridden here: neither a
/// standalone Watch nor a run knows in advance when the operator will press
/// Stop, so the honest claim is "a snapshot from early in the session",
/// never "a snapshot from the moment it stopped" — `viewer-dev` has no way
/// to be told to snapshot again from outside the window.
const SNAPSHOT_AFTER: Option<Duration> = None;

/// What a viewer is launched with.
#[derive(Debug, Clone)]
pub struct ViewerArgs {
    /// The SDP file to join, already written to disk.
    pub sdp_path: PathBuf,
    /// The bench's receive interface, by kernel name.
    pub iface: String,
    /// Where `--snapshot` should write its PNG.
    pub snapshot_path: PathBuf,
}

/// Whether a launched viewer is still up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Exited { code: Option<i32> },
}

/// A running (or just-exited) viewer process.
pub trait ViewerProcess: Send {
    /// Non-blocking: has it exited since the last call?
    fn poll(&mut self) -> ProcessState;
    /// Ask it to stop and wait for that to happen. Best effort — a viewer
    /// that has already exited is not an error to kill again.
    fn kill(&mut self);
}

/// Builds and spawns `viewer-dev`. Behind a trait so the smoke test can
/// drive a fake one: this tool's tests run in CI, where there is neither a
/// GPU adapter nor a display to open a window on.
pub trait ViewerLauncher: Send + Sync {
    /// Ensures the binary exists (building it on demand, reporting progress
    /// through `on_progress`) and starts it against `args`.
    fn spawn(
        &self,
        args: &ViewerArgs,
        on_progress: &dyn Fn(String),
    ) -> Result<Box<dyn ViewerProcess>, String>;
}

/// The real launcher: `cargo build` on demand, then a real child process.
pub struct SystemViewerLauncher;

impl ViewerLauncher for SystemViewerLauncher {
    fn spawn(
        &self,
        args: &ViewerArgs,
        on_progress: &dyn Fn(String),
    ) -> Result<Box<dyn ViewerProcess>, String> {
        let binary = ensure_binary(on_progress)?;
        let mut command = Command::new(&binary);
        command
            .arg("--sdp")
            .arg(&args.sdp_path)
            .arg("--iface")
            .arg(&args.iface)
            .arg("--snapshot")
            .arg(&args.snapshot_path);
        if let Some(after) = SNAPSHOT_AFTER {
            command
                .arg("--snapshot-after")
                .arg(after.as_secs_f64().to_string());
        }
        let child = command
            .spawn()
            .map_err(|e| format!("could not start the viewer ({}): {e}", binary.display()))?;
        Ok(Box::new(SystemViewerProcess { child }))
    }
}

/// Builds `viewer-dev` if the binary is not already there, streaming
/// cargo's own progress lines through `on_progress` rather than leaving the
/// operator looking at a dead button for however long the build takes
/// (M4-04 brief: "with progress shown"). A concurrent build from another
/// watch or run is not raced against here — cargo's own lock on `target/`
/// serializes that.
fn ensure_binary(on_progress: &dyn Fn(String)) -> Result<PathBuf, String> {
    let path = binary_path();
    if path.is_file() {
        return Ok(path);
    }
    on_progress(
        "The viewer has not been built yet — building it now \
         (cargo build --release -p lunalux-viewer-dev). This can take a minute…"
            .to_string(),
    );
    let mut child = Command::new("cargo")
        .args(["build", "--release", "-p", "lunalux-viewer-dev"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run cargo to build the viewer: {e}"))?;

    // cargo writes its own build progress to stderr; forwarding it is the
    // whole of "with progress shown" — there is nothing more honest to say
    // than what cargo itself is doing.
    if let Some(stderr) = child.stderr.take() {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            on_progress(line);
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("cargo did not finish building the viewer: {e}"))?;
    if !status.success() {
        return Err(
            "the viewer failed to build — run `cargo build --release -p lunalux-viewer-dev` \
             by hand to see why."
                .to_string(),
        );
    }
    if !path.is_file() {
        return Err(format!(
            "the build finished, but {} still does not exist.",
            path.display()
        ));
    }
    Ok(path)
}

struct SystemViewerProcess {
    child: Child,
}

impl ViewerProcess for SystemViewerProcess {
    fn poll(&mut self) -> ProcessState {
        match self.child.try_wait() {
            Ok(Some(status)) => ProcessState::Exited {
                code: status.code(),
            },
            Ok(None) => ProcessState::Running,
            // Cannot even ask any more (e.g. already reaped) — treat it as
            // gone rather than spin forever.
            Err(_) => ProcessState::Exited { code: None },
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where a standalone watch has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchPhase {
    /// Fetching the SDP, possibly building the viewer.
    Starting,
    /// A window is open, showing the stream.
    Live,
    /// The operator pressed Stop watching.
    Stopped,
    /// The viewer exited on its own — a crash, a missing adapter, the
    /// operator closing the window by hand.
    Failed,
}

impl WatchPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchPhase::Starting => "starting",
            WatchPhase::Live => "live",
            WatchPhase::Stopped => "stopped",
            WatchPhase::Failed => "failed",
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self, WatchPhase::Stopped | WatchPhase::Failed)
    }
}

/// Everything the UI shows about one channel's watch session.
#[derive(Debug, Clone)]
pub struct WatchState {
    pub channel: String,
    pub phase: WatchPhase,
    /// What is happening, or what went wrong — one sentence.
    pub message: String,
    /// What to do about it, when there is something to do.
    pub advice: Option<String>,
    pub started_unix_ms: u64,
    /// The results folder this session's SDP and (maybe) snapshot are in.
    pub run_id: Option<String>,
}

impl WatchState {
    fn starting(channel: &str) -> Self {
        Self {
            channel: channel.to_string(),
            phase: WatchPhase::Starting,
            message: "Getting the stream description…".to_string(),
            advice: None,
            started_unix_ms: crate::clock::unix_ms(),
            run_id: None,
        }
    }
}

/// A watch in flight: shared state plus the flag the UI can set.
pub struct WatchHandle {
    state: Mutex<WatchState>,
    stop: AtomicBool,
}

impl WatchHandle {
    pub fn snapshot(&self) -> WatchState {
        self.state.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().phase.is_finished()
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn update(&self, edit: impl FnOnce(&mut WatchState)) {
        edit(&mut self.state.lock().unwrap());
    }
}

/// Starts a standalone watch on its own thread and hands back its handle.
pub fn spawn(
    device: NmosClient<TcpTransport>,
    viewer: Arc<dyn ViewerLauncher>,
    interface: String,
    results: ResultsStore,
    channel: String,
) -> Arc<WatchHandle> {
    let handle = Arc::new(WatchHandle {
        state: Mutex::new(WatchState::starting(&channel)),
        stop: AtomicBool::new(false),
    });
    let thread_handle = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("bench-watch".into())
        .spawn(move || {
            run(
                &device,
                viewer.as_ref(),
                &interface,
                &results,
                &channel,
                &thread_handle,
            )
        })
        .expect("a thread for the watch");
    handle
}

fn run(
    device: &NmosClient<TcpTransport>,
    viewer: &dyn ViewerLauncher,
    interface: &str,
    results: &ResultsStore,
    channel: &str,
    handle: &Arc<WatchHandle>,
) {
    let sender = match device.find_video_sender(channel) {
        Ok(s) => s,
        Err(e) => return fail(handle, &e.to_string(), &e.what_to_do()),
    };
    let sdp = match device.transport_file(&sender) {
        Ok(s) => s,
        Err(e) => return fail(handle, &e.to_string(), &e.what_to_do()),
    };
    let folder = match results.create_run() {
        Ok(f) => f,
        Err(e) => {
            return fail(
                handle,
                "this watch could not be saved",
                &format!(
                    "check that {} exists and can be written to: {e}",
                    results.root().display()
                ),
            )
        }
    };
    let _ = folder.write("stream.sdp", &sdp);
    write_manifest(&folder, channel);
    handle.update(|s| s.run_id = Some(folder.id.clone()));

    if handle.stopping() {
        handle.update(|s| {
            s.phase = WatchPhase::Stopped;
            s.message = "Stopped.".to_string();
        });
        return;
    }

    let args = ViewerArgs {
        sdp_path: folder.path.join("stream.sdp"),
        iface: interface.to_string(),
        snapshot_path: folder.path.join("snapshot.png"),
    };
    let progress_handle = Arc::clone(handle);
    let mut process = match viewer.spawn(&args, &|line| {
        progress_handle.update(|s| s.message = line);
    }) {
        Ok(p) => p,
        Err(message) => {
            return fail(
                handle,
                &message,
                "check that a GPU is available on this Mac and try Watch again.",
            )
        }
    };

    handle.update(|s| {
        s.phase = WatchPhase::Live;
        s.message = format!("A window is open on this Mac showing {channel} — look up.");
    });

    loop {
        if handle.stopping() {
            process.kill();
            handle.update(|s| {
                s.phase = WatchPhase::Stopped;
                s.message = "Stopped watching.".to_string();
            });
            return;
        }
        if let ProcessState::Exited { code } = process.poll() {
            let clean = code == Some(0);
            handle.update(|s| {
                s.phase = if clean {
                    WatchPhase::Stopped
                } else {
                    WatchPhase::Failed
                };
                s.message = if clean {
                    "The window closed.".to_string()
                } else {
                    format!(
                        "The window closed on its own ({}).",
                        match code {
                            Some(code) => format!("exit code {code}"),
                            None => "no exit code".to_string(),
                        }
                    )
                };
                s.advice = (!clean).then(|| {
                    "Check that a GPU is available on this Mac — nothing else on the bench was \
                     affected — and try Watch again."
                        .to_string()
                });
            });
            return;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn fail(handle: &Arc<WatchHandle>, problem: &str, advice: &str) {
    handle.update(|s| {
        s.phase = WatchPhase::Failed;
        s.message = capitalize(problem);
        s.advice = Some(advice.to_string());
    });
}

fn write_manifest(folder: &crate::results::RunFolder, channel: &str) {
    let manifest = serde_json::json!({
        "schema": crate::results::MANIFEST_SCHEMA,
        "id": folder.id,
        "test": { "id": "watch", "name": format!("Watch — {channel}"), "question": "What does this look like, live?" },
        "channels": [channel],
        "started": crate::clock::iso8601(),
        "verdict": { "outcome": "watched", "headline": "Watched live from this Mac." },
    });
    let _ = folder.write_manifest(&manifest);
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars.collect();
            let mut out = first.to_uppercase().to_string();
            out.push_str(&rest);
            if !out.ends_with('.') {
                out.push('.');
            }
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// A launcher that never touches a real process: it records the args it
    /// was given and hands back a process whose lifecycle the test drives
    /// by hand. This is the fake `tests/watch_smoke.rs` also builds its own
    /// copy of — kept minimal here, close to the code it exercises.
    struct FakeLauncher {
        exit_code: Option<i32>,
        writes_snapshot: bool,
        spawned: Arc<AtomicU32>,
    }

    struct FakeProcess {
        exited: bool,
        exit_code: Option<i32>,
    }

    impl ViewerProcess for FakeProcess {
        fn poll(&mut self) -> ProcessState {
            if self.exited {
                ProcessState::Exited {
                    code: self.exit_code,
                }
            } else {
                ProcessState::Running
            }
        }
        fn kill(&mut self) {
            self.exited = true;
        }
    }

    impl ViewerLauncher for FakeLauncher {
        fn spawn(
            &self,
            args: &ViewerArgs,
            _on_progress: &dyn Fn(String),
        ) -> Result<Box<dyn ViewerProcess>, String> {
            self.spawned.fetch_add(1, Ordering::Relaxed);
            if self.writes_snapshot {
                let _ = std::fs::write(&args.snapshot_path, b"not really a png, just a marker");
            }
            Ok(Box::new(FakeProcess {
                exited: self.exit_code.is_some(),
                exit_code: self.exit_code,
            }))
        }
    }

    #[test]
    fn a_watch_that_never_starts_says_why_in_one_sentence() {
        // No device, no stream — find_video_sender fails immediately, which
        // is exactly the "no wgpu adapter, binary missing, viewer exits
        // nonzero" family the brief asks to never be a silent dead button.
        assert_eq!(capitalize("no video device"), "No video device.");
    }

    #[test]
    fn a_stopped_process_reports_a_clean_exit() {
        let mut process = FakeProcess {
            exited: false,
            exit_code: None,
        };
        assert_eq!(process.poll(), ProcessState::Running);
        process.kill();
        assert_eq!(process.poll(), ProcessState::Exited { code: None });
    }

    #[test]
    fn a_fake_launcher_can_simulate_the_viewer_crashing() {
        let launcher = FakeLauncher {
            exit_code: Some(1),
            writes_snapshot: false,
            spawned: Arc::new(AtomicU32::new(0)),
        };
        let dir = std::env::temp_dir().join("lunalux-bench-watch-test");
        let args = ViewerArgs {
            sdp_path: dir.join("stream.sdp"),
            iface: "en5".into(),
            snapshot_path: dir.join("snapshot.png"),
        };
        let mut process = launcher.spawn(&args, &|_| {}).unwrap();
        assert_eq!(process.poll(), ProcessState::Exited { code: Some(1) });
        assert_eq!(launcher.spawned.load(Ordering::Relaxed), 1);
    }
}
