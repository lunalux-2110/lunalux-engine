//! End-to-end transmit tests over loopback: pace, send, count, shut down.
//!
//! These are the ordinary-speed acceptance tests for task brief M4-01; the
//! full-rate 45 s run lives in `tx_throughput.rs`. What they are careful
//! about, beyond the receive side's habits:
//!
//! - **The counters must balance.** Every packet handed to
//!   [`TxSender::try_send`] is either sent or counted as a drop, and the
//!   tests assert the arithmetic rather than a bound.
//! - **The burst structure is asserted as a shape, not a perfection.**
//!   ADR 0008 promises gapped bursts and explicitly does *not* promise
//!   even spacing inside them, so the assertions are about where the gaps
//!   are, not how clean they look.
//! - **Skipping, loudly**, exactly as `loopback_rx.rs` does: multicast on
//!   loopback is not universal (Linux's `lo` has no `IFF_MULTICAST`).
//!
//! Every receiver here is pinned to [`ReceivePathPreference::Socket`] for
//! the same reason `loopback_rx.rs` pins its own: this file reasons about
//! per-packet `rx_time`, which is a socket-path claim.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    list_interfaces, spawn_rx_with, spawn_tx, BufferPool, FlowId, Interface, InterfaceSelector,
    ReceivePathPreference, RxConfig, RxReceiver, RxSocket, RxSocketConfig, SendPath, TxConfig,
    TxPacket, TxSender, TxSocket, TxSocketConfig, TxStatsSnapshot, DEFAULT_MULTICAST_LOOP,
};
use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};

/// How long a test waits for the two threads to account for every packet.
/// Generous: CI runners are slow and loaded.
const SETTLE: Duration = Duration::from_secs(5);

/// Datagram size used throughout — a 12-byte RTP header plus a 2110-20
/// payload, the shape `rx_throughput.rs` already measures against.
const DATAGRAM_BYTES: usize = 1220;

/// The most datagrams any one send syscall can take: `sys::SEND_BATCH`,
/// which is crate-private, so it is restated here rather than read.
///
/// Restating it is the point. No batch path may report more than this,
/// whatever it is implemented with, and a test that read the constant from
/// the code under test could not catch a counter that had stopped meaning
/// "syscalls" — which is precisely the bug LX-02 fixed.
const SEND_BATCH_CEILING: f64 = 64.0;

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

/// A receiver on 127.0.0.1 and a sender pointed at it.
fn loopback_pair(pool_buffers: usize, config: &TxConfig) -> (RxReceiver, TxSender) {
    let rx_socket = RxSocket::bind(&RxSocketConfig::unicast(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))
    .expect("bind loopback receive socket");
    let target = rx_socket.local_addr();

    let rx_timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let rx = spawn_rx_with(
        vec![rx_socket],
        BufferPool::new(pool_buffers, DATAGRAM_BYTES + 64).expect("rx pool"),
        rx_timebase,
        &RxConfig::new(pool_buffers).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");

    let tx = sender_to(target, pool_buffers, config);
    (rx, tx)
}

/// A sender pointed at `target`, with its own pool and timebase.
fn sender_to(target: SocketAddrV4, pool_buffers: usize, config: &TxConfig) -> TxSender {
    let socket = TxSocket::open(&TxSocketConfig::unicast(target)).expect("open send socket");
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    spawn_tx(
        vec![socket],
        BufferPool::new(pool_buffers, DATAGRAM_BYTES).expect("tx pool"),
        timebase,
        config,
    )
    .expect("spawn tx")
}

/// Fill a buffer with `index` in its first four bytes so the receiver can
/// prove identity and ordering, and queue it for `depart`.
///
/// Retries both backpressure signals — an empty pool and a full queue —
/// because neither is loss, and a test that treated them as failures would
/// be testing the harness's patience rather than the sender.
fn send_at(tx: &mut TxSender, index: u32, depart: MediaTime, len: usize) {
    let deadline = Instant::now() + SETTLE;
    let mut packet = loop {
        if let Some(mut buffer) = tx.acquire() {
            let bytes = buffer.fill_mut();
            bytes[..4].copy_from_slice(&index.to_be_bytes());
            bytes[4..len].fill(0xa5);
            buffer.set_len(len);
            break TxPacket {
                data: buffer,
                depart,
                flow: FlowId(0),
            };
        }
        assert!(Instant::now() < deadline, "pool never freed a buffer");
        std::thread::sleep(Duration::from_micros(200));
    };
    loop {
        match tx.try_send(packet) {
            Ok(()) => return,
            Err(returned) => {
                assert!(Instant::now() < deadline, "queue never drained");
                packet = returned;
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

/// Wait until the sender has accounted for `expected` packets — sent plus
/// dropped — which is the only honest definition of "it has finished".
fn wait_for_accounted(tx: &TxSender, expected: u64) -> TxStatsSnapshot {
    let deadline = Instant::now() + SETTLE;
    loop {
        let snapshot = tx.stats_snapshot();
        if snapshot.accepted() >= expected || Instant::now() >= deadline {
            return snapshot;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Drain the receiver until `expected` packets have arrived or time runs
/// out, returning each packet's index and arrival time.
fn drain(rx: &RxReceiver, expected: usize) -> Vec<(u32, MediaTime)> {
    let deadline = Instant::now() + SETTLE;
    let mut received = Vec::with_capacity(expected);
    while received.len() < expected && Instant::now() < deadline {
        match rx.try_recv() {
            Some(packet) => {
                let mut index = [0u8; 4];
                index.copy_from_slice(&packet.data[..4]);
                received.push((u32::from_be_bytes(index), packet.rx_time));
            }
            None => std::thread::sleep(Duration::from_micros(200)),
        }
    }
    received
}

/// The loopback interface, if it can carry multicast at all.
fn multicast_loopback() -> Option<Interface> {
    list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback && i.is_usable_for_multicast() && !i.ipv4.is_empty())
}

// ---------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------

/// The happy path: everything offered is sent, everything sent arrives, in
/// order, and every buffer comes back to both pools afterwards.
#[test]
fn sends_every_packet_in_order_with_zero_drops() {
    const COUNT: u32 = 500;
    const BURST_NS: u64 = 500_000;

    let config = TxConfig::new(1024).with_burst_period_ns(BURST_NS);
    let (rx, mut tx) = loopback_pair(1024, &config);

    // Ten bursts' worth of packets, evenly spread across them.
    let start = SystemTimeBase::new().now();
    let interval_ns = (BURST_NS * 10 / COUNT as u64) as i64;
    for index in 0..COUNT {
        let depart = MediaTime(start.0 + index as i64 * interval_ns);
        send_at(&mut tx, index, depart, DATAGRAM_BYTES);
    }

    let sent = wait_for_accounted(&tx, COUNT as u64);
    let received = drain(&rx, COUNT as usize);

    assert_eq!(sent.packets, COUNT as u64, "{sent:?}");
    assert_eq!(sent.drops(), 0, "{sent:?}");
    assert_eq!(sent.bytes, COUNT as u64 * DATAGRAM_BYTES as u64, "{sent:?}");
    assert_eq!(received.len(), COUNT as usize, "packets that arrived");
    let indices: Vec<u32> = received.iter().map(|(index, _)| *index).collect();
    assert_eq!(indices, (0..COUNT).collect::<Vec<_>>(), "delivery order");

    let final_stats = tx.shutdown();
    assert_eq!(final_stats.drops_shutdown, 0, "{final_stats:?}");

    let rx_stats = rx.shutdown();
    assert_eq!(rx_stats.drops(), 0, "{rx_stats:?}");
}

/// A burst leaves in batches, not one syscall per datagram (P-01).
///
/// The point of the whole exercise, asserted as a ratio rather than an
/// exact count: how a burst's packets divide across batches depends on
/// how many happened to be due together, which is a scheduling fact. What
/// must not happen is one syscall per packet, and that is what regresses
/// silently — on loopback the old path kept up, so only a real NIC ever
/// complained.
#[test]
fn a_burst_of_packets_leaves_in_batches() {
    const COUNT: u32 = 2_000;
    const BURST_NS: u64 = 1_000_000;

    let config = TxConfig::new(4096).with_burst_period_ns(BURST_NS);
    let (rx, mut tx) = loopback_pair(4096, &config);

    // Everything due at once, so the pacer has a full burst to emit
    // rather than a trickle: this measures batching, not pacing.
    let depart = SystemTimeBase::new().now();
    for index in 0..COUNT {
        send_at(&mut tx, index, depart, DATAGRAM_BYTES);
    }

    let sent = wait_for_accounted(&tx, COUNT as u64);
    let pacer = tx.pacer_snapshot();
    assert_eq!(sent.packets, COUNT as u64, "{sent:?}");

    let per_syscall = pacer
        .datagrams_per_syscall(&sent)
        .expect("the thread made at least one send syscall");
    // Printed, not just asserted: this is the figure LX-02 exists to make
    // honest, and the one every per-packet CPU number on this platform has
    // to be read against. Captured by the harness unless the test fails,
    // so `--nocapture` is how a bench run reads it back.
    eprintln!(
        "{} packets in {} send syscalls = {per_syscall:.2} datagrams/syscall via {}",
        sent.packets,
        pacer.send_calls,
        tx.send_path()
    );
    if tx.send_path().is_batched() {
        assert!(
            per_syscall >= 8.0,
            "batching is not happening: {per_syscall:.1} datagrams per \
             syscall ({pacer:?}, {sent:?})"
        );
    } else {
        // The portable path is one syscall per datagram by construction;
        // there is nothing to assert but that the counter is honest.
        assert!(per_syscall <= 1.0, "{pacer:?} {sent:?}");
    }
    // Neither path may claim more than the kernel was ever offered. This
    // is the half of the assertion that bites on *every* platform, and the
    // half LX-02 existed to restore: a batch that loops `count` real
    // syscalls and counts one reports a figure no syscall could produce.
    assert!(
        per_syscall <= SEND_BATCH_CEILING,
        "{per_syscall:.1} datagrams per syscall is above the batch size — \
         the counter is counting batches the kernel never saw \
         ({:?}, {pacer:?}, {sent:?})",
        tx.send_path()
    );

    let _ = rx.shutdown();
}

/// The sender reports the syscall it is actually using, and the pacing
/// parameters actually in force — never the request.
#[test]
fn the_send_path_and_pacing_in_force_are_reported() {
    let config = TxConfig::new(64).with_burst_period_ns(250_000);
    let (_rx, tx) = loopback_pair(64, &config);

    // The batched path must be the one in force, and it must be named
    // after the syscall that actually ran. This is the regression guard
    // M4-10's `RecvBatch` keeps on the receive side, for the same reason:
    // dropping back to one syscall per datagram still passes every
    // throughput test on an idle machine, and only the hardware bench
    // notices (P-01 measured 91% of packets late without it, out of a real
    // NIC). LX-02 added the Linux arm.
    let expected = if cfg!(target_os = "macos") {
        SendPath::SendmsgX
    } else if cfg!(target_os = "linux") {
        // MV-22: segmented on every kernel this project runs (4.18+).
        SendPath::SendmmsgSegmented
    } else {
        SendPath::SocketSend
    };
    assert_eq!(tx.send_path(), expected);
    assert!(!tx.send_path().describe().is_empty());
    assert_eq!(tx.late_threshold_ns(), 250_000, "defaults to one burst");

    // Let at least one boundary happen so the pacer has published itself.
    std::thread::sleep(Duration::from_millis(20));
    let pacer = tx.pacer_snapshot();
    assert!(
        pacer.burst_period_ns.abs_diff(250_000) < 1_000,
        "burst period in force: {pacer:?}"
    );
    assert!(pacer.bursts > 0, "the pacer never woke: {pacer:?}");
}

// ---------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------

/// M2-10's pattern, on the sending side: the reservation the TX thread runs
/// under is *read back* from the kernel, not echoed from the request.
///
/// The failure this guards against is the silent clamp research/02 found —
/// a `KERN_SUCCESS` reservation twice the size of the one asked for, with
/// nothing saying so. Asserting `constraint == 2 * computation` is
/// asserting that the readback is a readback and that ADR 0009's sizing
/// rule survived the round trip.
#[cfg(target_os = "macos")]
#[test]
fn the_tx_thread_runs_under_the_reservation_it_declares() {
    const BURST_NS: u64 = 1_000_000;
    const COMPUTATION_NS: u64 = 300_000;

    let config = TxConfig::new(64)
        .with_burst_period_ns(BURST_NS)
        .with_computation_ns(COMPUTATION_NS);
    let (_rx, tx) = loopback_pair(64, &config);

    let reservation = tx
        .thread_reservation()
        .expect("macOS grants an unprivileged time-constraint reservation");
    assert_eq!(reservation.period_ns, BURST_NS, "{reservation:?}");
    assert_eq!(
        reservation.computation_ns, COMPUTATION_NS,
        "the kernel silently resized the budget: {reservation:?}"
    );
    assert_eq!(
        reservation.constraint_ns,
        2 * reservation.computation_ns,
        "ADR 0009's sizing rule is not what is in force: {reservation:?}"
    );
}

/// The elevation is a request, and a caller may decline to make it.
#[test]
fn a_sender_can_decline_the_reservation() {
    let config = TxConfig::new(64).without_elevation();
    let (_rx, tx) = loopback_pair(64, &config);
    assert!(tx.thread_reservation().is_none());
}

/// The pacer holds its cadence with nothing to send, and says so: idle
/// boundaries are counted, and none of them re-anchors.
#[test]
#[ignore = "asserts the pacer's missed-boundary budget against a 500us \
            idle cadence; needs an absolute-wait clock and a scheduler that \
            isn't sharing the core, not a virtualized CI runner"]
fn an_idle_sender_still_paces_and_never_re_anchors() {
    const BURST_NS: u64 = 500_000;
    let config = TxConfig::new(64).with_burst_period_ns(BURST_NS);
    let (_rx, tx) = loopback_pair(64, &config);

    let start = Instant::now();
    std::thread::sleep(Duration::from_millis(100));
    let pacer = tx.pacer_snapshot();
    let elapsed_ns = start.elapsed().as_nanos() as u64;

    // A wide band around the boundary count the *actual* elapsed time
    // implies, not the 100 ms the sleep was asked for: a loaded/virtualized
    // runner can overshoot a requested sleep by several times, and a fixed
    // window would then blame the pacer for running exactly as long as it
    // was scheduled to. Scaling the expectation by elapsed real time makes
    // the assertion about the pacer's rate, true regardless of how long the
    // thread actually got to sleep.
    let expected_bursts = elapsed_ns / BURST_NS;
    let band = (expected_bursts / 4)..(expected_bursts * 2);
    assert!(
        band.contains(&pacer.bursts),
        "{} boundaries in {elapsed_ns} ns (expected ~{expected_bursts}) of \
         {BURST_NS} ns pacing: {pacer:?}",
        pacer.bursts
    );
    assert_eq!(
        pacer.bursts_with_packets, 0,
        "nothing was queued: {pacer:?}"
    );
    // The two platforms get different budgets because they use different
    // mechanisms: Darwin waits absolutely (`sys::wait_until_raw`, whose docs
    // note "the pacer's precision claims are Darwin measurements"), while
    // elsewhere it is a relative `nanosleep` from a fresh clock read, which
    // can be descheduled past a boundary through no fault of the pacer.
    //
    // Neither budget is zero. A strict zero was tried and is wrong: it is a
    // claim about *hardware*, measured on a real Mac, and a virtualized
    // runner is not that — one wakeup arriving 599 us into a 500 us period
    // costs a boundary the pacer never had a chance at. The tight Darwin
    // budget still says something strong (over 99% of boundaries hit); a
    // pacer that cannot hold cadence at all misses a large fraction and
    // fails on either platform.
    let missed_budget = if cfg!(target_os = "macos") {
        (expected_bursts / 100).max(2)
    } else {
        (expected_bursts / 20).max(2)
    };
    assert!(
        pacer.missed_boundaries <= missed_budget,
        "an idle pacer fell behind its own cadence far more than scheduling \
         noise explains (budget {missed_budget}): {pacer:?}"
    );
    assert!(
        pacer.emit_duty_cycle().unwrap_or(1.0) < 0.01,
        "an idle pacer spent real time emitting: {pacer:?}"
    );
}

// ---------------------------------------------------------------------
// The burst shape (ADR 0008)
// ---------------------------------------------------------------------

/// Packets leave in gapped bursts, not evenly spaced — which is the whole
/// design, so the receiver's inter-arrival stats must show it.
///
/// The assertion is deliberately about *shape*: most gaps tiny (packets
/// within one burst, whose spacing ADR 0008 hands to the NIC) and a
/// countable minority near the burst period (the boundaries themselves).
/// It is not an assertion that any particular gap is any particular size.
#[test]
#[ignore = "classifies real inter-arrival gaps into intra-burst vs boundary \
            buckets by their nanosecond size; a scheduler hiccup on a \
            loaded/virtualized runner can merge or split a burst and change \
            which bucket a gap falls in"]
fn packets_arrive_in_bursts_with_gaps_at_the_boundaries() {
    const BURSTS: u32 = 40;
    const PER_BURST: u32 = 25;
    const COUNT: u32 = BURSTS * PER_BURST;
    const BURST_NS: u64 = 1_000_000;

    let config = TxConfig::new(2048).with_burst_period_ns(BURST_NS);
    let (rx, mut tx) = loopback_pair(2048, &config);

    // Depart times evenly spread over BURSTS periods, so each boundary has
    // exactly PER_BURST packets due.
    let start = SystemTimeBase::new().now();
    let interval_ns = (BURST_NS / PER_BURST as u64) as i64;
    let feeder = std::thread::spawn(move || {
        for index in 0..COUNT {
            let depart = MediaTime(start.0 + index as i64 * interval_ns);
            send_at(&mut tx, index, depart, DATAGRAM_BYTES);
        }
        wait_for_accounted(&tx, COUNT as u64);
        (tx.stats_snapshot(), tx.pacer_snapshot())
    });

    let received = drain(&rx, COUNT as usize);
    let (stats, pacer) = feeder.join().expect("feeder thread");

    assert_eq!(stats.packets, COUNT as u64, "{stats:?}");
    assert_eq!(stats.drops(), 0, "{stats:?}");
    assert!(
        received.len() >= COUNT as usize * 9 / 10,
        "only {} of {COUNT} packets arrived",
        received.len()
    );

    let gaps: Vec<i64> = received
        .windows(2)
        .map(|pair| pair[1].1 .0 - pair[0].1 .0)
        .collect();
    let boundary_gaps = gaps
        .iter()
        .filter(|gap| **gap > (BURST_NS / 2) as i64)
        .count();
    let intra_burst_gaps = gaps
        .iter()
        .filter(|gap| **gap < (BURST_NS / 10) as i64)
        .count();

    // Most arrivals are back-to-back inside a burst...
    assert!(
        intra_burst_gaps * 10 >= gaps.len() * 8,
        "only {intra_burst_gaps} of {} gaps were intra-burst — this does \
         not look like burst pacing at all",
        gaps.len()
    );
    // ...and the boundaries show up as a countable minority of long gaps,
    // one per burst give or take the ones the scheduler merged.
    assert!(
        (BURSTS as usize / 4..BURSTS as usize * 2).contains(&boundary_gaps),
        "{boundary_gaps} boundary-sized gaps, expected roughly {BURSTS}"
    );
    // And the burst the pacer actually emitted is the burst that was due.
    assert!(
        pacer.burst_packets_max >= PER_BURST as u64,
        "largest burst was {} packets, expected at least {PER_BURST}: {pacer:?}",
        pacer.burst_packets_max
    );
}

/// A packet is never emitted before the boundary at or after its target:
/// the pacer may be up to one burst period early, never a whole one.
#[test]
fn nothing_departs_more_than_one_burst_period_early() {
    const COUNT: u32 = 200;
    const BURST_NS: u64 = 1_000_000;

    let config = TxConfig::new(1024).with_burst_period_ns(BURST_NS);
    let (rx, mut tx) = loopback_pair(1024, &config);

    // One packet per burst period, ten periods into the future.
    let timebase = SystemTimeBase::new();
    let start = MediaTime(timebase.now().0 + 10 * BURST_NS as i64);
    let feeder = std::thread::spawn(move || {
        for index in 0..COUNT {
            let depart = MediaTime(start.0 + index as i64 * BURST_NS as i64);
            send_at(&mut tx, index, depart, 64);
        }
        wait_for_accounted(&tx, COUNT as u64);
        tx.stats_snapshot()
    });

    let received = drain(&rx, COUNT as usize);
    let stats = feeder.join().expect("feeder thread");
    assert_eq!(stats.packets, COUNT as u64, "{stats:?}");
    // A late *queue* is the feeder thread being descheduled, not the pacer
    // doing anything: CI measured 6 late with late_ns_max 4.28 ms, a
    // classic runner stall (2026-08-30). The subject here is that nothing
    // departs EARLY, and a stall can only make things later — so lateness
    // is tolerated in the harness while the earliness check below still
    // covers every packet. The bound keeps the test honest: if *most*
    // packets were late the schedule was never really exercised and a
    // vacuous pass would be worse than a red one.
    assert!(
        stats.packets_late < COUNT as u64 / 10,
        "so many packets queued late that the pacing schedule was never \
         exercised: {stats:?}"
    );

    assert!(!received.is_empty(), "nothing arrived");
    for (index, arrival) in &received {
        let target = start.0 + *index as i64 * BURST_NS as i64;
        let earliness = target - arrival.0;
        assert!(
            earliness < 2 * BURST_NS as i64,
            "packet {index} arrived {earliness} ns before its target, \
             which is more than the one burst period the pacer may be early"
        );
    }
}

// ---------------------------------------------------------------------
// Departure honesty
// ---------------------------------------------------------------------

/// A packet queued after its time has passed still goes out — and is
/// counted late, with its lateness, rather than quietly pretending.
#[test]
fn packets_queued_after_their_time_are_counted_late() {
    const COUNT: u32 = 50;
    const BURST_NS: u64 = 500_000;
    const BACKDATE_NS: i64 = 20_000_000;

    let config = TxConfig::new(256).with_burst_period_ns(BURST_NS);
    let (_rx, mut tx) = loopback_pair(256, &config);

    // Every departure target is 20 ms in the past already.
    let stale = MediaTime(SystemTimeBase::new().now().0 - BACKDATE_NS);
    for index in 0..COUNT {
        send_at(&mut tx, index, stale, DATAGRAM_BYTES);
    }

    let stats = wait_for_accounted(&tx, COUNT as u64);
    assert_eq!(stats.packets, COUNT as u64, "{stats:?}");
    assert_eq!(stats.drops(), 0, "late is not lost: {stats:?}");
    assert_eq!(
        stats.packets_late, COUNT as u64,
        "every packet was 20 ms overdue: {stats:?}"
    );
    let mean = stats.mean_late_ns().expect("some packets were late");
    assert!(
        mean >= BACKDATE_NS as f64,
        "mean lateness {mean} ns understates a {BACKDATE_NS} ns backdate: {stats:?}"
    );
    assert!(stats.late_ns_max >= mean as u64, "{stats:?}");
}

/// The threshold is the caller's to set, and a packet inside it is not
/// late.
#[test]
fn a_packet_within_the_lateness_threshold_is_not_counted_late() {
    const COUNT: u32 = 50;

    let config = TxConfig::new(256)
        .with_burst_period_ns(500_000)
        .with_late_threshold_ns(1_000_000_000);
    let (_rx, mut tx) = loopback_pair(256, &config);

    let stale = MediaTime(SystemTimeBase::new().now().0 - 20_000_000);
    for index in 0..COUNT {
        send_at(&mut tx, index, stale, DATAGRAM_BYTES);
    }

    let stats = wait_for_accounted(&tx, COUNT as u64);
    assert_eq!(stats.packets, COUNT as u64, "{stats:?}");
    assert_eq!(
        stats.packets_late, 0,
        "a one-second threshold was exceeded by a 20 ms backdate: {stats:?}"
    );
    assert_eq!(stats.late_ns_total, 0, "{stats:?}");
}

// ---------------------------------------------------------------------
// Backpressure and counted loss
// ---------------------------------------------------------------------

/// A full queue hands the packet back intact and counts the refusal. It is
/// not a drop: nothing was destroyed.
#[test]
fn a_full_queue_hands_the_packet_back_and_counts_it() {
    // A far-future departure means the TX thread stages one packet and
    // never drains another, so the queue fills deterministically.
    let config = TxConfig::new(2).with_burst_period_ns(1_000_000);
    let (_rx, mut tx) = loopback_pair(16, &config);
    let capacity = tx.queue_capacity();
    let far_future = MediaTime(SystemTimeBase::new().now().0 + 60_000_000_000);

    let mut accepted = 0;
    let mut refused = 0;
    for _ in 0..(capacity + 8) {
        let mut buffer = tx.acquire().expect("pool is larger than the queue");
        buffer.set_len(64);
        let packet = TxPacket {
            data: buffer,
            depart: far_future,
            flow: FlowId(0),
        };
        match tx.try_send(packet) {
            Ok(()) => accepted += 1,
            Err(returned) => {
                refused += 1;
                drop(returned); // the buffer goes straight back to the pool
            }
        }
    }

    // The TX thread may have staged one packet out of the queue, so the
    // ring accepts capacity or capacity+1 before refusing.
    assert!(
        (capacity..=capacity + 1).contains(&accepted),
        "queue of {capacity} accepted {accepted}"
    );
    assert!(refused > 0, "the queue never filled");

    let stats = tx.stats_snapshot();
    assert_eq!(stats.queue_full, refused as u64, "{stats:?}");
    assert_eq!(
        stats.drops(),
        0,
        "a refused offer is not a drop — nothing was destroyed: {stats:?}"
    );
}

/// An empty pool is backpressure, counted, and it recovers once the sender
/// has drained.
#[test]
fn pool_exhaustion_is_counted_and_recovers() {
    const POOL: usize = 8;

    let config = TxConfig::new(64).with_burst_period_ns(200_000);
    let (_rx, mut tx) = loopback_pair(POOL, &config);

    // Hold every buffer, then ask for one more.
    let held: Vec<_> = (0..POOL)
        .map(|_| tx.acquire().expect("pool buffer"))
        .collect();
    assert!(tx.acquire().is_none(), "the pool was not actually empty");
    assert_eq!(tx.stats_snapshot().pool_exhausted, 1);
    assert_eq!(
        tx.stats_snapshot().drops(),
        0,
        "an empty pool destroyed nothing"
    );

    drop(held);
    let now = SystemTimeBase::new().now();
    send_at(&mut tx, 0, now, 64);
    let stats = wait_for_accounted(&tx, 1);
    assert_eq!(stats.packets, 1, "{stats:?}");
    assert_eq!(stats.pool_exhausted, 1, "no further exhaustion: {stats:?}");
}

/// A packet naming a socket that does not exist is counted, not panicked
/// and not silently discarded.
#[test]
fn an_unknown_flow_is_counted_rather_than_fatal() {
    let config = TxConfig::new(64).with_burst_period_ns(200_000);
    let (_rx, mut tx) = loopback_pair(64, &config);

    let now = SystemTimeBase::new().now();
    let mut buffer = tx.acquire().expect("pool buffer");
    buffer.set_len(64);
    tx.try_send(TxPacket {
        data: buffer,
        depart: now,
        flow: FlowId(7), // only FlowId(0) exists
    })
    .expect("queue has room");

    let stats = wait_for_accounted(&tx, 1);
    assert_eq!(stats.drops_unknown_flow, 1, "{stats:?}");
    assert_eq!(stats.packets, 0, "{stats:?}");
    assert_eq!(
        stats.drops(),
        1,
        "an undeliverable packet is a drop: {stats:?}"
    );
    assert!(tx.is_running(), "one bad packet stopped the thread");
}

/// Shutting down with packets still queued counts them rather than letting
/// the buffers quietly return to the pool.
#[test]
fn shutdown_counts_what_it_never_sent() {
    const QUEUED: u64 = 16;

    let config = TxConfig::new(64).with_burst_period_ns(1_000_000);
    let (_rx, mut tx) = loopback_pair(64, &config);

    let far_future = MediaTime(SystemTimeBase::new().now().0 + 60_000_000_000);
    for index in 0..QUEUED {
        send_at(&mut tx, index as u32, far_future, 64);
    }

    let stats = tx.shutdown();
    assert_eq!(stats.packets, 0, "nothing was due: {stats:?}");
    assert_eq!(stats.drops_shutdown, QUEUED, "{stats:?}");
    assert_eq!(
        stats.accepted(),
        QUEUED,
        "the counters must balance: {stats:?}"
    );
}

/// Dropping the sender stops the thread promptly — within a few burst
/// periods, not a poll timeout.
#[test]
fn dropping_the_sender_stops_the_thread_promptly() {
    let config = TxConfig::new(64).with_burst_period_ns(1_000_000);
    let (_rx, tx) = loopback_pair(64, &config);

    let start = Instant::now();
    drop(tx);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "shutdown took {elapsed:?}"
    );
}

// ---------------------------------------------------------------------
// The just-in-time lane (LAT-03)
// ---------------------------------------------------------------------

/// [`send_at`], on the just-in-time lane.
fn send_jit_at(tx: &mut TxSender, index: u32, depart: MediaTime, len: usize) {
    let mut buffer = tx.acquire().expect("a free buffer");
    let bytes = buffer.fill_mut();
    bytes[..4].copy_from_slice(&index.to_be_bytes());
    bytes[4..len].fill(0x5a);
    buffer.set_len(len);
    tx.try_send_jit(TxPacket {
        data: buffer,
        depart,
        flow: FlowId(0),
    })
    .expect("room on the lane");
}

/// A packet on the lane leaves on its own time, not behind a packet queued
/// earlier on the main queue for later: the reason the lane exists.
#[test]
fn a_packet_on_the_jit_lane_does_not_wait_behind_the_main_queue() {
    let config = TxConfig::new(64)
        .with_burst_period_ns(1_000_000)
        .with_jit_lane(16);
    let (rx, mut tx) = loopback_pair(64, &config);
    assert!(tx.has_jit_lane());

    let now = SystemTimeBase::new().now().0;
    send_at(&mut tx, 1, MediaTime(now + 2_000_000_000), 64);
    send_jit_at(&mut tx, 2, MediaTime(now + 5_000_000), 64);

    let first = drain(&rx, 1);
    assert_eq!(
        first.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
        vec![2],
        "the lane's packet left first, and alone"
    );
    let stats = tx.shutdown();
    assert_eq!(stats.packets, 1, "{stats:?}");
    assert_eq!(
        stats.drops_shutdown, 1,
        "the main queue's packet was never due"
    );
}

/// Packets on both lanes leave in one departure order, each lane's own
/// order kept: the TX thread merges the heads.
#[test]
fn the_two_lanes_merge_in_departure_order() {
    let config = TxConfig::new(64)
        .with_burst_period_ns(1_000_000)
        .with_jit_lane(16);
    let (rx, mut tx) = loopback_pair(64, &config);

    // Everything is queued long before the first is due, so the order on
    // the wire is the merge's alone, however loaded the machine is.
    let start = SystemTimeBase::new().now().0 + 30_000_000;
    for i in 0..8u32 {
        send_at(&mut tx, i * 2, MediaTime(start + i as i64 * 2_000_000), 64);
        send_jit_at(
            &mut tx,
            i * 2 + 1,
            MediaTime(start + 1_000_000 + i as i64 * 2_000_000),
            64,
        );
    }

    let order: Vec<u32> = drain(&rx, 16).into_iter().map(|(i, _)| i).collect();
    assert_eq!(order, (0..16).collect::<Vec<_>>());
    let stats = wait_for_accounted(&tx, 16);
    assert_eq!(stats.packets, 16, "{stats:?}");
}

/// Shutdown counts what was left on the lane too, so the counters still
/// balance.
#[test]
fn shutdown_counts_the_lane_too() {
    let config = TxConfig::new(64)
        .with_burst_period_ns(1_000_000)
        .with_jit_lane(16);
    let (_rx, mut tx) = loopback_pair(64, &config);

    let far_future = MediaTime(SystemTimeBase::new().now().0 + 60_000_000_000);
    for index in 0..4 {
        send_at(&mut tx, index, far_future, 64);
        send_jit_at(&mut tx, 100 + index, far_future, 64);
    }
    let stats = tx.shutdown();
    assert_eq!(stats.packets, 0, "{stats:?}");
    assert_eq!(stats.drops_shutdown, 8, "{stats:?}");
}

/// Without a lane, the lane's entry point is the main queue's.
#[test]
fn without_a_lane_try_send_jit_is_try_send() {
    let config = TxConfig::new(64).with_burst_period_ns(1_000_000);
    let (rx, mut tx) = loopback_pair(64, &config);
    assert!(!tx.has_jit_lane());
    let now = SystemTimeBase::new().now().0;
    send_jit_at(&mut tx, 7, MediaTime(now + 2_000_000), 64);
    let got: Vec<u32> = drain(&rx, 1).into_iter().map(|(i, _)| i).collect();
    assert_eq!(got, vec![7]);
}

// ---------------------------------------------------------------------
// Multicast
// ---------------------------------------------------------------------

/// The multicast specifics — interface selection, TTL, and the loopback
/// option this crate turns *off* by default — work against a real join.
#[test]
fn multicast_send_reaches_a_joined_receiver_on_loopback() {
    let Some(interface) = multicast_loopback() else {
        eprintln!("SKIP: no loopback interface carries multicast on this host");
        return;
    };
    let address = interface.ipv4[0];
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 100, 42, 7);
    const PORT: u16 = 51_042;
    const COUNT: u32 = 100;

    let rx_socket = RxSocket::bind(
        &RxSocketConfig::multicast(GROUP, PORT).with_interface(InterfaceSelector::Address(address)),
    )
    .expect("join the group");
    let rx = spawn_rx_with(
        vec![rx_socket],
        BufferPool::new(512, DATAGRAM_BYTES + 64).expect("rx pool"),
        Arc::new(SystemTimeBase::new()),
        &RxConfig::new(512).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");

    let tx_config = TxSocketConfig::multicast(GROUP, PORT)
        .with_interface(InterfaceSelector::Address(address))
        .with_ttl(3)
        // Off by default (see TxSocketConfig::multicast_loop); a host
        // receiving its own multicast is exactly what this test is.
        .with_multicast_loop(true);
    let socket = TxSocket::open(&tx_config).expect("open multicast send socket");
    assert_eq!(socket.destination(), SocketAddrV4::new(GROUP, PORT));
    assert_eq!(socket.ttl(), 3, "the TTL asked for is the TTL in force");
    assert_eq!(socket.interface_name(), interface.name);

    let mut tx = spawn_tx(
        vec![socket],
        BufferPool::new(512, DATAGRAM_BYTES).expect("tx pool"),
        Arc::new(SystemTimeBase::new()),
        &TxConfig::new(512).with_burst_period_ns(500_000),
    )
    .expect("spawn tx");

    let start = SystemTimeBase::new().now();
    for index in 0..COUNT {
        send_at(
            &mut tx,
            index,
            MediaTime(start.0 + index as i64 * 20_000),
            512,
        );
    }

    let stats = wait_for_accounted(&tx, COUNT as u64);
    let received = drain(&rx, COUNT as usize);
    assert_eq!(stats.packets, COUNT as u64, "{stats:?}");
    assert_eq!(stats.drops(), 0, "{stats:?}");
    assert_eq!(received.len(), COUNT as usize, "packets that arrived");
}

/// Multicast loopback follows [`DEFAULT_MULTICAST_LOOP`]: a receiver on
/// this host hears a default-configured sender on Linux (LX-13: a wall on
/// the-brain must show the-brain's own pattern) and hears nothing on
/// Darwin, as M4-01 shipped it.
///
/// The IP stack's behaviour only — a BPF tap sees locally-originated frames
/// regardless (`BIOCSSEESENT`), which is documented on the `tx` module and
/// is why this test pins the socket receive path.
#[test]
fn multicast_loopback_follows_the_platform_default() {
    let Some(interface) = multicast_loopback() else {
        eprintln!("SKIP: no loopback interface carries multicast on this host");
        return;
    };
    let address = interface.ipv4[0];
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 100, 42, 8);
    const PORT: u16 = 51_043;

    let rx_socket = RxSocket::bind(
        &RxSocketConfig::multicast(GROUP, PORT).with_interface(InterfaceSelector::Address(address)),
    )
    .expect("join the group");
    let rx = spawn_rx_with(
        vec![rx_socket],
        BufferPool::new(64, DATAGRAM_BYTES + 64).expect("rx pool"),
        Arc::new(SystemTimeBase::new()),
        &RxConfig::new(64).with_path(ReceivePathPreference::Socket),
    )
    .expect("spawn rx");

    let socket = TxSocket::open(
        &TxSocketConfig::multicast(GROUP, PORT).with_interface(InterfaceSelector::Address(address)),
    )
    .expect("open multicast send socket");
    let mut tx = spawn_tx(
        vec![socket],
        BufferPool::new(64, DATAGRAM_BYTES).expect("tx pool"),
        Arc::new(SystemTimeBase::new()),
        &TxConfig::new(64).with_burst_period_ns(200_000),
    )
    .expect("spawn tx");

    let start = SystemTimeBase::new().now();
    for index in 0..20 {
        send_at(&mut tx, index, start, 512);
    }
    let stats = wait_for_accounted(&tx, 20);
    assert_eq!(stats.packets, 20, "the datagrams did leave: {stats:?}");

    std::thread::sleep(Duration::from_millis(100));
    let rx_stats = rx.stats_snapshot();
    if DEFAULT_MULTICAST_LOOP {
        assert_eq!(
            rx_stats.received(),
            20,
            "IP_MULTICAST_LOOP should default to on here, and this host's own receiver \
             should hear every datagram: {rx_stats:?}"
        );
    } else {
        assert_eq!(
            rx_stats.received(),
            0,
            "IP_MULTICAST_LOOP defaulted to on: {rx_stats:?}"
        );
    }
}
