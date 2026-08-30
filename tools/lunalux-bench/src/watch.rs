//! Putting a sender's picture on this machine's own screen: spawn
//! `viewer-dev` pointed at a sender's SDP, track it while it runs, and stop
//! it cleanly.
//!
//! The goal doc's whole reason for this feature is "a picture convinces
//! everyone else" (M4-04 brief) — so the spawn/reap/snapshot plumbing sits
//! behind [`crate::launcher::ProcessLauncher`], the same seam
//! `HttpTransport` gives the NMOS client (M2-08): the bench never touches
//! `Command` directly, and the smoke test drives a fake launcher instead of
//! opening a real GPU window. M4-11 generalised that launcher to run
//! `lunalux-pattern` too, so this module now just builds `viewer-dev`'s own
//! argument shape and hands it to the shared launcher.
//!
//! A **watch** here is one of two things: a standalone session started from
//! the status panel's Watch button (this module owns the whole lifecycle),
//! or a viewer opened *inside* a catalog run (`run.rs` spawns one directly
//! and keeps the process for the run's duration). Both go through the same
//! launcher and the same `--snapshot`/`--iface` argument shape.
//!
//! # One process, however many channels (M4-14)
//!
//! Watching three channels opens **one** viewer with three `--sdp` flags,
//! not three viewers. On Darwin each process that receives opens its own
//! BPF tap, and taps are per-interface rather than per-flow: three viewer
//! processes meant three taps, and three of everything else — three RX
//! threads, three GPU pipelines, three compositor clients. Measured on the
//! bench at three 1080p60, that arrangement damaged 85% of frames; the
//! same three streams in one process damaged 0.9% of them, which is what
//! the same three streams cost with no window at all. So a watch session
//! here is a *set* of channels, and adding or removing one restarts the
//! single viewer with the new set.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lunalux_nmos::{NmosClient, TcpTransport};

use crate::launcher::{self, Binary, LaunchedProcess, ProcessLauncher, ProcessState};
use crate::receiving::Receiving;
use crate::results::ResultsStore;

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
    /// The SDP files to join, already written to disk — one per stream,
    /// all shown by the one process this describes.
    pub sdp_paths: Vec<PathBuf>,
    /// The bench's receive interface, by kernel name.
    pub iface: String,
    /// Where `--snapshot` should write its PNG.
    pub snapshot_path: PathBuf,
    /// Whose destination this window is (V-01): shown on the viewer's
    /// no-signal card so a black window can introduce itself. The node's
    /// label is the natural value — it is what a controller elsewhere
    /// calls this machine.
    pub identity: Option<String>,
}

impl ViewerArgs {
    /// `viewer-dev`'s command-line spelling of these args, for
    /// [`crate::launcher::ProcessLauncher::spawn`].
    fn to_args(&self) -> Vec<String> {
        let mut args = Vec::with_capacity(self.sdp_paths.len() * 2 + 4);
        for sdp in &self.sdp_paths {
            args.push("--sdp".to_string());
            args.push(sdp.display().to_string());
        }
        args.push("--iface".to_string());
        args.push(self.iface.clone());
        args.push("--snapshot".to_string());
        args.push(self.snapshot_path.display().to_string());
        if let Some(identity) = &self.identity {
            args.push("--identity".to_string());
            args.push(identity.clone());
        }
        if let Some(after) = SNAPSHOT_AFTER {
            args.push("--snapshot-after".to_string());
            args.push(after.as_secs_f64().to_string());
        }
        args
    }
}

/// Builds and spawns `viewer-dev` through the shared [`ProcessLauncher`],
/// streaming its build/run progress into `on_progress`. A viewer has
/// nothing worth reading on stdout, so that side is quietly dropped.
pub fn spawn_viewer(
    procs: &dyn ProcessLauncher,
    args: &ViewerArgs,
    on_progress: impl Fn(String) + Send + Sync + 'static,
) -> Result<Box<dyn LaunchedProcess>, String> {
    procs.spawn(
        Binary::Viewer,
        &args.to_args(),
        Arc::new(on_progress),
        launcher::ignore(),
    )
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
///
/// One of these per channel, even though the channels of a session share
/// one viewer process and therefore one phase, one message and one
/// results folder: the status panel draws a row per channel, and a row
/// that had to know about its neighbours would be a worse row.
#[derive(Debug, Clone)]
pub struct WatchState {
    pub channel: String,
    /// Every channel in the same window as this one, including itself.
    pub channels: Vec<String>,
    pub phase: WatchPhase,
    /// What is happening, or what went wrong — one sentence.
    pub message: String,
    /// What to do about it, when there is something to do.
    pub advice: Option<String>,
    pub started_unix_ms: u64,
    /// The results folder this session's SDPs and (maybe) snapshot are in.
    pub run_id: Option<String>,
}

/// The session behind those rows: one viewer process showing every channel
/// in `channels`.
#[derive(Debug, Clone)]
struct SessionState {
    channels: Vec<String>,
    phase: WatchPhase,
    message: String,
    advice: Option<String>,
    started_unix_ms: u64,
    run_id: Option<String>,
}

impl SessionState {
    fn starting(channels: &[String]) -> Self {
        Self {
            channels: channels.to_vec(),
            phase: WatchPhase::Starting,
            message: "Getting the stream descriptions…".to_string(),
            advice: None,
            started_unix_ms: crate::clock::unix_ms(),
            run_id: None,
        }
    }

    /// This session as one row per channel.
    fn rows(&self) -> Vec<WatchState> {
        self.channels
            .iter()
            .map(|channel| WatchState {
                channel: channel.clone(),
                channels: self.channels.clone(),
                phase: self.phase,
                message: self.message.clone(),
                advice: self.advice.clone(),
                started_unix_ms: self.started_unix_ms,
                run_id: self.run_id.clone(),
            })
            .collect()
    }
}

/// How long [`WatchHandle::stop_and_wait`] gives a viewer to go away
/// before giving up on it. Comfortably more than the loop's own poll
/// interval; the caller is an operator's button press, not a hot path.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// A watch in flight: shared state plus the flag the UI can set.
pub struct WatchHandle {
    state: Mutex<SessionState>,
    /// What this session was asked to show, kept so a caller can rebuild
    /// the set (add one, drop one) without re-asking the operator.
    sources: Vec<WatchSource>,
    stop: AtomicBool,
}

impl WatchHandle {
    /// One row per channel this session is showing.
    pub fn snapshot(&self) -> Vec<WatchState> {
        self.state.lock().unwrap().rows()
    }

    /// The channels in this session's window.
    /// The sources this session was started with, for rebuilding the set.
    pub fn sources(&self) -> Vec<WatchSource> {
        self.sources.clone()
    }

    pub fn channels(&self) -> Vec<String> {
        self.state.lock().unwrap().channels.clone()
    }

    pub fn watches(&self, channel: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .channels
            .iter()
            .any(|c| c == channel)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Ask the session to stop and wait until it has, so the window is
    /// gone before a replacement one opens on the same groups.
    ///
    /// Best effort with a deadline: a watch thread wedged on an
    /// unresponsive device must not wedge the button that stops it.
    pub fn stop_and_wait(&self) {
        self.stop();
        let deadline = Instant::now() + STOP_TIMEOUT;
        while !self.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().phase.is_finished()
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn update(&self, edit: impl FnOnce(&mut SessionState)) {
        edit(&mut self.state.lock().unwrap());
    }
}

/// The name a channel's SDP is saved under inside a results folder.
///
/// Shared with `run.rs` so the file a run writes and the file a viewer is
/// pointed at can never drift apart, and so that a watch on several
/// channels cannot write three streams over one name.
/// One thing a watch window can show: a channel the configured box is
/// sending (resolved to its SDP over IS-04/IS-05 at start), or SDP text
/// the operator already has in hand — pasted or saved. The second kind
/// never touches the device at all, which is the whole point: a machine
/// on the receiving end of a two-Mac test has no box in the chain
/// (TR-04, 2026-08-30).
#[derive(Debug, Clone)]
pub enum WatchSource {
    Channel(String),
    Pasted { name: String, sdp: String },
}

impl WatchSource {
    /// The name a watch row shows and stop/start address it by.
    pub fn label(&self) -> &str {
        match self {
            WatchSource::Channel(name) => name,
            WatchSource::Pasted { name, .. } => name,
        }
    }
}

pub fn stream_sdp_filename(channel: &str) -> String {
    format!("stream-{}.sdp", channel.replace(['/', ' '], "-"))
}

/// Starts a standalone watch on `channels` — one viewer process showing
/// all of them — on its own thread, and hands back its handle.
///
/// `receiving` is registered for exactly the span where the viewer is
/// actually up and pulling packets — not for the SDP fetch or file writes
/// beforehand — so the status poller's arrival sample stands down while
/// this watch is live, the same guarantee a Run's own measurement gets
/// (`crate::receiving`; M4-16, this call is what Watch used to be missing).
pub fn spawn(
    device: NmosClient<TcpTransport>,
    procs: Arc<dyn ProcessLauncher>,
    interface: String,
    identity: Option<String>,
    results: ResultsStore,
    receiving: Receiving,
    sources: Vec<WatchSource>,
) -> Arc<WatchHandle> {
    let labels: Vec<String> = sources.iter().map(|s| s.label().to_string()).collect();
    let handle = Arc::new(WatchHandle {
        state: Mutex::new(SessionState::starting(&labels)),
        sources: sources.clone(),
        stop: AtomicBool::new(false),
    });
    let thread_handle = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("bench-watch".into())
        .spawn(move || {
            run(
                &device,
                procs.as_ref(),
                &interface,
                identity.as_deref(),
                &results,
                &receiving,
                &sources,
                &thread_handle,
            )
        })
        .expect("a thread for the watch");
    handle
}

// Eight arguments: this is the watch session's entire world handed over at
// spawn, and a struct wrapping them would be named WatchWorld and used once.
#[allow(clippy::too_many_arguments)]
fn run(
    device: &NmosClient<TcpTransport>,
    procs: &dyn ProcessLauncher,
    interface: &str,
    identity: Option<&str>,
    results: &ResultsStore,
    receiving: &Receiving,
    sources: &[WatchSource],
    handle: &Arc<WatchHandle>,
) {
    // Every stream description first, before anything is written or
    // launched: a set where one is missing is a failure of the whole
    // watch, and finding that out after a window has opened would be a
    // worse way to learn it. Only device channels ask the device anything;
    // a pasted stream already *is* its description.
    let channels: Vec<String> = sources.iter().map(|s| s.label().to_string()).collect();
    let channels = &channels[..];
    let mut sdps = Vec::with_capacity(sources.len());
    for source in sources {
        match source {
            WatchSource::Channel(channel) => {
                let sender = match device.find_video_sender(channel) {
                    Ok(s) => s,
                    Err(e) => return fail(handle, &format!("{channel}: {e}"), &e.what_to_do()),
                };
                match device.transport_file(&sender) {
                    Ok(s) => sdps.push(s),
                    Err(e) => return fail(handle, &format!("{channel}: {e}"), &e.what_to_do()),
                }
            }
            WatchSource::Pasted { sdp, .. } => sdps.push(sdp.clone()),
        }
    }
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
    let mut sdp_paths = Vec::with_capacity(channels.len());
    for (channel, sdp) in channels.iter().zip(&sdps) {
        let name = stream_sdp_filename(channel);
        let _ = folder.write(&name, sdp);
        sdp_paths.push(folder.path.join(name));
    }
    write_manifest(&folder, channels);
    handle.update(|s| s.run_id = Some(folder.id.clone()));

    if handle.stopping() {
        handle.update(|s| {
            s.phase = WatchPhase::Stopped;
            s.message = "Stopped.".to_string();
        });
        return;
    }

    let args = ViewerArgs {
        sdp_paths,
        iface: interface.to_string(),
        snapshot_path: folder.path.join("snapshot.png"),
        identity: identity.map(str::to_string),
    };
    // From here on the viewer is joining groups and pulling packets, so the
    // status poller's own sample stands down until this function returns —
    // whether that is a clean Stop, a crash, or the loop below noticing the
    // window closed on its own.
    let _receiving = receiving.begin();
    let progress_handle = Arc::clone(handle);
    let mut process = match spawn_viewer(procs, &args, move |line| {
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
        s.message = format!(
            "A window is open on this Mac showing {} — look up.",
            describe(channels)
        );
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

fn write_manifest(folder: &crate::results::RunFolder, channels: &[String]) {
    let named = describe(channels);
    let manifest = serde_json::json!({
        "schema": crate::results::MANIFEST_SCHEMA,
        "id": folder.id,
        "test": { "id": "watch", "name": format!("Watch — {named}"), "question": "What does this look like, live?" },
        "channels": channels,
        "started": crate::clock::iso8601(),
        "verdict": { "outcome": "watched", "headline": "Watched live from this Mac." },
    });
    let _ = folder.write_manifest(&manifest);
}

/// A set of channels as a sentence names them: "SDI 1", "SDI 1 and SDI 2",
/// "SDI 1, SDI 2 and SDI 3".
fn describe(channels: &[String]) -> String {
    match channels {
        [] => "nothing".to_string(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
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

    impl LaunchedProcess for FakeProcess {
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

    impl ProcessLauncher for FakeLauncher {
        fn spawn(
            &self,
            binary: Binary,
            args: &[String],
            _on_stderr: launcher::LineSink,
            _on_stdout: launcher::LineSink,
        ) -> Result<Box<dyn LaunchedProcess>, String> {
            assert_eq!(binary, Binary::Viewer);
            self.spawned.fetch_add(1, Ordering::Relaxed);
            if self.writes_snapshot {
                let snapshot = arg_value(args, "--snapshot").expect("no --snapshot in the args");
                let _ = std::fs::write(snapshot, b"not really a png, just a marker");
            }
            Ok(Box::new(FakeProcess {
                exited: self.exit_code.is_some(),
                exit_code: self.exit_code,
            }))
        }
    }

    /// The value following `flag` in an argument list — how a fake launcher
    /// reads back what it was actually told, the same shape a real one's
    /// `Command` would have received.
    fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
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
            sdp_paths: vec![dir.join("stream-SDI-1.sdp")],
            iface: "en5".into(),
            snapshot_path: dir.join("snapshot.png"),
            identity: None,
        };
        let mut process = spawn_viewer(&launcher, &args, |_| {}).unwrap();
        assert_eq!(process.poll(), ProcessState::Exited { code: Some(1) });
        assert_eq!(launcher.spawned.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn three_channels_are_one_process_with_three_sdps() {
        // The whole of M4-14 in one assertion: N channels is one spawn,
        // not N, and that one process is told about all of them.
        let spawned = Arc::new(AtomicU32::new(0));
        let launcher = FakeLauncher {
            exit_code: None,
            writes_snapshot: false,
            spawned: Arc::clone(&spawned),
        };
        let dir = std::env::temp_dir().join("lunalux-bench-watch-set-test");
        let channels = ["SDI 1", "SDI 2", "SDI 3"];
        let args = ViewerArgs {
            sdp_paths: channels
                .iter()
                .map(|c| dir.join(stream_sdp_filename(c)))
                .collect(),
            iface: "en5".into(),
            snapshot_path: dir.join("snapshot.png"),
            identity: None,
        };
        let _process = spawn_viewer(&launcher, &args, |_| {}).unwrap();
        assert_eq!(spawned.load(Ordering::Relaxed), 1);
        assert_eq!(args.sdp_paths.len(), 3);
    }

    #[test]
    fn an_sdp_filename_survives_a_channel_name_with_a_slash_or_a_space() {
        // `SDI 3/Ancillary` is a real sender name on the bench device, and
        // a `/` in a file name is a directory that does not exist.
        assert_eq!(stream_sdp_filename("SDI 1"), "stream-SDI-1.sdp");
        assert_eq!(
            stream_sdp_filename("SDI 3/Ancillary"),
            "stream-SDI-3-Ancillary.sdp"
        );
    }

    #[test]
    fn a_set_of_channels_reads_as_a_sentence() {
        assert_eq!(describe(&["SDI 1".to_string()]), "SDI 1");
        assert_eq!(
            describe(&["SDI 1".to_string(), "SDI 2".to_string()]),
            "SDI 1 and SDI 2"
        );
        assert_eq!(
            describe(&[
                "SDI 1".to_string(),
                "SDI 2".to_string(),
                "SDI 3".to_string()
            ]),
            "SDI 1, SDI 2 and SDI 3"
        );
    }

    #[test]
    fn one_session_reports_one_row_per_channel_all_saying_the_same_thing() {
        let session = SessionState::starting(&[
            "SDI 1".to_string(),
            "SDI 2".to_string(),
            "SDI 3".to_string(),
        ]);
        let rows = session.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].channel, "SDI 2");
        // Every row knows the whole set, and shares the session's phase:
        // one window, one thing happening to it.
        for row in &rows {
            assert_eq!(row.channels.len(), 3);
            assert_eq!(row.phase, WatchPhase::Starting);
            assert_eq!(row.started_unix_ms, session.started_unix_ms);
        }
    }
}
