//! Each pattern row's own group (ADR 0037, N-29).
//!
//! The owner, bench day 3 (2026-10-10): *"groups should be deliberately
//! created when you create a sender. I dont want to have to manage
//! multiple overlapping groups of 16 things on a machine thats only going
//! to have 2 senders."* Until N-29 row *n* sent on group *n* of this
//! machine's block (`[send]` × 16). Now a row carries its group: offered
//! the first free group of the site's pool when it is added, typed over on
//! its card, checked against the network either way, and kept here.
//!
//! **Where, and why not the settings file.** A row's group is the
//! instance tier (ADR 0017) — per-sender, like what the row is set to
//! ([`crate::started`]'s settings file), and not the machine tier
//! `config.toml` describes. One small file of its own rather than a field
//! in the row's settings, because a row has a group from the moment it is
//! added, long before anybody has set it to anything.
//!
//! **The one-time move.** A machine upgraded from before N-29 has rows and
//! no file. Each row keeps the group it sends on now ([`RowGroups::migrate`]):
//! the group an operator typed on its card (UI-05), or else group *n* of
//! the old block — so nothing a controller has routed moves.
//!
//! Small per-user state beside the settings file, written atomically like
//! the node's own memory. An unreadable file is a sentence on stderr and
//! the move again, never a failure.

use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lunalux_config::Config;

/// The file, beside the settings file.
pub const FILE_NAME: &str = "pattern-rows.groups.json";

/// Row name → the group it sends on, with its port.
pub struct RowGroups {
    path: PathBuf,
    rows: Mutex<BTreeMap<String, SocketAddrV4>>,
}

impl RowGroups {
    /// The groups kept beside `config_path`, read now.
    pub fn beside(config_path: &Path) -> Self {
        let path = config_path.with_file_name(FILE_NAME);
        let rows = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<BTreeMap<String, String>>(&text) {
                Ok(rows) => rows
                    .into_iter()
                    .filter_map(|(name, group)| Some((name, group.parse().ok()?)))
                    .collect(),
                Err(e) => {
                    eprintln!(
                        "lunalux-bench: {} is not readable ({e}); each pattern row takes the \
                         group it had before N-29 again.",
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

    /// Row `name`'s group, once it has one.
    pub fn get(&self, name: &str) -> Option<SocketAddrV4> {
        self.rows.lock().unwrap().get(name).copied()
    }

    /// Row `name` sends on `group` from now on.
    pub fn set(&self, name: &str, group: SocketAddrV4) {
        let mut rows = self.rows.lock().unwrap();
        if rows.insert(name.to_string(), group) != Some(group) {
            self.write(&rows);
        }
    }

    /// Row `name`'s group, or — for a row that somehow has none — the
    /// group it would have had before N-29, so a row is never without one.
    pub fn group_of(&self, config: &Config, name: &str, index: usize) -> SocketAddrV4 {
        self.get(name)
            .unwrap_or_else(|| crate::pattern_sender::legacy_destination(config, index))
    }

    /// The one-time move (see the module docs): every row of `config`
    /// without a group takes the one it sends on now — `typed(name)`, the
    /// destination its card was set to, or else group *n* of the old
    /// block. Returns what was written, for one line in the log.
    pub fn migrate(
        &self,
        config: &Config,
        typed: impl Fn(&str) -> Option<SocketAddrV4>,
    ) -> Vec<(String, SocketAddrV4)> {
        let mut rows = self.rows.lock().unwrap();
        let mut moved = Vec::new();
        for (index, name) in config.sender_rows().into_iter().enumerate() {
            if rows.contains_key(&name) {
                continue;
            }
            let group = typed(&name)
                .unwrap_or_else(|| crate::pattern_sender::legacy_destination(config, index));
            rows.insert(name.clone(), group);
            moved.push((name, group));
        }
        if !moved.is_empty() {
            self.write(&rows);
        }
        moved
    }

    /// Temporary file, then rename, so a crash mid-write leaves the old
    /// list rather than half of a new one.
    fn write(&self, rows: &BTreeMap<String, SocketAddrV4>) {
        let spelled: BTreeMap<&String, String> = rows
            .iter()
            .map(|(name, group)| (name, group.to_string()))
            .collect();
        let Ok(text) = serde_json::to_string_pretty(&spelled) else {
            return;
        };
        let temporary = self.path.with_extension("json.tmp");
        let written =
            std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &self.path));
        if let Err(e) = written {
            eprintln!(
                "lunalux-bench: could not write {} ({e}); a pattern row's group may not survive \
                 a restart.",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-row-groups-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    /// The-brain before N-29: `[send]` from 239.21.12.1 port 5021, two
    /// rows, Pattern 2 typed onto another group on its card. Each row
    /// keeps exactly what it sends on; the move happens once.
    #[test]
    fn an_upgraded_machine_keeps_every_rows_group() {
        let path = scratch("upgrade");
        let (config, _) = Config::from_toml(
            "[sender]\nrows = \"Pattern 1, Pattern 2, Bars\"\n\
             [send]\nfirst_group = \"239.21.12.1\"\ngroup_count = 16\nport = 5021\n",
        )
        .unwrap();
        let groups = RowGroups::beside(&path);
        let typed: SocketAddrV4 = "239.21.155.7:5004".parse().unwrap();
        let moved = groups.migrate(&config, |name| (name == "Pattern 2").then_some(typed));
        assert_eq!(
            moved,
            vec![
                ("Pattern 1".into(), "239.21.12.1:5021".parse().unwrap()),
                ("Pattern 2".into(), typed),
                ("Bars".into(), "239.21.12.3:5021".parse().unwrap()),
            ]
        );
        // Read back by the next start, and not moved again.
        let again = RowGroups::beside(&path);
        assert_eq!(again.get("Pattern 2"), Some(typed));
        assert!(again.migrate(&config, |_| None).is_empty());
    }

    #[test]
    fn a_rows_group_is_its_own_once_set() {
        let path = scratch("set");
        let groups = RowGroups::beside(&path);
        let config = Config::default();
        assert_eq!(
            groups.group_of(&config, "Pattern 3", 2),
            "239.21.10.3:5004".parse().unwrap(),
            "a row with none falls back to its old group rather than having none"
        );
        groups.set("Pattern 3", "239.21.10.40:5004".parse().unwrap());
        assert_eq!(
            RowGroups::beside(&path).group_of(&config, "Pattern 3", 2),
            "239.21.10.40:5004".parse().unwrap()
        );
    }
}
