//! What the RX thread did with its time.
//!
//! # Why this exists
//!
//! `lunalux-stream` has had [`DrainSnapshot`] since M2-10 — a supported
//! way to ask the session thread "were you short of CPU, or were you not
//! running at all?". The RX thread had nothing equivalent, so when M4-08
//! needed its duty cycle the only instrument available was `ps -M`: an
//! external tool, sampling a whole thread from outside, unable to separate
//! waiting for packets from working on them, and impossible to put in a
//! bench artifact. It measured ~60% of a core at one 1080p60 flow against
//! a 30% declaration, which is exactly the kind of finding that has to be
//! reproducible before anyone changes a real-time reservation on the
//! strength of it (ADR 0009 clause 2: size `computation` from a measured
//! duty cycle).
//!
//! This is that instrument, and M4-10 is the correction it enabled.
//!
//! # What it separates
//!
//! Wall-clock time on the RX thread divides three ways, and the difference
//! between them is the whole diagnosis:
//!
//! | where the time went | field | what it means |
//! |---|---|---|
//! | blocked in `poll`, nothing to do | `wait_ns` | keeping up, with margin |
//! | reading and placing packets | `busy_ns` | the real cost of the load |
//! | neither — runnable but not running | [`RxLoopSnapshot::off_cpu_ns`] | something else had the core |
//!
//! `off_cpu_ns` is what the owner saw as "moving a window drops packets":
//! a thread with no margin loses it the moment a compositor competes.
//!
//! That split says *where the wall clock went*, which is not the same
//! question as *how much CPU was used* — a syscall burns its CPU inside
//! itself, where a wall clock either side of it sees only waiting. So the
//! thread also asks the kernel directly, and
//! [`RxLoopSnapshot::cpu_duty_cycle`] — user plus system time over the
//! window — is the figure a reservation is sized from.
//! [`RxLoopSnapshot::system_share`] is the other half of M4-08's
//! diagnosis: a receive thread that is nearly all system time is paying
//! for syscalls rather than for packets.
//!
//! # And what it cost per syscall
//!
//! `reads` and `waits` are counted because M4-10's finding was a syscall
//! rate, not a packet rate: with `BIOCIMMEDIATE` set the BPF path made one
//! `read` per *packet*, and no counter in this crate could show it —
//! M3-04 had to infer it from batch sizes. [`RxLoopSnapshot::syscalls_per_packet`]
//! is that number directly, so the before and after of a batching change
//! are one field apart.
//!
//! # Cost
//!
//! Two clock reads per pass of the receive loop, plus a third per `read`
//! on the BPF path for [`RxLoopSnapshot::batch_age_ns_max`]. Per *pass*,
//! not per packet: batched, that is on the order of a thousand a second
//! against 259,000 packets. In immediate mode a pass is a packet, and the
//! instrument then costs ~1% of a core — worth knowing when reading a
//! measurement taken in that mode, and small next to the ~60% the mode
//! itself costs.
//!
//! [`DrainSnapshot`]: https://docs.rs/lunalux-stream

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Live receive-loop instrumentation, written by the RX thread and read by
/// whoever wants a snapshot.
///
/// Plain relaxed atomics, like [`crate::RxStats`]: the writer is one
/// thread and no reader needs the fields to agree with each other to the
/// packet.
#[derive(Debug, Default)]
pub(crate) struct RxLoopStats {
    passes: AtomicU64,
    busy_ns: AtomicU64,
    waits: AtomicU64,
    wait_ns: AtomicU64,
    reads: AtomicU64,
    packets_read: AtomicU64,
    batch_max: AtomicU64,
    batch_age_ns_max: AtomicU64,
    batch_age_ns_total: AtomicU64,
    batch_ages: AtomicU64,
    cpu_user_ns: AtomicU64,
    cpu_system_ns: AtomicU64,
}

impl RxLoopStats {
    /// One blocking wait ended, having taken `waited`.
    pub(crate) fn record_wait(&self, waited: Duration) {
        self.waits.fetch_add(1, Ordering::Relaxed);
        self.wait_ns
            .fetch_add(waited.as_nanos() as u64, Ordering::Relaxed);
    }

    /// One pass of the loop did `busy` worth of work after its wait.
    pub(crate) fn record_pass(&self, busy: Duration) {
        self.passes.fetch_add(1, Ordering::Relaxed);
        self.busy_ns
            .fetch_add(busy.as_nanos() as u64, Ordering::Relaxed);
    }

    /// One `read`/`recvmsg` syscall returned `packets` of them.
    ///
    /// Called for every such syscall including the ones that come back
    /// empty — an `EWOULDBLOCK` costs the same trip into the kernel as a
    /// full buffer does, and a "syscalls per packet" figure that quietly
    /// omitted them would flatter whichever mode makes the most of them.
    pub(crate) fn record_read(&self, packets: usize) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if packets > 0 {
            self.packets_read
                .fetch_add(packets as u64, Ordering::Relaxed);
            self.batch_max.fetch_max(packets as u64, Ordering::Relaxed);
        }
    }

    /// How long the oldest packet in one read had been waiting when the
    /// read returned. See [`RxLoopSnapshot::batch_age_ns_max`].
    ///
    /// Only the BPF path can measure this, so off Darwin nothing calls it
    /// — the field stays zero and says so, rather than the type growing a
    /// `cfg` and two shapes to keep correct.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn record_batch_age(&self, age: Duration) {
        let ns = age.as_nanos() as u64;
        self.batch_ages.fetch_add(1, Ordering::Relaxed);
        self.batch_age_ns_total.fetch_add(ns, Ordering::Relaxed);
        self.batch_age_ns_max.fetch_max(ns, Ordering::Relaxed);
    }

    /// Ask the kernel what CPU this thread has used and publish it.
    ///
    /// Called by the RX thread about itself, every few dozen rounds and
    /// once on the way out — a Mach RPC is far too expensive to do per
    /// batch, and cumulative CPU does not need to be sampled often to be
    /// exact when it is read.
    pub(crate) fn sample_cpu(&self) {
        if let Some((user_ns, system_ns)) = crate::sys::thread_cpu_time() {
            self.cpu_user_ns.store(user_ns, Ordering::Relaxed);
            self.cpu_system_ns.store(system_ns, Ordering::Relaxed);
        }
    }

    pub(crate) fn snapshot(&self) -> RxLoopSnapshot {
        RxLoopSnapshot {
            passes: self.passes.load(Ordering::Relaxed),
            busy_ns: self.busy_ns.load(Ordering::Relaxed),
            waits: self.waits.load(Ordering::Relaxed),
            wait_ns: self.wait_ns.load(Ordering::Relaxed),
            reads: self.reads.load(Ordering::Relaxed),
            packets_read: self.packets_read.load(Ordering::Relaxed),
            batch_max: self.batch_max.load(Ordering::Relaxed),
            batch_age_ns_max: self.batch_age_ns_max.load(Ordering::Relaxed),
            batch_age_ns_total: self.batch_age_ns_total.load(Ordering::Relaxed),
            batch_ages: self.batch_ages.load(Ordering::Relaxed),
            cpu_user_ns: self.cpu_user_ns.load(Ordering::Relaxed),
            cpu_system_ns: self.cpu_system_ns.load(Ordering::Relaxed),
        }
    }
}

/// What the RX thread's receive loop did, as of one moment.
///
/// A fact about **the machine**, never about a stream — which is why it is
/// a separate type rather than more fields on
/// [`RxStatsSnapshot`](crate::RxStatsSnapshot). That split is ratified
/// (packet-model.md, and `lunalux-stream` keeps `DrainSnapshot` out of
/// `SessionStatsSnapshot` for the same reason): a snapshot a golden test
/// compares bit-for-bit must not carry numbers that differ every time the
/// host is busier. It also means one of these describes the whole RX
/// thread even when that thread serves several flows — there is one loop,
/// so there is one answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RxLoopSnapshot {
    /// Passes of the receive loop that found something to read.
    pub passes: u64,
    /// Time spent reading packets off the backend and placing them —
    /// everything outside the blocking wait. Divide by the run's
    /// wall-clock length for the duty cycle: see
    /// [`RxLoopSnapshot::duty_cycle`], which is the number ADR 0009
    /// requires a reservation to be sized from.
    pub busy_ns: u64,
    /// Blocking waits (`poll` calls), including the ones that timed out
    /// with nothing ready.
    pub waits: u64,
    /// Time spent inside them. A thread that is keeping up spends most of
    /// its life here; a thread that spends none of it is either saturated
    /// or being woken per packet, and `reads / packets_read` says which.
    pub wait_ns: u64,
    /// Syscalls issued to read datagrams, empty ones included: a BPF
    /// `read`, or one call into `sys::RecvBatch::recv` — which is **one
    /// trip into the kernel** (`recvmsg_x` on Darwin, `recvmmsg` on Linux)
    /// on every platform this crate targets, and a loop of `recvmsg` on
    /// any other, where this counter would be one per *batch* and the
    /// truth one per *datagram*. That gap was LX-02's bug on Linux; read
    /// this figure against
    /// [`RxReceiver::receive_path`](crate::RxReceiver), which names the
    /// syscall that actually ran.
    pub reads: u64,
    /// Packets those reads returned — **everything the backend handed
    /// over**, including frames that belonged to no configured flow and
    /// were counted as `packets_ignored_flow`. That is deliberate: this is
    /// the denominator for "what did a syscall buy us", and a syscall that
    /// returned somebody else's traffic still cost what it cost.
    pub packets_read: u64,
    /// The most packets any single read returned.
    pub batch_max: u64,
    /// The longest any packet sat between arriving and being read.
    ///
    /// Measured per read as the age of the **oldest** packet in the batch
    /// — the worst case in that read, not the typical one — from the
    /// kernel's own capture timestamp. So this is the added latency the
    /// batching trade buys its syscall savings with, measured rather than
    /// assumed, and it should stay under `RxConfig::bpf_read_timeout` plus
    /// the time one batch takes to process.
    ///
    /// BPF path only: a datagram off a socket carries no "when did the
    /// kernel first see this" the socket path can subtract, so it stays
    /// zero there rather than reporting a made-up number.
    pub batch_age_ns_max: u64,
    /// Those per-read worst cases added up, for a mean.
    pub batch_age_ns_total: u64,
    /// How many reads contributed one.
    pub batch_ages: u64,
    /// CPU the RX thread has spent in **user** space, from the kernel's
    /// own accounting, cumulative over the thread's life.
    ///
    /// Read this next to `busy_ns` rather than instead of it: `busy_ns`
    /// says where the wall clock went and this says how much of it was
    /// CPU at all. They differ by the CPU a syscall burns *inside* itself,
    /// which the wall-clock split charges to `wait_ns` — negligible at a
    /// batched read rate, and most of the cost at an unbatched one.
    ///
    /// Zero where the platform cannot say (everything but Darwin so far).
    pub cpu_user_ns: u64,
    /// CPU spent in the **kernel** on this thread's behalf: syscalls, and
    /// on the BPF path the copy out of the tap's buffer.
    ///
    /// The ratio to `cpu_user_ns` is the diagnosis M4-08 reached from `ps`
    /// — a receive thread whose time is overwhelmingly system time is
    /// paying for syscalls, not for packet work — now available in-process
    /// and therefore in a bench artifact.
    pub cpu_system_ns: u64,
}

impl RxLoopSnapshot {
    /// Share of `elapsed` the RX thread spent working rather than waiting,
    /// or `None` if it never ran.
    ///
    /// This is the figure a real-time reservation is sized from (ADR 0009:
    /// declare what you use, `constraint ≈ 2 × computation`, read it back).
    /// It is a share of **one core** and can exceed nothing else: the RX
    /// thread is one thread.
    pub fn duty_cycle(&self, elapsed: Duration) -> Option<f64> {
        if self.passes == 0 || elapsed.is_zero() {
            return None;
        }
        Some(self.busy_ns as f64 / elapsed.as_nanos() as f64)
    }

    /// Time the thread was neither working nor waiting for packets: it
    /// wanted the CPU and did not have it.
    ///
    /// Saturating, and that matters — `busy_ns + wait_ns` can exceed
    /// `elapsed` by a sliver when the two are sampled from different
    /// threads, and a wrapping subtraction would turn a rounding error
    /// into an eighteen-quintillion-nanosecond stall.
    pub fn off_cpu_ns(&self, elapsed: Duration) -> u64 {
        (elapsed.as_nanos() as u64)
            .saturating_sub(self.busy_ns)
            .saturating_sub(self.wait_ns)
    }

    /// Kernel round trips per packet received: `(waits + reads) /
    /// packets_read`.
    ///
    /// The M4-10 headline. One per packet or worse means the receive path
    /// is paying a syscall per packet — what `BIOCIMMEDIATE` did to the
    /// BPF path, and what ADR 0011's `recvmsg_x` batching removed from the
    /// socket path (LX-02 did the same for Linux with `recvmmsg`). Well
    /// under one means reads are batching.
    ///
    /// Only meaningful against the path that was in force: on a platform
    /// with no batching receive syscall a "batch" is a loop of `recvmsg`,
    /// [`RxLoopSnapshot::reads`] counts one where the kernel saw many, and
    /// this figure reads far lower than the truth — see the "What one syscall means" note at the top of this crate's `sys` module.
    pub fn syscalls_per_packet(&self) -> Option<f64> {
        (self.packets_read > 0).then(|| (self.waits + self.reads) as f64 / self.packets_read as f64)
    }

    /// Mean packets per read, counting reads that returned nothing.
    pub fn mean_batch(&self) -> Option<f64> {
        (self.reads > 0).then(|| self.packets_read as f64 / self.reads as f64)
    }

    /// Mean of the per-read worst-case ages. See
    /// [`RxLoopSnapshot::batch_age_ns_max`].
    pub fn mean_batch_age_ns(&self) -> Option<u64> {
        (self.batch_ages > 0).then(|| self.batch_age_ns_total / self.batch_ages)
    }

    /// CPU the thread actually used, as a share of `elapsed`, or `None`
    /// where the platform does not account for it.
    ///
    /// **This is the figure a reservation is sized from** (ADR 0009: size
    /// `computation` from a measured duty cycle), because admission
    /// control reserves CPU and this is the CPU. Take the difference of
    /// two snapshots over a window rather than dividing a lifetime total
    /// by a window's length.
    pub fn cpu_duty_cycle(&self, elapsed: Duration) -> Option<f64> {
        let cpu = self.cpu_user_ns + self.cpu_system_ns;
        if cpu == 0 || elapsed.is_zero() {
            return None;
        }
        Some(cpu as f64 / elapsed.as_nanos() as f64)
    }

    /// Share of the thread's CPU that was system time, or `None` if it has
    /// used none. Near 1.0 means the thread's cost is syscalls.
    pub fn system_share(&self) -> Option<f64> {
        let cpu = self.cpu_user_ns + self.cpu_system_ns;
        (cpu > 0).then(|| self.cpu_system_ns as f64 / cpu as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duty_cycle_is_busy_time_over_wall_time() {
        let stats = RxLoopStats::default();
        stats.record_wait(Duration::from_millis(700));
        stats.record_pass(Duration::from_millis(250));
        let snap = stats.snapshot();
        assert_eq!(snap.duty_cycle(Duration::from_secs(1)), Some(0.25));
        assert_eq!(
            RxLoopSnapshot::default().duty_cycle(Duration::from_secs(1)),
            None,
            "a thread that never ran has no duty cycle, not a zero one"
        );
    }

    #[test]
    fn what_is_neither_busy_nor_waiting_is_off_cpu() {
        let stats = RxLoopStats::default();
        stats.record_wait(Duration::from_millis(500));
        stats.record_pass(Duration::from_millis(250));
        let snap = stats.snapshot();
        assert_eq!(snap.off_cpu_ns(Duration::from_secs(1)), 250_000_000);
    }

    #[test]
    fn a_sliver_of_disagreement_does_not_become_a_giant_stall() {
        let stats = RxLoopStats::default();
        stats.record_wait(Duration::from_millis(999));
        stats.record_pass(Duration::from_millis(2));
        assert_eq!(
            stats.snapshot().off_cpu_ns(Duration::from_secs(1)),
            0,
            "counters sampled from two threads may overshoot; that is not a stall"
        );
    }

    #[test]
    fn syscalls_per_packet_counts_empty_reads_too() {
        let stats = RxLoopStats::default();
        stats.record_wait(Duration::from_micros(900));
        stats.record_read(400);
        stats.record_read(3);
        stats.record_read(0);
        let snap = stats.snapshot();
        assert_eq!(snap.packets_read, 403);
        assert_eq!(snap.reads, 3);
        assert_eq!(snap.batch_max, 400);
        assert_eq!(snap.syscalls_per_packet(), Some(4.0 / 403.0));
        assert_eq!(snap.mean_batch(), Some(403.0 / 3.0));
        assert_eq!(
            RxLoopSnapshot::default().syscalls_per_packet(),
            None,
            "no packets is not zero syscalls per packet"
        );
    }

    #[test]
    fn one_read_per_packet_is_what_the_headline_looks_like() {
        // The pre-M4-10 shape: poll wakes on one frame, the read returns
        // it, the next read finds nothing.
        let stats = RxLoopStats::default();
        for _ in 0..1000 {
            stats.record_wait(Duration::from_micros(4));
            stats.record_read(1);
            stats.record_read(0);
        }
        let per_packet = stats.snapshot().syscalls_per_packet().expect("packets");
        assert!(
            (per_packet - 3.0).abs() < 1e-9,
            "a poll and two reads per packet, which is the cost M4-10 removed: {per_packet}"
        );
    }

    #[test]
    fn cpu_time_is_reported_separately_from_wall_time() {
        let snap = RxLoopSnapshot {
            busy_ns: 250_000_000,
            wait_ns: 750_000_000,
            cpu_user_ns: 40_000_000,
            cpu_system_ns: 360_000_000,
            passes: 1,
            ..RxLoopSnapshot::default()
        };
        // 400 ms of CPU in a second, of which 90% is system — and more
        // than the 250 ms the wall-clock split calls "busy", because the
        // rest was burnt inside syscalls the wall clock called waiting.
        assert_eq!(snap.cpu_duty_cycle(Duration::from_secs(1)), Some(0.4));
        assert_eq!(snap.system_share(), Some(0.9));
        assert_eq!(snap.duty_cycle(Duration::from_secs(1)), Some(0.25));
        assert_eq!(
            RxLoopSnapshot::default().cpu_duty_cycle(Duration::from_secs(1)),
            None,
            "a platform that cannot account for thread CPU reports nothing, not zero"
        );
        assert_eq!(RxLoopSnapshot::default().system_share(), None);
    }

    #[test]
    fn batch_age_keeps_its_worst_and_its_mean() {
        let stats = RxLoopStats::default();
        stats.record_batch_age(Duration::from_micros(900));
        stats.record_batch_age(Duration::from_micros(1_100));
        let snap = stats.snapshot();
        assert_eq!(snap.batch_age_ns_max, 1_100_000);
        assert_eq!(snap.mean_batch_age_ns(), Some(1_000_000));
        assert_eq!(RxLoopSnapshot::default().mean_batch_age_ns(), None);
    }
}
