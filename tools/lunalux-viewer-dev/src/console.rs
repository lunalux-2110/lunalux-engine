//! Where LunaLux Viewer's words go when nobody launched it from a terminal
//! — the wall's rule (MV-10: "normal operation should not include this
//! console window"), carried to Viewer (V-06). A copy of
//! `lunalux-multiview`'s `console.rs` with its own file names; the two are
//! candidates for one shared home when a third app needs it.
//!
//! Opened from the Dock, the app grid or a login item, Viewer has no
//! terminal: on a Mac its output would go nowhere at all, and the fix for
//! that must not be a Terminal window, which is what the owner saw. So a
//! Viewer whose output goes nowhere anybody reads writes everything it would
//! have printed — every
//! `say!`, every library's warning, a panic's message — to a plain text
//! file in the results folder, beside the run logs:
//!
//! ```text
//!   <results>/logs/viewer-viewer-2026-09-27T14-02-11Z.txt
//! ```
//!
//! One file per launch, the newest [`KEEP`] kept, so a Viewer that opens
//! every morning does not fill a disk. Launched from a terminal, nothing
//! changes: the terminal is where a person is reading.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// How many of these files a machine keeps.
const KEEP: usize = 20;

/// Send this process's stdout and stderr to a file, if nobody launched it
/// somewhere its words can be read. Returns the file, for the page to
/// name. `who` goes in the file name (`viewer`).
pub fn to_results_when_detached(results: &Path, who: &str) -> Option<PathBuf> {
    if !detached() {
        return None;
    }
    let dir = lunalux_log::log_dir(results);
    std::fs::create_dir_all(&dir).ok()?;
    prune(&dir);
    let path = dir.join(format!("viewer-{who}-{}.txt", stamp()));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    use std::os::fd::AsRawFd;
    // SAFETY: `dup2` onto the process's own standard descriptors, with a
    // descriptor this function owns. The file stays open through the two
    // copies after `file` is dropped.
    unsafe {
        libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO);
        libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO);
    }
    Some(path)
}

/// Whether stderr goes nowhere a person reads.
///
/// **Not** simply "not a terminal". A script that pipes Viewer's output,
/// a test reading its refusals, `2> run.txt` — all of those are not
/// terminals and all of them are someone reading; taking the words from
/// them broke every test that checks what a mistake is told, and would
/// have broken every bench script that keeps Viewer's output. What a
/// launch from the Dock, Finder or a login item gets is `/dev/null` (a
/// character device that is not a terminal), and what a Linux desktop
/// session gives an app is a socket into the journal; those are the two
/// the words are rescued from.
fn detached() -> bool {
    if std::io::stderr().is_terminal() {
        return false;
    }
    // SAFETY: `fstat` on a standard descriptor into a zeroed struct.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(libc::STDERR_FILENO, &mut stat) } != 0 {
        // Closed altogether: nobody is reading.
        return true;
    }
    goes_nowhere_read(stat.st_mode)
}

/// The rule [`detached`] applies, on a descriptor's mode bits: a
/// character device (that is not a terminal — checked first) or a socket.
/// In `mode_t` throughout, which is 16 bits on macOS and 32 on Linux.
fn goes_nowhere_read(mode: libc::mode_t) -> bool {
    let kind = mode & libc::S_IFMT;
    kind == libc::S_IFCHR || kind == libc::S_IFSOCK
}

/// Keep the newest `KEEP - 1` files, so this launch's makes `KEEP`.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("viewer-") && name.ends_with(".txt"))
        })
        .collect();
    // By the stamp — `viewer-<who>-<stamp>.txt` — which sorts by time
    // whatever the app. (The stamp has dashes of its own, so it is what
    // follows the *second* one.)
    files.sort_by_key(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("viewer-"))
            .and_then(|n| n.split_once('-').map(|(_, stamp)| stamp.to_string()))
            .unwrap_or_default()
    });
    let excess = files.len().saturating_sub(KEEP - 1);
    for old in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
}

/// `2026-09-27T14-02-11Z`, the run logs' own spelling (UTC, no colons).
fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}-{mi:02}-{s:02}Z")
}

/// Howard Hinnant's `civil_from_days` — the algorithm `lunalux-log` names
/// its files with, so the two sort together.
fn civil_utc(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (secs_of_day / 3600) as u32,
        ((secs_of_day % 3600) / 60) as u32,
        (secs_of_day % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stamp_is_the_run_logs_spelling() {
        // 2026-09-27T14:02:11Z
        assert_eq!(civil_utc(1_790_517_731), (2026, 9, 27, 14, 2, 11));
        assert_eq!(civil_utc(0), (1970, 1, 1, 0, 0, 0));
        let stamp = stamp();
        assert_eq!(stamp.len(), "2026-09-27T14-02-11Z".len(), "{stamp}");
        assert!(!stamp.contains(':'));
    }

    /// A pipe or a file is somebody reading — a script, a test, `2>` —
    /// and keeps the words. `/dev/null` and a journal socket do not.
    #[test]
    fn only_output_nobody_reads_is_rescued() {
        let mode = |kind: libc::mode_t| kind | 0o644;
        assert!(goes_nowhere_read(mode(libc::S_IFCHR)), "/dev/null");
        assert!(goes_nowhere_read(mode(libc::S_IFSOCK)), "the journal");
        assert!(!goes_nowhere_read(mode(libc::S_IFIFO)), "a pipe");
        assert!(!goes_nowhere_read(mode(libc::S_IFREG)), "a file");
    }

    #[test]
    fn old_files_go_and_the_newest_stay() {
        let dir = std::env::temp_dir().join(format!("lunalux-mv10-console-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        for day in 1..=30 {
            let name = format!("viewer-1-2026-09-{day:02}T00-00-00Z.txt");
            std::fs::write(dir.join(name), "x").expect("a file");
        }
        std::fs::write(dir.join("keep-me.jsonl"), "x").expect("a run log");
        prune(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("the directory")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert!(
            left.contains(&"keep-me.jsonl".to_string()),
            "not ours to prune"
        );
        assert_eq!(left.len(), KEEP - 1 + 1, "{left:?}");
        assert!(left.contains(&"viewer-1-2026-09-30T00-00-00Z.txt".to_string()));
        assert!(!left.contains(&"viewer-1-2026-09-01T00-00-00Z.txt".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
