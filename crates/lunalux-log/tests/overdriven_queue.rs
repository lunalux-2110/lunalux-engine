//! L-01's acceptance criterion for a log that could not keep up:
//!
//! > *A deliberately over-driven queue produces a file that **says** it
//! > dropped log entries.*
//!
//! The failure mode this rules out is the quiet one. A bounded queue that
//! discards silently turns a struggling machine into a clean-looking
//! record, which is precisely the sort of lie this project treats as its
//! cardinal sin — and worse here than elsewhere, because the file exists
//! to be believed on a machine that cannot check.
//!
//! It gets a test binary to itself because the drop counter is
//! process-global and cumulative: sharing a binary with tests that log
//! normally would make the totals meaningless.

use std::path::PathBuf;
use std::time::Instant;

use lunalux_log::{LogOptions, Name, Record};
use lunalux_stream::{DrainSnapshot, SessionStatsSnapshot};

/// Records to force through as fast as a single thread can. Far more than
/// the queue holds, and far more than any real run produces — the point is
/// to guarantee the writer falls behind, not to imitate anything.
const BURST: u64 = 200_000;

fn scratch() -> PathBuf {
    std::env::temp_dir().join(format!("lunalux-log-overdrive-{}", std::process::id()))
}

fn a_tick(elapsed_ms: u64) -> Record {
    Record::ReceiverTick {
        name: Name::new("Camera 1"),
        elapsed_ms,
        stats: SessionStatsSnapshot::default(),
        drain: DrainSnapshot::default(),
    }
}

#[test]
fn an_overdriven_queue_says_so_in_the_file_and_never_blocks_the_producer() {
    let dir = scratch();
    let _ = std::fs::remove_dir_all(&dir);
    let path = lunalux_log::start(LogOptions::new(&dir, "probe", "v0")).unwrap();

    let started = Instant::now();
    for tick in 0..BURST {
        lunalux_log::log(a_tick(tick));
    }
    let burst_took = started.elapsed();

    lunalux_log::stop();

    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();

    let dropped = lunalux_log::dropped();
    assert!(
        dropped > 0,
        "{BURST} records in {burst_took:?} did not overrun a {}-deep queue; \
         the test can no longer demonstrate what it is for",
        lunalux_log::QUEUE_CAPACITY
    );

    // The file says it is gappy, in as many words.
    let announcements: Vec<&&str> = lines
        .iter()
        .filter(|l| l.contains("\"kind\":\"log_dropped\""))
        .collect();
    assert!(
        !announcements.is_empty(),
        "{dropped} records were discarded and the file never mentions it"
    );
    assert!(
        announcements[0].contains("\"dropped\":"),
        "the announcement does not say how many: {}",
        announcements[0]
    );

    // Nothing vanished unaccounted for: every record either reached the
    // file or is inside the drop total the file reports.
    let written = lines
        .iter()
        .filter(|l| l.contains("\"kind\":\"receiver_tick\""))
        .count() as u64;
    assert_eq!(
        written + dropped,
        BURST,
        "{written} written + {dropped} dropped is not the {BURST} logged"
    );

    // And the closing line carries the run's final total, so a reader who
    // only looks at the end of the file still learns the file is partial.
    let closed = lines.last().unwrap();
    assert!(closed.contains("\"kind\":\"closed\""), "{closed}");
    assert!(
        closed.contains(&format!("\"dropped_total\":{dropped}")),
        "the closing line does not carry the total: {closed}"
    );

    // The producer was never made to wait. This is a generous bound
    // rather than a benchmark — the assertion that matters is that a full
    // queue drops instead of blocking, and a blocking queue against a
    // writer doing disk I/O would be orders of magnitude over this.
    assert!(
        burst_took.as_secs() < 20,
        "logging {BURST} records took {burst_took:?}, which suggests the \
         producer waited on the writer"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
