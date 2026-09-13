//! Where a run's evidence goes, and how it is read back.
//!
//! The layout is the one `scripts/bench-run.sh` established and every
//! analysis session in this project already knows how to read: a
//! timestamped folder under `fixtures/validation/` holding the stream
//! description, the tick log, the bracketing counters, and the environment.
//! What M2-08 adds is `manifest.json` — the same facts a session used to
//! have to reconstruct from filenames and shell output, written down.
//!
//! Nothing here is deleted or overwritten: a bench result is evidence.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// The folder prefix every run gets, so the results directory can also
/// hold other things without confusing the history list.
const RUN_PREFIX: &str = "bench-";

/// The manifest schema, in the manifest, so a future reader can tell which
/// shape it is looking at.
pub const MANIFEST_SCHEMA: &str = "lunalux-bench/run/1";

/// The directory runs are written to and read back from.
#[derive(Debug, Clone)]
pub struct ResultsStore {
    root: PathBuf,
}

impl ResultsStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Makes a new run folder, named for the moment it started.
    ///
    /// A second run inside the same second gets a `-2`, `-3`, … suffix
    /// rather than sharing a folder: two runs in one directory is how
    /// evidence gets attributed to the wrong test.
    ///
    /// **The claim is the `create_dir`, not the look before it** (G-02).
    /// Asking whether a folder exists and then creating it is two steps
    /// with a gap in the middle, and `create_dir_all` succeeds on a
    /// directory that is already there — so two callers a microsecond
    /// apart inside one second both walked away with the *same* folder,
    /// and the second one's `pattern.sdp` overwrote the first one's. That
    /// was theoretical while only one thing at a time created a run. Two
    /// pattern senders started together is the ordinary case now, so the
    /// name is claimed by the only operation that can claim it: a
    /// `create_dir` that fails when somebody else got there first.
    pub fn create_run(&self) -> std::io::Result<RunFolder> {
        let stamp = crate::clock::folder_stamp();
        fs::create_dir_all(&self.root)?;
        let mut attempt = 1u32;
        loop {
            let id = match attempt {
                1 => format!("{RUN_PREFIX}{stamp}"),
                n => format!("{RUN_PREFIX}{stamp}-{n}"),
            };
            let path = self.root.join(&id);
            match fs::create_dir(&path) {
                Ok(()) => return Ok(RunFolder { id, path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    attempt += 1;
                    // A folder a second, forever, would still not reach
                    // this — but a caller looping on a failure it cannot
                    // see should not spin here silently either.
                    if attempt > 1000 {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Every finished run, newest first. Folders without a manifest (an
    /// interrupted run, or a folder from the shell-script era) are listed
    /// with what can be read from their name, never hidden.
    pub fn history(&self, limit: usize) -> Vec<HistoryEntry> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut runs: Vec<HistoryEntry> = entries
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let id = e.file_name().to_string_lossy().into_owned();
                id.starts_with(RUN_PREFIX).then(|| self.entry(&id))
            })
            .collect();
        runs.sort_by(|a, b| b.id.cmp(&a.id));
        runs.truncate(limit);
        runs
    }

    fn entry(&self, id: &str) -> HistoryEntry {
        let manifest = self.manifest(id);
        let get = |key: &str| -> String {
            manifest
                .as_ref()
                .and_then(|m| m.get(key)?.as_str().map(str::to_string))
                .unwrap_or_default()
        };
        let verdict = manifest.as_ref().and_then(|m| m.get("verdict").cloned());
        HistoryEntry {
            id: id.to_string(),
            path: self.root.join(id).display().to_string(),
            test_name: {
                let name = manifest
                    .as_ref()
                    .and_then(|m| m.get("test")?.get("name")?.as_str().map(str::to_string))
                    .unwrap_or_default();
                if name.is_empty() {
                    "(from before this tool existed)".to_string()
                } else {
                    name
                }
            },
            channels: manifest
                .as_ref()
                .and_then(|m| m.get("channels")?.as_array().cloned())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            format: get("format"),
            started: get("started"),
            outcome: verdict
                .as_ref()
                .and_then(|v| v.get("outcome")?.as_str().map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string()),
            headline: verdict
                .as_ref()
                .and_then(|v| v.get("headline")?.as_str().map(str::to_string))
                .unwrap_or_default(),
            loss_percent: verdict
                .as_ref()
                .and_then(|v| v.get("loss_percent")?.as_f64())
                .unwrap_or(f64::NAN),
            has_manifest: manifest.is_some(),
            has_snapshot: self.has_snapshot(id),
        }
    }

    /// One run's manifest, if it has one.
    pub fn manifest(&self, id: &str) -> Option<Value> {
        if !is_safe_id(id) {
            return None;
        }
        let text = fs::read_to_string(self.root.join(id).join("manifest.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// One run's ticks, for the loss-over-time view.
    pub fn ticks(&self, id: &str) -> Vec<Value> {
        if !is_safe_id(id) {
            return Vec::new();
        }
        let Ok(text) = fs::read_to_string(self.root.join(id).join("run.jsonl")) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Did a run (or a watch — same folder shape) leave a `viewer-dev
    /// --snapshot` picture behind? The single source of truth for whether
    /// the browser has anything to show, checked fresh each time rather
    /// than cached: a snapshot can land on disk well after the folder
    /// itself was created.
    pub fn has_snapshot(&self, id: &str) -> bool {
        is_safe_id(id) && self.root.join(id).join("snapshot.png").is_file()
    }

    /// The snapshot's PNG bytes, for serving straight to a browser tab.
    pub fn snapshot_bytes(&self, id: &str) -> Option<Vec<u8>> {
        if !is_safe_id(id) {
            return None;
        }
        fs::read(self.root.join(id).join("snapshot.png")).ok()
    }
}

/// A run id may only ever be a folder name. The bench binds localhost and
/// has no auth, but a browser page is still the one place a path can arrive
/// from — `../../etc/passwd` is not a run id.
fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.starts_with(RUN_PREFIX)
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// One run in the history list.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: String,
    pub path: String,
    pub test_name: String,
    pub channels: Vec<String>,
    pub format: String,
    pub started: String,
    pub outcome: String,
    pub headline: String,
    pub loss_percent: f64,
    pub has_manifest: bool,
    pub has_snapshot: bool,
}

impl HistoryEntry {
    /// The one-line summary the "copy for analysis" button hands over, next
    /// to the folder path.
    pub fn summary(&self) -> String {
        let channels = if self.channels.is_empty() {
            String::new()
        } else {
            format!("{} · ", self.channels.join(", "))
        };
        let loss = if self.loss_percent.is_finite() {
            format!(" ({:.2}% loss)", self.loss_percent)
        } else {
            String::new()
        };
        let format = if self.format.is_empty() {
            String::new()
        } else {
            format!("{} · ", self.format)
        };
        format!(
            "{} — {} · {}{}{}{}",
            self.id, self.test_name, channels, format, self.outcome, loss
        )
    }
}

/// A run's folder while the run is happening.
#[derive(Debug)]
pub struct RunFolder {
    pub id: String,
    pub path: PathBuf,
}

impl RunFolder {
    /// Writes one file into the folder. Failures are returned, not
    /// swallowed: a run whose evidence did not land is worth saying so.
    pub fn write(&self, name: &str, contents: &str) -> std::io::Result<()> {
        fs::write(self.path.join(name), contents)
    }

    /// Opens the tick log for appending.
    pub fn tick_log(&self) -> std::io::Result<File> {
        File::create(self.path.join("run.jsonl"))
    }

    /// Writes `manifest.json`, pretty-printed — it is read by people as
    /// often as by programs.
    pub fn write_manifest(&self, manifest: &Value) -> std::io::Result<()> {
        let mut file = File::create(self.path.join("manifest.json"))?;
        let text = serde_json::to_string_pretty(manifest).unwrap_or_else(|_| manifest.to_string());
        file.write_all(text.as_bytes())?;
        file.write_all(b"\n")
    }
}

/// The environment record every run carries: what the machine was, what
/// the code was, and how its networking was set at the time.
pub fn environment(interface: &str, sysctl: &[(String, String)]) -> Value {
    json!({
        "os": crate::counters::os_description(),
        "git_commit": crate::counters::git_commit(),
        "tool_version": env!("CARGO_PKG_VERSION"),
        "interface": interface,
        "sysctl": settings_object(sysctl),
    })
}

/// `name = value` pairs as a JSON object.
pub fn settings_object(settings: &[(String, String)]) -> Value {
    let mut object = serde_json::Map::new();
    for (name, value) in settings {
        object.insert(name.clone(), Value::String(value.clone()));
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests run in the same process and the same millisecond, so the
    /// clock alone does not make a unique directory.
    static NEXT_TEMP_DIR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn temp_store() -> (ResultsStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-test-{}-{}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        (ResultsStore::new(dir.clone()), dir)
    }

    #[test]
    fn a_run_folder_is_created_and_never_shared() {
        let (store, dir) = temp_store();
        let first = store.create_run().unwrap();
        let second = store.create_run().unwrap();
        assert_ne!(first.path, second.path, "two runs must not share a folder");
        assert!(first.path.is_dir());
        assert!(first.id.starts_with("bench-"));
        fs::remove_dir_all(dir).ok();
    }

    /// G-02: two pattern senders started together each create a run
    /// folder in the same instant, and each writes `pattern.sdp` into it.
    /// Sharing one folder means one sender's transport file describing the
    /// other sender's stream — a wrong SDP handed to an operator, not a
    /// tidiness problem.
    #[test]
    fn runs_created_at_the_same_instant_from_several_threads_never_share_one() {
        const THREADS: usize = 8;
        let (store, dir) = temp_store();
        let folders: Vec<PathBuf> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|_| scope.spawn(|| store.create_run().unwrap().path))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut unique = folders.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            THREADS,
            "{THREADS} runs claimed {} folders between them: {folders:?}",
            unique.len()
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn history_reads_back_what_a_run_wrote_newest_first() {
        let (store, dir) = temp_store();
        for (id, loss, outcome) in [
            ("bench-20260819-100000", 0.2, "clean"),
            ("bench-20260819-110000", 41.3, "lossy"),
        ] {
            let folder = dir.join(id);
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join("manifest.json"),
                json!({
                    "schema": MANIFEST_SCHEMA,
                    "id": id,
                    "test": {"id": "format-loss", "name": "Format loss check"},
                    "channels": ["SDI 1"],
                    "format": "1920x1080p60",
                    "started": "2026-08-19T10:00:00Z",
                    "verdict": {"outcome": outcome, "headline": "…", "loss_percent": loss},
                })
                .to_string(),
            )
            .unwrap();
        }

        let history = store.history(10);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].id, "bench-20260819-110000", "newest first");
        assert_eq!(history[0].outcome, "lossy");
        assert_eq!(history[1].loss_percent, 0.2);
        assert!(history[1].summary().contains("Format loss check"));
        assert!(history[1].summary().contains("0.20% loss"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_folder_from_the_shell_script_era_is_listed_not_hidden() {
        let (store, dir) = temp_store();
        fs::create_dir_all(dir.join("bench-20260818-190620")).unwrap();
        fs::create_dir_all(dir.join("some-other-directory")).unwrap();

        let history = store.history(10);
        assert_eq!(
            history.len(),
            1,
            "only bench- folders, but that one is listed"
        );
        assert!(!history[0].has_manifest);
        assert_eq!(history[0].outcome, "unknown");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn ticks_come_back_as_the_lines_that_parsed() {
        let (store, dir) = temp_store();
        let folder = dir.join("bench-20260819-120000");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("run.jsonl"),
            "{\"elapsed_ms\":5000}\n\n{\"elapsed_ms\":10000}\nnot json\n",
        )
        .unwrap();
        let ticks = store.ticks("bench-20260819-120000");
        assert_eq!(ticks.len(), 2);
        assert_eq!(ticks[1]["elapsed_ms"], 10_000);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_run_id_that_is_really_a_path_reads_nothing() {
        let (store, dir) = temp_store();
        assert!(store.manifest("../../etc").is_none());
        assert!(store.manifest("bench-../secret").is_none());
        assert!(store.ticks("../..").is_empty());
        fs::remove_dir_all(dir).ok();
    }
}
