//! TOOL-05: the logs the Timing page can draw, and their contents.
//!
//! The page does the reading and the drawing; this module only says what
//! there is to read in this machine's results folder and hands a file
//! over. Two kinds of file are offered:
//!
//! - **run logs** (`*.jsonl`, L-01): ticks once a second, and the
//!   `stages` records every producer writes the same way;
//! - **stage budgets in text** (`*.txt`, `*.log`): an OBS Save report
//!   (OBS-14) or an OBS log carrying LAT-02's `Latency 1 …` lines. Only a
//!   text file that actually carries them is listed, so the results
//!   folder's many other text files do not crowd the list.
//!
//! A file is named by its path **relative to the results folder**, and
//! nothing outside that folder is ever read: a name that climbs out of it
//! (`..`, an absolute path, a symlink pointing elsewhere) is refused.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

/// How deep under the results folder to look. Bench's run folders and
/// L-01's `logs/<tool>/` are two levels down; a run folder copied in from
/// another machine is often one more.
const DEPTH: usize = 4;

/// The most files listed, newest first.
const LISTED: usize = 200;

/// The largest file the page is handed. A five-minute wall's log is a few
/// megabytes; this is far beyond any run the 45-second rule allows, and
/// short of what would stall a browser tab.
pub const LARGEST: u64 = 64 * 1024 * 1024;

/// How far into a text file to look for LAT-02's lines.
const TEXT_SCAN: u64 = 4 * 1024 * 1024;

/// What a text file must say to be a stage budget: LAT-02's first stage
/// line, as the OBS plugin writes it in Details, a Save report and its log.
const BUDGET_MARK: &str = "Latency 1 ";

/// Every log in `results` the Timing page can draw, newest first.
pub fn logs(results: &Path) -> Value {
    let mut found = Vec::new();
    walk(results, results, 0, &mut found);
    found.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    found.truncate(LISTED);
    json!({
        "root": results.display().to_string(),
        "logs": found.iter().map(Found::json).collect::<Vec<_>>(),
    })
}

/// The contents of the log named `id`, relative to `results`.
pub fn read(results: &Path, id: &str) -> Result<Vec<u8>, String> {
    let path = resolve(results, id)?;
    let kind = kind_of(&path).ok_or("That is not a log the Timing page reads.")?;
    let size = fs::metadata(&path)
        .map_err(|e| format!("Cannot read {id}: {e}"))?
        .len();
    if size > LARGEST {
        return Err(format!(
            "{id} is {} MB. The Timing page reads logs up to {} MB.",
            size / (1024 * 1024),
            LARGEST / (1024 * 1024)
        ));
    }
    if kind == Kind::Text && !carries_budget(&path) {
        return Err(format!("{id} has no LAT-02 stage lines in it."));
    }
    fs::read(&path).map_err(|e| format!("Cannot read {id}: {e}"))
}

/// `id` as a path inside `results`, or why it is not one.
fn resolve(results: &Path, id: &str) -> Result<PathBuf, String> {
    let relative = Path::new(id);
    let climbs = relative
        .components()
        .any(|c| !matches!(c, Component::Normal(_)));
    if id.is_empty() || climbs {
        return Err("A log is named by its place in the results folder.".to_string());
    }
    let root =
        fs::canonicalize(results).map_err(|e| format!("Cannot open the results folder: {e}"))?;
    let path =
        fs::canonicalize(root.join(relative)).map_err(|_| format!("There is no log {id}."))?;
    // A symlink inside the folder can still point out of it.
    if !path.starts_with(&root) {
        return Err("A log is named by its place in the results folder.".to_string());
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Jsonl,
    Text,
}

fn kind_of(path: &Path) -> Option<Kind> {
    match path.extension()?.to_str()? {
        "jsonl" => Some(Kind::Jsonl),
        "txt" | "log" => Some(Kind::Text),
        _ => None,
    }
}

/// Whether a text file carries LAT-02's stage lines.
fn carries_budget(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::new();
    if file.take(TEXT_SCAN).read_to_end(&mut head).is_err() {
        return false;
    }
    String::from_utf8_lossy(&head).contains(BUDGET_MARK)
}

struct Found {
    id: String,
    kind: Kind,
    bytes: u64,
    modified: u64,
    /// The header's tool, machine and start, for a run log.
    header: Option<HeaderFacts>,
    /// The run's own name (TOOL-09): its folder's `README.md` title.
    title: Option<String>,
}

/// What a run log's first line says about whose it is.
#[derive(Default)]
struct HeaderFacts {
    tool: Option<String>,
    host: Option<String>,
    at: Option<String>,
}

impl Found {
    fn json(&self) -> Value {
        let name = self.id.rsplit('/').next().unwrap_or(&self.id).to_string();
        let folder = self
            .id
            .rsplit_once('/')
            .map(|(folder, _)| folder.to_string())
            .unwrap_or_default();
        json!({
            "id": self.id,
            "name": name,
            "folder": folder,
            "kind": match self.kind { Kind::Jsonl => "jsonl", Kind::Text => "budget" },
            "bytes": self.bytes,
            "modified_ms": self.modified,
            "tool": self.header.as_ref().and_then(|h| h.tool.clone()),
            "host": self.header.as_ref().and_then(|h| h.host.clone()),
            "at": self.header.as_ref().and_then(|h| h.at.clone()),
            "title": self.title,
        })
    }
}

fn walk(root: &Path, dir: &Path, depth: usize, found: &mut Vec<Found>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Not followed: a link out of the folder is not a log of this
        // machine's, and a loop would never end.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if depth + 1 < DEPTH {
                walk(root, &path, depth + 1, found);
            }
            continue;
        }
        if !meta.is_file() || meta.len() == 0 || meta.len() > LARGEST {
            continue;
        }
        let Some(kind) = kind_of(&path) else {
            continue;
        };
        if kind == Kind::Text && !carries_budget(&path) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let id = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        let header = (kind == Kind::Jsonl).then(|| header_facts(&path)).flatten();
        let title = path.parent().and_then(readme_title);
        found.push(Found {
            id,
            kind,
            bytes: meta.len(),
            modified,
            header,
            title,
        });
    }
}

/// What a run log's header says: the `tool` (`multiview`, `pattern`,
/// `bench`…), the machine's host name and when the log opened.
fn header_facts(path: &Path) -> Option<HeaderFacts> {
    let file = fs::File::open(path).ok()?;
    let mut head = Vec::new();
    file.take(64 * 1024).read_to_end(&mut head).ok()?;
    let first = head.split(|b| *b == b'\n').next()?;
    let header: Value = serde_json::from_slice(first).ok()?;
    if header.get("kind")? != "header" {
        return None;
    }
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    Some(HeaderFacts {
        tool: text(header.get("tool")),
        host: text(header.pointer("/machine/hostname")),
        at: text(header.get("at")),
    })
}

/// A run folder's own name for itself: the first `# ` heading of its
/// `README.md`, as the scripts that make run folders write it (TOOL-09:
/// "the row names are nonsense like lat-02 … raw raw").
fn readme_title(folder: &Path) -> Option<String> {
    let file = fs::File::open(folder.join("README.md")).ok()?;
    let mut head = Vec::new();
    file.take(4096).read_to_end(&mut head).ok()?;
    String::from_utf8_lossy(&head)
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
}

/// A query string's value, percent-decoded: a log's id has slashes and
/// often spaces in it, which the page encodes.
pub fn query_id(query: &str) -> Option<String> {
    let raw = query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "id").then_some(value)
    })?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes.get(i + 1..i + 3)?;
                let hex = std::str::from_utf8(hex).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-timing-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const BUDGET: &str = "Latency budget, in frames of 16.67 ms (LAT-02):\n\
                          Latency 1 first packet → in OBS: 1.91 frames (1.33–2.03).\n";

    /// Run logs anywhere a few levels down, and text files only when they
    /// carry LAT-02's stage lines — newest first, named relative to the
    /// folder, with the tool a run log's header names.
    #[test]
    fn the_list_is_run_logs_and_stage_budgets_newest_first() {
        let root = scratch("list");
        fs::create_dir_all(root.join("logs/multiview")).unwrap();
        fs::create_dir_all(root.join("bench-20261001-120000")).unwrap();
        fs::create_dir_all(root.join("lat-02/174941 raw-pyrowave")).unwrap();
        fs::write(
            root.join("logs/multiview/multiview-2026-10-01.jsonl"),
            "{\"kind\":\"header\",\"at\":\"2026-10-01T21:00:00.000Z\",\"tool\":\"multiview\",\
             \"machine\":{\"hostname\":\"lab-brat.local\"}}\n{\"kind\":\"closed\"}\n",
        )
        .unwrap();
        fs::write(
            root.join("bench-20261001-120000/summary.txt"),
            "no stages here\n",
        )
        .unwrap();
        fs::write(root.join("bench-20261001-120000/notes.md"), BUDGET).unwrap();
        fs::write(root.join("lat-02/174941 raw-pyrowave/report.txt"), BUDGET).unwrap();
        fs::write(
            root.join("lat-02/174941 raw-pyrowave/README.md"),
            "\n# LAT-02 — PyroWave in, raw out through OBS (20261001-174941)\n\nPattern on …\n",
        )
        .unwrap();

        let listed = logs(&root);
        let ids: Vec<&str> = listed["logs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 2, "{listed:#}");
        assert!(ids.contains(&"logs/multiview/multiview-2026-10-01.jsonl"));
        assert!(ids.contains(&"lat-02/174941 raw-pyrowave/report.txt"));
        let wall = listed["logs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["kind"] == "jsonl")
            .unwrap();
        assert_eq!(wall["tool"], "multiview");
        assert_eq!(wall["name"], "multiview-2026-10-01.jsonl");
        assert_eq!(wall["folder"], "logs/multiview");
        // TOOL-09: what a run is called, from the run itself.
        assert_eq!(wall["host"], "lab-brat.local");
        assert_eq!(wall["at"], "2026-10-01T21:00:00.000Z");
        assert!(wall["title"].is_null());
        let budget = listed["logs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["kind"] == "budget")
            .unwrap();
        assert_eq!(
            budget["title"],
            "LAT-02 — PyroWave in, raw out through OBS (20261001-174941)"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A listed log is handed over whole; nothing outside the results
    /// folder is, however it is named.
    #[test]
    fn only_logs_inside_the_results_folder_are_read() {
        let root = scratch("read");
        let outside = scratch("outside");
        fs::create_dir_all(root.join("run")).unwrap();
        fs::write(root.join("run/report.txt"), BUDGET).unwrap();
        fs::write(root.join("run/settings.toml"), "secret = 1\n").unwrap();
        fs::write(root.join("run/plain.txt"), "nothing to draw\n").unwrap();
        fs::write(outside.join("elsewhere.jsonl"), "{}\n").unwrap();

        assert_eq!(read(&root, "run/report.txt").unwrap(), BUDGET.as_bytes());
        for refused in [
            "../outside/elsewhere.jsonl",
            "/etc/passwd",
            outside.join("elsewhere.jsonl").to_str().unwrap(),
            "run/../../elsewhere.jsonl",
            "run/settings.toml",
            "run/plain.txt",
            "run/missing.jsonl",
            "",
        ] {
            assert!(read(&root, refused).is_err(), "{refused:?} was read");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.join("elsewhere.jsonl"),
                root.join("run/link.jsonl"),
            )
            .unwrap();
            assert!(
                read(&root, "run/link.jsonl").is_err(),
                "a symlink out was followed"
            );
        }
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_log_id_is_percent_decoded() {
        assert_eq!(
            query_id("id=lat-02%2F174941%20raw-pyrowave%2Freport.txt").as_deref(),
            Some("lat-02/174941 raw-pyrowave/report.txt")
        );
        assert_eq!(query_id("x=1&id=a.jsonl").as_deref(), Some("a.jsonl"));
        assert_eq!(query_id("x=1"), None);
        assert_eq!(query_id("id=bad%zz"), None);
    }
}
