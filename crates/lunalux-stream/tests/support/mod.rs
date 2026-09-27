//! Test scaffolding shared by this crate's integration tests: reading the
//! oracle pcap fixtures, and replaying them into a session through the same
//! handoff surface `lunalux_net::RxReceiver` offers.
//!
//! `Capture` and `ReplaySource` come from `lunalux-pcap` (M3-03): this used
//! to be a from-scratch minimal pcap reader, deliberately a *copy* of
//! nothing, with a comment promising that a third caller would earn a
//! shared crate (M2-02 SESSION-NOTES). `lunalux-viewer-dev` (M3-01) became
//! that third caller.

// Compiled into several test binaries, each using a different part of it.
#![allow(dead_code, unused_imports)]

use std::path::PathBuf;

use lunalux_stream::{FrameIntegrity, VideoFrame};
use lunalux_timebase::MediaTime;

pub use lunalux_pcap::{Capture, ReplaySource};

/// Git LFS writes this pointer text when the real object has not been
/// fetched; a fixture in that state must make a test skip loudly, not fail.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs";

/// Read a fixture, or `None` (having printed why) if this checkout does not
/// have it. Callers early-return, which is a skip rather than a failure.
pub fn read_fixture(name: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    let Ok(data) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPING: fixture {name} not found under fixtures/ — this checkout \
             may be missing its Git LFS objects entirely."
        );
        return None;
    };
    if data.starts_with(LFS_POINTER_PREFIX) {
        eprintln!(
            "SKIPPING: fixture {name} is an unfetched Git LFS pointer, not the \
             real pcap — run `git lfs pull` and re-run tests."
        );
        return None;
    }
    Some(data)
}

/// What a delivered frame was, kept instead of the frame itself so tests can
/// assert over every frame without pinning down the whole frame pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFacts {
    pub index: u64,
    pub rtp_time: u32,
    pub integrity: FrameIntegrity,
    pub arrival: MediaTime,
    pub width: u32,
    pub height: u32,
}

impl FrameFacts {
    pub fn of(frame: &VideoFrame) -> Self {
        Self {
            index: frame.index,
            rtp_time: frame.rtp_time,
            integrity: frame.integrity,
            arrival: frame.arrival,
            width: frame.width,
            height: frame.height,
        }
    }
}

/// The `lunalux-codec-null` dynamic library cargo built for this run.
///
/// A dev-dependency of this crate, which is what makes cargo build it
/// before these tests run; the `cdylib` artifact lands beside the test
/// binaries rather than being reachable by any `env!`, so it is found by
/// walking up from the test executable.
#[allow(dead_code)]
pub fn null_codec_path() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!(
        "liblunalux_codec_null.{}",
        lunalux_codec_host::PLUGIN_EXTENSION
    );
    for _ in 0..3 {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// A scratch directory holding a copy of the null codec, as a codec
/// directory `--codec-dir` would point at. Removed when it drops.
///
/// Staged rather than loaded in place so that the default acceptance run
/// goes through `CodecRegistry::load_dir` — the same loader a real plugin
/// takes — instead of a shortcut only the fixture can use.
#[allow(dead_code)]
pub struct CodecDir {
    path: std::path::PathBuf,
}

static NEXT_CODEC_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[allow(dead_code)]
impl CodecDir {
    pub fn with_null(name: &str) -> Self {
        // A per-process counter, not the clock: macOS's clock has microsecond
        // resolution, so two tests starting together got one directory and
        // the first to finish deleted the other's codec (TEST-03).
        let path = std::env::temp_dir().join(format!(
            "lunalux-codec-acceptance-{}-{}",
            std::process::id(),
            NEXT_CODEC_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("a scratch codec directory");
        std::fs::copy(
            null_codec_path(),
            path.join(format!("{name}.{}", lunalux_codec_host::PLUGIN_EXTENSION)),
        )
        .expect("the null codec copies");
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
