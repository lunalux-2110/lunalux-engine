//! S-01's promise, demonstrated on the file: **every kind of glitch lands
//! in the log as one timestamped event with the fields that let somebody
//! diagnose it afterwards**, and every tick says what changed since the
//! last one.
//!
//! The snapshots here are built by hand rather than produced by a real
//! session, deliberately: a watch's whole job is to turn *counters that
//! moved* into *events*, and the exact movement is the input. A session
//! that really lost packets is a slower, less exact way of arriving at the
//! same struct — `tools/lunalux-probe/tests/live_self_test.rs` does that
//! end to end over a real socket, with the compiled binary, which is the
//! other half of the proof.
//!
//! Time is passed in rather than read, so a two-second signal loss and a
//! four-window late wave take no wall clock at all and cannot flake.
//!
//! These tests share the process-wide gate and writer, so they take a
//! mutex rather than running side by side — the same arrangement
//! `run_log.rs` uses, and for the same reason: a process has one run in
//! it.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunalux_log::{LogOptions, Name, ReceiverWatch, Record, SenderWatch};
use lunalux_net::TxPacerSnapshot;
use lunalux_stream::{DrainSnapshot, SenderStatsSnapshot, SessionStatsSnapshot};
use st2110_core::reassemble::LossPosition;

static ONE_RUN_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serialised() -> MutexGuard<'static, ()> {
    ONE_RUN_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// A log open at a path of its own, and the lines it ends up holding.
///
/// `body` gets the moment the run started; everything it does with a watch
/// is relative to that, so a test can move two seconds in one statement.
fn logged(name: &str, body: impl FnOnce(Instant)) -> Vec<String> {
    let path = std::env::temp_dir().join(format!(
        "lunalux-log-glitch-{name}-{}-{:?}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&path);
    lunalux_log::start(LogOptions::new(std::env::temp_dir(), "probe", "v0").at(Some(path.clone())))
        .expect("the log opens");
    body(Instant::now());
    lunalux_log::stop();
    let lines = read(&path);
    let _ = std::fs::remove_file(&path);
    lines
}

fn read(path: &PathBuf) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect()
}

/// Every line that is an `event` of this kind, in order.
fn events<'a>(lines: &'a [String], kind: &str) -> Vec<&'a String> {
    let needle = format!("\"event\":\"{kind}\"");
    lines
        .iter()
        .filter(|line| line.contains("\"kind\":\"event\"") && line.contains(&needle))
        .collect()
}

/// The one event of this kind, or a failure naming what the file did hold.
fn only<'a>(lines: &'a [String], kind: &str) -> &'a String {
    let found = events(lines, kind);
    assert_eq!(
        found.len(),
        1,
        "expected exactly one {kind} event, got {}:\n{}",
        found.len(),
        lines.join("\n")
    );
    found[0]
}

/// A numeric field's value, without a JSON parser — these tests are the
/// last place that should depend on this crate's writer being right.
fn number(line: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":");
    let start = line
        .find(&needle)
        .unwrap_or_else(|| panic!("no {key} in {line}"))
        + needle.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    rest[..end]
        .parse::<f64>()
        .unwrap_or_else(|e| panic!("{key} is not a number in {line}: {e}")) as u64
}

/// The `delta` object of a tick, on its own — a tick carries the same
/// field names as totals and inside the delta, which is the point of it,
/// and a test reading the wrong one would pass for the wrong reason.
fn delta(line: &str) -> &str {
    const OPEN: &str = "\"delta\":{";
    let start = line
        .find(OPEN)
        .unwrap_or_else(|| panic!("no delta in {line}"))
        + OPEN.len();
    let rest = &line[start..];
    // The delta is flat by construction, so its first `}` closes it.
    &rest[..rest.find('}').expect("a closed delta object")]
}

fn text(line: &str, key: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let start = line
        .find(&needle)
        .unwrap_or_else(|| panic!("no {key} in {line}"))
        + needle.len();
    let rest = &line[start..];
    rest[..rest.find('"').expect("a closed string")].to_string()
}

/// A healthy session, as the counters a watch reads.
fn healthy() -> SessionStatsSnapshot {
    SessionStatsSnapshot {
        packets_placed: 500_000,
        frames_completed: 100,
        ..SessionStatsSnapshot::default()
    }
}

// ------------------------------------------------------------ the receiver

#[test]
fn a_damaged_frame_lands_with_the_loss_that_damaged_it() {
    let _guard = serialised();
    let lines = logged("damaged", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);

        // One frame, one gap: twelve packets missing from sequence 41312.
        stats.frames_completed = 100;
        stats.frames_damaged = 1;
        stats.packets_lost = 12;
        stats.loss_events = 1;
        stats.last_loss = Some(LossPosition {
            at_ext_seq: 41_312,
            missing: 12,
        });
        watch.observe(&stats, start + Duration::from_millis(20));
    });

    let event = only(&lines, "frame_damaged");
    assert_eq!(text(event, "subject"), "Camera 1", "{event}");
    assert_eq!(number(event, "frames"), 1, "{event}");
    // The sentence this brief exists to make possible, as fields: a loss
    // event of N packets, a gap of M sequence numbers, on stream X.
    assert_eq!(number(event, "packets_lost"), 12, "{event}");
    assert_eq!(number(event, "loss_events"), 1, "{event}");
    assert_eq!(number(event, "loss_packets"), 12, "{event}");
    assert_eq!(number(event, "at_ext_seq"), 41_312, "{event}");
    assert_eq!(number(event, "through_ext_seq"), 41_323, "{event}");
    // Timestamped to the millisecond, like every line in the file.
    let at = text(event, "at");
    assert!(at.ends_with('Z') && at.contains('.'), "{at}");
    assert_eq!(at.len(), "2026-09-13T14:32:07.250Z".len(), "{at}");
}

#[test]
fn a_glitching_stream_is_one_line_a_second_and_not_a_firehose() {
    let _guard = serialised();
    let lines = logged("firehose", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);

        // Three seconds of a link losing a packet every frame, watched at
        // the 20 ms cadence a tool's poll loop runs at: 150 passes, 150
        // damaged frames.
        for pass in 1..=150u64 {
            stats.frames_damaged = pass;
            stats.packets_lost = pass * 4;
            stats.loss_events = pass;
            stats.last_loss = Some(LossPosition {
                at_ext_seq: 1_000 + pass as u32 * 4,
                missing: 4,
            });
            watch.observe(&stats, start + Duration::from_millis(pass * 20));
        }
        watch.finish(start + Duration::from_millis(3_100));
    });

    let found = events(&lines, "frame_damaged");
    // One at the moment it started, one at the end of each second after
    // it, and the leftovers when the run ended — never one per frame.
    assert!(
        (2..=5).contains(&found.len()),
        "expected a handful of coalesced events, got {}:\n{}",
        found.len(),
        lines.join("\n")
    );
    // The first one is immediate and small: the moment it began is not
    // rounded away by the coalescing that follows it.
    assert_eq!(number(found[0], "frames"), 1, "{}", found[0]);
    // Nothing is lost to coalescing — every damaged frame is accounted
    // for across the events, because each carries its span's count.
    let counted: u64 = found.iter().map(|line| number(line, "frames")).sum();
    assert_eq!(
        counted,
        150,
        "damaged frames went missing:\n{}",
        lines.join("\n")
    );
}

#[test]
fn a_frame_the_consumer_never_saw_is_its_own_event() {
    let _guard = serialised();
    let lines = logged("missed", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);
        stats.frames_dropped_consumer = 3;
        stats.frames_dropped_no_buffer = 1;
        watch.observe(&stats, start + Duration::from_millis(20));
    });

    let event = only(&lines, "frames_missed");
    assert_eq!(number(event, "frames"), 4, "{event}");
    assert_eq!(number(event, "frames_dropped_consumer"), 3, "{event}");
    assert_eq!(number(event, "frames_dropped_no_buffer"), 1, "{event}");
}

#[test]
fn a_sequence_resync_is_its_own_event() {
    let _guard = serialised();
    let lines = logged("resync", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);
        stats.sequence_resyncs = 1;
        watch.observe(&stats, start + Duration::from_millis(20));
    });

    let event = only(&lines, "sequence_resync");
    assert_eq!(number(event, "resyncs"), 1, "{event}");
    assert_eq!(number(event, "sequence_resyncs"), 1, "{event}");
}

#[test]
fn a_stream_that_stops_arriving_and_comes_back_brackets_the_gap() {
    let _guard = serialised();
    let lines = logged("signal", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);

        // A second of nothing is a hiccup, not a loss.
        watch.observe(&stats, start + Duration::from_millis(1_000));
        // Past the threshold it is a loss.
        watch.observe(&stats, start + Duration::from_millis(2_500));
        // And then the sender comes back.
        stats.packets_placed += 4_320;
        watch.observe(&stats, start + Duration::from_millis(4_000));
    });

    let found = events(&lines, "stream_signal");
    assert_eq!(found.len(), 2, "{}", lines.join("\n"));
    assert_eq!(text(found[0], "state"), "lost", "{}", found[0]);
    assert_eq!(number(found[0], "quiet_ms"), 2_500, "{}", found[0]);
    assert_eq!(text(found[1], "state"), "returned", "{}", found[1]);
    assert_eq!(number(found[1], "quiet_ms"), 4_000, "{}", found[1]);
}

/// A stream arriving broken has not stopped arriving, and the file must
/// not say it has: what happened to the frames is the damage events, on
/// the same timeline, and the two together are the diagnosis.
#[test]
fn a_stream_whose_every_frame_is_damaged_has_not_stopped_arriving() {
    let _guard = serialised();
    let lines = logged("all-damaged", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        let mut stats = healthy();
        watch.observe(&stats, start);
        // Ten seconds of packets that keep arriving and keep damaging
        // frames: no frame completes in any of it.
        for pass in 1..=500u64 {
            stats.packets_placed += 4_000;
            stats.frames_damaged = pass / 3;
            stats.packets_lost = pass * 8;
            watch.observe(&stats, start + Duration::from_millis(pass * 20));
        }
    });
    assert!(
        events(&lines, "stream_signal").is_empty(),
        "arriving broken was reported as not arriving:\n{}",
        lines.join("\n")
    );
    assert!(!events(&lines, "frame_damaged").is_empty());
}

#[test]
fn a_stream_that_never_arrived_is_not_a_signal_that_was_lost() {
    let _guard = serialised();
    let lines = logged("never", |start| {
        let mut watch = ReceiverWatch::new("Camera 1");
        // Nothing has ever been received: this is a run that has not
        // started, which the viewer's card already calls `never_seen`.
        let stats = SessionStatsSnapshot::default();
        watch.observe(&stats, start);
        watch.observe(&stats, start + Duration::from_secs(30));
    });
    assert!(
        events(&lines, "stream_signal").is_empty(),
        "{}",
        lines.join("\n")
    );
}

#[test]
fn turning_logging_on_again_does_not_report_the_gap_as_one_giant_glitch() {
    let _guard = serialised();
    let mut watch = ReceiverWatch::new("Camera 1");
    let mut stats = healthy();

    let first = logged("rebase-a", |start| {
        watch.observe(&stats, start);
    });
    assert!(events(&first, "frame_damaged").is_empty());

    // Off. The counters go on climbing, because the stream did not stop
    // just because nobody was writing it down.
    stats.frames_damaged = 9_999;
    stats.packets_lost = 400_000;

    let second = logged("rebase-b", |start| {
        watch.observe(&stats, start);
        stats.frames_damaged += 1;
        stats.packets_lost += 7;
        stats.last_loss = Some(LossPosition {
            at_ext_seq: 900,
            missing: 7,
        });
        watch.observe(&stats, start + Duration::from_millis(20));
    });

    let event = only(&second, "frame_damaged");
    assert_eq!(number(event, "frames"), 1, "{event}");
    assert_eq!(number(event, "packets_lost"), 7, "{event}");
}

// -------------------------------------------------------------- the sender

/// One [`lunalux_log::LATE_WAVE_WINDOW`] of a sender's traffic.
fn window(stats: &mut SenderStatsSnapshot, packets: u64, late: u64) {
    stats.tx.packets += packets;
    stats.tx.packets_late += late;
}

#[test]
fn a_late_wave_is_an_event_with_a_peak_and_a_duration() {
    let _guard = serialised();
    let lines = logged("late-wave", |start| {
        let mut watch = SenderWatch::new("bars 1080p59.94");
        let mut stats = SenderStatsSnapshot::default();
        watch.observe(&stats, start);

        let at = |n: u64| start + Duration::from_millis(n * 250);
        // Clean.
        window(&mut stats, 10_000, 0);
        watch.observe(&stats, at(1));
        // Over the threshold — the wave begins.
        window(&mut stats, 10_000, 1_200);
        stats.tx.late_ns_max = 812_000;
        watch.observe(&stats, at(2));
        // Still over it, less badly.
        window(&mut stats, 10_000, 800);
        watch.observe(&stats, at(3));
        // Four clean windows end it.
        for n in 4..=7 {
            window(&mut stats, 10_000, 0);
            watch.observe(&stats, at(n));
        }
    });

    let began = only(&lines, "late_wave");
    assert_eq!(number(began, "late_pct"), 12, "{began}");
    assert_eq!(number(began, "packets_late"), 1_200, "{began}");
    assert_eq!(text(began, "subject"), "bars 1080p59.94", "{began}");

    let over = only(&lines, "late_wave_over");
    // Two windows above the threshold: 500 ms in, 750 ms out.
    assert_eq!(number(over, "duration_ms"), 250, "{over}");
    assert_eq!(number(over, "peak_pct"), 12, "{over}");
    assert_eq!(number(over, "packets_late"), 2_000, "{over}");
    assert_eq!(number(over, "packets"), 20_000, "{over}");
    assert_eq!(number(over, "late_ns_max"), 812_000, "{over}");
}

#[test]
fn a_drizzle_under_the_threshold_is_not_a_wave() {
    let _guard = serialised();
    let lines = logged("drizzle", |start| {
        let mut watch = SenderWatch::new("bars 1080p59.94");
        let mut stats = SenderStatsSnapshot::default();
        watch.observe(&stats, start);
        for n in 1..=20 {
            // 2%: real, worth a counter, not worth waking anybody.
            window(&mut stats, 10_000, 200);
            watch.observe(&stats, start + Duration::from_millis(n * 250));
        }
    });
    assert!(
        events(&lines, "late_wave").is_empty(),
        "{}",
        lines.join("\n")
    );
}

#[test]
fn a_run_that_ends_mid_wave_still_records_it() {
    let _guard = serialised();
    let lines = logged("unfinished", |start| {
        let mut watch = SenderWatch::new("bars 1080p59.94");
        let mut stats = SenderStatsSnapshot::default();
        watch.observe(&stats, start);
        for n in 1..=3 {
            window(&mut stats, 10_000, 3_000);
            watch.observe(&stats, start + Duration::from_millis(n * 250));
        }
        watch.finish(&stats, start + Duration::from_millis(800));
    });
    assert_eq!(events(&lines, "late_wave").len(), 1, "{}", lines.join("\n"));
    let over = only(&lines, "late_wave_over");
    assert_eq!(number(over, "peak_pct"), 30, "{over}");
    assert_eq!(number(over, "duration_ms"), 500, "{over}");
}

#[test]
fn packets_that_never_left_are_an_event_of_their_own() {
    let _guard = serialised();
    let lines = logged("send-drops", |start| {
        let mut watch = SenderWatch::new("bars 1080p59.94");
        let mut stats = SenderStatsSnapshot::default();
        watch.observe(&stats, start);
        // lab-brat's `en0` fault, as counters: the send call refusing.
        stats.tx.drops_send_error = 40;
        stats.slots_skipped = 2;
        watch.observe(&stats, start + Duration::from_millis(20));
    });

    let event = only(&lines, "sender_drops");
    assert_eq!(number(event, "packets"), 40, "{event}");
    assert_eq!(number(event, "slots_skipped"), 2, "{event}");
    assert_eq!(number(event, "drops_send_error"), 40, "{event}");
}

// --------------------------------------------------------------- the ticks

#[test]
fn a_tick_says_what_changed_since_the_last_one() {
    let _guard = serialised();
    let lines = logged("deltas", |_| {
        let mut stats = SessionStatsSnapshot {
            packets_placed: 4_320,
            frames_completed: 1,
            ..SessionStatsSnapshot::default()
        };
        lunalux_log::log(Record::ReceiverTick {
            name: Name::new("Camera 1"),
            elapsed_ms: 1_000,
            stats,
            drain: DrainSnapshot::default(),
        });
        // The interesting second: sixty frames, one of them damaged.
        stats.packets_placed += 259_200;
        stats.frames_completed += 59;
        stats.frames_damaged += 1;
        stats.packets_lost += 12;
        stats.loss_events += 1;
        lunalux_log::log(Record::ReceiverTick {
            name: Name::new("Camera 1"),
            elapsed_ms: 2_000,
            stats,
            drain: DrainSnapshot::default(),
        });
        lunalux_log::flush();
    });

    let ticks: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("\"kind\":\"receiver_tick\""))
        .collect();
    assert_eq!(ticks.len(), 2, "{}", lines.join("\n"));

    // A stream's first tick is measured from the run's own start, so the
    // first second is not a hole in the file.
    assert_eq!(number(delta(ticks[0]), "since_ms"), 1_000, "{}", ticks[0]);
    assert_eq!(
        number(delta(ticks[0]), "frames_completed"),
        1,
        "{}",
        ticks[0]
    );

    assert_eq!(number(delta(ticks[1]), "since_ms"), 1_000, "{}", ticks[1]);
    assert_eq!(
        number(delta(ticks[1]), "packets_placed"),
        259_200,
        "{}",
        ticks[1]
    );
    assert_eq!(number(delta(ticks[1]), "frames_damaged"), 1, "{}", ticks[1]);
    assert_eq!(number(delta(ticks[1]), "packets_lost"), 12, "{}", ticks[1]);
    // The totals are still there, and still say 60: the delta is a finding
    // aid, not a replacement.
    assert!(
        ticks[1].contains("\"frames_completed\":60,"),
        "{}",
        ticks[1]
    );
}

#[test]
fn two_streams_do_not_borrow_each_others_deltas() {
    let _guard = serialised();
    let lines = logged("two-streams", |_| {
        for (index, name) in ["Camera 1", "Camera 2"].iter().enumerate() {
            for second in 1..=2u64 {
                lunalux_log::log(Record::ReceiverTick {
                    name: Name::new(name),
                    elapsed_ms: second * 1_000,
                    stats: SessionStatsSnapshot {
                        // One stream is doing ten times the other's work.
                        packets_placed: second * 1_000 * (index as u64 + 1) * 10,
                        ..SessionStatsSnapshot::default()
                    },
                    drain: DrainSnapshot::default(),
                });
            }
        }
        lunalux_log::log(Record::SenderTick {
            name: Name::new("bars"),
            elapsed_ms: 1_000,
            stats: SenderStatsSnapshot::default(),
            pacer: TxPacerSnapshot::default(),
        });
        lunalux_log::flush();
    });

    let second_tick_of = |name: &str| -> String {
        lines
            .iter()
            .filter(|l| l.contains("\"kind\":\"receiver_tick\"") && l.contains(name))
            .nth(1)
            .unwrap_or_else(|| panic!("two ticks for {name} in\n{}", lines.join("\n")))
            .clone()
    };
    assert_eq!(
        number(delta(&second_tick_of("Camera 1")), "packets_placed"),
        10_000
    );
    assert_eq!(
        number(delta(&second_tick_of("Camera 2")), "packets_placed"),
        20_000
    );
    // And a sender tick has one too, of its own shape.
    let sender = lines
        .iter()
        .find(|l| l.contains("\"kind\":\"sender_tick\""))
        .expect("a sender tick");
    assert!(sender.contains("\"delta\":"), "{sender}");
    assert!(sender.contains("\"tx_packets_late\":"), "{sender}");
}
