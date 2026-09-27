//! The pattern rows this machine was asked to keep sending, kept across a
//! restart (N-11).
//!
//! The bench-day finding (2026-09-26): quit and relaunch Bench with a row
//! started from the page and routed to an OBS source. The route came back
//! (N-07), the row did not, and OBS went black two seconds later.
//!
//! N-07's memory holds **a controller's** activations only, and that rule
//! is ratified: Bench *reports* its generators stopping as it exits, and a
//! memory that believed those reports would be emptied by the very restart
//! it exists for. The page's Start is not a controller's activation, and
//! Connections, finding the row already sending, never sends one — so a
//! row an operator started had nothing anywhere to bring it back.
//!
//! This is Bench's own half of the same rule, and it follows the same
//! discipline: **a row is remembered when it is started, by either door,
//! and forgotten only by a deliberate stop** — the page's Stop, a
//! controller's disable, the operator deleting the row. Never by Bench
//! quitting, crashing, or the generator dying on its own; each of those is
//! exactly what a restart should undo.
//!
//! What is kept is the request itself, in the page's own JSON shape
//! ([`DemoRequest::to_page`]). A restart has to put *the same picture*
//! back, not the controller's default one: an OBS source's restored route
//! carries the transport file of what was running, and a 720p50 grid
//! coming back as 1080p60 bars would be a different stream under the same
//! name. Two parts of a request are not kept, because neither is the
//! stream: the converter channel it patched (the box holds its own route
//! through a restart, and re-patching it would be this machine routing on
//! its own account) and the Watch window (a look at the stream, not the
//! stream).
//!
//! Small per-user state beside the settings file, written atomically like
//! the node's own memory (`nmos-node-state.active.json`). An unreadable
//! file is a sentence on stderr and an empty list, never a failure.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::demo::DemoRequest;

/// The file, beside the settings file and the node's identity file.
pub const FILE_NAME: &str = "pattern-rows.started.json";

/// Which rows to start again, and with what.
pub struct StartedRows {
    path: PathBuf,
    /// Row name → the request it was started with, in the page's shape.
    rows: Mutex<BTreeMap<String, Value>>,
}

impl StartedRows {
    /// The list kept beside `config_path`, read now.
    pub fn beside(config_path: &Path) -> Self {
        let path = config_path.with_file_name(FILE_NAME);
        let rows = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<BTreeMap<String, Value>>(&text) {
                Ok(rows) => rows,
                Err(e) => {
                    eprintln!(
                        "lunalux-bench: {} is not readable ({e}); no pattern row will start \
                         again on its own this time.",
                        path.display()
                    );
                    BTreeMap::new()
                }
            },
            Err(_) => BTreeMap::new(),
        };
        Self {
            path,
            rows: Mutex::new(rows),
        }
    }

    /// Row `name` was started with `request`.
    pub fn remember(&self, name: &str, request: &DemoRequest) {
        let mut kept = request.clone();
        kept.channel = String::new();
        kept.watch = false;
        let mut rows = self.rows.lock().unwrap();
        rows.insert(name.to_string(), kept.to_page());
        self.write(&rows);
    }

    /// Row `name` was stopped on purpose.
    pub fn forget(&self, name: &str) {
        let mut rows = self.rows.lock().unwrap();
        if rows.remove(name).is_some() {
            self.write(&rows);
        }
    }

    /// Every row to start again, with the request it was started with in
    /// the page's shape — [`DemoRequest::from_page`] reads it back, and a
    /// request it refuses is a row that does not start rather than one
    /// started with a guess at what the operator meant.
    pub fn rows(&self) -> Vec<(String, Value)> {
        self.rows
            .lock()
            .unwrap()
            .iter()
            .map(|(name, request)| (name.clone(), request.clone()))
            .collect()
    }

    /// Temporary file, then rename, so a crash mid-write leaves the old
    /// list rather than half of a new one.
    fn write(&self, rows: &BTreeMap<String, Value>) {
        let text = match serde_json::to_string_pretty(rows) {
            Ok(text) => text,
            Err(_) => return,
        };
        let temporary = self.path.with_extension("json.tmp");
        let written =
            std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &self.path));
        if let Err(e) = written {
            eprintln!(
                "lunalux-bench: could not write {} ({e}); a restart may not start the pattern \
                 rows that are sending now.",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::PatternRequest;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-started-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    fn request() -> DemoRequest {
        DemoRequest {
            pattern: PatternRequest::Bars { level: 75 },
            width: 1280,
            height: 720,
            rate: 50,
            moving: false,
            group_index: 1,
            destination: None,
            channel: "SDI 1".into(),
            watch: true,
            payload_budget: None,
            tone: None,
        }
    }

    /// Kept across a restart, and kept *as the stream*: the converter
    /// patch and the Watch window are not part of what comes back.
    #[test]
    fn a_started_row_is_read_back_by_the_next_launch_without_its_box_patch_or_window() {
        let config = scratch("kept");
        StartedRows::beside(&config).remember("Bars", &request());

        let rows = StartedRows::beside(&config).rows();
        assert_eq!(rows.len(), 1);
        let (name, page) = &rows[0];
        assert_eq!(name, "Bars");
        let back = DemoRequest::from_page(page, 0).unwrap();
        assert_eq!(
            back,
            DemoRequest {
                channel: String::new(),
                watch: false,
                ..request()
            }
        );
    }

    #[test]
    fn a_forgotten_row_is_gone_for_the_next_launch_too() {
        let config = scratch("forgotten");
        let started = StartedRows::beside(&config);
        started.remember("Bars", &request());
        started.remember("Grid", &request());
        started.forget("Bars");

        let names: Vec<String> = StartedRows::beside(&config)
            .rows()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["Grid"]);
    }

    /// An unreadable file starts nothing and stops nothing.
    #[test]
    fn an_unreadable_file_is_an_empty_list() {
        let config = scratch("unreadable");
        std::fs::write(config.with_file_name(FILE_NAME), "{ not json").unwrap();
        assert!(StartedRows::beside(&config).rows().is_empty());
    }
}
