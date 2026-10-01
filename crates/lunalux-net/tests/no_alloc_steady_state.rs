//! Proof, not assertion, for the hot-path rule "no per-packet heap
//! allocation in steady state" (conventions.md).
//!
//! This test binary installs a global allocator that counts allocations,
//! attributes each one to the thread that made it, and holds **the
//! threads the rule is about** to a delta of exactly zero: the RX/TX
//! worker thread, which has no allocator of its own, and the thread
//! running the measurement, which is the consumer. After a warm-up that
//! lets every lazy initialisation happen, the counter is armed, several
//! hundred datagrams are pushed through the full path (socket → pool →
//! queue → consumer → buffer recycled), and the counter is read. The
//! delta must be zero.
//!
//! ## Why the counter is attributed by thread (R-11)
//!
//! It used to count the whole process, which is a different claim than
//! the one being made and a strictly weaker test: this binary has other
//! threads in it, and they are libtest's. A sibling test finishing while
//! a measurement is in flight allocates — five times on the test's own
//! thread as it prints and unwinds, five more on libtest's `main` thread
//! as it records the completion — and those ten allocations were charged
//! to the receive path.
//!
//! That is exactly what CI hit. On a host with capture permission the BPF
//! test below holds [`MEASUREMENT`] for a whole measurement and finishes
//! long before the next one starts counting. On a GitHub runner it has no
//! BPF device, returns in microseconds, prints its SKIP line and finishes
//! — right as the socket measurement is running. Hence "5 allocations on
//! SocketBatch" on CI and never locally, with nothing wrong on the
//! receive path at all.
//!
//! So: an allocation is **counted** when it is made by the thread that
//! armed the measurement, or by a thread this crate spawned — every one
//! of those is named `lunalux-<role>` (`lunalux-rx` in `rx.rs`,
//! `lunalux-tx` in `tx.rs`). Everything else in this process is the test
//! harness. Those allocations are still counted, separately, and printed
//! with every result so nothing is hidden — they are simply not evidence
//! about the hot path.
//!
//! This narrows *what is measured*, never the assertion: the threads
//! under test are still held to zero, not to a tolerance.
//! [`the_counter_watches_worker_threads_and_not_the_harness`] is the
//! standing proof that the attribution covers a worker thread, so a
//! genuine per-packet allocation cannot slip through it.
//!
//! It lives in its own test binary because `#[global_allocator]` is
//! process-wide; the other tests should not pay for the counting.
//!
//! Both receive backends are held to it. The BPF path (M2-09) does more
//! work per packet than the socket path — it walks a chunk, unwraps
//! Ethernet/IPv4/UDP, demuxes and copies — and every piece of that had to
//! be written to touch nothing but preallocated scratch. A test is the
//! only way to know it stayed that way.
//!
//! The transmit path (M4-01) is held to the same rule from the other
//! direction: acquiring a buffer, filling it, queueing it, pacing to a
//! burst boundary and sending it must not allocate either. See
//! [`steady_state_transmit_allocates_nothing`].
//!
//! ## Every measurement is made twice, with the run log off and on (L-01)
//!
//! L-01 added an opt-in run log, and its central claim is that a tool
//! logging a run costs the media path nothing it did not already cost.
//! That claim is about *these* threads, so it is checked here rather than
//! asserted in a doc comment: each measurement below runs once with
//! logging off and once with a real log open and a tick record put on its
//! queue from inside the measured window — the same `Record` a tool
//! writes once a second, from the same thread the rule covers.
//!
//! Both runs are held to zero. If a future change to `lunalux-log` made a
//! producer allocate — a `String` on a record, a boxed queue element, a
//! lock that heap-allocates on contention — it would show up here as a
//! failure on the media path, which is exactly where it would hurt and
//! exactly where it would otherwise be invisible.
//!
//! The log writer's *own* thread allocates freely and is supposed to —
//! that is what it is for. It is named `lunalux-log`, which does carry
//! this project's worker prefix, so it is excluded from the measured side
//! by exact name; [`LOG_WRITER_THREAD`] explains why that is a correction
//! to a proxy rather than an exemption, and
//! [`the_counter_watches_worker_threads_and_not_the_harness`] holds the
//! exclusion to that one name.
//!
//! Writing this test is how the misattribution was found: with the writer
//! counted, all three measurements failed the moment logging was switched
//! on, reporting allocations "on the RX path" that were the log writer
//! formatting JSON on a thread of its own.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_fanout, spawn_rx_flows, spawn_rx_with, spawn_tx, BufferPool, FlowId,
    FlowJoin, InterfaceSelector, NetError, ReceivePath, ReceivePathPreference, RxConfig, RxSocket,
    RxSocketConfig, TxConfig, TxPacket, TxSocket, TxSocketConfig,
};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};

/// Whether a measurement is in flight. Nothing is counted otherwise, so
/// the counting costs one relaxed load per allocation for the rest of the
/// binary's life.
static ARMED: AtomicBool = AtomicBool::new(false);

/// The thread that armed it, as a `pthread_t`. Its allocations are the
/// consumer's, which the rule covers.
static MEASURING: AtomicUsize = AtomicUsize::new(0);

/// Allocations by the threads the hot-path rule is about. The number the
/// assertions are made on.
static ON_PATH: AtomicU64 = AtomicU64::new(0);

/// Allocations by every other thread in this process while armed — all of
/// them libtest's. Reported, never asserted on; see the module docs.
static OFF_PATH: AtomicU64 = AtomicU64::new(0);

/// On-path allocations made by a **worker thread this crate spawned**,
/// as opposed to by the thread that armed the measurement.
///
/// The two are both "on path" for the packet-per-packet tests, where the
/// consumer is as much the subject as the RX thread. MV-03's live join is
/// the first measurement where they differ: a join is control-plane work
/// the brief explicitly allows to allocate, and it is issued by whoever
/// is reconciling desired state — never by the RX thread. Counting them
/// apart lets that test assert the thing it means (the RX thread
/// allocated nothing) instead of a stronger thing that is not the rule.
static ON_WORKER: AtomicU64 = AtomicU64::new(0);

/// Packets completed so far in the measured window, stamped on each
/// [`ON_PATH`] allocation so a failure says *where* in the run they
/// happened. Five allocations at packets 0..5 is a warm-up that was not
/// long enough; five spread across 500 is a per-packet regression. That
/// distinction is the whole diagnosis, so the test makes it itself.
static PROGRESS: AtomicU64 = AtomicU64::new(0);

/// How many of those positions are kept. Fixed-size and static: the
/// bookkeeping inside the allocator must not allocate.
const WITNESSES: usize = 8;
static WITNESS_AT: [AtomicU64; WITNESSES] = [const { AtomicU64::new(0) }; WITNESSES];
/// What each witness asked for, in bytes. A size names the buffer: a
/// failure that says "1500 bytes" has already said "the discard buffer".
static WITNESS_SIZE: [AtomicUsize; WITNESSES] = [const { AtomicUsize::new(0) }; WITNESSES];
/// Which thread made each witness, by kernel thread id where there is one
/// (TEST-06). Every RX reader is named `lunalux-rx`, so a name cannot
/// tell the reader carrying a flow from one parked for a join; the id can,
/// against the ids [`thread_ids`] lists in the failure.
static WITNESS_THREAD: [AtomicU64; WITNESSES] = [const { AtomicU64::new(0) }; WITNESSES];
static WITNESS_COUNT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Cached answer to "is this thread one of the crate's workers",
    /// which cannot change for the life of a thread. `const`-initialised
    /// and `Copy`, so touching it from inside the allocator neither
    /// allocates nor registers a destructor.
    static IS_WORKER: Cell<Worker> = const { Cell::new(Worker::Unknown) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Worker {
    Unknown,
    Yes,
    No,
}

/// This thread's `pthread_t`, as a plain integer. Cheap and, unlike
/// [`std::thread::current`], guaranteed not to allocate — which matters
/// when it is called from inside the global allocator.
fn this_thread() -> usize {
    // SAFETY: `pthread_self` takes no arguments, cannot fail, and returns
    // an opaque handle to the calling thread.
    unsafe { libc::pthread_self() as usize }
}

/// Whether this thread is one the crate spawned.
///
/// Every thread `lunalux-net` creates is named `lunalux-<role>` —
/// `lunalux-rx` (`rx.rs`) and `lunalux-tx` (`tx.rs`) — and the hot path
/// runs on those and nowhere else. libtest's threads are `main` and one
/// named after each running test, so the prefix separates the two sets
/// exactly. `pthread_getname_np` is used rather than
/// `std::thread::current().name()` because it writes into a stack buffer
/// and cannot allocate.
fn thread_is_a_crate_worker() -> bool {
    let mut name = [0 as libc::c_char; 64];
    if !read_thread_name(&mut name) {
        // No name to go on. Count it: an unattributable allocation is a
        // reason to fail loudly, not to look away. On a platform with no
        // way to ask, this is every thread, which is exactly the
        // process-wide counter this test started life with.
        return true;
    }
    let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    if len == 0 {
        // A host where naming did not take is no more attributable than
        // one with no way to ask, and falls back the same conservative
        // way: count it.
        return true;
    }
    // SAFETY: `read_thread_name` succeeded, so `name[..len]` is
    // initialised, and `libc::c_char` and `u8` have the same layout.
    //
    // `.cast()` rather than `as *const u8`: `libc::c_char` is `i8` on
    // x86_64 and on Darwin but **`u8` on aarch64 Linux**, where the `as`
    // cast is a no-op and `clippy::unnecessary_cast` fails the build.
    // `.cast()` says the same thing on every arch and is never redundant.
    let bytes = unsafe { std::slice::from_raw_parts(name.as_ptr().cast::<u8>(), len) };
    bytes.starts_with(WORKER_THREAD_PREFIX) && bytes != LOG_WRITER_THREAD
}

/// Write the calling thread's name into `buf` as a NUL-terminated string,
/// reporting whether it could be read. Never allocates — it is called
/// from inside the global allocator, where [`std::thread::current`] is not
/// safe to reach for.
///
/// Linux has no `pthread_getname_np` in the `libc` crate, and its names
/// are the 16-byte `comm` field either way, which is what `PR_GET_NAME`
/// returns; `buf` must therefore be at least 16 bytes. That truncation
/// does not matter here: the prefix being matched is eight characters and
/// the longest worker name is ten.
#[cfg(target_os = "macos")]
fn read_thread_name(buf: &mut [libc::c_char; 64]) -> bool {
    // SAFETY: `buf` is a live buffer of exactly the length passed, and
    // `pthread_getname_np` writes a NUL-terminated string no longer than
    // that into it.
    unsafe { libc::pthread_getname_np(libc::pthread_self(), buf.as_mut_ptr(), buf.len()) == 0 }
}

#[cfg(target_os = "linux")]
fn read_thread_name(buf: &mut [libc::c_char; 64]) -> bool {
    // SAFETY: `PR_GET_NAME` writes at most 16 bytes, NUL included, into
    // the buffer the second argument points at; `buf` is four times that.
    unsafe { libc::prctl(libc::PR_GET_NAME, buf.as_mut_ptr()) == 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn read_thread_name(_buf: &mut [libc::c_char; 64]) -> bool {
    false
}

/// How this crate names every thread it spawns. Hard-coded here because
/// the names are not public API; the standing check that the two still
/// agree is
/// [`the_counter_watches_worker_threads_and_not_the_harness`].
const WORKER_THREAD_PREFIX: &[u8] = b"lunalux-";

/// The one thread that carries the project's worker prefix and is **not**
/// a media thread: `lunalux-log`'s writer (L-01).
///
/// This is not an exemption for the hot path, and it is worth being
/// precise about why, because "the test stopped counting a thread" is
/// exactly the shape a false pass takes.
///
/// The claim these measurements make is about the threads that touch
/// packets. The log writer touches none: it exists so that formatting,
/// buffering and disk I/O happen on the far side of a bounded queue,
/// where allocating is not merely allowed but the point — L-01 puts the
/// writer on its own thread for that reason. What it is *not* is
/// `lunalux-net`'s, and the prefix above is a proxy for "a thread this
/// crate spawned" that this one name happens to satisfy without being
/// one.
///
/// The exclusion is by exact name, never by prefix, so it can only ever
/// cover this single thread: a future `lunalux-log-something` would be
/// counted, and so would every media thread.
/// [`the_counter_watches_worker_threads_and_not_the_harness`] holds that
/// to be true.
const LOG_WRITER_THREAD: &[u8] = b"lunalux-log";

/// The calling thread's kernel id on Linux, where `/proc` can name it back;
/// its `pthread_t` elsewhere. Allocation-free either way.
fn kernel_thread_id() -> u64 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `gettid` takes no arguments and cannot fail.
        (unsafe { libc::gettid() }) as u64
    }
    #[cfg(not(target_os = "linux"))]
    {
        this_thread() as u64
    }
}

/// Every thread in this process as `id name`, read from `/proc` — what a
/// witness's thread id is matched against. Called after disarming, so it
/// may allocate. Empty off Linux.
fn thread_ids() -> Vec<String> {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return Vec::new();
    };
    let mut ids: Vec<(u64, String)> = tasks
        .flatten()
        .filter_map(|task| {
            let id = task.file_name().to_str()?.parse().ok()?;
            let name = std::fs::read_to_string(task.path().join("comm")).ok()?;
            Some((id, name.trim().to_string()))
        })
        .collect();
    ids.sort();
    ids.into_iter()
        .map(|(id, name)| format!("{id} {name}"))
        .collect()
}

/// Charge one allocation of `size` bytes to whichever side of the line
/// made it.
fn note_allocation(size: usize) {
    if !ARMED.load(Ordering::Relaxed) {
        return;
    }
    let on_path = MEASURING.load(Ordering::Relaxed) == this_thread() || {
        IS_WORKER.with(|cached| match cached.get() {
            Worker::Yes => true,
            Worker::No => false,
            Worker::Unknown => {
                let answer = thread_is_a_crate_worker();
                cached.set(if answer { Worker::Yes } else { Worker::No });
                answer
            }
        })
    };
    if !on_path {
        OFF_PATH.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Asked again rather than reusing `on_path`: that is true for the
    // measuring thread too, and the split is the whole point here.
    if IS_WORKER.with(|cached| matches!(cached.get(), Worker::Yes)) {
        ON_WORKER.fetch_add(1, Ordering::Relaxed);
    }
    ON_PATH.fetch_add(1, Ordering::Relaxed);
    let slot = WITNESS_COUNT.fetch_add(1, Ordering::Relaxed);
    if slot < WITNESSES {
        WITNESS_AT[slot].store(PROGRESS.load(Ordering::Relaxed), Ordering::Relaxed);
        WITNESS_SIZE[slot].store(size, Ordering::Relaxed);
        WITNESS_THREAD[slot].store(kernel_thread_id(), Ordering::Relaxed);
    }
}

struct CountingAllocator;

// SAFETY: every method forwards to the system allocator with the same
// arguments and returns its result unchanged; the only addition is
// [`note_allocation`], which allocates nothing itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_allocation(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_allocation(new_size);
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Start counting, charging this thread's allocations to the path under
/// test. Called with [`MEASUREMENT`] held, which is what makes the
/// process-wide statics safe to reuse across the tests.
fn arm() {
    ON_PATH.store(0, Ordering::Relaxed);
    ON_WORKER.store(0, Ordering::Relaxed);
    OFF_PATH.store(0, Ordering::Relaxed);
    WITNESS_COUNT.store(0, Ordering::Relaxed);
    PROGRESS.store(0, Ordering::Relaxed);
    MEASURING.store(this_thread(), Ordering::Relaxed);
    ARMED.store(true, Ordering::SeqCst);
}

/// Stop counting and report what the window saw.
fn disarm() -> Measured {
    ARMED.store(false, Ordering::SeqCst);
    let on_path = ON_PATH.load(Ordering::Relaxed);
    let seen = WITNESS_COUNT.load(Ordering::Relaxed).min(WITNESSES);
    Measured {
        on_path,
        on_worker: ON_WORKER.load(Ordering::Relaxed),
        off_path: OFF_PATH.load(Ordering::Relaxed),
        witnesses: (0..seen)
            .map(|i| Witness {
                packet: WITNESS_AT[i].load(Ordering::Relaxed),
                bytes: WITNESS_SIZE[i].load(Ordering::Relaxed),
                thread: WITNESS_THREAD[i].load(Ordering::Relaxed),
            })
            .collect(),
        // Only a failure is read against the list, so only a failure pays for it.
        threads: if on_path > 0 {
            thread_ids()
        } else {
            Vec::new()
        },
    }
}

/// One measured window.
struct Measured {
    /// Allocations by the RX/TX thread and by the consumer. Must be zero.
    on_path: u64,
    /// The subset of `on_path` made by a thread this crate spawned — the
    /// RX or TX thread itself. See [`ON_WORKER`].
    on_worker: u64,
    /// Allocations by libtest's threads during the same window. Context,
    /// not a verdict.
    off_path: u64,
    /// The first [`WITNESSES`] on-path allocations: where in the run, how
    /// big, and by which thread.
    witnesses: Vec<Witness>,
    /// The process's threads as `id name`, for reading `witnesses` against.
    threads: Vec<String>,
}

/// One on-path allocation, kept so a failure can say what it was.
struct Witness {
    /// Packets already completed when it was made.
    packet: u64,
    bytes: usize,
    /// [`kernel_thread_id`] of the thread that made it.
    thread: u64,
}

impl std::fmt::Debug for Witness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "packet {}: {} B on {}",
            self.packet, self.bytes, self.thread
        )
    }
}

impl std::fmt::Display for Measured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} on-path allocations ({} of them on a worker thread; {:?}), {} \
             elsewhere in the process (libtest's own threads, not evidence about the hot path)",
            self.on_path, self.on_worker, self.witnesses, self.off_path
        )?;
        if self.on_path > 0 && !self.threads.is_empty() {
            write!(f, "; threads {:?}", self.threads)?;
        }
        Ok(())
    }
}

/// The loopback interface, which a BPF tap has to be bound to by name.
/// `lo0` on Darwin, `lo` on Linux (R-10): looked up at runtime rather than
/// assumed. Called during setup, before allocation counting starts.
fn loopback_interface_name() -> String {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this host has a loopback interface")
        .name
}

/// Serializes the measurements against each other.
///
/// The allocation counter is *process-wide* — that is the whole point of
/// it — so two of these running at once measure each other's allocations
/// and the one that finishes second fails for a reason that has nothing
/// to do with the RX path. `cargo test` runs a binary's tests in parallel
/// by default, so this lock is what makes the file correct as written
/// rather than correct only with `--test-threads=1`.
static MEASUREMENT: Mutex<()> = Mutex::new(());

/// Poisoning is irrelevant — the lock guards a process, not data — so a
/// panicking measurement must not wedge the other one.
fn measurement_guard() -> MutexGuard<'static, ()> {
    MEASUREMENT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether a measurement is being made with L-01's run log open.
///
/// Passed down rather than read from a global so each test says, in its
/// own body, that it makes the measurement both ways — the two runs are
/// the assertion, and a reader should not have to find a static to see
/// that.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Logging {
    Off,
    On,
}

impl Logging {
    /// Both ways round, in the order a failure is easiest to read: if the
    /// first fails the path itself is broken, and if only the second
    /// fails then logging is what broke it.
    const BOTH: [Logging; 2] = [Logging::Off, Logging::On];
}

/// An open run log for the duration of a measurement, cleaned up however
/// the measurement ends.
///
/// Writing to a real file rather than to nowhere on purpose: the point is
/// that a producer's cost does not depend on what the writer is doing, and
/// a writer with no disk to touch would be a weaker claim than the one
/// being made.
struct OpenLog {
    dir: std::path::PathBuf,
}

impl OpenLog {
    fn open(what: &str) -> OpenLog {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-net-noalloc-log-{what}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        lunalux_log::start(lunalux_log::LogOptions::new(&dir, "probe", "no-alloc-test"))
            .expect("open a run log");
        assert!(lunalux_log::is_on());
        OpenLog { dir }
    }
}

impl Drop for OpenLog {
    fn drop(&mut self) {
        lunalux_log::stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One receive tick, exactly as `probe live` writes one: the real RX
/// counters inside the session snapshot whose `rx` field they belong to.
///
/// Called from inside the armed window, on the measured thread, at the
/// cadence a tool logs at. `is_on` is checked here and not inside
/// `lunalux_log::log` because that is the call-site pattern the whole
/// design rests on — behind a closed gate, nothing is built at all.
fn log_a_receive_tick(index: usize, rx: &lunalux_net::RxStatsSnapshot) {
    if !lunalux_log::is_on() {
        return;
    }
    lunalux_log::log(lunalux_log::Record::ReceiverTick {
        name: lunalux_log::Name::new("no-alloc measurement"),
        elapsed_ms: index as u64,
        stats: lunalux_stream::SessionStatsSnapshot {
            rx: *rx,
            ..Default::default()
        },
        drain: lunalux_stream::DrainSnapshot::default(),
    });
}

/// One transmit tick, exactly as `lunalux-pattern` writes one.
fn log_a_transmit_tick(
    index: usize,
    tx: &lunalux_net::TxStatsSnapshot,
    pacer: &lunalux_net::TxPacerSnapshot,
) {
    if !lunalux_log::is_on() {
        return;
    }
    lunalux_log::log(lunalux_log::Record::SenderTick {
        name: lunalux_log::Name::new("no-alloc measurement"),
        elapsed_ms: index as u64,
        stats: lunalux_stream::SenderStatsSnapshot {
            tx: *tx,
            ..Default::default()
        },
        pacer: *pacer,
    });
}

/// How often a tick is logged inside a measured window.
///
/// A real tool logs one a second and pushes ~259,000 packets past in the
/// same time. These windows are 500 packets long, so one tick per 50 of
/// them is thousands of times more logging per packet than anything real
/// — deliberately, since the number being asserted is zero and a rate that
/// flatters the claim would prove nothing.
const TICK_EVERY: usize = 50;

#[test]
fn steady_state_receive_allocates_nothing() {
    for logging in Logging::BOTH {
        measure(ReceivePathPreference::Socket, logging)
            .unwrap_or_else(|| panic!("the socket path is always available ({logging:?})"));
    }
}

/// The same proof for the BPF backend, which does the parsing, demux and
/// copy the socket path gets from the kernel — all of it out of scratch
/// allocated before the loop.
#[test]
fn steady_state_bpf_receive_allocates_nothing() {
    for logging in Logging::BOTH {
        if measure(ReceivePathPreference::Bpf, logging).is_none() {
            eprintln!(
                "SKIP: this host cannot open a BPF device. On macOS run \
                 lunalux-meta/workflow/setup-macos-bpf-capture.sh once."
            );
            return;
        }
    }
}

/// The same proof for fan-out (V-05): one arriving flow copied to three
/// consumers, on both backends, with the allocator untouched.
///
/// The copy an extra consumer needs comes out of the same buffer pool as
/// the original — a `PoolBuf` has one owner, so a second reader needs a
/// second buffer — and this is what says the pool is really where it comes
/// from. A `Vec` grown per extra consumer, or a queue that reallocated as
/// it fanned out, would show up here at three times the packet rate of the
/// flow.
#[test]
fn steady_state_fanout_allocates_nothing() {
    measure_fanout(ReceivePathPreference::Socket, 3).expect("the socket path is always available");
    if measure_fanout(ReceivePathPreference::Bpf, 3).is_none() {
        eprintln!(
            "SKIP: this host cannot open a BPF device, so only the socket path's \
             fan-out was measured."
        );
    }
}

/// The same proof for the transmit path: a caller taking a pool buffer,
/// filling it, queueing a [`TxPacket`] and the TX thread pacing and
/// sending it, all with the allocator untouched.
///
/// The TX thread's own steady state is one packet of held-back state and a
/// pacer built before the first boundary; everything else it touches was
/// allocated by `spawn_tx`. Anything that allocates here allocates 259,000
/// times a second on a real 1080p60 sender.
/// **TEST-06: a spawn returns with every reader's scratch allocated** —
/// the parked ones included.
///
/// A receive loop allocates once, as it starts (eight allocations on the
/// socket path: its poll set, batch headers, a discard buffer, its join
/// watch). Until TEST-06 the spawn returned as soon as each thread had
/// reported its priority, so those eight landed whenever the thread next
/// ran. A reader carrying a flow is pushed through them by its first
/// packet, before any window here opens. A reader parked for a join
/// (LX-13: one per headroom slot on Linux) has no packet to push it, and
/// under a loaded gate on the-brain its eight landed inside
/// [`a_flow_joining_mid_stream_allocates_nothing_on_the_rx_thread`]'s
/// window, at packet 9. That test can only catch it by luck; this one arms
/// the moment the spawn returns, with nothing arriving, and waits. Before
/// the fix it saw 3–6 of a parked reader's allocations on every run on
/// the-brain, and a shared reader's 8 on the Mac.
#[test]
fn every_reader_has_allocated_before_its_spawn_returns() {
    let _serialized = measurement_guard();

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let first = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind");

    // Three slots of headroom: on Linux, three readers that only a join
    // would ever wake.
    let (thread, flows) = spawn_rx_flows(
        vec![first],
        pool.clone(),
        timebase,
        &RxConfig::new(64)
            .with_path(ReceivePathPreference::Socket)
            .with_flow_headroom(3),
    )
    .expect("spawn rx");
    arm();
    // Long enough for a reader the spawn did not wait for to finish
    // starting, many times over; short of the link watch's first look,
    // which a quiet reader makes after a second.
    std::thread::sleep(Duration::from_millis(50));
    let measured = disarm();

    let readers = thread.reader_count();
    drop(flows);
    let _ = thread.shutdown();
    assert_eq!(
        measured.on_worker, 0,
        "{measured} after a spawn of {readers} reader(s) returned, with nothing arriving — a \
         reader was still allocating its scratch after its spawn said it was ready"
    );
}

/// **MV-03: a flow joining mid-stream must not make the RX thread
/// allocate.**
///
/// The brief's rule is that joining is control-plane work — allocation is
/// fine, on the caller's thread — while the RX thread's steady state stays
/// no-alloc. That is easy to say and easy to lose: the obvious
/// implementation pushes a lane, pushes a route, rebuilds a poll array and
/// compiles a BPF program, and three of those four would allocate on
/// exactly the thread this file exists to protect.
///
/// So the join happens **inside the armed window**, between measured
/// packets, and the RX thread is held to the same zero as always.
///
/// # Why the join is made from a third thread
///
/// The harness charges an allocation to the path under test when the
/// thread that armed the measurement makes it — and here that thread is
/// the *consumer*, draining packets. A join made from it would count its
/// own legitimate control-plane allocations (a socket, a queue, a filter
/// program: measured at 87) against the RX thread, and the test would be
/// asserting something the brief explicitly permits.
///
/// Doing it from a separate, unnamed thread is not a dodge but the
/// production shape: a patch arrives on whatever thread the node service
/// answered a controller on, never on the one reading packets. Its
/// allocations land in the "elsewhere in the process" column, where they
/// are still printed and still visible, and the zero being asserted is
/// the RX thread's alone.
#[test]
fn a_flow_joining_mid_stream_allocates_nothing_on_the_rx_thread() {
    let _serialized = measurement_guard();

    const WARMUP: usize = 16;
    const BEFORE: usize = 200;
    const AFTER: usize = 200;
    const LEN: usize = 1200;

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let iface = loopback_interface_name();
    let first = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(iface.clone())),
    )
    .expect("bind");
    let target = first.local_addr();

    // Headroom of one: the thread reserves its lanes, routes and poll
    // descriptors now, so the join later is an assignment.
    let (thread, mut flows) = spawn_rx_flows(
        vec![first],
        pool.clone(),
        timebase,
        &RxConfig::new(64)
            .with_path(ReceivePathPreference::Socket)
            .with_flow_headroom(1),
    )
    .expect("spawn rx");
    let established = flows.pop().expect("one flow");

    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let payload = vec![0x5au8; LEN];

    // The joining flow's port is chosen before the window, because binding
    // a probe socket is the harness's allocation and not the subject.
    let joining_port = {
        let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("a port");
        let port = probe.local_addr().expect("addr").port();
        drop(probe);
        port
    };

    // The patcher exists *before* the window, waiting. Spawning a thread
    // allocates on whoever spawns it, and the measuring thread is charged
    // to the path — so doing it inside the window would measure the
    // harness starting a thread (5 allocations) and call it the RX
    // thread's. Both channels are `sync_channel`s, whose buffers are
    // allocated at creation, and both are warmed with a round trip below.
    let (patch_now, patch_wanted) = std::sync::mpsc::sync_channel::<Option<FlowJoin>>(1);
    let (patched, patch_done) =
        std::sync::mpsc::sync_channel::<(lunalux_net::RxThread, lunalux_net::RxFlow)>(1);
    let patcher = std::thread::Builder::new()
        // Named, and deliberately not `lunalux-` prefixed: an *unnamed*
        // thread is unattributable, and this file counts what it cannot
        // attribute rather than looking away.
        .name("mv03-patcher".into())
        .spawn(move || {
            let mut thread = thread;
            while let Ok(request) = patch_wanted.recv() {
                let Some(request) = request else {
                    // The warm-up round trip: everything both channels
                    // will ever allocate, allocated before arming.
                    continue;
                };
                let flow = thread.join_flow(&request).expect("a flow joins mid-stream");
                let _ = patched.send((thread, flow));
                return;
            }
        })
        .expect("a thread to patch from");

    for _ in 0..WARMUP {
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
    }
    // Warm the control channel itself, so the send inside the window is
    // a copy into a buffer that already exists.
    patch_now.send(None).expect("the patcher is listening");

    arm();
    for index in 0..BEFORE {
        PROGRESS.store(index as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
    }

    // **The patch, mid-steady-state, from somewhere else.** The RX thread
    // applies it between two poll passes while packets are still flowing
    // through it; the control-plane work happens on a thread this file
    // does not attribute to the hot path, which is where it happens in
    // production too.
    patch_now
        .send(Some(FlowJoin {
            bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, joining_port),
            interface: InterfaceSelector::Name(iface),
            sources: Vec::new(),
        }))
        .expect("the patcher is listening");
    let (thread, joined) = patch_done.recv().expect("the patch lands");

    let joined_target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, joining_port);
    for index in 0..AFTER {
        PROGRESS.store((BEFORE + index) as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
        // The new flow carries traffic inside the window too, so what is
        // measured is a thread demuxing two flows rather than one that
        // merely knows about a second.
        sender.send_to(&payload, joined_target).expect("send");
        recv_one_flow(&joined);
    }
    let measured = disarm();

    drop(established);
    drop(joined);
    let _ = patcher.join();
    let snapshot = thread.shutdown();
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    // **The assertion the brief's rule actually makes.** `on_worker` is
    // the RX thread's own allocations; `on_path` additionally includes the
    // consumer's, and the consumer here is the harness handing a patch
    // across two channels — control-plane work the brief permits. Held to
    // the narrower, truer claim, with the wider number printed so a
    // regression in either is visible.
    assert_eq!(
        measured.on_worker, 0,
        "{measured} across {BEFORE} packets, a live join, and {AFTER} more on two flows — \
         the join is control-plane work and must not allocate on the RX thread"
    );
}

/// MV-28: a second consumer joins a **running flow** mid-stream — a second
/// tile patched to a source a tile already shows — both read it, and then
/// it leaves mid-stream. The RX thread moves the flow's lanes into a `Vec`
/// the caller sized, and drops one on the leave; neither allocates on it.
///
/// Same harness as the flow join above, for the same reasons: the patch
/// arrives from a thread of its own, already started and warmed before the
/// window opens.
#[test]
fn a_consumer_joining_and_leaving_a_running_flow_allocates_nothing_on_the_rx_thread() {
    let _serialized = measurement_guard();

    const WARMUP: usize = 16;
    const BEFORE: usize = 150;
    const BOTH: usize = 150;
    const AFTER: usize = 150;
    const LEN: usize = 1200;

    enum Patch {
        Warm,
        Join(FlowJoin),
        Leave(FlowId, lunalux_net::ConsumerId),
    }

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let iface = loopback_interface_name();
    let first = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(iface.clone())),
    )
    .expect("bind");
    let target = first.local_addr();

    let (thread, mut flows) = spawn_rx_flows(
        vec![first],
        pool.clone(),
        timebase,
        &RxConfig::new(64)
            .with_path(ReceivePathPreference::Socket)
            .with_flow_headroom(1),
    )
    .expect("spawn rx");
    let established = flows.pop().expect("one flow");

    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let payload = vec![0x5au8; LEN];

    let (patch_now, patch_wanted) = std::sync::mpsc::sync_channel::<Patch>(1);
    let (patched, patch_done) = std::sync::mpsc::sync_channel::<Option<lunalux_net::RxFlow>>(1);
    let patcher = std::thread::Builder::new()
        .name("mv28-patcher".into())
        .spawn(move || {
            let mut thread = thread;
            while let Ok(request) = patch_wanted.recv() {
                match request {
                    Patch::Warm => continue,
                    Patch::Join(join) => {
                        let flow = thread.join_flow(&join).expect("a consumer joins");
                        let _ = patched.send(Some(flow));
                    }
                    Patch::Leave(flow, consumer) => {
                        thread
                            .leave_consumer(flow, consumer)
                            .expect("a consumer leaves");
                        let _ = patched.send(None);
                    }
                }
            }
            thread
        })
        .expect("a thread to patch from");

    for _ in 0..WARMUP {
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
    }
    patch_now
        .send(Patch::Warm)
        .expect("the patcher is listening");

    arm();
    for index in 0..BEFORE {
        PROGRESS.store(index as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
    }

    // **A second tile on the same source**, mid-steady-state.
    patch_now
        .send(Patch::Join(FlowJoin {
            bind: target,
            interface: InterfaceSelector::Name(iface),
            sources: Vec::new(),
        }))
        .expect("the patcher is listening");
    let second = patch_done
        .recv()
        .expect("the patch lands")
        .expect("a consumer");
    assert_eq!(second.flow(), established.flow(), "one flow, two consumers");

    for index in 0..BOTH {
        PROGRESS.store((BEFORE + index) as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&established);
        recv_one_flow(&second);
    }

    // **The first tile leaves**, mid-steady-state.
    patch_now
        .send(Patch::Leave(established.flow(), established.consumer()))
        .expect("the patcher is listening");
    patch_done.recv().expect("the leave lands");
    for index in 0..AFTER {
        PROGRESS.store((BEFORE + BOTH + index) as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one_flow(&second);
    }
    let measured = disarm();

    drop(patch_now);
    let thread = patcher.join().expect("the patcher ends");
    drop(established);
    drop(second);
    let snapshot = thread.shutdown();
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        measured.on_worker, 0,
        "{measured} across {BEFORE} packets, a consumer joining a running flow, {BOTH} packets \
         to two consumers, that consumer's neighbour leaving, and {AFTER} more — joining and \
         leaving a flow is control-plane work and must not allocate on the RX thread"
    );
}

#[test]
fn steady_state_transmit_allocates_nothing() {
    for logging in Logging::BOTH {
        measure_transmit(logging);
    }
}

fn measure_transmit(logging: Logging) {
    let _serialized = measurement_guard();
    let _log = (logging == Logging::On).then(|| OpenLog::open("tx"));

    const WARMUP: usize = 16;
    const MEASURED: usize = 500;
    const LEN: usize = 1200;
    // Short boundaries so 516 packets do not take a wall-clock age; this
    // measures allocation, not pacing.
    const BURST_NS: u64 = 200_000;

    // A real receiver on the other end, so the sends are the ordinary
    // path and not a socket writing into nowhere.
    let sink = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sink");
    sink.set_nonblocking(true).expect("O_NONBLOCK");
    let target = match sink.local_addr().expect("getsockname") {
        std::net::SocketAddr::V4(v4) => v4,
        other => panic!("loopback bound to {other}"),
    };

    let pool = BufferPool::new(64, 1500).unwrap();
    let socket = TxSocket::open(&TxSocketConfig::unicast(target)).expect("open send socket");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut tx = spawn_tx(
        vec![socket],
        pool.clone(),
        timebase,
        &TxConfig::new(64).with_burst_period_ns(BURST_NS),
    )
    .expect("spawn tx");

    // Warm up: the first packets pay for lazy initialisation in the TX
    // thread (its pacer, the timebase's cached mach ratio) and in this one.
    let mut sent = 0u64;
    let send_one = |tx: &mut lunalux_net::TxSender, sent: &mut u64| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(mut buffer) = tx.acquire() {
                buffer.fill_mut()[..LEN].fill(0x5a);
                buffer.set_len(LEN);
                let packet = TxPacket {
                    // Due immediately: every boundary emits what it has.
                    data: buffer,
                    depart: MediaTime(0),
                    flow: FlowId(0),
                };
                if tx.try_send(packet).is_ok() {
                    *sent += 1;
                    return;
                }
            }
            assert!(Instant::now() < deadline, "the sender never drained");
            std::hint::spin_loop();
        }
    };

    for _ in 0..WARMUP {
        send_one(&mut tx, &mut sent);
    }
    while tx.stats_snapshot().accepted() < sent {
        std::hint::spin_loop();
    }
    log_a_transmit_tick(0, &tx.stats_snapshot(), &tx.pacer_snapshot());

    arm();
    for index in 0..MEASURED {
        PROGRESS.store(index as u64, Ordering::Relaxed);
        send_one(&mut tx, &mut sent);
        if index % TICK_EVERY == 0 {
            log_a_transmit_tick(index, &tx.stats_snapshot(), &tx.pacer_snapshot());
        }
    }
    while tx.stats_snapshot().accepted() < sent {
        std::hint::spin_loop();
    }
    let measured = disarm();

    // Shut down first: with the TX thread joined, the pool accounting is
    // final and the counters cannot still be moving.
    let snapshot = tx.shutdown();
    assert_eq!(
        snapshot.packets,
        (WARMUP + MEASURED) as u64,
        "the measured run was not the clean path we think it was: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        measured.on_path, 0,
        "{measured} across {MEASURED} transmitted packets with logging {logging:?} \
         — something on the TX path is allocating"
    );
}

/// The attribution the three measurements above rest on, checked rather
/// than assumed (R-11).
///
/// Narrowing the counter from "the whole process" to "the threads the
/// rule is about" is only safe while the RX and TX threads land on the
/// counted side of that line. They are matched by name, and the names are
/// not public API, so nothing but this test stands between a rename in
/// `rx.rs` and a proof that quietly stops proving anything: an allocation
/// on the receive thread would be filed under [`OFF_PATH`] and ignored.
///
/// So: allocate on a thread named the way this crate names its threads
/// and confirm it is counted; allocate on a thread named the way libtest
/// names its own and confirm it is not.
#[test]
fn the_counter_watches_worker_threads_and_not_the_harness() {
    let _serialized = measurement_guard();

    let worker = allocate_on_a_thread_named("lunalux-probe");
    assert!(
        worker.on_path >= 1,
        "an allocation on a thread named like this crate's workers was not \
         charged to the path under test — the measurements above are proving \
         nothing: {worker}"
    );

    let harness = allocate_on_a_thread_named("probe_not_a_worker");
    assert_eq!(
        harness.on_path, 0,
        "a thread that is not one of this crate's was charged to the path \
         under test: {harness}"
    );
    assert!(
        harness.off_path >= 1,
        "the allocation this test made on purpose was not counted at all, so \
         this check would pass with the counter switched off entirely: {harness}"
    );

    // L-01: the log writer is the one thread carrying the worker prefix
    // that is not a media thread, and it is excluded by exact name. Both
    // halves are checked, because the danger of an exclusion is that it
    // quietly widens: the exact name must be off the path, and a name
    // merely starting with it must not be.
    let writer = allocate_on_a_thread_named("lunalux-log");
    assert_eq!(
        writer.on_path, 0,
        "the log writer was charged to the media path; it is allowed to \
         allocate, and counting it would make every run with logging on fail \
         for the wrong reason: {writer}"
    );
    assert!(
        writer.off_path >= 1,
        "the log writer's allocation went uncounted entirely: {writer}"
    );

    let lookalike = allocate_on_a_thread_named("lunalux-logger");
    assert!(
        lookalike.on_path >= 1,
        "the exclusion is matching a prefix rather than one exact name, so a \
         future worker thread could hide behind it: {lookalike}"
    );
}

/// Arm the counter, have a thread with the given name make exactly one
/// heap allocation, and report what the window saw.
///
/// The thread is spawned and parked *before* arming, and this thread only
/// spins inside the window, so the only allocation either of them makes
/// while armed is the deliberate one.
fn allocate_on_a_thread_named(name: &str) -> Measured {
    static GO: AtomicBool = AtomicBool::new(false);
    static DONE: AtomicBool = AtomicBool::new(false);
    GO.store(false, Ordering::SeqCst);
    DONE.store(false, Ordering::SeqCst);

    let thread = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(|| {
            while !GO.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            // One allocation, and nothing the optimiser may remove.
            let buffer: Vec<u8> = Vec::with_capacity(4096);
            std::hint::black_box(&buffer);
            DONE.store(true, Ordering::SeqCst);
        })
        .expect("spawn the probe thread");

    arm();
    GO.store(true, Ordering::SeqCst);
    while !DONE.load(Ordering::SeqCst) {
        std::hint::spin_loop();
    }
    let measured = disarm();

    thread.join().expect("the probe thread panicked");
    measured
}

/// Run the measurement over one backend. `None` means this host cannot
/// provide it — never a silent fallback, which would prove the wrong
/// path allocates nothing.
fn measure(preference: ReceivePathPreference, logging: Logging) -> Option<()> {
    let _serialized = measurement_guard();
    // Opened before the warm-up so the writer thread, the channel buffer
    // and the file all exist before anything is counted: a one-time
    // initialisation is not a per-tick cost, and the same argument the
    // packet warm-up rests on applies to it.
    let _log = (logging == Logging::On).then(|| OpenLog::open("rx"));

    const WARMUP: usize = 16;
    const MEASURED: usize = 500;
    const LEN: usize = 1200;

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let socket = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind");
    let target = socket.local_addr();
    let rx = match spawn_rx_with(
        vec![socket],
        pool.clone(),
        timebase,
        &RxConfig::new(64).with_path(preference),
    ) {
        Ok(rx) => rx,
        Err(NetError::BpfUnavailable { .. }) => return None,
        Err(other) => panic!("spawn rx: {other}"),
    };
    assert_eq!(
        rx.receive_path() == ReceivePath::Bpf,
        preference == ReceivePathPreference::Bpf,
        "this run measured a different backend than it asked for"
    );

    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let payload = vec![0x5au8; LEN];

    // Warm up: first packets pay for lazy initialisation in the RX thread
    // (its poll array, its discard buffer) and in this one.
    for _ in 0..WARMUP {
        sender.send_to(&payload, target).expect("send");
        recv_one(&rx);
    }

    // Warm the log too, for the same reason: the first record pays for
    // the writer thread and its buffers.
    log_a_receive_tick(0, &rx.stats_snapshot());

    arm();
    for index in 0..MEASURED {
        PROGRESS.store(index as u64, Ordering::Relaxed);
        sender.send_to(&payload, target).expect("send");
        recv_one(&rx);
        if index % TICK_EVERY == 0 {
            log_a_receive_tick(index, &rx.stats_snapshot());
        }
    }
    let measured = disarm();

    // Shut down first: with the RX thread joined, the pool accounting is
    // final (a running thread briefly holds a buffer across each recv).
    let rx_path = rx.receive_path();
    let snapshot = rx.shutdown();
    assert_eq!(
        snapshot.received(),
        (WARMUP + MEASURED) as u64,
        "the measured run was not the clean path we think it was: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        measured.on_path, 0,
        "{measured} across {MEASURED} received packets on {rx_path:?} with logging \
         {logging:?} — something on the RX path is allocating"
    );
    Some(())
}

/// [`measure`] for a flow with `consumers` readers rather than one.
///
/// Every consumer is drained on each round, so the run stays in a steady
/// state and the pool is back where it started at the end — which is the
/// other half of the claim: fan-out neither allocates nor leaks a buffer.
fn measure_fanout(preference: ReceivePathPreference, consumers: usize) -> Option<()> {
    let _serialized = measurement_guard();

    const WARMUP: usize = 16;
    const MEASURED: usize = 200;
    const LEN: usize = 1200;

    let pool = BufferPool::new(64, 1500).unwrap();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let socket = RxSocket::bind(
        &RxSocketConfig::unicast(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .with_interface(InterfaceSelector::Name(loopback_interface_name())),
    )
    .expect("bind");
    let target = socket.local_addr();
    let (thread, mut flows) = match spawn_rx_fanout(
        vec![socket],
        &[consumers],
        pool.clone(),
        timebase,
        &RxConfig::new(64).with_path(preference),
    ) {
        Ok(started) => started,
        Err(NetError::BpfUnavailable { .. }) => return None,
        Err(other) => panic!("spawn rx: {other}"),
    };
    assert_eq!(
        thread.receive_path() == ReceivePath::Bpf,
        preference == ReceivePathPreference::Bpf,
        "this run measured a different backend than it asked for"
    );
    let readers = flows.pop().expect("one flow");
    assert_eq!(readers.len(), consumers);

    let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("bind sender");
    let payload = vec![0x5au8; LEN];

    let round = |sender: &UdpSocket| {
        sender.send_to(&payload, target).expect("send");
        for reader in &readers {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if reader.try_recv().is_some() {
                    break;
                }
                assert!(Instant::now() < deadline, "a consumer never got its copy");
                std::hint::spin_loop();
            }
        }
    };

    for _ in 0..WARMUP {
        round(&sender);
    }

    arm();
    for index in 0..MEASURED {
        PROGRESS.store(index as u64, Ordering::Relaxed);
        round(&sender);
    }
    let measured = disarm();

    let rx_path = thread.receive_path();
    let snapshot = thread.shutdown();
    assert_eq!(
        snapshot.received(),
        ((WARMUP + MEASURED) * consumers) as u64,
        "every consumer should have received every datagram: {snapshot:?}"
    );
    assert_eq!(snapshot.drops(), 0, "{snapshot:?}");
    assert_eq!(pool.in_use(), 0, "every buffer went back to the pool");
    assert_eq!(
        measured.on_path, 0,
        "{measured} across {MEASURED} datagrams fanned out to {consumers} consumers on \
         {rx_path:?} — the fan-out copy is allocating"
    );
    Some(())
}

/// Receive exactly one packet and drop it, returning its buffer to the
/// pool. Spins rather than sleeping so the whole test stays inside a
/// steady state.
fn recv_one(rx: &lunalux_net::RxReceiver) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if rx.try_recv().is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "packet never arrived");
        std::hint::spin_loop();
    }
}

/// [`recv_one`] for a per-flow handle rather than the single-queue one.
fn recv_one_flow(flow: &lunalux_net::RxFlow) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if flow.try_recv().is_some() {
            return;
        }
        assert!(Instant::now() < deadline, "packet never arrived");
        std::hint::spin_loop();
    }
}
