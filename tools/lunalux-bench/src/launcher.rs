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
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// Which of this project's own binaries a launch is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binary {
    /// `viewer-dev`, built from the `lunalux-viewer-dev` package.
    Viewer,
    /// `lunalux-pattern`, built from the package of the same name.
    Pattern,
}

impl Binary {
    fn package(self) -> &'static str {
        match self {
            Binary::Viewer => "lunalux-viewer-dev",
            Binary::Pattern => "lunalux-pattern",
        }
    }

    fn exe_name(self) -> &'static str {
        match self {
            Binary::Viewer => "viewer-dev",
            Binary::Pattern => "lunalux-pattern",
        }
    }

    /// What to call it in a sentence meant for the operator.
    pub fn what(self) -> &'static str {
        match self {
            Binary::Viewer => "the viewer",
            Binary::Pattern => "the pattern sender",
        }
    }

    /// Where `cargo build --release -p <package>` puts it, relative to the
    /// workspace root the bench is started from — the same convention
    /// `scripts/bench-run.sh` uses for `lunalux-probe`.
    fn path(self) -> PathBuf {
        PathBuf::from(format!(
            "target/release/{}{}",
            self.exe_name(),
            std::env::consts::EXE_SUFFIX
        ))
    }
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
        let path = ensure_binary(binary, on_stderr.as_ref())?;
        let mut child = Command::new(&path)
            .args(args)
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

/// Builds `binary` if it is not already there, streaming cargo's own build
/// progress through `on_stderr` rather than leaving the operator looking at
/// a dead button for however long the build takes (M4-04 brief: "with
/// progress shown"). A concurrent build from another launch is not raced
/// against here — cargo's own lock on `target/` serializes that.
fn ensure_binary(
    binary: Binary,
    on_stderr: &(dyn Fn(String) + Send + Sync),
) -> Result<PathBuf, String> {
    let path = binary.path();
    if path.is_file() {
        return Ok(path);
    }
    on_stderr(format!(
        "{} has not been built yet — building it now (cargo build --release -p {}). This can \
         take a minute…",
        binary.what(),
        binary.package(),
    ));
    let mut child = Command::new("cargo")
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
    fn each_binary_names_its_own_package_and_executable() {
        assert_eq!(Binary::Viewer.package(), "lunalux-viewer-dev");
        assert_eq!(Binary::Viewer.exe_name(), "viewer-dev");
        assert_eq!(Binary::Pattern.package(), "lunalux-pattern");
        assert_eq!(Binary::Pattern.exe_name(), "lunalux-pattern");
    }

    #[test]
    fn a_binarys_path_is_under_the_release_target_directory() {
        let path = Binary::Pattern.path();
        assert!(path.starts_with("target/release"));
        assert!(path.ends_with(format!("lunalux-pattern{}", std::env::consts::EXE_SUFFIX)));
    }
}
