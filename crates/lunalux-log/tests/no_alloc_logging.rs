//! Proof, not assertion, for L-01's central claim: **a producer pays no
//! allocation to log**, whether the gate is closed or open.
//!
//! The method is `lunalux-net`'s `no_alloc_steady_state.rs`, narrowed to
//! the one thread the claim is about. A global allocator counts every
//! allocation made *by the thread that armed the measurement* — the
//! producer — and ignores the rest of the process, which is libtest and
//! the log writer thread. The writer allocates freely and is supposed to:
//! the whole design is that formatting, buffering and disk I/O happen over
//! there, on the far side of a bounded queue, on someone else's time.
//!
//! Attribution is by a thread-local flag rather than by thread name, so
//! there is no FFI here and nothing to get wrong on a second platform. A
//! thread that never arms the counter never counts.
//!
//! It lives in its own test binary because `#[global_allocator]` is
//! process-wide.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunalux_log::{LogOptions, Name, ReceiverWatch, Record, SenderWatch, ViewerCounters};
use lunalux_net::TxPacerSnapshot;
use lunalux_stream::{DrainSnapshot, SenderStatsSnapshot, SessionStatsSnapshot};

thread_local! {
    /// Whether this thread is the one being measured. `const`-initialised
    /// and `Copy`, so reading it from inside the allocator neither
    /// allocates nor registers a destructor — which it must not, on pain
    /// of infinite recursion.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    /// Allocations made by this thread while counting.
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

struct CountingAllocator;

// SAFETY: every method forwards to the system allocator with the same
// arguments and returns its result unchanged. The only addition is a
// thread-local `Cell` bump, which allocates nothing itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

fn note() {
    // `try_with`, not `with`: during thread teardown the local is gone,
    // and a panic inside the allocator would be a spectacular way to fail
    // a test about allocation.
    let counting = COUNTING.try_with(Cell::get).unwrap_or(false);
    if counting {
        let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Runs `body` with this thread's allocations counted, and returns how
/// many it made.
fn measure(body: impl FnOnce()) -> u64 {
    COUNT.with(|c| c.set(0));
    COUNTING.with(|c| c.set(true));
    body();
    COUNTING.with(|c| c.set(false));
    COUNT.with(Cell::get)
}

/// The gate is process-global, so a test that asserts it is closed cannot
/// run beside one that opens it.
static ONE_RUN_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serialised() -> MutexGuard<'static, ()> {
    ONE_RUN_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn scratch() -> PathBuf {
    std::env::temp_dir().join(format!("lunalux-log-noalloc-{}", std::process::id()))
}

fn receiver_tick(elapsed_ms: u64) -> Record {
    Record::ReceiverTick {
        name: Name::new("Camera 1"),
        elapsed_ms,
        stats: SessionStatsSnapshot::default(),
        drain: DrainSnapshot::default(),
    }
}

fn sender_tick(elapsed_ms: u64) -> Record {
    Record::SenderTick {
        name: Name::new("bars 1080p59.94"),
        elapsed_ms,
        stats: SenderStatsSnapshot::default(),
        pacer: TxPacerSnapshot::default(),
    }
}

fn viewer_tick(elapsed_ms: u64) -> Record {
    Record::ViewerTick {
        name: Name::new("SDI 1"),
        elapsed_ms,
        view: ViewerCounters {
            frames_shown: elapsed_ms / 16,
            signal: "live",
            width: Some(1920),
            height: Some(1080),
            display_fps: Some(59.94),
            ..ViewerCounters::default()
        },
    }
}

/// Every shape of tick, put on the queue the way a tool's stats tick does.
fn log_a_tick_of_each_kind(round: u64) {
    lunalux_log::log(receiver_tick(round));
    lunalux_log::log(sender_tick(round));
    lunalux_log::log(viewer_tick(round));
}

#[test]
fn logging_off_costs_a_gate_check_and_nothing_else() {
    let _guard = serialised();
    assert!(!lunalux_log::is_on());
    // The call-site pattern, exactly as a tool writes it: the record is
    // never built, so nothing it would have contained is either.
    let allocations = measure(|| {
        for round in 0..1_000 {
            if lunalux_log::is_on() {
                log_a_tick_of_each_kind(round);
            }
        }
    });
    assert_eq!(
        allocations, 0,
        "a closed gate allocated {allocations} times"
    );
}

/// TOOL-08: a `stages` record off is free too — the OBS plugin calls it
/// from OBS's own threads once a second whether or not anyone is logging,
/// and a C host's stage names are only copied behind an open gate.
#[test]
fn a_stages_record_with_the_log_off_allocates_nothing() {
    let _guard = serialised();
    assert!(!lunalux_log::is_on());
    let host_named = String::from("canvas");
    let allocations = measure(|| {
        for _ in 0..1_000 {
            lunalux_log::stages(
                "Program",
                Some(16.667),
                &[(host_named.as_str(), 0.5), ("queue", 0.02), ("slot", 15.0)],
            );
        }
    });
    assert_eq!(
        allocations, 0,
        "a closed gate allocated {allocations} times"
    );
}

#[test]
fn logging_on_costs_the_producer_no_allocation() {
    let _guard = serialised();
    let dir = scratch();
    let _ = std::fs::remove_dir_all(&dir);
    lunalux_log::start(LogOptions::new(&dir, "probe", "v0")).unwrap();

    // Warm-up. Everything lazy — the writer thread, the channel's buffer,
    // the file — happens once, here, before anything is counted. This is
    // the same warm-up the net crate's harness does and for the same
    // reason: a one-time initialisation is not a per-tick cost, and a test
    // that counted it would be measuring the wrong thing.
    for round in 0..64 {
        log_a_tick_of_each_kind(round);
    }
    lunalux_log::flush();

    // 1500 records is roughly eight minutes of a three-stream run's ticks,
    // delivered as fast as the loop can go. That deliberately overruns the
    // bounded queue, so the drop-and-count path is measured too — a drop
    // that allocated would be the worst possible place for one, since it
    // only happens when the machine is already struggling.
    let allocations = measure(|| {
        for round in 0..500 {
            log_a_tick_of_each_kind(round);
        }
    });
    assert_eq!(
        allocations, 0,
        "an open gate allocated {allocations} times on the producer thread"
    );

    lunalux_log::stop();
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-01's own version of the claim above.
///
/// A watch is asked on **every pass** of a tool's loop — 20 ms in Probe, a
/// render pass in the viewer, a frame in `pattern` — and the overwhelming
/// majority of those passes have nothing to report. That pass is the one
/// with a cost rule: emitting an event allocates and is supposed to, but a
/// watch that allocated while merely *looking* would put a per-pass cost
/// on threads that are running next to media.
#[test]
fn watching_a_clean_stream_costs_the_caller_no_allocation() {
    let _guard = serialised();
    let dir = scratch();
    let _ = std::fs::remove_dir_all(&dir);
    lunalux_log::start(LogOptions::new(&dir, "probe", "v0")).unwrap();

    let mut receiver = ReceiverWatch::new("Camera 1");
    let mut sender = SenderWatch::new("bars 1080p59.94");
    let mut stats = SessionStatsSnapshot::default();
    let mut send = SenderStatsSnapshot::default();
    let start = Instant::now();
    // The first observe of each takes its baseline; the counted loop is
    // every pass after that.
    receiver.observe(&stats, start);
    sender.observe(&send, start);

    // Forty seconds of a three-stream-class load at Probe's poll cadence,
    // with the sender crossing its late-wave window 160 times and never
    // being late — the path that decides "nothing to report" and returns.
    let allocations = measure(|| {
        for pass in 1..=2_000u64 {
            let now = start + Duration::from_millis(pass * 20);
            stats.packets_placed += 4_320;
            stats.rx.packets += 4_320;
            stats.frames_completed = pass / 3;
            send.tx.packets += 4_320;
            send.packets_queued += 4_320;
            send.frames_sent = pass / 3;
            receiver.observe(&stats, now);
            sender.observe(&send, now);
        }
    });
    assert_eq!(
        allocations, 0,
        "watching a clean stream allocated {allocations} times"
    );

    lunalux_log::stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_counter_would_notice_an_allocation_on_the_measured_thread() {
    // The standing proof that the two tests above can fail: without this,
    // an attribution bug that counted nothing would read as a pass.
    let allocations = measure(|| {
        let v: Vec<u64> = vec![1];
        std::hint::black_box(&v);
    });
    assert!(
        allocations > 0,
        "the counter saw nothing when it should have"
    );
}

#[test]
fn a_name_costs_nothing_to_build_or_copy() {
    // Names are the one piece of free text on a tick record, and the
    // reason they are inline rather than `String`.
    let allocations = measure(|| {
        for _ in 0..1_000 {
            let name = Name::new("a session name of quite reasonable length");
            std::hint::black_box(name);
        }
    });
    assert_eq!(
        allocations, 0,
        "building a Name allocated {allocations} times"
    );
}
