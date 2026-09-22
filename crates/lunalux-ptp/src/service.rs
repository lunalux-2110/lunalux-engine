//! The follower as a running service, and the [`TimeBase`] over it.
//!
//! PTP-01 built a follower that locks and measured it. This is what turns
//! that into a clock the engine can actually send on: a background thread
//! that keeps the follower running, and a lock-free snapshot of its
//! affine estimate that `now()` reads on the hot path.
//!
//! # Why a seqlock and not a `Mutex`
//!
//! `timebase-trait.md` rule 1: `now()` is cheap and lock-light, because it
//! is called per packet on a sender's hot path. There is exactly one
//! writer (the follower thread, ~8 updates a second) and N readers, which
//! is the textbook case for a sequence lock: readers never block, never
//! write a cache line, and retry only if they happen to land inside the
//! writer's update. No external dependency, no allocation, no `unsafe`.
//!
//! # The one step, and why it is bounded
//!
//! Before the follower has ever locked, there is no grandmaster time to
//! report, so the estimate is the identity map and `now()` returns the raw
//! host clock — free-running, honestly reported as such. On the *first*
//! lock the anchor moves to grandmaster time, which is a step, and on this
//! bench a large one: the house grandmaster runs an ARB timescale whose
//! epoch is its own boot, about 25 000 s.
//!
//! **A media clock that steps under a running session is broken**, so that
//! step must happen before any session's epoch is taken. [`PtpService::
//! wait_for_lock`] exists for exactly that, and the pattern sender calls
//! it before it starts. After the first lock the estimate is only ever
//! slewed, except on a grandmaster change — which [`PtpSnapshot::steps`]
//! counts so a consumer can see that it happened rather than infer it from
//! a glitch.

use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_ptp_clock::{ClockWriter, PublishedClock};
use lunalux_timebase::{ClockQuality, ClockState, GrandmasterId, MediaTime, TimeBase};

use crate::follower::{DelayRespMatch, Follower, FollowerConfig, Stamp};
use crate::servo::{LockState, ServoConfig, TimestampQuality};
use crate::sys::PtpIo;
use crate::wire;

/// How the service is configured.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Media interface to follow on — never the management NIC (ADR 0020).
    pub interface: String,
    pub group: Ipv4Addr,
    pub domain: u8,
    pub match_mode: DelayRespMatch,
    pub delay_req_interval_s: f64,
    pub path_delay_filter_len: usize,
    /// Window over which the published error estimate is the worst
    /// |offset| seen. Five seconds is long enough to catch the wander and
    /// short enough that a recovering clock stops being punished for it.
    pub error_window: Duration,
}

impl ServiceConfig {
    /// The SMPTE ST 2059-2 defaults, on `interface`.
    pub fn smpte(interface: impl Into<String>) -> ServiceConfig {
        ServiceConfig {
            interface: interface.into(),
            group: wire::PRIMARY_GROUP,
            domain: wire::SMPTE_DEFAULT_DOMAIN,
            match_mode: DelayRespMatch::Strict,
            delay_req_interval_s: 0.25,
            path_delay_filter_len: 64,
            error_window: Duration::from_secs(5),
        }
    }
}

/// The affine estimate plus everything a consumer needs to judge it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PtpSnapshot {
    /// Raw host-clock instant the estimate is anchored at.
    pub anchor_raw_ns: u64,
    /// Grandmaster time at that instant.
    pub anchor_ptp_ns: i64,
    /// Rate of the virtual clock against the raw host clock.
    pub freq_ppb: f64,
    pub state: LockState,
    /// Worst |offset| over the configured window, nanoseconds.
    ///
    /// An error *bound*, not a reading: it is a max-hold, so it steps up
    /// when the clock has a bad moment and only comes down when that
    /// moment leaves the window. What a person watching a clock settle
    /// needs is [`PtpSnapshot::offset_now_ns`].
    pub error_ns: u64,
    /// The **latest** filtered offset from the master, signed
    /// nanoseconds — negative means this clock is behind.
    ///
    /// `None` until a tracking sample exists. Deliberately not set from a
    /// *stepped* sample: the size of an acquisition step is not a
    /// measurement of how good a clock is, and on this bench the first one
    /// is the grandmaster's ARB epoch against the host's uptime (PTP-02
    /// shipped that as a tracking error once, and it read as 2.9e15 ns).
    ///
    /// This is what ADR 0030 §8's "live offset from master and its trend
    /// over time" is about: a trend of `error_ns` is a trend of a
    /// max-hold, which cannot show settling or wander.
    pub offset_now_ns: Option<f64>,
    /// Steps applied since the service started. The first is the
    /// acquisition; any later one moved a running clock.
    pub steps: u32,
    /// Set once the follower has locked at least once — before that,
    /// `now()` is the raw host clock and means nothing about PTP.
    pub ever_locked: bool,
    /// Whether a grandmaster is being heard **right now**.
    ///
    /// This is what separates *holdover* from *settling*, and the two are
    /// not the same thing at all: holdover is the master having gone
    /// quiet and this clock coasting on its last estimate, while settling
    /// is the servo tracking a master that is right there and merely
    /// sitting outside the lock band. On macOS the band is 50 µs and
    /// PTP-01 measured the platform at ±50 µs, so a *healthy* clock
    /// crosses it all day — reporting that as "the master has gone quiet"
    /// makes the most opaque part of 2110 less legible rather than more
    /// (ADR 0030 §8), and PTP-04's page caught it doing exactly that.
    pub hears_master: bool,
    /// The filtered mean path delay to the grandmaster, nanoseconds, once
    /// a delay exchange has completed.
    ///
    /// Diagnostics only: the servo already has it, and a person asking
    /// "why is my offset what it is" cannot answer without it (ADR 0030
    /// §8). It is deliberately **not** in the shared region — it travels
    /// the node service's control channel, like everything else a page
    /// renders rather than a sender sends (ADR 0030 §6).
    pub path_delay_ns: Option<f64>,
}

impl PtpSnapshot {
    /// Grandmaster time at a raw host-clock instant.
    pub fn estimate(&self, raw_ns: u64) -> i64 {
        let elapsed = raw_ns as f64 - self.anchor_raw_ns as f64;
        self.anchor_ptp_ns + (elapsed * (1.0 + self.freq_ppb / 1e9)) as i64
    }
}

/// How much offset history the service keeps for a diagnostics surface.
///
/// ADR 0030 §8 asks for the live offset "and its trend over time", and a
/// trend is the service's to keep rather than a browser tab's: a page
/// that accumulated its own would lose it on every reload, collect
/// nothing while hidden, and draw a line whose samples were one second
/// apart at one end and four at the other. Thirty seconds at the Sync
/// rate is a couple of hundred points — enough to see a clock settle or
/// wander, small enough to hand over in a JSON reply.
const HISTORY_SECONDS: f64 = 30.0;

/// A sequence lock over the estimate. One writer, many readers.
#[derive(Debug)]
struct Shared {
    seq: AtomicU64,
    anchor_raw_ns: AtomicU64,
    anchor_ptp_ns: AtomicI64,
    /// `f64::to_bits`, because there is no `AtomicF64`.
    freq_bits: AtomicU64,
    state: AtomicU32,
    error_ns: AtomicU64,
    steps: AtomicU32,
    ever_locked: AtomicBool,
    /// Whether an Announce has been heard inside the announce timeout.
    /// Written once per loop pass rather than per sample, because its
    /// interesting transition — the master going quiet — is detected by
    /// a timeout and not by a message arriving.
    hears_master: AtomicBool,
    /// Path delay in nanoseconds as `f64::to_bits`, or `u64::MAX` for
    /// "no delay exchange has completed yet".
    path_delay_bits: AtomicU64,
    /// Latest filtered offset as `f64::to_bits`, or `u64::MAX` for "no
    /// tracking sample yet". The same sentinel as above rather than a
    /// NaN, because a NaN would compare unequal to itself and a reader
    /// checking for "no value" would get it wrong once in a while.
    offset_now_bits: AtomicU64,
    /// The grandmaster's EUI-64, published once a master is selected.
    gm: std::sync::Mutex<Option<GrandmasterId>>,
    /// Recent (raw host instant, signed offset) pairs, newest last.
    ///
    /// A `Mutex` and not the seqlock: this is the control plane's, read
    /// once a second by a page and never by anything sending a packet
    /// (conventions.md — locks are fine everywhere except the hot path).
    /// The lock is never held while anything slow happens.
    history: std::sync::Mutex<std::collections::VecDeque<(f64, f64)>>,
    /// Everything else the grandmaster's Announce says about itself —
    /// the control channel's half of ADR 0030 §8, which a diagnostics
    /// page renders and a sender never needs.
    master: std::sync::Mutex<Option<MasterDetails>>,
    stop: AtomicBool,
}

/// What a grandmaster says about itself, for a person to read.
///
/// ADR 0030 §8 makes this a first-class deliverable rather than a
/// nicety: PTP is the most opaque part of 2110, and "locked to what, on
/// which domain, how far away" is the question every operator has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterDetails {
    /// The grandmaster's EUI-64, RFC 7273 spelling.
    pub grandmaster: GrandmasterId,
    /// The port on the master this follower is listening to, EUI-64 plus
    /// port number, as a person would read it in a capture.
    pub source_port: String,
    pub priority1: u8,
    pub priority2: u8,
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub offset_scaled_log_variance: u16,
    pub steps_removed: u16,
    pub time_source: u8,
    /// Whether the master's timescale is PTP (TAI-traceable) or
    /// arbitrary. The bench grandmaster is arbitrary, and a sender must
    /// not imply traceability it does not have (PTP-01).
    pub arbitrary_timescale: bool,
}

fn state_to_u32(s: LockState) -> u32 {
    match s {
        LockState::Unlocked => 0,
        LockState::Stepping => 1,
        LockState::Settling => 2,
        LockState::Locked => 3,
    }
}

fn state_from_u32(v: u32) -> LockState {
    match v {
        1 => LockState::Stepping,
        2 => LockState::Settling,
        3 => LockState::Locked,
        _ => LockState::Unlocked,
    }
}

impl Shared {
    fn new() -> Shared {
        Shared {
            seq: AtomicU64::new(0),
            anchor_raw_ns: AtomicU64::new(0),
            anchor_ptp_ns: AtomicI64::new(0),
            freq_bits: AtomicU64::new(0f64.to_bits()),
            state: AtomicU32::new(0),
            error_ns: AtomicU64::new(0),
            steps: AtomicU32::new(0),
            ever_locked: AtomicBool::new(false),
            hears_master: AtomicBool::new(false),
            path_delay_bits: AtomicU64::new(u64::MAX),
            offset_now_bits: AtomicU64::new(u64::MAX),
            history: std::sync::Mutex::new(std::collections::VecDeque::new()),
            gm: std::sync::Mutex::new(None),
            master: std::sync::Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    /// Writer side. Odd sequence means "in flight"; readers spin past it.
    fn publish(&self, s: PtpSnapshot) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Release);
        // The fields are only valid between the two sequence writes, and
        // the fences are what make that true for a reader on another core.
        std::sync::atomic::fence(Ordering::Release);
        self.anchor_raw_ns.store(s.anchor_raw_ns, Ordering::Relaxed);
        self.anchor_ptp_ns.store(s.anchor_ptp_ns, Ordering::Relaxed);
        self.freq_bits
            .store(s.freq_ppb.to_bits(), Ordering::Relaxed);
        self.state.store(state_to_u32(s.state), Ordering::Relaxed);
        self.error_ns.store(s.error_ns, Ordering::Relaxed);
        self.steps.store(s.steps, Ordering::Relaxed);
        self.ever_locked.store(s.ever_locked, Ordering::Relaxed);
        self.hears_master.store(s.hears_master, Ordering::Relaxed);
        self.path_delay_bits.store(
            s.path_delay_ns.map(f64::to_bits).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.offset_now_bits.store(
            s.offset_now_ns.map(f64::to_bits).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        std::sync::atomic::fence(Ordering::Release);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Reader side. Retries while the writer is mid-update.
    fn read(&self) -> PtpSnapshot {
        loop {
            let before = self.seq.load(Ordering::Acquire);
            if !before.is_multiple_of(2) {
                std::hint::spin_loop();
                continue;
            }
            let snap = PtpSnapshot {
                anchor_raw_ns: self.anchor_raw_ns.load(Ordering::Relaxed),
                anchor_ptp_ns: self.anchor_ptp_ns.load(Ordering::Relaxed),
                freq_ppb: f64::from_bits(self.freq_bits.load(Ordering::Relaxed)),
                state: state_from_u32(self.state.load(Ordering::Relaxed)),
                error_ns: self.error_ns.load(Ordering::Relaxed),
                steps: self.steps.load(Ordering::Relaxed),
                ever_locked: self.ever_locked.load(Ordering::Relaxed),
                hears_master: self.hears_master.load(Ordering::Relaxed),
                path_delay_ns: match self.path_delay_bits.load(Ordering::Relaxed) {
                    u64::MAX => None,
                    bits => Some(f64::from_bits(bits)),
                },
                offset_now_ns: match self.offset_now_bits.load(Ordering::Relaxed) {
                    u64::MAX => None,
                    bits => Some(f64::from_bits(bits)),
                },
            };
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Acquire) == before {
                return snap;
            }
        }
    }
}

/// A running PTP follower.
///
/// Dropping it stops the thread and joins it, so a service cannot outlive
/// the socket it is following on.
pub struct PtpService {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl PtpService {
    /// Starts a follower on `cfg.interface`.
    ///
    /// macOS only, and deliberately so — see [`PtpTimeBase`] for why the
    /// Linux timestamping domains do not line up with the media clock yet.
    pub fn start(cfg: ServiceConfig) -> io::Result<PtpService> {
        PtpService::start_publishing(cfg, None)
    }

    /// Starts a follower that also publishes into `writer` — the shared
    /// region every other process on this machine reads (ADR 0030 §6).
    ///
    /// This is how the machine's PTP service runs. The writer is moved
    /// onto the follower thread, so the region is created before the
    /// first sample and unlinked when the thread ends: *the region exists
    /// exactly while a follower is behind it*, which is the whole of "is
    /// PTP on?" for every reader.
    pub fn start_publishing(
        cfg: ServiceConfig,
        writer: Option<ClockWriter>,
    ) -> io::Result<PtpService> {
        if !cfg!(target_os = "macos") {
            return Err(io::Error::other(
                "PtpService drives a media clock and only macOS's software \
                 timestamps share a domain with the engine's raw clock \
                 (see PtpTimeBase); on Linux use lunalux-ptpwatch to measure",
            ));
        }
        let shared = Arc::new(Shared::new());
        let worker = Arc::clone(&shared);
        // Open the sockets on *this* thread so a bad interface is an error
        // the caller gets, not a thread that dies quietly behind them.
        let run_cfg = crate::run::RunConfig {
            interface: cfg.interface.clone(),
            group: cfg.group,
            domain: cfg.domain,
            seconds: 0.0,
            quality: TimestampQuality::Software,
            servo: ServoConfig::for_quality(TimestampQuality::Software),
            match_mode: cfg.match_mode,
            delay_req_interval_s: cfg.delay_req_interval_s,
            path_delay_filter_len: cfg.path_delay_filter_len,
            warmup_samples: 0,
        };
        let mut io = crate::open_io(&run_cfg)?;
        let thread = thread::Builder::new()
            .name("lunalux-ptp".to_string())
            .spawn(move || follow(io.as_mut(), &cfg, &worker, writer.as_ref()))?;
        Ok(PtpService {
            shared,
            thread: Some(thread),
        })
    }

    /// A timebase reading this service's estimate.
    pub fn timebase(&self) -> PtpTimeBase {
        PtpTimeBase {
            shared: Arc::clone(&self.shared),
            host: lunalux_timebase::SystemTimeBase::new(),
        }
    }

    pub fn snapshot(&self) -> PtpSnapshot {
        self.shared.read()
    }

    pub fn grandmaster(&self) -> Option<GrandmasterId> {
        self.shared.gm.lock().ok().and_then(|g| g.clone())
    }

    /// The recent offset history as (seconds ago, signed offset in
    /// nanoseconds) pairs, oldest first.
    ///
    /// The ages are computed here rather than by the caller because this
    /// crate is the one that knows which clock the samples are stamped on
    /// — the raw host clock, host-wide on both platforms, the same fact
    /// the shared region rests on. A caller doing the subtraction would
    /// have to know that too, and would eventually get it wrong.
    ///
    /// A sample reading in the future would mean the two clocks were not
    /// the same one; it is clamped to zero rather than served as a
    /// negative age, because nothing can do anything useful with one.
    pub fn offset_history(&self) -> Vec<(f64, f64)> {
        use lunalux_timebase::TimeBase;

        let Some(now) = lunalux_timebase::SystemTimeBase::new().raw_clock_ns() else {
            return Vec::new();
        };
        let now = now as f64;
        self.shared
            .history
            .lock()
            .map(|history| {
                history
                    .iter()
                    .map(|(at, offset_ns)| (((now - at) / 1e9).max(0.0), *offset_ns))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Everything the grandmaster's Announce says about itself, for a
    /// diagnostics surface (ADR 0030 §8). The **control channel's** half
    /// of the clock: none of it is in the shared region, because none of
    /// it is needed to send a packet.
    pub fn master_details(&self) -> Option<MasterDetails> {
        self.shared.master.lock().ok().and_then(|m| m.clone())
    }

    /// Blocks until the follower reaches `Locked`, or `timeout` passes.
    ///
    /// This is how a caller avoids the acquisition step landing under a
    /// running session — take the lock first, take the session's epoch
    /// second. Returns whether it locked.
    pub fn wait_for_lock(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.shared.read().state == LockState::Locked {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.shared.read().state == LockState::Locked
    }
}

impl Drop for PtpService {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The follower loop, run on the service thread.
fn follow(io: &mut dyn PtpIo, cfg: &ServiceConfig, shared: &Shared, writer: Option<&ClockWriter>) {
    let identity = io.identity();
    let mut follower = Follower::new(FollowerConfig {
        domain: cfg.domain,
        identity,
        delay_req_interval_s: cfg.delay_req_interval_s,
        match_mode: cfg.match_mode,
        servo: ServoConfig::for_quality(TimestampQuality::Software),
        path_delay_filter_len: cfg.path_delay_filter_len,
        announce_timeout_s: 5.0,
    });

    let host = lunalux_timebase::SystemTimeBase::new();
    let mut buf = [0u8; 2_048];
    let mut steps = 0u32;
    let mut ever_locked = false;
    // (raw instant, |offset|) over the error window.
    let mut recent: std::collections::VecDeque<(f64, f64)> = std::collections::VecDeque::new();
    let window_ns = cfg.error_window.as_nanos() as f64;
    let mut published_gm: Option<GrandmasterId> = None;

    while !shared.stop.load(Ordering::Acquire) {
        // A short poll so `stop` is noticed promptly on shutdown.
        if io.wait(50).unwrap_or(false) {
            while let Ok(Some(got)) = io.recv(&mut buf) {
                let msg = &buf[..got.len];
                // A Sync we cannot stamp in the run's own domain is not a
                // weaker sample, it is one from another clock. Drop it.
                if !got.kernel_stamped && is_sync(msg) {
                    continue;
                }
                let at = Stamp {
                    ts_ns: got.ts_ns,
                    sched_ns: got.sched_ns,
                };
                if let Some(sample) = follower.on_message(at, msg) {
                    if sample.state == LockState::Locked {
                        ever_locked = true;
                    }
                    // Signed, unlike the bound below: "12 µs behind" and
                    // "12 µs ahead" are different facts about a clock and
                    // a person watching one settle wants both. `None` on a
                    // step, because the size of an acquisition step is not
                    // a measurement of how good a clock is.
                    let offset_now = (!sample.stepped).then_some(sample.filtered_offset_ns);
                    if let Ok(mut history) = shared.history.lock() {
                        if sample.stepped {
                            // A step is a discontinuity, and a line drawn
                            // across one would read as a clock that moved
                            // smoothly by however far it actually jumped.
                            history.clear();
                        } else {
                            history.push_back((sample.local_ns, sample.filtered_offset_ns));
                            let window = HISTORY_SECONDS * 1e9;
                            while history
                                .front()
                                .is_some_and(|(t, _)| sample.local_ns - t > window)
                            {
                                history.pop_front();
                            }
                        }
                    }
                    if sample.stepped {
                        steps = steps.saturating_add(1);
                        // A stepped sample's "offset" is the size of the
                        // step, not a tracking error, and on this bench
                        // the first one is enormous: the grandmaster's
                        // ARB epoch against a Mac's uptime came to 33
                        // days. Recording it would make the first five
                        // seconds of every locked run report an error of
                        // 2.9e15 ns — which is exactly what the first
                        // version of this printed.
                        recent.clear();
                    } else {
                        recent.push_back((sample.local_ns, sample.filtered_offset_ns.abs()));
                    }
                    while recent
                        .front()
                        .is_some_and(|(t, _)| sample.local_ns - t > window_ns)
                    {
                        recent.pop_front();
                    }
                    let error_ns =
                        recent.iter().fold(0.0_f64, |m, (_, e)| m.max(*e)).max(0.0) as u64;

                    // The follower's timestamping domain on macOS is the
                    // mach timebase, which is the same clock
                    // `SystemTimeBase` reads — the whole reason this
                    // backend is sound. `anchor_raw_ns` is therefore
                    // directly comparable to `raw_clock_ns()`.
                    let snapshot = PtpSnapshot {
                        anchor_raw_ns: sample.local_ns.max(0.0) as u64,
                        // Clamped at both ends, not just the top: the
                        // estimate is `i128` because a grandmaster on an
                        // arbitrary timescale can hand us anything, and a
                        // bare `as i64` on a wild value would wrap the
                        // media clock rather than pin it.
                        anchor_ptp_ns: follower
                            .estimate_ptp_ns(sample.local_ns)
                            .clamp(i64::MIN as i128, i64::MAX as i128)
                            as i64,
                        freq_ppb: follower.freq_ppb(),
                        state: sample.state,
                        error_ns,
                        steps,
                        ever_locked,
                        path_delay_ns: follower.path_delay_ns(),
                        offset_now_ns: offset_now,
                        hears_master: follower.master().is_some(),
                    };
                    shared.publish(snapshot);
                    // The same reading, into the page every other process
                    // on this machine reads (ADR 0030 §6). The region's
                    // seqlock is the in-process one lifted across the
                    // boundary; both are written from this one thread, so
                    // there is still exactly one writer.
                    if let Some(writer) = writer {
                        writer.publish(&published(
                            &snapshot,
                            shared.gm.lock().ok().and_then(|gm| gm.clone()).as_ref(),
                            host.raw_clock_ns().unwrap_or(snapshot.anchor_raw_ns),
                        ));
                    }
                }
            }
        }

        // The heartbeat is *the service is alive*, never *the clock is
        // good* — so it is refreshed every time round this loop rather
        // than only when a PTP sample arrives. A follower that has lost
        // its grandmaster is still a running service, and lock state is
        // what says the clock has gone bad.
        if let Some(writer) = writer {
            if let Some(raw) = host.raw_clock_ns() {
                writer.beat(raw);
            }
        }

        // Every pass, not only on a sample: the master going quiet is a
        // timeout, so nothing arrives to notice it.
        shared
            .hears_master
            .store(follower.master().is_some(), Ordering::Release);

        // Re-published when the identity *changes*, not only the first
        // time one appears. BMCA can elect a different grandmaster — after
        // an announce timeout, or because a better clock arrived — and a
        // page still naming the old one would be telling an operator a
        // clock they are not on. (`PtpSnapshot::steps` already counts the
        // step that comes with it; this is the other half of saying so.)
        let seen_gm = follower
            .master()
            .map(|master| GrandmasterId::format_eui64(master.grandmaster.0));
        if seen_gm.is_some()
            && published_gm.as_ref().map(|gm: &GrandmasterId| &gm.identity) != seen_gm.as_ref()
        {
            if let Some(master) = follower.master() {
                let gm = GrandmasterId {
                    version: "IEEE1588-2008".to_string(),
                    identity: GrandmasterId::format_eui64(master.grandmaster.0),
                    domain: Some(cfg.domain),
                };
                if let Ok(mut slot) = shared.gm.lock() {
                    *slot = Some(gm.clone());
                }
                if let Ok(mut slot) = shared.master.lock() {
                    *slot = Some(MasterDetails {
                        grandmaster: gm.clone(),
                        source_port: master.identity.to_string(),
                        priority1: master.announce.priority1,
                        priority2: master.announce.priority2,
                        clock_class: master.announce.clock_class,
                        clock_accuracy: master.announce.clock_accuracy,
                        offset_scaled_log_variance: master.announce.offset_scaled_log_variance,
                        steps_removed: master.announce.steps_removed,
                        time_source: master.announce.time_source,
                        arbitrary_timescale: master.timescale
                            == crate::follower::Timescale::Arbitrary,
                    });
                }
                published_gm = Some(gm);
            }
        }

        let now = io.sched_now_ns();
        follower.check_announce_timeout(now);
        if let Some(seq) = follower.delay_req_due(now) {
            let msg = follower.build_delay_req(seq);
            if let Ok(Some(t3)) = io.send_delay_req(&msg) {
                follower.on_delay_req_sent(seq, t3);
            }
        }
    }
}

/// The in-process snapshot as the shared region carries it.
///
/// One function, so the two sides of the boundary cannot drift: what the
/// region gets is a strict subset of what this service knows, and the
/// subset is "what an SDP needs" (`interfaces/ptp-shared-clock.md`).
fn published(
    snapshot: &PtpSnapshot,
    gm: Option<&GrandmasterId>,
    heartbeat_raw_ns: u64,
) -> PublishedClock {
    PublishedClock {
        anchor_raw_ns: snapshot.anchor_raw_ns,
        anchor_ptp_ns: snapshot.anchor_ptp_ns,
        freq_ppb: snapshot.freq_ppb,
        error_ns: snapshot.error_ns,
        heartbeat_raw_ns,
        state: match snapshot.state {
            LockState::Unlocked => lunalux_ptp_clock::LockState::Unlocked,
            LockState::Stepping => lunalux_ptp_clock::LockState::Stepping,
            LockState::Settling => lunalux_ptp_clock::LockState::Settling,
            LockState::Locked => lunalux_ptp_clock::LockState::Locked,
        },
        steps: snapshot.steps,
        ever_locked: snapshot.ever_locked,
        grandmaster: gm.and_then(|gm| parse_eui64(&gm.identity)),
        // Stamped by the writer from its own configuration; whatever is
        // put here is overwritten.
        domain: gm.and_then(|gm| gm.domain).unwrap_or(0),
        writer_pid: 0,
    }
}

/// RFC 7273's `7C-2E-0D-FF-FE-1B-A4-74` back to the eight bytes the
/// region carries.
fn parse_eui64(text: &str) -> Option<[u8; 8]> {
    let mut id = [0u8; 8];
    let mut parts = text.split('-');
    for slot in id.iter_mut() {
        *slot = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(id)
}

fn is_sync(msg: &[u8]) -> bool {
    wire::Header::parse(msg)
        .map(|h| h.message_type == wire::MessageType::Sync)
        .unwrap_or(false)
}

/// A [`TimeBase`] whose media time is the grandmaster's.
///
/// # Why this is macOS-only
///
/// The estimate maps *the host's raw monotonic clock* onto grandmaster
/// time, so the clock the follower stamps packets with and the clock
/// `raw_clock_ns()` reads must be the same one. On macOS they are:
/// `SO_TIMESTAMP_MONOTONIC` delivers mach ticks and `lunalux-timebase`
/// reads `mach_absolute_time`, so the two agree by construction (there is
/// a test).
///
/// On Linux they do not. Hardware timestamps arrive in the NIC's **PHC**
/// domain, which no `clock_gettime` reads; software timestamps arrive in
/// **`CLOCK_REALTIME`**, which is NTP-disciplined and which `research/01`
/// bans from media timing outright — while `lunalux-timebase`'s Linux
/// backend reads `CLOCK_MONOTONIC_RAW`. Bridging either into the media
/// clock is real work and is not this brief's (`mac-is-the-target`).
/// [`PtpService::start`] refuses rather than quietly serving a clock
/// built on a domain mismatch.
pub struct PtpTimeBase {
    shared: Arc<Shared>,
    host: lunalux_timebase::SystemTimeBase,
}

impl PtpTimeBase {
    pub fn snapshot(&self) -> PtpSnapshot {
        self.shared.read()
    }
}

impl TimeBase for PtpTimeBase {
    fn now(&self) -> MediaTime {
        let raw = self.host.raw_clock_ns().unwrap_or(0);
        let snap = self.shared.read();
        if !snap.ever_locked {
            // No grandmaster time to report yet. The raw host clock is
            // monotonic and honest, and `quality()` says FreeRunning so
            // nothing downstream mistakes it for PTP.
            return MediaTime(raw.min(i64::MAX as u64) as i64);
        }
        MediaTime(snap.estimate(raw))
    }

    fn quality(&self) -> ClockQuality {
        let snap = self.shared.read();
        let gm = self.shared.gm.lock().ok().and_then(|g| g.clone());
        let state = match snap.state {
            LockState::Locked => ClockState::Locked,
            // Settling or stepping *after* a lock is holdover: the
            // estimate is still the grandmaster's, coasting. Before the
            // first lock it is not the grandmaster's at all.
            _ if snap.ever_locked => ClockState::Holdover,
            _ => ClockState::FreeRunning,
        };
        let source = match &gm {
            Some(gm) => format!(
                "sw-ptp gm={} domain={}",
                gm.identity,
                gm.domain.unwrap_or(0)
            ),
            None => "sw-ptp (no master)".to_string(),
        };
        ClockQuality {
            state,
            est_error: snap
                .ever_locked
                .then(|| Duration::from_nanos(snap.error_ns)),
            source,
            // Only a clock that is actually disciplined names its
            // grandmaster. A free-running backend that named one would be
            // inviting a `ts-refclk:ptp=` it has not earned.
            grandmaster: match state {
                ClockState::Locked | ClockState::Holdover => gm,
                ClockState::FreeRunning => None,
            },
        }
    }

    fn raw_clock_ns(&self) -> Option<u64> {
        self.host.raw_clock_ns()
    }

    /// Deliberately not overridden beyond the host's: ADR 0014's wallclock
    /// is RTCP/NMOS only and stays `CLOCK_REALTIME`. PTP disciplines the
    /// *media* clock here and nothing else — ADR 0014 is untouched.
    fn wallclock_ns(&self) -> Option<u64> {
        self.host.wallclock_ns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seqlock must hand a reader a self-consistent snapshot even
    /// while a writer is hammering it — a torn one would put the media
    /// clock somewhere it never was.
    #[test]
    fn the_seqlock_never_hands_out_a_torn_snapshot() {
        let shared = Arc::new(Shared::new());
        let writer = Arc::clone(&shared);
        let stop = Arc::new(AtomicBool::new(false));
        let wstop = Arc::clone(&stop);
        let h = thread::spawn(move || {
            let mut i = 0i64;
            while !wstop.load(Ordering::Acquire) {
                // Every published snapshot obeys anchor_ptp == anchor_raw * 2.
                writer.publish(PtpSnapshot {
                    anchor_raw_ns: i as u64,
                    anchor_ptp_ns: i * 2,
                    freq_ppb: i as f64,
                    state: LockState::Locked,
                    error_ns: i as u64,
                    steps: 0,
                    ever_locked: true,
                    path_delay_ns: None,
                    offset_now_ns: None,
                    hears_master: true,
                });
                i += 1;
            }
        });
        for _ in 0..200_000 {
            let s = shared.read();
            assert_eq!(
                s.anchor_ptp_ns,
                s.anchor_raw_ns as i64 * 2,
                "torn snapshot: {s:?}"
            );
            assert_eq!(s.error_ns, s.anchor_raw_ns);
        }
        stop.store(true, Ordering::Release);
        h.join().unwrap();
    }

    /// The affine map is the follower's, and it must agree with it
    /// exactly — this is the arithmetic every RTP timestamp rests on.
    #[test]
    fn the_snapshot_estimates_grandmaster_time_affinely() {
        let snap = PtpSnapshot {
            anchor_raw_ns: 1_000,
            anchor_ptp_ns: 24_031_000_000_000,
            freq_ppb: 10_000.0, // +10 ppm
            state: LockState::Locked,
            error_ns: 0,
            steps: 1,
            ever_locked: true,
            path_delay_ns: None,
            offset_now_ns: None,
            hears_master: true,
        };
        assert_eq!(snap.estimate(1_000), 24_031_000_000_000);
        // One second of raw time later, 10 ppm ahead.
        assert_eq!(snap.estimate(1_000 + 1_000_000_000), 24_032_000_010_000);
    }

    /// Before the first lock the backend must not claim a grandmaster,
    /// however much a caller would like one — that is the whole of
    /// ADR 0027 §5 in one assertion.
    #[test]
    fn an_unlocked_service_reports_free_running_and_names_no_grandmaster() {
        let shared = Arc::new(Shared::new());
        let tb = PtpTimeBase {
            shared: Arc::clone(&shared),
            host: lunalux_timebase::SystemTimeBase::new(),
        };
        let q = tb.quality();
        assert_eq!(q.state, ClockState::FreeRunning);
        assert!(q.grandmaster.is_none());
        assert!(q.est_error.is_none());
        // And `now()` is still monotonic, because a sender may be running
        // on it already.
        let a = tb.now();
        let b = tb.now();
        assert!(b >= a);
    }

    /// The acquisition step is not a measurement of how good the clock
    /// is, and must never be reported as one. On this bench the first
    /// step is the grandmaster's ARB epoch against the host's uptime —
    /// days — and a run that reported that as its error would be
    /// unreadable for as long as the window held it.
    #[test]
    fn a_steps_magnitude_is_never_reported_as_the_clocks_error() {
        // The published error comes from `recent`, which the loop clears
        // on a step and does not push the stepped sample into. Model that
        // rule directly: the invariant is that a step contributes
        // nothing, however large it was.
        let mut recent: std::collections::VecDeque<(f64, f64)> = std::collections::VecDeque::new();
        let step_offset = 2.88e15_f64;
        // A step: clear, and do not record.
        recent.clear();
        // Then ordinary tracking samples.
        for i in 0..40 {
            recent.push_back((i as f64 * 125e6, 20_000.0));
        }
        let error_ns = recent.iter().fold(0.0_f64, |m, (_, e)| m.max(*e)) as u64;
        assert_eq!(error_ns, 20_000, "the step must not survive into the error");
        assert!(
            (error_ns as f64) < step_offset / 1e6,
            "reported error is still step-sized"
        );
    }

    /// Once locked with a master, the quality carries the identity the
    /// SDP will print — spelled RFC 7273's way, not the parser's.
    #[test]
    fn a_locked_service_names_its_grandmaster_in_rfc7273_spelling() {
        let shared = Arc::new(Shared::new());
        *shared.gm.lock().unwrap() = Some(GrandmasterId {
            version: "IEEE1588-2008".to_string(),
            identity: GrandmasterId::format_eui64([0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74]),
            domain: Some(127),
        });
        shared.publish(PtpSnapshot {
            anchor_raw_ns: 0,
            anchor_ptp_ns: 0,
            freq_ppb: 0.0,
            state: LockState::Locked,
            error_ns: 37_000,
            steps: 1,
            ever_locked: true,
            path_delay_ns: Some(21_500.0),
            offset_now_ns: Some(-12_400.0),
            hears_master: true,
        });
        let tb = PtpTimeBase {
            shared,
            host: lunalux_timebase::SystemTimeBase::new(),
        };
        let q = tb.quality();
        assert_eq!(q.state, ClockState::Locked);
        let gm = q.grandmaster.expect("a locked clock names its master");
        assert_eq!(gm.identity, "7C-2E-0D-FF-FE-1B-A4-74");
        assert_eq!(gm.domain, Some(127));
        assert_eq!(q.est_error, Some(Duration::from_nanos(37_000)));
        assert!(q.source.contains("7C-2E-0D-FF-FE-1B-A4-74"), "{}", q.source);
    }

    /// **The assumption the whole backend rests on.** The follower stamps
    /// packets with `SO_TIMESTAMP_MONOTONIC` (mach ticks, converted in
    /// `sys::darwin`) and `PtpTimeBase::now` maps them through
    /// `lunalux-timebase`'s raw clock. If those two ever stopped being the
    /// same clock, every RTP timestamp this brief produces would be wrong
    /// by their difference, silently. So: assert it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_followers_stamping_clock_is_the_engines_raw_clock() {
        use lunalux_timebase::SystemTimeBase;
        let host = SystemTimeBase::new();
        // Read both back to back, several times, and take the closest
        // pair — on a loaded machine any single pair can be preempted
        // between the two reads, and that gap is not a clock difference.
        let mut best = f64::MAX;
        for _ in 0..50 {
            let a = host.raw_clock_ns().expect("darwin exposes a raw clock") as f64;
            let b = crate::sys::darwin::raw_mach_ns();
            let c = host.raw_clock_ns().expect("darwin exposes a raw clock") as f64;
            // `b` was read between `a` and `c`, so if the clocks agree it
            // lies in [a, c]. The width of that bracket is the read cost.
            if b >= a && b <= c {
                best = best.min(c - a);
            }
        }
        assert!(
            best < 1_000_000.0,
            "the follower's mach reading never landed inside a back-to-back \
             bracket of the engine's raw clock — they are not the same clock"
        );
    }

    /// The identity the region carries must be the bytes the SDP's
    /// spelling came from — a round trip that silently lost a digit
    /// would have a sender naming a grandmaster that is not there.
    #[test]
    fn the_regions_grandmaster_bytes_round_trip_through_rfc7273_spelling() {
        let bytes = [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74];
        let spelled = GrandmasterId::format_eui64(bytes);
        assert_eq!(spelled, "7C-2E-0D-FF-FE-1B-A4-74");
        assert_eq!(parse_eui64(&spelled), Some(bytes));
        // And nothing else is accepted as an identity.
        assert_eq!(parse_eui64("7C-2E-0D-FF-FE-1B-A4"), None, "too short");
        assert_eq!(parse_eui64("7C-2E-0D-FF-FE-1B-A4-74-00"), None, "too long");
        assert_eq!(parse_eui64("not an identity"), None);
    }

    /// What crosses into the shared region is a strict subset of what
    /// this service knows — and the parts that cross must arrive
    /// unchanged, because a sender's RTP timestamps are this arithmetic.
    #[test]
    fn the_published_region_payload_carries_the_snapshot_faithfully() {
        let snapshot = PtpSnapshot {
            anchor_raw_ns: 1_234_567,
            anchor_ptp_ns: 24_031_000_000_000,
            freq_ppb: -3.25,
            state: LockState::Locked,
            error_ns: 52_800,
            steps: 1,
            ever_locked: true,
            // Diagnostics: deliberately *not* in the region (ADR 0030 §6).
            path_delay_ns: Some(21_500.0),
            offset_now_ns: Some(-12_400.0),
            hears_master: true,
        };
        let gm = GrandmasterId {
            version: "IEEE1588-2008".to_string(),
            identity: "7C-2E-0D-FF-FE-1B-A4-74".to_string(),
            domain: Some(127),
        };
        let published = published(&snapshot, Some(&gm), 9_876_543);

        assert_eq!(published.anchor_raw_ns, snapshot.anchor_raw_ns);
        assert_eq!(published.anchor_ptp_ns, snapshot.anchor_ptp_ns);
        assert_eq!(published.freq_ppb, snapshot.freq_ppb);
        assert_eq!(published.error_ns, snapshot.error_ns);
        assert_eq!(published.steps, snapshot.steps);
        assert!(published.ever_locked);
        assert_eq!(published.state, lunalux_ptp_clock::LockState::Locked);
        assert_eq!(published.heartbeat_raw_ns, 9_876_543);
        assert_eq!(
            published.grandmaster,
            Some([0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74])
        );
        assert_eq!(published.domain, 127);
        assert!(published.is_locked());

        // Both sides of the boundary must compute the same instant.
        assert_eq!(
            published.estimate(2_000_000),
            snapshot.estimate(2_000_000),
            "the region's affine map has drifted from the follower's"
        );
    }

    /// A service with no master yet must publish no identity — a region
    /// that named one would have a sender declaring `ts-refclk:ptp=` for
    /// a grandmaster nobody has heard from (ADR 0027 §5).
    #[test]
    fn a_region_with_no_master_names_no_grandmaster() {
        let snapshot = PtpSnapshot {
            anchor_raw_ns: 0,
            anchor_ptp_ns: 0,
            freq_ppb: 0.0,
            state: LockState::Unlocked,
            error_ns: 0,
            steps: 0,
            ever_locked: false,
            path_delay_ns: None,
            offset_now_ns: None,
            hears_master: false,
        };
        let published = published(&snapshot, None, 42);
        assert_eq!(published.grandmaster, None);
        assert!(!published.is_locked());
    }

    /// Losing the lock after having had one is holdover, not
    /// free-running: the estimate is still the grandmaster's, coasting.
    /// It keeps naming the master, because it is still that master's
    /// clock — what it must never do is claim `Locked`.
    #[test]
    fn losing_the_lock_becomes_holdover_rather_than_free_running() {
        let shared = Arc::new(Shared::new());
        *shared.gm.lock().unwrap() = Some(GrandmasterId {
            version: "IEEE1588-2008".to_string(),
            identity: "7C-2E-0D-FF-FE-1B-A4-74".to_string(),
            domain: Some(127),
        });
        shared.publish(PtpSnapshot {
            anchor_raw_ns: 0,
            anchor_ptp_ns: 0,
            freq_ppb: 0.0,
            state: LockState::Settling,
            error_ns: 900_000,
            steps: 1,
            ever_locked: true,
            path_delay_ns: Some(21_500.0),
            offset_now_ns: Some(-12_400.0),
            hears_master: true,
        });
        let tb = PtpTimeBase {
            shared,
            host: lunalux_timebase::SystemTimeBase::new(),
        };
        assert_eq!(tb.quality().state, ClockState::Holdover);
        assert!(tb.quality().grandmaster.is_some());
    }
}
