//! MV-14: on a headless machine, the engine keeps the machine's walls up.
//!
//! A desktop opens a wall from its icon, or from a login item when the
//! operator logs in (MV-10). A headless box — a blade in a rack, a Linux
//! machine with its desktop stopped — has neither: nobody logs in, and
//! there is no icon to click. So the engine, which does start with the
//! machine (a systemd *system* service), starts them instead: **every saved
//! wall that says it starts with the machine** (`open_at_login`, which a
//! headless wall's page calls "Start with this machine"), each as
//! `lunalux-multiview --wall <id> --headless`. A machine with no saved
//! wall at all gets wall 1, made headless, which starts with the machine
//! from then on — so a new blade comes up with a wall to configure from
//! another machine's Settings (ADR 0033) and nothing needs a keyboard.
//!
//! **A wall is up when its claim is held**, not when a process this engine
//! started is running. A wall claims itself with a lock on
//! `walls/.<id>.lock` for as long as it runs (MV-10), whoever started it;
//! the page's Restart starts its successor and exits, and that successor
//! is nobody's child here. Judging by our own children would start a
//! second copy of every restarted wall, which would find the claim taken
//! and exit, over and over. So every [`CHECK_EVERY`], a wall that should
//! be up and whose claim is free is started, at most once a
//! [`START_GRACE`] — long enough for a wall to open its claim, or to fail
//! and say why, before it is tried again.
//!
//! The walls are this engine's children (`--watch-parent`): they stop
//! when it stops, and systemd's control group takes them with the
//! service. Their words come here, prefixed with the wall, so the
//! service's journal is the place to read a headless box's walls.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};

/// How often the walls are looked at.
pub const CHECK_EVERY: Duration = Duration::from_secs(5);

/// How long a wall that was started is left to take its claim before it
/// is started again.
pub const START_GRACE: Duration = Duration::from_secs(30);

/// A saved wall, as far as the engine needs to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedWall {
    pub id: String,
    pub name: String,
    /// Whether the machine starts it (`open_at_login` in its file).
    pub starts_with_machine: bool,
}

/// Where a machine's saved walls are: `walls/` beside its settings file
/// (MV-10).
pub fn walls_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("walls")
}

/// The saved walls in `dir`, by number. A file that is not a wall — a
/// layout, a lock, something unreadable — is passed over.
///
/// Only the two fields the engine acts on are read. The rest of the file
/// is the wall's own (its schema is `lunalux-multiview`'s), so this reads
/// it as JSON rather than as a type that would have to keep up with it.
pub fn saved_walls(dir: &Path) -> Vec<SavedWall> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut walls: Vec<(u32, SavedWall)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_string();
            let number: u32 = id.parse().ok().filter(|n| *n > 0)?;
            let text = std::fs::read_to_string(&path).ok()?;
            let value: serde_json::Value = serde_json::from_str(&text).ok()?;
            Some((
                number,
                SavedWall {
                    name: value["name"]
                        .as_str()
                        .map_or_else(|| format!("Multiview {id}"), str::to_string),
                    starts_with_machine: value["open_at_login"].as_bool().unwrap_or(false),
                    id,
                },
            ))
        })
        .collect();
    walls.sort_by_key(|(number, _)| *number);
    walls.into_iter().map(|(_, wall)| wall).collect()
}

/// Whether wall `id` is open somewhere on this machine: its claim is held.
///
/// Asked by taking the claim and letting go at once — the lock a wall
/// takes for itself (`lunalux-multiview`'s `WallStore::claim`), never
/// held here for longer than the question. A wall opening at that moment
/// waits for it (the engine starts walls with `--claim-wait`).
#[cfg(unix)]
pub fn claimed(dir: &Path, id: &str) -> bool {
    use std::os::fd::AsRawFd;
    let path = dir.join(format!(".{id}.lock"));
    // Opened, never created: a wall makes its lock when it claims itself,
    // so no file — a new machine has no `walls/` at all — is nobody
    // holding it. Any other reason it cannot be opened is said by the wall
    // that is then started and fails to claim it, in the journal, once a
    // `START_GRACE`; silence here would leave the machine with no wall and
    // no word why.
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(&path) else {
        return false;
    };
    // SAFETY: `flock` on a descriptor this function owns.
    let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    // Closing the file lets go of a lock taken just now.
    drop(file);
    !taken
}

#[cfg(not(unix))]
pub fn claimed(_dir: &Path, _id: &str) -> bool {
    true
}

/// What the keeper decides to start this time round, from what is saved,
/// what is open, and when each was last started. A machine with no saved
/// wall starts wall 1.
pub fn to_start(
    walls: &[SavedWall],
    is_claimed: &dyn Fn(&str) -> bool,
    started: &HashMap<String, Instant>,
    now: Instant,
) -> Vec<String> {
    let wanted: Vec<String> = if walls.is_empty() {
        vec!["1".to_string()]
    } else {
        walls
            .iter()
            .filter(|wall| wall.starts_with_machine)
            .map(|wall| wall.id.clone())
            .collect()
    };
    wanted
        .into_iter()
        .filter(|id| {
            started
                .get(id)
                .is_none_or(|at| now.saturating_duration_since(*at) >= START_GRACE)
        })
        .filter(|id| !is_claimed(id))
        .collect()
}

/// The arguments a wall is started with: headless, this engine's settings
/// file and node service, and a wait for a claim a moment from free.
pub fn wall_args(id: &str, config_path: &Path, node_service_port: u16) -> Vec<String> {
    vec![
        "--wall".to_string(),
        id.to_string(),
        "--headless".to_string(),
        "--config".to_string(),
        config_path.display().to_string(),
        "--node-service-port".to_string(),
        node_service_port.to_string(),
        "--claim-wait".to_string(),
        "10".to_string(),
    ]
}

/// Keep this machine's walls up, on a thread of its own, for as long as
/// the process runs (MV-14). Only a headless engine does this; a desktop's
/// walls are opened by the operator and their login items.
pub fn keep_up(
    launcher: Arc<dyn ProcessLauncher>,
    config_path: PathBuf,
    node_service_port: u16,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("lunalux-walls".into())
        .spawn(move || {
            let dir = walls_dir(&config_path);
            let mut started: HashMap<String, Instant> = HashMap::new();
            let mut children: Vec<(String, Box<dyn LaunchedProcess>)> = Vec::new();
            lunalux_log::say!(
                "lunalux-bench: headless — starting this machine's walls from {}",
                dir.display()
            );
            loop {
                // Reaped, and said: a wall that stops on its own is worth a
                // line in the journal, whatever it said before it went.
                children.retain_mut(|(id, child)| match child.poll() {
                    ProcessState::Running => true,
                    ProcessState::Exited { code } => {
                        lunalux_log::say!(
                            "lunalux-bench: wall {id} stopped ({})",
                            code.map_or("by a signal".to_string(), |c| format!("exit {c}"))
                        );
                        false
                    }
                });
                let walls = saved_walls(&dir);
                let now = Instant::now();
                for id in to_start(&walls, &|id| claimed(&dir, id), &started, now) {
                    let name = walls
                        .iter()
                        .find(|wall| wall.id == id)
                        .map_or_else(|| format!("Multiview {id}"), |wall| wall.name.clone());
                    let say: LineSink = {
                        let id = id.clone();
                        Arc::new(move |line: String| {
                            lunalux_log::say!("lunalux-bench: wall {id}: {line}");
                        })
                    };
                    let args = wall_args(&id, &config_path, node_service_port);
                    match launcher.spawn(Binary::Multiview, &args, Arc::clone(&say), say) {
                        Ok(child) => {
                            lunalux_log::say!(
                                "lunalux-bench: started wall {id} ({name}), headless"
                            );
                            children.push((id.clone(), child));
                        }
                        Err(problem) => {
                            lunalux_log::say!(
                                "lunalux-bench: could not start wall {id} ({name}): {problem}"
                            );
                        }
                    }
                    started.insert(id, now);
                }
                std::thread::sleep(CHECK_EVERY);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall(id: &str, starts: bool) -> SavedWall {
        SavedWall {
            id: id.to_string(),
            name: format!("Multiview {id}"),
            starts_with_machine: starts,
        }
    }

    #[test]
    fn a_machine_with_no_wall_starts_wall_one() {
        let now = Instant::now();
        assert_eq!(to_start(&[], &|_| false, &HashMap::new(), now), ["1"]);
    }

    #[test]
    fn only_walls_that_start_with_the_machine_and_are_not_open_are_started() {
        let now = Instant::now();
        let walls = [wall("1", true), wall("2", false), wall("3", true)];
        assert_eq!(
            to_start(&walls, &|id| id == "3", &HashMap::new(), now),
            ["1"],
            "2 does not start with the machine; 3 is already open"
        );
    }

    #[test]
    fn a_wall_just_started_is_given_time_to_take_its_claim() {
        let now = Instant::now();
        let walls = [wall("1", true)];
        let mut started = HashMap::new();
        started.insert("1".to_string(), now);
        assert!(to_start(&walls, &|_| false, &started, now + Duration::from_secs(5)).is_empty());
        assert_eq!(
            to_start(&walls, &|_| false, &started, now + START_GRACE),
            ["1"],
            "a wall that never took its claim is started again"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lunalux-bench-walls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn saved_walls_are_read_by_number_and_anything_else_is_passed_over() {
        let dir = scratch("read");
        std::fs::write(
            dir.join("2.json"),
            r#"{"name":"Gallery","open_at_login":true}"#,
        )
        .unwrap();
        std::fs::write(dir.join("10.json"), r#"{"name":"Ten"}"#).unwrap();
        std::fs::write(dir.join("1.json"), r#"{"open_at_login":false}"#).unwrap();
        std::fs::write(dir.join("broken.json"), "{").unwrap();
        std::fs::write(dir.join("3.json"), "not json").unwrap();
        std::fs::write(dir.join("2.layout"), "a layout").unwrap();
        std::fs::write(dir.join(".2.lock"), "").unwrap();
        let walls = saved_walls(&dir);
        assert_eq!(
            walls,
            [
                SavedWall {
                    id: "1".into(),
                    name: "Multiview 1".into(),
                    starts_with_machine: false
                },
                SavedWall {
                    id: "2".into(),
                    name: "Gallery".into(),
                    starts_with_machine: true
                },
                SavedWall {
                    id: "10".into(),
                    name: "Ten".into(),
                    starts_with_machine: false
                },
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_claim_held_by_a_wall_reads_as_open_and_a_free_one_as_not() {
        use std::os::fd::AsRawFd;
        let dir = scratch("claim");
        // A new machine: no `walls/` at all. Found by driving it — a probe
        // that called this "open" started nothing, ever.
        assert!(!claimed(&dir.join("walls"), "1"), "no folder, no claim");
        assert!(!dir.join("walls").exists(), "asking made nothing");
        assert!(!claimed(&dir, "1"), "nobody holds wall 1");
        assert!(!claimed(&dir, "1"), "asking did not keep it");
        // Held the way a wall holds it.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".1.lock"))
            .unwrap();
        // SAFETY: `flock` on a descriptor this test owns.
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(claimed(&dir, "1"), "a wall holds wall 1");
        drop(lock);
        assert!(!claimed(&dir, "1"), "a wall that stopped let go");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wall_is_started_headless_on_this_engines_settings_and_service() {
        let args = wall_args("2", Path::new("/etc/x/config.toml"), 7890);
        assert_eq!(
            args.join(" "),
            "--wall 2 --headless --config /etc/x/config.toml --node-service-port 7890 \
             --claim-wait 10"
        );
    }
}
