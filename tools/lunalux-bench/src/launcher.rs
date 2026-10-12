//! Spawning either of this project's own binaries — `viewer-dev`,
//! `lunalux-pattern` — behind one seam.
//!
//! Watch (M4-04) built the shape this generalises: build the binary on
//! demand with cargo's own progress shown, start it, and kill it on every
//! exit path. A Demo sender (M4-11) needs exactly that for a second
//! binary, so this is the machinery pulled out from under `watch.rs`
//! rather than a second copy of it growing beside `demo.rs` — and, being
//! behind a trait, it is what lets `tests/` drive a fake instead of
//! opening a real GPU window or sending real packets in CI.
//!
//! The one difference from watch.rs's original shape: a launched process's
//! stdout and stderr are now piped and streamed line by line for the whole
//! of its life, not just during the on-demand build. A viewer has nothing
//! worth reading on stdout, but the pattern sender's `--json` stats are
//! exactly that, and a pattern binary that fails after it has started
//! (a bad destination, a socket it cannot open) says why on stderr — both
//! useless to an operator sitting at a browser unless something reads them
//! for it.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// Which of this project's own binaries a launch is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binary {
    /// `viewer-dev`, built from the `lunalux-viewer-dev` package. The
    /// `.pkg` ships this as `LunaLux Viewer.app` in `/Applications`
    /// (`scripts/package.sh`); the `.deb` as `/usr/bin/lunalux-viewer-dev`
    /// (`scripts/build-deb.sh`).
    Viewer,
    /// `lunalux-pattern`, built from the package of the same name. The
    /// `.pkg` ships this as a plain executable in `/usr/local/bin`, the
    /// `.deb` in `/usr/bin`.
    Pattern,
    /// `lunalux-multiview`: what a headless engine starts its walls with
    /// (MV-14). The `.pkg` ships it as `LunaLux Multiview.app`, the `.deb`
    /// as `/usr/bin/lunalux-multiview`.
    Multiview,
}

/// Which operator package's layout the fixed system paths come from. A
/// parameter rather than a `cfg` so each platform's layout is testable on
/// the other: the Linux gate is the only thing that runs the Linux arm
/// otherwise, and it would never see the Mac's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `scripts/package.sh`: apps in `/Applications`, tools in
    /// `/usr/local/bin`.
    Pkg,
    /// `scripts/build-deb.sh` (LX-06, ADR 0031): everything flat in
    /// `/usr/bin`, where Debian puts a packaged program.
    Deb,
}

/// What an operator on this platform installs LunaLux from — `.pkg` or
/// `.deb` — for advice that tells them to (re)install it.
pub(crate) fn operator_package() -> &'static str {
    Layout::HOST.package_name()
}

/// Why a viewer window cannot open on this machine at all, or `None` when
/// it can.
///
/// LX-07. On the bench day of 2026-09-26 a Bench started over ssh — no
/// `WAYLAND_DISPLAY`, no `DISPLAY` — accepted routes and then failed to open
/// any viewer: the route flipped back to unpatched with no message. A
/// window this machine starts inherits Bench's environment, so a Bench with
/// no display can say so before it tries. macOS has no equivalent: its
/// window server is the login session, not a variable.
///
/// MV-14: on a **headless** engine that is the machine's role, not a
/// mistake, and the sentence says so instead of sending the operator to an
/// app grid the machine may not have.
pub(crate) fn no_display() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        return None;
    }
    no_display_in(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("DISPLAY").as_deref(),
        headless(),
    )
}

/// [`no_display`] on the two variables it reads and the role, so a test
/// can hand it every case without touching this process's environment.
fn no_display_in(
    wayland: Option<&std::ffi::OsStr>,
    x11: Option<&std::ffi::OsStr>,
    headless: bool,
) -> Option<&'static str> {
    let set = |value: Option<&std::ffi::OsStr>| value.is_some_and(|v| !v.is_empty());
    if set(wayland) || set(x11) {
        return None;
    }
    Some(if headless {
        HEADLESS_NO_VIEWER
    } else {
        "this machine has no display for a viewer. LunaLux Bench is running outside the \
         desktop session. Open LunaLux Bench from the app grid to run it on the desktop."
    })
}

/// What a headless engine says when asked for a viewer window (MV-14).
pub const HEADLESS_NO_VIEWER: &str = "this machine runs LunaLux headless. It has no screen \
     for a viewer window. Its walls send their pictures instead: route a wall's output to a \
     viewer on another machine.";

/// Whether this engine runs headless (MV-14): started with `--headless`,
/// on a machine with no desktop. A fact about the whole process, set once
/// at start and read wherever a window would otherwise be offered.
static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make this engine headless (MV-14). Called once, at start.
pub fn declare_headless() {
    HEADLESS.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// See [`declare_headless`].
pub fn headless() -> bool {
    HEADLESS.load(std::sync::atomic::Ordering::Relaxed)
}

impl Layout {
    /// The one this build's operator package uses.
    const HOST: Layout = if cfg!(target_os = "macos") {
        Layout::Pkg
    } else {
        Layout::Deb
    };
}

/// Where the operator package actually puts a binary, so [`ensure_binary`]
/// knows what to look for and what to name in an error rather than
/// assuming every shipped binary looks like `viewer-dev`'s app bundle.
enum InstallShape {
    /// A macOS `.app` bundle in `/Applications`, whose executable lives at
    /// `<app_name>/Contents/MacOS/<exe_name>`.
    AppBundle {
        app_name: &'static str,
        exe_name: &'static str,
    },
    /// A plain executable: `/usr/local/bin` from the `.pkg`, `/usr/bin`
    /// from the `.deb`.
    CliTool { exe_name: &'static str },
}

impl Binary {
    fn package(self) -> &'static str {
        match self {
            Binary::Viewer => "lunalux-viewer-dev",
            Binary::Pattern => "lunalux-pattern",
            Binary::Multiview => "lunalux-multiview",
        }
    }

    /// The name `cargo build` gives it under `target/release` — a
    /// developer's workspace layout, never an installed one.
    fn dev_exe_name(self) -> &'static str {
        match self {
            Binary::Viewer => "viewer-dev",
            Binary::Pattern => "lunalux-pattern",
            Binary::Multiview => "lunalux-multiview",
        }
    }

    /// What to call it in a sentence meant for the operator.
    pub fn what(self) -> &'static str {
        match self {
            Binary::Viewer => "the viewer",
            Binary::Pattern => "the pattern sender",
            Binary::Multiview => "the multiviewer",
        }
    }

    fn install_shape(self, layout: Layout) -> InstallShape {
        match self {
            // The `.deb` has no bundles: the viewer is a plain executable
            // like every other, and its icon comes from a `.desktop` file.
            Binary::Viewer if layout == Layout::Deb => InstallShape::CliTool {
                exe_name: "lunalux-viewer-dev",
            },
            Binary::Viewer => InstallShape::AppBundle {
                app_name: "LunaLux Viewer.app",
                exe_name: "lunalux-viewer-dev",
            },
            Binary::Pattern => InstallShape::CliTool {
                exe_name: "lunalux-pattern",
            },
            Binary::Multiview if layout == Layout::Deb => InstallShape::CliTool {
                exe_name: "lunalux-multiview",
            },
            Binary::Multiview => InstallShape::AppBundle {
                app_name: "LunaLux Multiview.app",
                exe_name: "lunalux-multiview",
            },
        }
    }

    /// Where `cargo build --release -p <package>` puts it, relative to the
    /// workspace root the bench is started from — the same convention
    /// `scripts/bench-run.sh` uses for `lunalux-probe`. Only meaningful
    /// when a workspace is actually present; see [`is_workspace_root`].
    fn dev_path(self) -> PathBuf {
        PathBuf::from(format!(
            "target/release/{}{}",
            self.dev_exe_name(),
            std::env::consts::EXE_SUFFIX
        ))
    }

    /// Every place an *installed* copy could be, in the order to try them.
    ///
    /// **A copy sitting beside the running Bench wins over the fixed system
    /// path.** `dev-update` ships Bench and its tools together, so a sibling
    /// is guaranteed to be the *same build* — while `/usr/local/bin` (or
    /// `/Applications`) may still hold a stale copy from an earlier `.pkg`
    /// that `dev-update` never touches. Preferring the system path (the
    /// original R-34 order) made a v0.2.5 dev Bench launch a v0.2.4 pkg
    /// `lunalux-pattern`, which then rejected the `--log` flag L-01 had
    /// added — a version skew from Bench shadowing its own matched tool.
    /// For a `.pkg`-installed Bench the sibling and the system path are the
    /// same location, and dedup collapses them.
    fn install_candidates(self, layout: Layout, current_exe: Option<&Path>) -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        let mut add = |p: PathBuf| {
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        };
        // A tool in the *same directory as the running Bench binary*. This
        // is the headless / LaunchAgent case: Bench runs as the bare
        // `…/LunaLux/bin/lunalux-bench`, not through its `.app`, so it has
        // no bundle structure — but `lunalux-pattern` and
        // `lunalux-viewer-dev` sit right next to it in that same `bin/`.
        // Without this a LaunchAgent Bench found nothing but `/usr/local/bin`
        // (empty on a dev-install machine) and could not launch its own
        // sender (lab-brat, 2026-09-06). Version-matched by construction.
        if let Some(dir) = current_exe.and_then(Path::parent) {
            add(dir.join(self.sibling_exe_name(layout)));
        }
        // The `.app`-bundle case: tools live in `bin/` (a CLI tool) or a
        // sibling `.app` (the viewer), beside the bundle Bench.app lives in.
        if let Some(dir) = current_exe.and_then(bundle_container_dir) {
            add(self.beside_bench(layout, &dir));
        }
        // The `.pkg` system location, last: it may hold a stale copy that
        // `dev-update` never touches, so a version-matched sibling above
        // must win over it (the R-34 version-skew fix).
        add(self.system_path(layout));
        candidates
    }

    /// The binary's plain name as it appears in the tarball's `bin/` — the
    /// same for a CLI tool and for the viewer, both of which ship as a bare
    /// executable there beside `lunalux-bench`.
    fn sibling_exe_name(self, layout: Layout) -> &'static str {
        match self.install_shape(layout) {
            InstallShape::AppBundle { exe_name, .. } | InstallShape::CliTool { exe_name } => {
                exe_name
            }
        }
    }

    /// The version-matched copy that sits beside Bench's own bundle in
    /// `dir` (the directory Bench's `.app` lives in): a `bin/` sibling for
    /// a CLI tool, a sibling `.app` for a bundle.
    fn beside_bench(self, layout: Layout, dir: &Path) -> PathBuf {
        match self.install_shape(layout) {
            InstallShape::AppBundle { app_name, exe_name } => {
                dir.join(app_name).join("Contents/MacOS").join(exe_name)
            }
            InstallShape::CliTool { exe_name } => dir.join("bin").join(exe_name),
        }
    }

    /// The fixed location the operator package installs to — the fallback
    /// when no version-matched sibling is beside Bench.
    fn system_path(self, layout: Layout) -> PathBuf {
        match self.install_shape(layout) {
            InstallShape::AppBundle { app_name, exe_name } => PathBuf::from("/Applications")
                .join(app_name)
                .join("Contents/MacOS")
                .join(exe_name),
            InstallShape::CliTool { exe_name } => layout.bin_dir().join(exe_name),
        }
    }

    /// A sentence naming what should exist, for when nothing does — the
    /// app or tool an operator can go install, never a `cargo` command
    /// (R-19: "never invoke cargo from an installed app").
    fn missing_message(self, layout: Layout) -> String {
        match self.install_shape(layout) {
            InstallShape::AppBundle { app_name, .. } => format!(
                "Could not find {}: {app_name} is not installed in /Applications. Install \
                 LunaLux from its .pkg, then try again.",
                self.what()
            ),
            InstallShape::CliTool { exe_name } => format!(
                "Could not find {}: {exe_name} is not in {} or beside this app. \
                 Install LunaLux from its {}, or update the dev copy, then try again.",
                self.what(),
                layout.bin_dir().display(),
                layout.package_name(),
            ),
        }
    }
}

impl Layout {
    /// Where this package puts a plain executable.
    fn bin_dir(self) -> PathBuf {
        match self {
            Layout::Pkg => PathBuf::from("/usr/local/bin"),
            Layout::Deb => PathBuf::from("/usr/bin"),
        }
    }

    /// What an operator would call the thing they install.
    fn package_name(self) -> &'static str {
        match self {
            Layout::Pkg => ".pkg",
            Layout::Deb => ".deb",
        }
    }
}

/// If `exe` looks like it sits inside a macOS `.app` bundle —
/// `.../Something.app/Contents/MacOS/exe` — the directory that bundle
/// itself lives in (`/Applications` for a normal install, or wherever an
/// operator dragged the whole pair of apps). `None` for anything else, so
/// a plain `cargo build` binary (no such structure around it) never gets a
/// false hit here.
fn bundle_container_dir(exe: &Path) -> Option<PathBuf> {
    Some(app_bundle(exe)?.parent()?.to_path_buf())
}

/// The `.app` bundle `exe` is the executable of —
/// `.../Something.app/Contents/MacOS/exe` gives `.../Something.app` — or
/// `None` for anything else.
fn app_bundle(exe: &Path) -> Option<&Path> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|e| e.to_str()) != Some("app") {
        return None;
    }
    Some(app_dir)
}

/// Whether `cargo_toml` (the contents of a `Cargo.toml`, if one was found
/// where a binary would be built from) actually describes a workspace —
/// the one condition under which shelling out to `cargo build` is ever
/// appropriate. An installed app's working directory has no such file at
/// all, which is exactly the case this must refuse.
fn is_workspace_root(cargo_toml: Option<&str>) -> bool {
    cargo_toml.is_some_and(|text| text.contains("[workspace]"))
}

/// Tries every place `binary` could already be — installed, then a
/// developer's own build — without touching `cargo`. Pulled out of
/// [`ensure_binary`] so a test can drive it against a fake bundle layout
/// instead of the real filesystem.
fn locate(
    layout: Layout,
    binary: Binary,
    current_exe: Option<&Path>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    // A bench running out of a workspace prefers the workspace's own
    // binaries: dev pairs with dev, installed with installed. Without
    // this, a dev bench that has grown a new viewer flag launches the
    // *installed* viewer, which refuses the flag — the two halves of one
    // build have to move together (V-01 found this the hard way).
    let dev_first =
        current_exe.is_some_and(|exe| exe.components().any(|c| c.as_os_str() == "target"));
    if dev_first {
        let dev = binary.dev_path();
        if exists(&dev) {
            return Some(dev);
        }
    }
    for candidate in binary.install_candidates(layout, current_exe) {
        if exists(&candidate) {
            return Some(candidate);
        }
    }
    let dev = binary.dev_path();
    exists(&dev).then_some(dev)
}

/// Whether a launched process is still up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Running,
    Exited { code: Option<i32> },
}

/// A running (or just-exited) process.
pub trait LaunchedProcess: Send {
    /// Non-blocking: has it exited since the last call?
    fn poll(&mut self) -> ProcessState;
    /// Ask it to stop and wait for that to happen. Best effort — a process
    /// that has already exited is not an error to kill again.
    fn kill(&mut self);
}

/// A line callback shareable with a reader thread: `Arc` rather than a
/// borrowed `&dyn Fn` because it has to outlive the `spawn` call that hands
/// it out, for as long as the process it is reading from keeps running.
pub type LineSink = Arc<dyn Fn(String) + Send + Sync>;

/// A [`LineSink`] that keeps nothing — for whichever of stdout/stderr a
/// caller has nothing to do with (a viewer's stdout, most callers' idea of
/// a running pattern sender's stderr beyond what it already logs once).
pub fn ignore() -> LineSink {
    Arc::new(|_| {})
}

/// Builds and spawns one of this project's binaries. Behind a trait so a
/// smoke test can drive a fake one: CI has neither a GPU adapter for the
/// viewer nor a reason to send real packets for the pattern sender.
pub trait ProcessLauncher: Send + Sync {
    /// Ensures `binary` exists (building it on demand, reporting cargo's
    /// own progress through `on_stderr`) and starts it with `args`.
    ///
    /// `on_stderr` and `on_stdout` are then called, each on its own
    /// thread, with every line the running process writes for as long as
    /// it runs.
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        on_stderr: LineSink,
        on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String>;

    /// Opens `binary` as an application of its own (V-06: *Open Viewer*
    /// on this page) — the way the operator would from its icon: no
    /// arguments, not watching this process, not stopped when it stops.
    /// One already running comes forward on its own.
    ///
    /// The default is a plain [`ProcessLauncher::spawn`] with no
    /// arguments, which is what a test's fake launcher records; the real
    /// launcher overrides it.
    fn open_app(&self, binary: Binary) -> Result<(), String> {
        self.spawn(binary, &[], ignore(), ignore()).map(drop)
    }
}

/// Appends `--watch-parent <this_pid>` to `args` — P-03: every process
/// this launches watches *this* process (Bench itself) and follows it
/// down if it ever disappears without reaping its children first, the
/// crash path [`SystemProcess::kill`] cannot cover since nothing here
/// runs after this process is gone. See `viewer-dev`/`lunalux-pattern`'s
/// own `parent_watch.rs` for why that is a watch from the child's side
/// rather than a process group. Pulled out to its own function so the
/// wiring — not just the watch mechanism itself, which each binary's own
/// tests already cover — has something to assert against.
fn with_watch_parent(args: &[String], this_pid: u32) -> Vec<String> {
    let mut full_args = args.to_vec();
    full_args.push("--watch-parent".to_string());
    full_args.push(this_pid.to_string());
    full_args
}

/// Appends `--log` when this Bench is logging — L-01's "plus whatever
/// launches it passes through".
///
/// A bench run is one story told by three processes: Bench, the viewer it
/// opened and the pattern sender it started. If only Bench keeps a log,
/// the evidence for "the picture broke" stops at the boundary of the
/// process that was not watching the picture. Each child writes its own
/// file in its own subfolder — `viewer/`, `pattern/` — because each is
/// its own run with its own lifetime, and stamps in the names line them
/// up afterwards.
///
/// Bare `--log`, never a path: the child resolves the default location
/// from the same settings file Bench read, so the two cannot disagree
/// about where logs live.
fn with_log(args: Vec<String>, logging: bool) -> Vec<String> {
    let mut args = args;
    if logging {
        args.push("--log".to_string());
    }
    args
}

/// Everything a process this engine starts is given: `args`, then
/// `--watch-parent <this_pid>`, then `--log` when this engine is logging.
/// Public so a tool's own tests can start it exactly as the engine does
/// (LX-18: a wall refused the bare `--log` and exited 2).
pub fn launch_args(args: &[String], this_pid: u32, logging: bool) -> Vec<String> {
    with_log(with_watch_parent(args, this_pid), logging)
}

/// The real launcher: `cargo build` on demand, then a real child process.
pub struct SystemProcessLauncher;

impl ProcessLauncher for SystemProcessLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        on_stderr: LineSink,
        on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        // LX-07: a Bench with no display says so, rather than starting a
        // window that exits before it opens. Here, in the real launcher,
        // so that every window this starts says it, and a
        // test's fake launcher is not asked about a screen it never uses.
        if binary == Binary::Viewer {
            if let Some(why) = no_display() {
                return Err(why.to_string());
            }
        }
        let path = ensure_binary(binary, on_stderr.as_ref())?;
        let full_args = launch_args(args, std::process::id(), lunalux_log::is_on());
        let mut command = Command::new(&path);
        crate::startup::release_held_signals(&mut command);
        let mut child = command
            .args(&full_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "could not start {} ({}): {e}",
                    binary.what(),
                    path.display()
                )
            })?;

        if let Some(stdout) = child.stdout.take() {
            stream_lines(stdout, Arc::clone(&on_stdout));
        }
        if let Some(stderr) = child.stderr.take() {
            stream_lines(stderr, Arc::clone(&on_stderr));
        }
        Ok(Box::new(SystemProcess { child }))
    }

    fn open_app(&self, binary: Binary) -> Result<(), String> {
        if binary == Binary::Viewer {
            if let Some(why) = no_display() {
                return Err(why.to_string());
            }
        }
        let path = ensure_binary(binary, &|line: String| {
            lunalux_log::say!("lunalux-bench: {line}");
        })?;
        // An installed app opens through Launch Services, exactly as its
        // Dock icon would: a running one comes forward, and it is nobody's
        // child. Anything else — a developer's build, the `.deb`'s binary
        // — starts bare, in a process group of its own so a Ctrl-C to a
        // terminal Bench does not reach it.
        let mut command = match app_bundle(&path).filter(|_| cfg!(target_os = "macos")) {
            Some(bundle) => {
                let mut open = Command::new("open");
                open.arg(bundle);
                open
            }
            None => Command::new(&path),
        };
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        crate::startup::release_held_signals(&mut command);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "could not start {} ({}): {e}",
                    binary.what(),
                    path.display()
                )
            })?;
        // Reaped when it exits, so it never lingers as a zombie of ours.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// Reads `reader` line by line on its own thread until it closes (the
/// process exited, or its own end of the pipe was dropped), handing every
/// line to `sink`.
fn stream_lines(reader: impl std::io::Read + Send + 'static, sink: LineSink) {
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(reader)
            .lines()
            .map_while(Result::ok)
        {
            sink(line);
        }
    });
}

/// Finds `binary` — the installed app or tool the `.pkg` put down, or a
/// developer's own build — and only builds it if neither exists *and* a
/// real Cargo workspace is actually present. An installed app has no
/// workspace, no source and no `cargo`, so trying to build there is not a
/// fallback, it is the R-19 bug: this must find the real thing or say so
/// in a sentence, never shell out to a tool that cannot exist.
fn ensure_binary(
    binary: Binary,
    on_stderr: &(dyn Fn(String) + Send + Sync),
) -> Result<PathBuf, String> {
    let current_exe = std::env::current_exe().ok();
    if let Some(path) = locate(Layout::HOST, binary, current_exe.as_deref(), &|p| {
        p.is_file()
    }) {
        return Ok(path);
    }
    if !is_workspace_root(std::fs::read_to_string("Cargo.toml").ok().as_deref()) {
        return Err(binary.missing_message(Layout::HOST));
    }

    let path = binary.dev_path();
    on_stderr(format!(
        "{} has not been built yet — building it now (cargo build --release -p {}). This can \
         take a minute…",
        binary.what(),
        binary.package(),
    ));
    let mut cargo = Command::new("cargo");
    crate::startup::release_held_signals(&mut cargo);
    let mut child = cargo
        .args(["build", "--release", "-p", binary.package()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run cargo to build {}: {e}", binary.what()))?;

    // cargo writes its own build progress to stderr; forwarding it is the
    // whole of "with progress shown" — there is nothing more honest to say
    // than what cargo itself is doing.
    if let Some(stderr) = child.stderr.take() {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            on_stderr(line);
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("cargo did not finish building {}: {e}", binary.what()))?;
    if !status.success() {
        return Err(format!(
            "{} failed to build — run `cargo build --release -p {}` by hand to see why.",
            binary.what(),
            binary.package(),
        ));
    }
    if !path.is_file() {
        return Err(format!(
            "the build finished, but {} still does not exist.",
            path.display()
        ));
    }
    Ok(path)
}

struct SystemProcess {
    child: Child,
}

impl LaunchedProcess for SystemProcess {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bench_with_neither_display_variable_has_no_display_for_a_viewer() {
        use std::ffi::OsStr;
        let why = no_display_in(None, None, false).expect("nothing to open a window on");
        assert!(
            why.starts_with("this machine has no display for a viewer"),
            "{why}"
        );
        assert!(no_display_in(Some(OsStr::new("")), Some(OsStr::new("")), false).is_some());
        assert_eq!(
            no_display_in(Some(OsStr::new("wayland-0")), None, false),
            None
        );
        assert_eq!(no_display_in(None, Some(OsStr::new(":0")), false), None);
    }

    /// MV-14: a headless engine has no display on purpose, and says that —
    /// never "open LunaLux Bench from the app grid" on a machine with none.
    #[test]
    fn a_headless_engine_says_it_is_headless_rather_than_outside_its_desktop() {
        let why = no_display_in(None, None, true).expect("no display, by role");
        assert_eq!(why, HEADLESS_NO_VIEWER);
        assert!(!why.contains("app grid"), "{why}");
        assert_eq!(
            no_display_in(None, Some(std::ffi::OsStr::new(":0")), true),
            None,
            "a headless engine that does have a display may still open a viewer"
        );
    }

    /// MV-14: the multiviewer is found where each package puts it.
    #[test]
    fn the_multiviewer_is_found_where_each_package_puts_it() {
        assert_eq!(
            Binary::Multiview.system_path(Layout::Deb),
            PathBuf::from("/usr/bin/lunalux-multiview")
        );
        assert_eq!(
            Binary::Multiview.system_path(Layout::Pkg),
            PathBuf::from("/Applications/LunaLux Multiview.app/Contents/MacOS/lunalux-multiview")
        );
    }

    /// V-06: *Open Viewer* opens an installed Viewer through its bundle,
    /// as its Dock icon would; a bare binary has none.
    #[test]
    fn an_installed_apps_bundle_is_found_from_its_executable() {
        let exe = Path::new("/Applications/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev");
        assert_eq!(
            app_bundle(exe),
            Some(Path::new("/Applications/LunaLux Viewer.app"))
        );
        assert_eq!(
            bundle_container_dir(exe),
            Some(PathBuf::from("/Applications"))
        );
        assert_eq!(app_bundle(Path::new("/usr/bin/lunalux-viewer-dev")), None);
        assert_eq!(app_bundle(Path::new("target/release/viewer-dev")), None);
    }

    #[test]
    fn every_launch_is_told_who_to_watch() {
        // P-03: this is the one thing standing between "the mechanism
        // works" (each binary's own `dies_with_parent.rs` proves that) and
        // "Bench actually invokes it" — the wiring this function is pulled
        // out to let a test reach at all.
        let args = with_watch_parent(&["--sdp".to_string(), "a.sdp".to_string()], 4242);
        assert_eq!(
            args,
            vec!["--sdp", "a.sdp", "--watch-parent", "4242"],
            "the caller's own args must survive, in order, with the watch flag appended"
        );
    }

    #[test]
    fn a_logging_bench_tells_what_it_launches_to_log_too() {
        // L-01: "the viewer gets the same flag, plus whatever launches it
        // passes through". Bare, so the child resolves the default
        // location from the same settings file rather than being handed a
        // path Bench guessed.
        let args = with_log(vec!["--sdp".to_string()], true);
        assert_eq!(args, vec!["--sdp", "--log"]);
    }

    #[test]
    fn a_bench_that_is_not_logging_adds_nothing_to_a_launch() {
        // The whole "off by default" claim, at the one place where a
        // mistake would turn logging on for somebody who never asked.
        let args = with_log(vec!["--sdp".to_string()], false);
        assert_eq!(args, vec!["--sdp"]);
    }

    #[test]
    fn each_binary_names_its_own_package_and_executable() {
        assert_eq!(Binary::Viewer.package(), "lunalux-viewer-dev");
        assert_eq!(Binary::Viewer.dev_exe_name(), "viewer-dev");
        assert_eq!(Binary::Pattern.package(), "lunalux-pattern");
        assert_eq!(Binary::Pattern.dev_exe_name(), "lunalux-pattern");
    }

    #[test]
    fn a_binarys_dev_path_is_under_the_release_target_directory() {
        let path = Binary::Pattern.dev_path();
        assert!(path.starts_with("target/release"));
        assert!(path.ends_with(format!("lunalux-pattern{}", std::env::consts::EXE_SUFFIX)));
    }

    // --- resolution order (R-19: an installed app has no workspace, no
    // source and no cargo — this must find the real thing without ever
    // shelling out) -----------------------------------------------------

    #[test]
    fn the_viewer_is_found_at_its_standard_applications_location() {
        let expected =
            PathBuf::from("/Applications/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Viewer, None, &exists),
            Some(expected)
        );
    }

    #[test]
    fn the_pattern_sender_is_found_in_usr_local_bin() {
        let expected = PathBuf::from("/usr/local/bin/lunalux-pattern");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, None, &exists),
            Some(expected)
        );
    }

    #[test]
    fn the_viewer_is_found_beside_a_relocated_bench_bundle() {
        // Bench.app was dragged, together with Viewer.app, out of
        // /Applications to somewhere else — current_exe() is the only way
        // to discover that, never a hardcoded absolute path.
        let bench_exe =
            PathBuf::from("/Volumes/External/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app");
        let expected =
            PathBuf::from("/Volumes/External/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Viewer, Some(&bench_exe), &exists),
            Some(expected)
        );
    }

    #[test]
    fn a_cli_tool_is_found_in_the_dev_bin_beside_a_moved_bench() {
        // The dev-update layout: ~/Applications/LunaLux/LunaLux Bench.app
        // and ~/Applications/LunaLux/bin/lunalux-pattern. Bench must find
        // the pattern sender there, not only in /usr/local/bin — the bug
        // the owner hit on shrimpbrat after a dev install (no .pkg).
        let bench_exe = PathBuf::from(
            "/Users/me/Applications/LunaLux/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app",
        );
        let expected = PathBuf::from("/Users/me/Applications/LunaLux/bin/lunalux-pattern");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, Some(&bench_exe), &exists),
            Some(expected)
        );
    }

    #[test]
    fn a_cli_tool_falls_back_to_usr_local_bin_when_nothing_is_beside_bench() {
        // A real .pkg install: no bin/ sibling next to Bench, so the system
        // path is used exactly as it always was.
        let bench_exe = PathBuf::from(
            "/Users/me/Applications/LunaLux/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app",
        );
        let pkg = PathBuf::from("/usr/local/bin/lunalux-pattern");
        let exists = |p: &Path| p == pkg;
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, Some(&bench_exe), &exists),
            Some(pkg)
        );
    }

    #[test]
    fn a_cli_tool_is_found_beside_a_bare_bench_binary() {
        // The headless / LaunchAgent case: Bench is the bare
        // ~/Applications/LunaLux/bin/lunalux-bench (no .app), and the
        // pattern sits next to it as bin/lunalux-pattern. Bench must find
        // it — the lab-brat bug where a LaunchAgent Bench could not launch
        // its own sender because it only looked in /usr/local/bin.
        let bench_exe = PathBuf::from("/Users/me/Applications/LunaLux/bin/lunalux-bench");
        let expected = PathBuf::from("/Users/me/Applications/LunaLux/bin/lunalux-pattern");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, Some(&bench_exe), &exists),
            Some(expected)
        );
    }

    #[test]
    fn the_viewer_is_found_beside_a_linux_dev_install() {
        // LX-05: `linux-dev-update.sh` installs every binary flat into
        // ~/.local/bin. Watch finds the viewer there only because the
        // script installs it under the ship name, `lunalux-viewer-dev`.
        // Under the dev name `viewer-dev`, Bench on the-brain found no
        // viewer at all. That script and this lookup have to agree, and
        // this test is the half of the agreement that can be run.
        let bench_exe = PathBuf::from("/home/me/.local/bin/lunalux-bench");
        let expected = PathBuf::from("/home/me/.local/bin/lunalux-viewer-dev");
        let exists = |p: &Path| p == expected;
        assert_eq!(
            locate(Layout::Pkg, Binary::Viewer, Some(&bench_exe), &exists),
            Some(expected)
        );
    }

    #[test]
    fn a_version_matched_sibling_beats_a_stale_usr_local_bin() {
        // The skew that broke the owner's test: BOTH exist, and the copy
        // beside a dev-update Bench is the one that matches its --log flag.
        // The stale /usr/local/bin pkg copy must not win.
        let bench_exe = PathBuf::from(
            "/Users/me/Applications/LunaLux/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app",
        );
        let sibling = PathBuf::from("/Users/me/Applications/LunaLux/bin/lunalux-pattern");
        let stale = PathBuf::from("/usr/local/bin/lunalux-pattern");
        let exists = |p: &Path| p == sibling || p == stale;
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, Some(&bench_exe), &exists),
            Some(sibling),
            "the version-matched sibling must win over a stale /usr/local/bin"
        );
    }

    #[test]
    fn a_version_matched_viewer_sibling_beats_a_stale_applications_copy() {
        // Same skew, the AppBundle arm: a dev Bench must not launch a stale
        // /Applications viewer over its own matched one.
        let bench_exe = PathBuf::from(
            "/Users/me/Applications/LunaLux/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app",
        );
        let sibling = PathBuf::from(
            "/Users/me/Applications/LunaLux/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev",
        );
        let stale =
            PathBuf::from("/Applications/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev");
        let exists = |p: &Path| p == sibling || p == stale;
        assert_eq!(
            locate(Layout::Pkg, Binary::Viewer, Some(&bench_exe), &exists),
            Some(sibling)
        );
    }

    #[test]
    fn a_bare_dev_binary_is_never_mistaken_for_a_bundle() {
        // `cargo run`'s own output path has no Contents/MacOS around it —
        // current_exe() must not invent a sibling app from it.
        let exe = PathBuf::from("/Users/dev/lunalux-engine/target/release/lunalux-bench-app");
        assert_eq!(bundle_container_dir(&exe), None);
    }

    #[test]
    fn falls_back_to_a_developers_own_build_under_target_release() {
        let exists = |p: &Path| p == Path::new("target/release/lunalux-pattern");
        assert_eq!(
            locate(Layout::Pkg, Binary::Pattern, None, &exists),
            Some(PathBuf::from("target/release/lunalux-pattern"))
        );
    }

    #[test]
    fn nothing_installed_and_no_dev_build_finds_nothing() {
        assert_eq!(locate(Layout::Pkg, Binary::Viewer, None, &|_| false), None);
    }

    #[test]
    fn a_real_workspace_root_is_recognised() {
        assert!(is_workspace_root(Some(
            "[workspace]\nmembers = [\"crates/*\", \"tools/*\"]\n"
        )));
    }

    #[test]
    fn no_cargo_toml_at_all_is_not_a_workspace() {
        // Exactly an installed app's working directory: no Cargo.toml to
        // even read.
        assert!(!is_workspace_root(None));
    }

    #[test]
    fn a_lone_package_manifest_is_not_a_workspace() {
        assert!(!is_workspace_root(Some(
            "[package]\nname = \"lunalux-viewer-dev\"\n"
        )));
    }

    #[test]
    fn the_missing_message_names_the_app_to_install_not_a_cargo_command() {
        let viewer = Binary::Viewer.missing_message(Layout::Pkg);
        assert!(viewer.contains("LunaLux Viewer.app"), "{viewer}");
        assert!(!viewer.contains("cargo"), "{viewer}");

        let pattern = Binary::Pattern.missing_message(Layout::Pkg);
        assert!(pattern.contains("lunalux-pattern"), "{pattern}");
        assert!(pattern.contains("/usr/local/bin"), "{pattern}");
        assert!(!pattern.contains("cargo"), "{pattern}");
    }

    // --- the .deb (LX-06): flat in /usr/bin, and nothing about .pkg -----

    #[test]
    fn a_deb_installed_bench_finds_both_tools_in_usr_bin() {
        // The systemd user service runs /usr/bin/lunalux-bench, so the
        // sibling rule already finds these; the system path is the same
        // place and dedup collapses them.
        let bench_exe = PathBuf::from("/usr/bin/lunalux-bench");
        for (binary, expected) in [
            (Binary::Viewer, "/usr/bin/lunalux-viewer-dev"),
            (Binary::Pattern, "/usr/bin/lunalux-pattern"),
        ] {
            let expected = PathBuf::from(expected);
            let exists = |p: &Path| p == expected;
            assert_eq!(
                locate(Layout::Deb, binary, Some(&bench_exe), &exists),
                Some(expected.clone())
            );
            assert_eq!(
                locate(Layout::Deb, binary, None, &exists),
                Some(expected),
                "and the fixed fallback is /usr/bin, not /Applications"
            );
        }
    }

    #[test]
    fn a_dev_bench_on_a_deb_box_takes_its_own_viewer_not_the_packaged_one() {
        // dev-installs-are-not-operator-installs, on Linux: both exist,
        // and the ~/.local/bin Bench must launch the ~/.local/bin viewer.
        let bench_exe = PathBuf::from("/home/me/.local/bin/lunalux-bench");
        let sibling = PathBuf::from("/home/me/.local/bin/lunalux-viewer-dev");
        let packaged = PathBuf::from("/usr/bin/lunalux-viewer-dev");
        let exists = |p: &Path| p == sibling || p == packaged;
        assert_eq!(
            locate(Layout::Deb, Binary::Viewer, Some(&bench_exe), &exists),
            Some(sibling)
        );
    }

    #[test]
    fn the_deb_missing_message_says_deb_and_usr_bin() {
        for binary in [Binary::Viewer, Binary::Pattern] {
            let message = binary.missing_message(Layout::Deb);
            assert!(message.contains("/usr/bin"), "{message}");
            assert!(message.contains(".deb"), "{message}");
            assert!(!message.contains(".pkg"), "{message}");
            assert!(!message.contains("/Applications"), "{message}");
            assert!(!message.contains("cargo"), "{message}");
        }
    }

    #[test]
    fn each_platform_uses_its_own_package_layout() {
        let expected = if cfg!(target_os = "macos") {
            Layout::Pkg
        } else {
            Layout::Deb
        };
        assert_eq!(Layout::HOST, expected);
    }
}

#[cfg(test)]
mod dev_pairing_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_bench_run_from_a_workspace_prefers_its_own_viewer_over_the_installed_one() {
        // Both exist; the dev bench must take the dev viewer, or a flag the
        // workspace pair share is refused by an older installed binary.
        let dev_bench = PathBuf::from("/w/target/release/lunalux-bench");
        let found = locate(
            Layout::Pkg,
            Binary::Viewer,
            Some(&dev_bench),
            &|_p: &Path| true,
        );
        assert!(
            found.is_some_and(|p| p.starts_with("target")),
            "dev pairs with dev"
        );
        // And an installed bench still takes the installed viewer first.
        let installed =
            PathBuf::from("/Applications/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app");
        let found = locate(
            Layout::Pkg,
            Binary::Viewer,
            Some(&installed),
            &|_p: &Path| true,
        );
        assert!(
            found.is_some_and(|p| p.starts_with("/Applications")),
            "installed pairs with installed"
        );
    }
}
