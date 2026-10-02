//! What L-01 promises an operator, demonstrated end to end: a run's worth
//! of logs is one file, it opens with everything needed to read it cold,
//! and the next run gets its own file without disturbing this one.
//!
//! These tests share process-global state — the gate, the writer thread,
//! the open file — so they take a mutex rather than running side by side.
//! That is not a limitation of the design: a process has one run in it.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use lunalux_log::{LogOptions, Name, Record, ViewerCounters};
use lunalux_stream::{DrainSnapshot, SessionStatsSnapshot};

static ONE_RUN_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serialised() -> MutexGuard<'static, ()> {
    ONE_RUN_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-log-it-{name}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Every line of the file, as text. The file is JSON Lines, so this is
/// also the check that it *is* JSON Lines: no record spans two lines.
fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
        .lines()
        .map(|l| l.to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// The value of a top-level string field, without a JSON parser — these
/// tests are the last place that should depend on this crate's own writer
/// being right about anything.
fn field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn kind(line: &str) -> String {
    field(line, "kind").unwrap_or_default()
}

fn a_receiver_tick(elapsed_ms: u64, packets: u64) -> Record {
    let stats = SessionStatsSnapshot {
        packets_placed: packets,
        frames_completed: packets / 4320,
        ..SessionStatsSnapshot::default()
    };
    Record::ReceiverTick {
        name: Name::new("Camera 1"),
        elapsed_ms,
        stats,
        drain: DrainSnapshot::default(),
    }
}

#[test]
fn a_run_is_one_file_another_machine_can_read_cold() {
    let _guard = serialised();
    let dir = scratch("cold-read");

    let path = lunalux_log::start(
        LogOptions::new(&dir, "probe", "v0.2.4-test")
            .setting("interface", "en5")
            .setting("group", "239.10.10.10:20000"),
    )
    .unwrap();

    assert!(lunalux_log::is_on(), "start did not open the gate");

    for tick in 1..=3 {
        lunalux_log::log(a_receiver_tick(tick * 1000, tick * 4320));
    }
    lunalux_log::event("session_join")
        .about("Camera 1")
        .message("joined 239.10.10.10:20000 on en5")
        .field("session", 1u64)
        .emit();
    lunalux_log::log(Record::ViewerTick {
        name: Name::new("SDI 1"),
        elapsed_ms: 4000,
        view: ViewerCounters {
            frames_shown: 240,
            signal: "live",
            width: Some(1920),
            height: Some(1080),
            display_fps: Some(59.94),
            ..ViewerCounters::default()
        },
    });
    lunalux_log::stop();
    assert!(!lunalux_log::is_on(), "stop did not close the gate");

    let lines = lines(&path);

    // Header first — the whole self-contained claim rests on this.
    assert_eq!(kind(&lines[0]), "header", "first line is {}", lines[0]);
    let header = &lines[0];
    assert_eq!(field(header, "tool").as_deref(), Some("probe"));
    assert_eq!(field(header, "build").as_deref(), Some("v0.2.4-test"));
    assert!(header.contains("\"interface\":\"en5\""), "{header}");
    assert!(
        header.contains("\"group\":\"239.10.10.10:20000\""),
        "{header}"
    );
    // The machine block, so a reader knows whose numbers these are.
    assert!(header.contains("\"machine\":{"), "{header}");
    assert!(header.contains("\"arch\":"), "{header}");
    // And the interfaces as they stood — the thing R-28 had to
    // reconstruct after the fact.
    assert!(header.contains("\"interfaces\":{"), "{header}");

    // Ticks and transitions after it, in the order they happened.
    let kinds: Vec<String> = lines[1..].iter().map(|l| kind(l)).collect();
    assert_eq!(
        kinds,
        vec![
            "receiver_tick",
            "receiver_tick",
            "receiver_tick",
            "event",
            "viewer_tick",
            "closed",
        ],
        "unexpected shape:\n{}",
        lines.join("\n")
    );

    // Timestamps throughout: every line, header and footer included.
    for line in &lines {
        let at = field(line, "at").unwrap_or_else(|| panic!("no timestamp on {line}"));
        assert!(at.ends_with('Z'), "{at} is not a UTC instant");
        assert!(at.len() >= 20, "{at} is too short to be an instant");
        assert!(
            line.contains("\"uptime_ms\":"),
            "no run-relative time on {line}"
        );
    }

    // The counters went in as fields, not as a rendered line.
    let tick = &lines[3];
    assert!(tick.contains("\"packets_placed\":12960"), "{tick}");
    assert!(tick.contains("\"rx\":{\"packets\":0"), "{tick}");
    assert!(tick.contains("\"name\":\"Camera 1\""), "{tick}");

    // The event kept its wording, which for V-03's link note *is* the
    // content, and its structured field alongside.
    let event = &lines[4];
    assert_eq!(field(event, "event").as_deref(), Some("session_join"));
    assert_eq!(field(event, "subject").as_deref(), Some("Camera 1"));
    assert!(event.contains("\"session\":1"), "{event}");

    let viewer = &lines[5];
    assert!(viewer.contains("\"signal\":\"live\""), "{viewer}");
    assert!(viewer.contains("\"display_fps\":59.94"), "{viewer}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn restarting_starts_a_new_file_and_leaves_the_old_one_intact() {
    let _guard = serialised();
    let dir = scratch("restart");

    let first = lunalux_log::start(LogOptions::new(&dir, "viewer", "v0")).unwrap();
    lunalux_log::log(a_receiver_tick(1000, 4320));
    lunalux_log::stop();
    let first_lines = lines(&first);

    let second = lunalux_log::start(LogOptions::new(&dir, "viewer", "v0")).unwrap();
    lunalux_log::log(a_receiver_tick(1000, 8640));
    lunalux_log::stop();

    assert_ne!(first, second, "the second run reused the first run's file");
    assert!(first.exists(), "the first run's file was taken away");
    assert_eq!(
        lines(&first),
        first_lines,
        "the first run's file was appended to"
    );
    assert!(lines(&second)[1].contains("\"packets_placed\":8640"));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn no_more_than_the_keep_count_survive() {
    let _guard = serialised();
    let dir = scratch("keep");

    for run in 0..7u64 {
        lunalux_log::start(LogOptions::new(&dir, "pattern", "v0").setting("run", run.to_string()))
            .unwrap();
        lunalux_log::log(a_receiver_tick(run, run));
        lunalux_log::stop();
    }

    let kept: Vec<_> = std::fs::read_dir(dir.join("pattern"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(
        kept.len(),
        lunalux_log::DEFAULT_KEEP,
        "kept {:?}",
        kept.iter().map(|e| e.file_name()).collect::<Vec<_>>()
    );
    // And every survivor is a complete file, not a truncated one.
    for entry in &kept {
        let lines = lines(&entry.path());
        assert_eq!(kind(&lines[0]), "header");
        assert_eq!(kind(lines.last().unwrap()), "closed");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_exact_path_is_honoured_and_not_rotated() {
    let _guard = serialised();
    let dir = scratch("exact");
    let asked_for = dir.join("nested").join("my-run.jsonl");

    let path = lunalux_log::start(LogOptions::new(&dir, "probe", "v0").at(Some(asked_for.clone())))
        .unwrap();
    assert_eq!(path, asked_for);
    assert_eq!(lunalux_log::current_path().as_ref(), Some(&asked_for));
    lunalux_log::log(a_receiver_tick(1000, 4320));
    lunalux_log::stop();
    assert_eq!(lunalux_log::current_path(), None);

    assert_eq!(kind(&lines(&asked_for)[0]), "header");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn with_the_gate_closed_nothing_is_written_anywhere() {
    let _guard = serialised();
    let dir = scratch("off");
    let path = lunalux_log::start(LogOptions::new(&dir, "probe", "v0")).unwrap();
    lunalux_log::stop();
    let after_stop = lines(&path);

    // Records logged with no run open go nowhere and cost nothing.
    for tick in 0..100 {
        lunalux_log::log(a_receiver_tick(tick, tick));
    }
    lunalux_log::event("stderr").message("not written").emit();
    lunalux_log::flush();

    assert_eq!(
        lines(&path),
        after_stop,
        "records leaked past a closed gate"
    );
    assert_eq!(lunalux_log::dropped(), 0, "a closed gate counted a drop");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_unwritable_location_is_an_error_the_caller_can_show_a_person() {
    let _guard = serialised();
    let dir = scratch("unwritable");
    std::fs::create_dir_all(&dir).unwrap();
    // A regular file where the tool's subfolder needs to be.
    std::fs::write(dir.join("probe"), b"in the way").unwrap();

    let err = lunalux_log::start(LogOptions::new(&dir, "probe", "v0")).unwrap_err();
    let sentence = err.to_string();
    assert!(sentence.contains("probe"), "{sentence}");
    assert!(!lunalux_log::is_on(), "a failed start left the gate open");

    std::fs::remove_dir_all(&dir).unwrap();
}

/// TOOL-05: the one shape every producer writes for "where the frames
/// went", read back exactly as Bench's Timing page reads it — stages in
/// pipeline order, each a field of its own in milliseconds, with the frame
/// period beside them. A stage with nothing to say is not written at all.
#[test]
fn a_stages_record_names_its_stages_in_order_in_milliseconds() {
    let _guard = serialised();
    let dir = scratch("stages");
    let path = lunalux_log::start(LogOptions::new(&dir, "multiview", "v0.3.1-test")).unwrap();

    lunalux_log::stages(
        "SDI 1",
        Some(16.667),
        &[("receive", 16.41), ("upload", 0.62), ("dispatch", 0.07)],
    );
    // Nothing went through any stage this window: no record.
    lunalux_log::stages("SDI 2", Some(16.667), &[]);
    lunalux_log::stop();

    let lines = lines(&path);
    let stages: Vec<&String> = lines
        .iter()
        .filter(|l| field(l, "event").as_deref() == Some(lunalux_log::STAGES))
        .collect();
    assert_eq!(stages.len(), 1, "{lines:#?}");
    let line = stages[0];
    assert_eq!(field(line, "subject").as_deref(), Some("SDI 1"));
    assert_eq!(field(line, "unit").as_deref(), Some("ms"));
    assert_eq!(
        field(line, "order").as_deref(),
        Some("receive,upload,dispatch")
    );
    for expected in [
        "\"frame_ms\":16.667",
        "\"receive\":16.41",
        "\"upload\":0.62",
        "\"dispatch\":0.07",
    ] {
        assert!(line.contains(expected), "{expected} missing from {line}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Off means free here too: with the gate closed nothing is built.
#[test]
fn a_stages_record_with_the_log_off_writes_nothing() {
    let _guard = serialised();
    assert!(!lunalux_log::is_on());
    lunalux_log::stages("SDI 1", None, &[("receive", 1.0)]);
    assert!(!lunalux_log::is_on());
}

/// TOOL-08: a C host names its stages at run time, so the names are not
/// `'static` — they are copied into the record. A name that would write
/// over one of the record's own fields, or is not a plain lowercase
/// identifier, is left out of both `order` and the fields.
#[test]
fn a_stages_record_takes_a_hosts_own_names_and_refuses_ones_that_collide() {
    let _guard = serialised();
    let dir = scratch("stages-host");
    let path =
        lunalux_log::start(LogOptions::new(&dir, String::from("obs"), "v0.3.1-test")).unwrap();

    let names: Vec<String> = ["canvas", "order", "output", "Bad Name", "slot", "encode"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let stages: Vec<(&str, f64)> = names
        .iter()
        .zip([0.5, 77.25, 27.1, 77.25, 15.4, 4.2])
        .map(|(n, ms)| (n.as_str(), ms))
        .collect();
    lunalux_log::stages("LunaLux Output", Some(16.667), &stages);
    lunalux_log::stop();

    assert!(path.starts_with(dir.join("obs")), "{}", path.display());
    let lines = lines(&path);
    assert_eq!(field(&lines[0], "tool").as_deref(), Some("obs"));
    let line = lines
        .iter()
        .find(|l| field(l, "event").as_deref() == Some(lunalux_log::STAGES))
        .expect("a stages record");
    assert_eq!(
        field(line, "order").as_deref(),
        Some("canvas,output,slot,encode")
    );
    assert!(line.contains("\"output\":27.1"), "{line}");
    assert!(
        !line.contains("77.25"),
        "a refused stage was written: {line}"
    );
    assert_eq!(line.matches("\"order\"").count(), 1, "{line}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stage_name_is_a_lowercase_identifier_that_is_not_a_record_field() {
    for good in ["receive", "decode_wait", "slot", "pass2"] {
        assert!(lunalux_log::is_stage_name(good), "{good}");
    }
    for bad in [
        "",
        "Receive",
        "2pass",
        "_x",
        "has space",
        "frame_ms",
        "order",
        "subject",
        "kind",
        "uptime_ms",
        "a_very_long_stage_name_over_thirty_two",
    ] {
        assert!(!lunalux_log::is_stage_name(bad), "{bad:?}");
    }
}
