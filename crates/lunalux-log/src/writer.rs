//! The writer thread, the file it owns, and the rotation that keeps one
//! run's evidence from being appended to by the next.
//!
//! Everything expensive about logging happens here and nowhere else:
//! opening files, deleting old ones, formatting JSON, touching the disk.
//! A producer's whole contribution is a `Copy` struct pushed onto a
//! bounded queue — see [`crate`]'s docs for why that division is the
//! entire performance contract.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::Duration;

use lunalux_net::Interface;

use crate::clock;
use crate::header::{self, Header, MachineFacts};
use crate::json::Line;
use crate::record::{Deltas, Record};
use crate::{LogError, DROPPED};

/// How long the writer waits for a record before flushing what it has and
/// going back to sleep. Only reached on an idle log — a busy one flushes
/// whenever the queue momentarily empties, which is every record at tick
/// cadence.
const IDLE_FLUSH: Duration = Duration::from_millis(500);

/// What a producer, or [`crate::start`], puts on the queue.
///
/// `Record` is much larger than the control variants, and deliberately not
/// boxed: boxing it would move an allocation onto the producer's thread on
/// every tick, which is the one cost L-01 says logging may not add. The
/// price is that the channel's fixed buffer is sized for the largest
/// variant — a few hundred kilobytes, paid once, on the thread that turned
/// logging on.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Message {
    /// A line to write.
    Record(Record),
    /// Take ownership of a newly-opened file and write its header.
    Open(Box<Opened>),
    /// Finish the current file and close it. The acknowledgement is sent
    /// once the bytes are on their way to the disk, so a tool that calls
    /// [`crate::stop`] before exiting knows the file it hands over is
    /// complete.
    Close(SyncSender<()>),
    /// Flush without closing. Used by tests, and by anything that wants to
    /// read the file while the run is still going — which is exactly what
    /// Bench's download link does.
    Flush(SyncSender<()>),
}

/// A file that has been created, with everything needed to write its
/// header. Built on the calling thread by [`crate::start`] so that a
/// directory it cannot write to is an error the operator sees *now*,
/// rather than a silence on a background thread.
pub(crate) struct Opened {
    pub file: File,
    pub path: PathBuf,
    pub header: Header,
    pub machine: MachineFacts,
    pub interfaces: Vec<Interface>,
    pub opened_at_ms: u64,
}

/// The writer thread's whole life.
pub(crate) fn run(rx: Receiver<Message>) {
    let mut open: Option<Sink> = None;
    loop {
        match rx.recv_timeout(IDLE_FLUSH) {
            Ok(message) => {
                if handle(&mut open, message) == Fate::Stop {
                    return;
                }
                // Drain whatever else is already waiting before touching
                // the disk, then flush once. On a busy log that batches
                // the writes; on a quiet one — tick cadence, one record a
                // second — it flushes every record, which is what makes
                // the log of a run that ended in a crash still worth
                // having.
                loop {
                    match rx.try_recv() {
                        Ok(message) => {
                            if handle(&mut open, message) == Fate::Stop {
                                return;
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            finish(&mut open);
                            return;
                        }
                    }
                }
                if let Some(sink) = open.as_mut() {
                    sink.flush();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(sink) = open.as_mut() {
                    sink.flush();
                }
            }
            // Every sender is gone. The sender is a process-lifetime
            // static, so this only happens at teardown.
            Err(RecvTimeoutError::Disconnected) => {
                finish(&mut open);
                return;
            }
        }
    }
}

/// Whether the writer thread should carry on after a message.
#[derive(PartialEq, Eq)]
enum Fate {
    Continue,
    Stop,
}

fn handle(open: &mut Option<Sink>, message: Message) -> Fate {
    match message {
        Message::Open(opened) => {
            // A second Open without a Close must not lose the first
            // file's tail: finish it properly before switching.
            finish(open);
            *open = Some(Sink::new(*opened));
        }
        Message::Record(record) => {
            if let Some(sink) = open.as_mut() {
                sink.write(&record);
            }
        }
        Message::Flush(ack) => {
            if let Some(sink) = open.as_mut() {
                sink.flush();
            }
            let _ = ack.try_send(());
        }
        Message::Close(ack) => {
            finish(open);
            let _ = ack.try_send(());
        }
    }
    Fate::Continue
}

fn finish(open: &mut Option<Sink>) {
    if let Some(mut sink) = open.take() {
        sink.close();
    }
}

/// One open log file and the buffer used to build its lines.
struct Sink {
    out: BufWriter<File>,
    line: Line,
    opened_at_ms: u64,
    /// Each stream's previous tick, so the next one can carry what changed
    /// (S-01). Per-file by construction: a new run starts a new file and a
    /// new `Sink`, and its first tick is measured from the run's own start
    /// rather than from a stream the previous file was watching.
    deltas: Deltas,
    /// Drops already accounted for in the file, so a gap is reported once
    /// rather than on every line after it.
    dropped_reported: u64,
}

impl Sink {
    fn new(opened: Opened) -> Sink {
        let mut sink = Sink {
            out: BufWriter::new(opened.file),
            line: Line::new(),
            opened_at_ms: opened.opened_at_ms,
            deltas: Deltas::default(),
            dropped_reported: DROPPED.load(Ordering::Relaxed),
        };
        let at = clock::iso8601_ms(opened.opened_at_ms);
        header::write(
            &mut sink.line,
            &opened.header,
            &opened.machine,
            &opened.interfaces,
            &at,
            &opened.path.display().to_string(),
        );
        sink.emit();
        sink.flush();
        sink
    }

    fn write(&mut self, record: &Record) {
        // A gappy file has to say it is gappy, and this is the first
        // moment it can: the queue had room again, so the writer is
        // keeping up, so the number is final for that gap.
        self.report_drops();
        let now = clock::unix_ms();
        let at = clock::iso8601_ms(now);
        record.write(
            &mut self.line,
            &at,
            now.saturating_sub(self.opened_at_ms),
            &mut self.deltas,
        );
        self.emit();
    }

    fn report_drops(&mut self) {
        let dropped = DROPPED.load(Ordering::Relaxed);
        if dropped <= self.dropped_reported {
            return;
        }
        let now = clock::unix_ms();
        let at = clock::iso8601_ms(now);
        self.line
            .object("log_dropped")
            .str("at", &at)
            .u64("uptime_ms", now.saturating_sub(self.opened_at_ms))
            .u64("dropped", dropped - self.dropped_reported)
            .u64("dropped_total", dropped)
            .str(
                "message",
                "log records were discarded: the writer could not keep up. \
                 The run itself was not slowed down — see the crate docs.",
            );
        self.dropped_reported = dropped;
        self.emit();
    }

    fn emit(&mut self) {
        // A write that fails takes the line with it and nothing else. A
        // full disk must not take down the run being logged, and there is
        // nowhere useful to report it to from here — stderr belongs to the
        // tool, and this thread exists so the tool never waits on it.
        let _ = self.out.write_all(self.line.finish().as_bytes());
    }

    fn flush(&mut self) {
        let _ = self.out.flush();
    }

    fn close(&mut self) {
        let now = clock::unix_ms();
        let at = clock::iso8601_ms(now);
        self.report_drops();
        self.line
            .object("closed")
            .str("at", &at)
            .u64("uptime_ms", now.saturating_sub(self.opened_at_ms))
            .u64("dropped_total", DROPPED.load(Ordering::Relaxed));
        self.emit();
        self.flush();
    }
}

/// Creates this run's file under `dir`, rotating older ones away first.
///
/// The name is `<tool>-<stamp>.jsonl`, in a `<tool>` subfolder of `dir`, so
/// several tools writing into one results location do not interleave their
/// history — and so "keep the last five" means the last five of *this*
/// tool.
pub(crate) fn create(dir: &Path, tool: &str, keep: usize) -> Result<(PathBuf, File), LogError> {
    let dir = dir.join(tool);
    fs::create_dir_all(&dir).map_err(|source| LogError::Directory {
        path: dir.clone(),
        source,
    })?;
    rotate(&dir, tool, keep);

    let stamp = clock::file_stamp(clock::unix_ms());
    // Two runs of one tool inside the same second are rare but not
    // impossible (a test does it deliberately), and the second must not
    // land on the first. `create_new` makes the check and the creation one
    // step, so two processes racing cannot both believe they won.
    //
    // The suffix is zero-padded, and the first file has none, so that the
    // names still sort oldest-first as plain text with the extension
    // stripped — which is what `rotate` below relies on to know which file
    // is the newest. `-1` before `-10` would delete the wrong one.
    for attempt in 0..100 {
        let name = match attempt {
            0 => format!("{tool}-{stamp}.jsonl"),
            n => format!("{tool}-{stamp}-{n:02}.jsonl"),
        };
        let path = dir.join(name);
        match File::options().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(LogError::Create { path, source }),
        }
    }
    Err(LogError::Directory {
        path: dir,
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "a hundred logs already carry this second's timestamp",
        ),
    })
}

/// Deletes this tool's oldest logs until at most `keep - 1` remain, so the
/// one about to be created makes `keep`.
///
/// Best-effort throughout: a file that will not delete is left alone. The
/// point of rotation is that a machine left running for a month does not
/// fill its disk, not that the count is enforced to the file.
fn rotate(dir: &Path, tool: &str, keep: usize) {
    let prefix = format!("{tool}-");
    let mut existing: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|e| e == "jsonl")
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect(),
        Err(_) => return,
    };
    // Names carry a sortable UTC stamp (`clock::file_stamp`), so sorting
    // by name is sorting by age. Deliberately not by mtime: a file copied
    // off the machine and back keeps its name and not its mtime, and the
    // name is what a person reading the folder goes by.
    //
    // By *stem*, not by filename: within one second `create` above adds a
    // `-01` suffix, and `.` sorts after `-`, so comparing whole filenames
    // would put the unsuffixed original — the oldest — last and delete the
    // newest instead.
    existing.sort_by_key(|path| stem(path));
    let keep_existing = keep.saturating_sub(1);
    if existing.len() <= keep_existing {
        return;
    }
    for path in &existing[..existing.len() - keep_existing] {
        let _ = fs::remove_file(path);
    }
}

/// A path's filename without its extension, as an owned string for
/// sorting. Empty for anything unnameable, which sorts first and is
/// therefore rotated away first — the right answer for a file that does
/// not look like one of ours.
fn stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-log-{name}-{}-{}",
            std::process::id(),
            clock::unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn names(dir: &Path, tool: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.join(tool))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_new_file_goes_in_a_subfolder_named_for_the_tool() {
        let dir = scratch("subfolder");
        let (path, _file) = create(&dir, "probe", 5).unwrap();
        assert_eq!(path.parent().unwrap(), dir.join("probe"));
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("probe-"), "{name}");
        assert!(name.ends_with(".jsonl"), "{name}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_run_in_the_same_second_gets_its_own_file() {
        let dir = scratch("collide");
        let (first, _a) = create(&dir, "probe", 5).unwrap();
        let (second, _b) = create(&dir, "probe", 5).unwrap();
        assert_ne!(first, second);
        assert!(first.exists() && second.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotation_holds_the_folder_to_the_keep_count() {
        let dir = scratch("rotate");
        let mut last = PathBuf::new();
        for _ in 0..8 {
            let (path, _file) = create(&dir, "probe", 3).unwrap();
            last = path;
        }
        let kept = names(&dir, "probe");
        assert_eq!(kept.len(), 3, "kept {kept:?}");
        // The run that just happened is one of the survivors, which is
        // the property an operator cares about.
        assert!(last.exists(), "{} was rotated away", last.display());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotation_deletes_the_oldest_by_stamp_not_by_string_length() {
        // Written by hand with distinct stamps, because eight real runs
        // land inside one second and share a stamp. The `-01` suffix case
        // is here on purpose: `.` sorts after `-`, so comparing whole
        // filenames would call the unsuffixed original the *newest* and
        // delete yesterday's evidence instead of last year's.
        let dir = scratch("rotate-order");
        let probe = dir.join("probe");
        fs::create_dir_all(&probe).unwrap();
        let oldest = probe.join("probe-2024-02-29T00-00-00Z.jsonl");
        let middle = probe.join("probe-2026-09-01T12-43-00Z.jsonl");
        let newest = probe.join("probe-2026-09-01T12-43-00Z-01.jsonl");
        for path in [&oldest, &middle, &newest] {
            fs::write(path, b"{}\n").unwrap();
        }
        // Something that is not one of ours, which rotation must not touch.
        let strangers = probe.join("notes.md");
        fs::write(&strangers, b"hello").unwrap();

        rotate(&probe, "probe", 3);

        assert!(!oldest.exists(), "the oldest should have gone");
        assert!(middle.exists(), "the middle one should have stayed");
        assert!(newest.exists(), "the newest should have stayed");
        assert!(
            strangers.exists(),
            "rotation deleted a file it does not own"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rotation_leaves_other_tools_alone() {
        let dir = scratch("per-tool");
        for _ in 0..5 {
            create(&dir, "probe", 2).unwrap();
        }
        for _ in 0..5 {
            create(&dir, "viewer", 2).unwrap();
        }
        assert_eq!(names(&dir, "probe").len(), 2);
        assert_eq!(names(&dir, "viewer").len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_directory_that_cannot_be_created_is_an_error_not_a_panic() {
        // A regular file where the directory should be: `create_dir_all`
        // fails, and the caller has to be told rather than discovering an
        // empty log later.
        let dir = scratch("blocked");
        fs::create_dir_all(&dir).unwrap();
        let blocking = dir.join("probe");
        fs::write(&blocking, b"not a directory").unwrap();
        let err = create(&dir, "probe", 5).unwrap_err();
        assert!(
            matches!(err, LogError::Directory { .. }),
            "unexpected error: {err}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
