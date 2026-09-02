//! Bench's half of L-01: the Settings toggle, where the file is, and how
//! an operator gets it off this machine.
//!
//! Three rules shape this module, and all three come from the brief:
//!
//! - **R2 applies.** A person clicks a switch, restarts nothing, and the
//!   current run starts logging from that moment. So the toggle opens the
//!   file itself rather than setting a flag that a restart would honour.
//! - **One launch, one file.** Turning the switch off closes the file and
//!   turning it on again opens a *new* one, so a file is always a complete
//!   account of an uninterrupted stretch rather than a splice of several.
//! - **Not on the network.** The download link is served from the page,
//!   which binds loopback only. R-30 has just finished narrowing what this
//!   machine offers to the world, and a diagnostics file — interface
//!   names, addresses, hostnames — is exactly what should not be added
//!   back to it. Nothing here is reachable from any other interface, and
//!   [`crate::server`] is where that is enforced by the bind address.

use std::path::{Path, PathBuf};

use lunalux_config::Config;
use serde_json::{json, Value};

/// Opens a log for this Bench launch, with the machine's resolved settings
/// in the header.
///
/// The answers, not the file: which interface video is expected on, which
/// one the node is published on, where the registry turned out to be —
/// what R-28 and P-05 both had to reconstruct after the fact. Secrets are
/// not a concern because this project has none: there is no credential
/// anywhere in `lunalux-config` (see `lunalux_log::header`).
pub fn start(config: &Config, settings_path: &Path) -> Result<PathBuf, String> {
    let results = config.results_dir(None);
    let options =
        lunalux_log::LogOptions::new(lunalux_log::log_dir(&results), "bench", lunalux_log::BUILD)
            .setting("results", results.display().to_string())
            .setting("settings_file", settings_path.display().to_string())
            .setting("page_port", config.bench.port.to_string())
            .maybe_setting("interface", config.interface(None))
            .maybe_setting("node_interface", config.node_interface())
            .setting("node_port", config.node.port.to_string())
            .maybe_setting("registry", config.registry.address.clone())
            .maybe_setting("device", config.device.endpoint())
            .setting("send_groups", config.send.groups.describe())
            .setting("receive_groups", config.receive.groups.describe())
            .setting("viewer_slots", config.viewer.to_setting());
    lunalux_log::start(options).map_err(|e| e.to_string())
}

/// Turns logging on or off for the launch that is already running.
///
/// Returns the sentence the page shows. Turning it on when it is already
/// on is not an error and not a no-op either: it closes the current file
/// and starts a fresh one, which is the only reading of "one run, one
/// file" that a second click can have.
pub fn set(on: bool, config: &Config, settings_path: &Path) -> Result<String, String> {
    if !on {
        let had = lunalux_log::current_path();
        lunalux_log::stop();
        return Ok(match had {
            Some(path) => format!("Logging is off. {} is complete.", path.display()),
            None => "Logging is off.".to_string(),
        });
    }
    let path = start(config, settings_path)?;
    Ok(format!("Logging to {}.", path.display()))
}

/// What the Settings panel shows next to the toggle.
///
/// The folder is named whether or not logging is on, because the point of
/// showing it is that an operator can go and find yesterday's file — and
/// so the "reveal in Finder" button has somewhere to go before the first
/// run is logged.
pub fn status(config: &Config) -> Value {
    let dir = lunalux_log::log_dir(&config.results_dir(None)).join("bench");
    let current = lunalux_log::current_path();
    // Flushed first: the size shown next to a download link that does not
    // match the file you get is worse than no size at all.
    if current.is_some() {
        lunalux_log::flush();
    }
    let bytes = current
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len());
    json!({
        "enabled": current.is_some(),
        "directory": dir.display().to_string(),
        "current": current.as_ref().map(|p| p.display().to_string()),
        "current_name": current
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string()),
        "bytes": bytes,
        "dropped": lunalux_log::dropped(),
        "keep": lunalux_log::DEFAULT_KEEP,
        "files": listing(&dir),
    })
}

/// The file the download link should serve: the one being written if there
/// is one, otherwise the most recent this tool left behind.
///
/// "Most recent" is by name, which carries a sortable UTC stamp — the same
/// rule `lunalux_log`'s rotation goes by, so the page and the rotation
/// cannot disagree about which file is newest.
pub fn newest(config: &Config) -> Option<PathBuf> {
    if let Some(path) = lunalux_log::current_path() {
        // Everything logged so far, on the disk, before it is handed over.
        lunalux_log::flush();
        return Some(path);
    }
    let dir = lunalux_log::log_dir(&config.results_dir(None)).join("bench");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    files.sort();
    files.pop()
}

/// This tool's log files, newest first, for the panel to list.
fn listing(dir: &Path) -> Vec<Value> {
    let mut files: Vec<(String, u64)> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
            .map(|e| {
                (
                    e.file_name().to_string_lossy().to_string(),
                    e.metadata().map(|m| m.len()).unwrap_or(0),
                )
            })
            .collect(),
        Err(_) => return Vec::new(),
    };
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .map(|(name, bytes)| json!({ "name": name, "bytes": bytes }))
        .collect()
}

/// Shows the log folder in the Finder.
///
/// R2's rule is that an operator never needs a terminal, and "the file is
/// at this path" is only useful to someone who has one. Bench already
/// opens windows for the pages it serves; this opens the one place the
/// operator has to reach to attach a file to an email.
pub fn reveal(config: &Config) -> Result<String, String> {
    let dir = lunalux_log::log_dir(&config.results_dir(None)).join("bench");
    // Created if it does not exist yet: a "reveal" that opens nothing
    // because no run has been logged is a dead end, and R-33's lesson was
    // that a dead end is worse than an empty room.
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Cannot use {} for logs: {e}", dir.display()))?;
    // The file if there is one, so it is selected rather than merely
    // contained; otherwise the folder.
    let target = lunalux_log::current_path().unwrap_or_else(|| dir.clone());
    open_in_finder(&target).map(|()| format!("Showing {} in the Finder.", target.display()))
}

#[cfg(target_os = "macos")]
fn open_in_finder(target: &Path) -> Result<(), String> {
    // `-R` reveals the item rather than opening it, which is what is
    // wanted for a `.jsonl` no application is registered for — opening it
    // would either do nothing or hand it to a text editor at random.
    let status = std::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(target)
        .status()
        .map_err(|e| format!("Cannot ask the Finder: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("The Finder refused to show {}.", target.display()))
    }
}

#[cfg(not(target_os = "macos"))]
fn open_in_finder(_target: &Path) -> Result<(), String> {
    Err("Showing a folder in the Finder is a macOS thing; the path is above.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_results(dir: &Path) -> Config {
        let mut config = Config::default();
        config.bench.results = dir.to_path_buf();
        config
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "lunalux-bench-runlog-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn the_status_names_the_folder_even_with_nothing_logged_yet() {
        let dir = scratch("empty");
        let config = config_with_results(&dir);
        let status = status(&config);
        assert_eq!(status["enabled"], json!(false));
        assert_eq!(status["current"], Value::Null);
        // The path an operator is shown, and the one "reveal" opens.
        let shown = status["directory"].as_str().unwrap();
        assert!(shown.ends_with("logs/bench"), "{shown}");
        assert_eq!(status["files"], json!([]));
    }

    #[test]
    fn newest_finds_the_last_file_left_behind_when_nothing_is_open() {
        let dir = scratch("newest");
        let bench = dir.join("logs").join("bench");
        std::fs::create_dir_all(&bench).unwrap();
        for name in [
            "bench-2024-02-29T00-00-00Z.jsonl",
            "bench-2026-09-01T12-43-00Z.jsonl",
            "notes.md",
        ] {
            std::fs::write(bench.join(name), b"{}\n").unwrap();
        }
        let found = newest(&config_with_results(&dir)).unwrap();
        assert_eq!(
            found.file_name().unwrap(),
            "bench-2026-09-01T12-43-00Z.jsonl"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nothing_logged_and_nothing_left_behind_is_none_rather_than_an_error() {
        let dir = scratch("nothing");
        assert!(newest(&config_with_results(&dir)).is_none());
    }
}
