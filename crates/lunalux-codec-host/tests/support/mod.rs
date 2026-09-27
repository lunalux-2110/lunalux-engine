//! Finding the null codec's dylib, and staging it as a codec directory.

use std::path::{Path, PathBuf};

use lunalux_codec_host::PLUGIN_EXTENSION;

/// The `lunalux-codec-null` dynamic library cargo built for this run.
///
/// It is a `dev-dependency` of this crate, which is what makes cargo build
/// it before these tests run; the `cdylib` artifact lands beside the test
/// binaries rather than being reachable by any `env!`, so it is found by
/// walking up from the test executable. A missing dylib is a hard failure,
/// not a skip: the conformance fixture not being there means the ABI is
/// untested, and quietly passing would be the worst possible outcome.
pub fn null_codec_path() -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    // .../target/<profile>/deps/<test>  →  .../target/<profile>/
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!("liblunalux_codec_null.{PLUGIN_EXTENSION}");
    for _ in 0..3 {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!(
        "{name} was not built beside {}: the null codec is a dev-dependency of this crate \
         precisely so that it always is",
        exe.display()
    );
}

/// A scratch directory holding a copy of the null codec, as a codec
/// directory `--codec-dir` would point at. Removed when it drops.
///
/// Not every test binary in this crate stages a directory — the refusal
/// test loads the fixture straight off disk — so this is allowed to be
/// unused in some of them.
#[allow(dead_code)]
pub struct CodecDir {
    path: PathBuf,
}

#[allow(dead_code)]
impl CodecDir {
    /// Stage the null codec under `name.dylib`.
    pub fn with_null(name: &str) -> Self {
        let dir = Self::empty();
        std::fs::copy(
            null_codec_path(),
            dir.path().join(format!("{name}.{PLUGIN_EXTENSION}")),
        )
        .expect("the null codec copies");
        dir
    }

    /// An empty codec directory, unique to this call.
    pub fn empty() -> Self {
        // A counter as well as the time: two tests in one binary run on
        // parallel threads, and this clock can hand both the same reading
        // — one would then delete the other's directory when it dropped.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "lunalux-codecdir-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&path).expect("a codec directory");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
