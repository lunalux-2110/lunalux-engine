//! The layout and the sequence lock — the contract itself.
//!
//! `interfaces/ptp-shared-clock.md` is the prose; this module is the
//! encoding, and it is the authority. A field that moves here breaks a
//! compile on both sides, which is the whole reason writer and reader
//! share one module rather than mirroring each other (the same rule
//! `lunalux-node-service`'s `wire.rs` follows).

use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};

/// `LXPTPCLK`, as the eight bytes at offset 0.
///
/// Held as a `u64` so it can be stored once, atomically, *after* the rest
/// of the region is initialised — a reader that maps mid-creation sees
/// zero and reports "not running" rather than reading a half-built page
/// as a clock.
pub const MAGIC: u64 = u64::from_le_bytes(*b"LXPTPCLK");

/// The layout version. A second version is a second **file** (the version
/// is in the region's filename), never a reshaping of this one.
pub const VERSION: u32 = 1;

/// The region is one page. Nothing in it is near that size; the slack is
/// reserved and written as zeroes, so a later field costs no reader a
/// remap.
pub const REGION_LEN: usize = 4096;

/// Lock states, as the region spells them.
///
/// The same four [`lunalux_ptp`](https://docs.rs/) — the follower crate —
/// uses, encoded so that "more locked" is "larger" and an unknown value
/// from a newer writer degrades to [`LockState::Unlocked`] rather than to
/// a lock we do not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockState {
    /// No usable master yet.
    Unlocked,
    /// A step is being applied — the estimate is moving.
    Stepping,
    /// Stepped, converging.
    Settling,
    /// Locked, within the servo's bound.
    Locked,
}

impl LockState {
    /// The region's encoding.
    pub fn as_u32(self) -> u32 {
        match self {
            LockState::Unlocked => 0,
            LockState::Stepping => 1,
            LockState::Settling => 2,
            LockState::Locked => 3,
        }
    }

    /// Back from the region. Anything unknown is [`LockState::Unlocked`]:
    /// the safe direction for a value we cannot interpret is *no lock*.
    pub fn from_u32(value: u32) -> LockState {
        match value {
            1 => LockState::Stepping,
            2 => LockState::Settling,
            3 => LockState::Locked,
            _ => LockState::Unlocked,
        }
    }

    /// What a diagnostics surface calls it.
    pub fn name(self) -> &'static str {
        match self {
            LockState::Unlocked => "acquiring",
            LockState::Stepping => "stepping",
            LockState::Settling => "settling",
            LockState::Locked => "locked",
        }
    }
}

/// Which timestamping the host's follower actually got.
///
/// ADR 0030 §4: the mechanism is **displayed, not chosen** — one Rust
/// follower on both platforms, and what differs is where the packet was
/// stamped. macOS stamps in the kernel on the host CPU; Linux stamps at
/// the MAC, on the NIC's own PTP hardware clock, when the NIC has one.
///
/// It is in the region rather than only on the control channel because
/// the precision a reader may claim differs by two orders of magnitude
/// between them, and a reader already holding the clock should not have
/// to make an HTTP request to find out which one it is holding. The
/// contract reserved this byte for exactly this question
/// (`interfaces/ptp-shared-clock.md`, "Open until STABLE").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    /// A region written before this field existed, or by a newer writer
    /// using a value this build does not know. Not a claim either way —
    /// a reader that needs the answer asks the control channel.
    Unknown,
    /// Stamped by the kernel on the host CPU. Tens of microseconds.
    Software,
    /// Stamped by the NIC on its own PTP hardware clock.
    Hardware,
}

impl Mechanism {
    /// The region's encoding.
    pub fn as_u8(self) -> u8 {
        match self {
            Mechanism::Unknown => 0,
            Mechanism::Software => 1,
            Mechanism::Hardware => 2,
        }
    }

    /// Back from the region. Anything unrecognised is
    /// [`Mechanism::Unknown`]: the safe direction for a value we cannot
    /// interpret is *we do not know*, never the better of the two.
    pub fn from_u8(value: u8) -> Mechanism {
        match value {
            1 => Mechanism::Software,
            2 => Mechanism::Hardware,
            _ => Mechanism::Unknown,
        }
    }

    /// What a diagnostics surface calls it.
    pub fn name(self) -> &'static str {
        match self {
            Mechanism::Unknown => "unknown",
            Mechanism::Software => "software",
            Mechanism::Hardware => "hardware",
        }
    }
}

/// One published reading of the host's clock — everything the region
/// carries, as an ordinary value.
///
/// This is the whole of what crosses the process boundary on the hot
/// path. Anything a *person* needs (frequency trend, path delay, the
/// grandmaster's priority and class, the cross-domain scan) is the node
/// service's control channel, not this (ADR 0030 §6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PublishedClock {
    /// Raw host-clock instant the estimate is anchored at.
    pub anchor_raw_ns: u64,
    /// Grandmaster time at that instant.
    pub anchor_ptp_ns: i64,
    /// Rate of the disciplined clock against the raw host clock.
    pub freq_ppb: f64,
    /// Worst |offset| over the service's error window, nanoseconds.
    pub error_ns: u64,
    /// Raw host-clock instant of the last publish — *the service is
    /// alive*, never *the clock is good*.
    pub heartbeat_raw_ns: u64,
    /// How locked the follower is right now.
    pub state: LockState,
    /// Steps applied since the service started. The first is acquisition;
    /// any later one moved a running clock.
    pub steps: u32,
    /// Set once the follower has locked at least once. Before that,
    /// [`PublishedClock::estimate`] is the raw host clock and means
    /// nothing about PTP.
    pub ever_locked: bool,
    /// The grandmaster's EUI-64 in wire order, once one is selected.
    pub grandmaster: Option<[u8; 8]>,
    /// The PTP domain the follower is on.
    pub domain: u8,
    /// Where the timestamps behind this estimate were taken — displayed,
    /// never chosen (ADR 0030 §4).
    pub mechanism: Mechanism,
    /// The publishing process, for diagnosis only.
    pub writer_pid: u32,
}

impl PublishedClock {
    /// A region that has never locked: the identity map, honestly
    /// labelled.
    pub fn free_running(domain: u8) -> PublishedClock {
        PublishedClock {
            anchor_raw_ns: 0,
            anchor_ptp_ns: 0,
            freq_ppb: 0.0,
            error_ns: 0,
            heartbeat_raw_ns: 0,
            state: LockState::Unlocked,
            steps: 0,
            ever_locked: false,
            grandmaster: None,
            domain,
            mechanism: Mechanism::Unknown,
            writer_pid: 0,
        }
    }

    /// Grandmaster time at a raw host-clock instant.
    ///
    /// The affine map, spelled the same way the follower's own timebase
    /// spells it (`lunalux-ptp`'s `PtpSnapshot::estimate`) — these two
    /// arithmetic expressions must stay identical, because every RTP
    /// timestamp a migrated sender writes rests on them agreeing.
    pub fn estimate(&self, raw_ns: u64) -> i64 {
        let elapsed = raw_ns as f64 - self.anchor_raw_ns as f64;
        self.anchor_ptp_ns + (elapsed * (1.0 + self.freq_ppb / 1e9)) as i64
    }

    /// Whether this reading may be declared as `ts-refclk:ptp`.
    ///
    /// Locked *and* having been locked — ADR 0027 §5 in one method, so no
    /// consumer has to remember both halves.
    pub fn is_locked(&self) -> bool {
        self.ever_locked && self.state == LockState::Locked
    }
}

/// The mapped page, as Rust sees it.
///
/// Every field is atomic because two processes touch them, and the
/// ordering rules between them are [`ClockRegion::publish`] and
/// [`ClockRegion::read`] and nothing else.
#[repr(C)]
pub struct ClockRegion {
    magic: AtomicU64,
    version: AtomicU32,
    region_len: AtomicU32,
    seq: AtomicU64,
    anchor_raw_ns: AtomicU64,
    anchor_ptp_ns: AtomicI64,
    freq_bits: AtomicU64,
    error_ns: AtomicU64,
    heartbeat_raw_ns: AtomicU64,
    state: AtomicU32,
    steps: AtomicU32,
    ever_locked: AtomicU8,
    gm_valid: AtomicU8,
    gm_domain: AtomicU8,
    /// The byte `interfaces/ptp-shared-clock.md` reserved for the
    /// timestamping mechanism, and PTP-06 spent. Written as zero by every
    /// writer before it, which is exactly [`Mechanism::Unknown`].
    mechanism: AtomicU8,
    gm_identity: [AtomicU8; 8],
    writer_pid: AtomicU32,
}

/// How many spins on an unchanging odd sequence before the reader starts
/// looking at a clock instead of a counter.
///
/// Spinning is the right thing for the first microsecond and the wrong
/// thing after that, and the reader must not call `Instant::now()` on the
/// path it takes every time (this is read per packet).
const SPINS_BEFORE_WAITING: u32 = 1_000;

/// How long the sequence may sit at **one odd value** before the region
/// is called corrupt.
///
/// The failure this exists to catch is narrow and specific: a writer that
/// died between its two sequence stores, leaving `seq` odd forever, which
/// is the one way a seqlock never settles. Counting *retries* would be
/// the wrong test twice over — a reader losing several races to a busy
/// writer is unlucky rather than doomed, and a writer merely *preempted*
/// inside its update resumes on the scheduler's timescale, not the spin
/// loop's. So what is bounded is wall-clock time at one unchanged odd
/// value: 50 ms is two orders past any scheduling delay a publish can
/// suffer, and a dead writer's sequence never moves again however long
/// anyone waits.
const STUCK_FOR: std::time::Duration = std::time::Duration::from_millis(50);

impl ClockRegion {
    /// Whether the header is this crate's, and initialised.
    ///
    /// `Ok(())`, or the reason it is not.
    pub fn check(&self) -> Result<(), HeaderProblem> {
        // Acquire: everything the writer stored during initialisation is
        // visible to us once we have seen the magic it stored last.
        let magic = self.magic.load(Ordering::Acquire);
        if magic == 0 {
            return Err(HeaderProblem::Uninitialised);
        }
        if magic != MAGIC {
            return Err(HeaderProblem::NotOurs);
        }
        let version = self.version.load(Ordering::Relaxed);
        if version != VERSION {
            return Err(HeaderProblem::Version(version));
        }
        if self.region_len.load(Ordering::Relaxed) as usize != REGION_LEN {
            return Err(HeaderProblem::Length);
        }
        Ok(())
    }

    /// Writer side of the sequence lock.
    ///
    /// Odd sequence means *in flight*; readers spin past it. The two
    /// fences are what make the payload stores visible to a reader on
    /// another core between the two sequence stores — and the reason this
    /// works across processes at all is that the mapping is `MAP_SHARED`,
    /// so these are the same cache lines rather than copies.
    pub fn publish(&self, clock: &PublishedClock) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        self.anchor_raw_ns
            .store(clock.anchor_raw_ns, Ordering::Relaxed);
        self.anchor_ptp_ns
            .store(clock.anchor_ptp_ns, Ordering::Relaxed);
        self.freq_bits
            .store(clock.freq_ppb.to_bits(), Ordering::Relaxed);
        self.error_ns.store(clock.error_ns, Ordering::Relaxed);
        self.heartbeat_raw_ns
            .store(clock.heartbeat_raw_ns, Ordering::Relaxed);
        self.state.store(clock.state.as_u32(), Ordering::Relaxed);
        self.steps.store(clock.steps, Ordering::Relaxed);
        self.ever_locked
            .store(u8::from(clock.ever_locked), Ordering::Relaxed);
        match clock.grandmaster {
            Some(id) => {
                for (slot, byte) in self.gm_identity.iter().zip(id) {
                    slot.store(byte, Ordering::Relaxed);
                }
                self.gm_valid.store(1, Ordering::Relaxed);
            }
            None => self.gm_valid.store(0, Ordering::Relaxed),
        }
        self.gm_domain.store(clock.domain, Ordering::Relaxed);
        self.mechanism
            .store(clock.mechanism.as_u8(), Ordering::Relaxed);
        self.writer_pid.store(clock.writer_pid, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Refreshes the heartbeat alone, under the same lock.
    ///
    /// Separate from [`ClockRegion::publish`] because the service's loop
    /// runs twenty times a second and PTP samples arrive eight, and what
    /// a reader needs to know between samples is that the *service* is
    /// still there — not that the clock changed.
    pub fn beat(&self, raw_ns: u64) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        self.heartbeat_raw_ns.store(raw_ns, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Reader side. Retries while the writer is mid-update.
    ///
    /// `None` once the sequence has sat at one odd value for
    /// [`STUCK_SPINS`] — a writer that died between its two sequence
    /// stores, which is the one way this can never settle. Against a
    /// living writer it always terminates, because a living writer's
    /// sequence always moves.
    pub fn read(&self) -> Option<PublishedClock> {
        let mut stuck_at: Option<u64> = None;
        let mut spins: u32 = 0;
        let mut waiting_since: Option<std::time::Instant> = None;
        loop {
            let before = self.seq.load(Ordering::Acquire);
            if !before.is_multiple_of(2) {
                if stuck_at == Some(before) {
                    spins = spins.saturating_add(1);
                    if spins > SPINS_BEFORE_WAITING {
                        match waiting_since {
                            Some(since) if since.elapsed() > STUCK_FOR => return None,
                            Some(_) => {}
                            None => waiting_since = Some(std::time::Instant::now()),
                        }
                        // Past the first microsecond this is a scheduling
                        // problem, not a cache-line one: give the writer
                        // the core rather than burning it.
                        std::thread::yield_now();
                        continue;
                    }
                } else {
                    stuck_at = Some(before);
                    spins = 0;
                    waiting_since = None;
                }
                std::hint::spin_loop();
                continue;
            }
            stuck_at = None;
            spins = 0;
            waiting_since = None;
            let clock = PublishedClock {
                anchor_raw_ns: self.anchor_raw_ns.load(Ordering::Relaxed),
                anchor_ptp_ns: self.anchor_ptp_ns.load(Ordering::Relaxed),
                freq_ppb: f64::from_bits(self.freq_bits.load(Ordering::Relaxed)),
                error_ns: self.error_ns.load(Ordering::Relaxed),
                heartbeat_raw_ns: self.heartbeat_raw_ns.load(Ordering::Relaxed),
                state: LockState::from_u32(self.state.load(Ordering::Relaxed)),
                steps: self.steps.load(Ordering::Relaxed),
                ever_locked: self.ever_locked.load(Ordering::Relaxed) != 0,
                grandmaster: (self.gm_valid.load(Ordering::Relaxed) != 0).then(|| {
                    let mut id = [0u8; 8];
                    for (slot, cell) in id.iter_mut().zip(self.gm_identity.iter()) {
                        *slot = cell.load(Ordering::Relaxed);
                    }
                    id
                }),
                domain: self.gm_domain.load(Ordering::Relaxed),
                mechanism: Mechanism::from_u8(self.mechanism.load(Ordering::Relaxed)),
                writer_pid: self.writer_pid.load(Ordering::Relaxed),
            };
            std::sync::atomic::fence(Ordering::Acquire);
            if self.seq.load(Ordering::Acquire) == before {
                return Some(clock);
            }
        }
    }

    /// Zeroes the page and stamps the header, magic **last**.
    ///
    /// # Safety of the ordering
    ///
    /// The magic is the gate: a reader mapping a file this writer has
    /// created but not yet stamped loads zero and reports "not running".
    /// Storing it with `Release` after everything else, and loading it
    /// with `Acquire` in [`ClockRegion::check`], is what makes the rest of
    /// the header visible to whoever passes that gate.
    pub fn initialise(&self, domain: u8, writer_pid: u32) {
        self.seq.store(0, Ordering::Relaxed);
        self.publish(&PublishedClock {
            writer_pid,
            ..PublishedClock::free_running(domain)
        });
        self.version.store(VERSION, Ordering::Relaxed);
        self.region_len.store(REGION_LEN as u32, Ordering::Relaxed);
        self.magic.store(MAGIC, Ordering::Release);
    }

    /// Clears the magic, so a reader mapping this page after the service
    /// has gone sees "not running" even if the file outlives the unlink
    /// (a reader that mapped it earlier still holds the pages).
    pub fn retire(&self) {
        self.magic.store(0, Ordering::Release);
    }
}

/// Why a mapped page is not a clock this build can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderProblem {
    /// Created but not yet stamped — a race with a starting service.
    Uninitialised,
    /// Some other file entirely.
    NotOurs,
    /// A LunaLux clock of a version this build does not read.
    Version(u32),
    /// Right magic, wrong length.
    Length,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layout is the contract, and `interfaces/ptp-shared-clock.md`
    /// prints these numbers. A field silently changing size or order
    /// would be a second process reading one field as another — so pin
    /// every offset here rather than trusting the compiler's `repr(C)`
    /// to keep doing what it did yesterday.
    #[test]
    fn the_layout_matches_the_published_contract() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        let base = region as *const ClockRegion as usize;
        fn at<T>(base: usize, field: &T) -> usize {
            field as *const T as usize - base
        }

        assert_eq!(at(base, &region.magic), 0);
        assert_eq!(at(base, &region.version), 8);
        assert_eq!(at(base, &region.region_len), 12);
        assert_eq!(at(base, &region.seq), 16);
        assert_eq!(at(base, &region.anchor_raw_ns), 24);
        assert_eq!(at(base, &region.anchor_ptp_ns), 32);
        assert_eq!(at(base, &region.freq_bits), 40);
        assert_eq!(at(base, &region.error_ns), 48);
        assert_eq!(at(base, &region.heartbeat_raw_ns), 56);
        assert_eq!(at(base, &region.state), 64);
        assert_eq!(at(base, &region.steps), 68);
        assert_eq!(at(base, &region.ever_locked), 72);
        assert_eq!(at(base, &region.gm_valid), 73);
        assert_eq!(at(base, &region.gm_domain), 74);
        assert_eq!(at(base, &region.mechanism), 75);
        assert_eq!(at(base, &region.gm_identity), 76);
        assert_eq!(at(base, &region.writer_pid), 84);
        assert_eq!(std::mem::size_of::<ClockRegion>(), 88);
        assert!(std::mem::size_of::<ClockRegion>() <= REGION_LEN);
        // A page is page-aligned, so the struct's alignment is met by
        // construction — but only while it stays at or under eight.
        assert!(std::mem::align_of::<ClockRegion>() <= 8);
    }

    /// The magic is the eight bytes the contract prints, in that order.
    #[test]
    fn the_magic_reads_as_lxptpclk_on_disk() {
        assert_eq!(&MAGIC.to_le_bytes(), b"LXPTPCLK");
    }

    /// A page the writer has created but not stamped must read as "not
    /// running", never as a clock at the Unix epoch.
    #[test]
    fn a_zeroed_page_is_uninitialised_rather_than_a_clock() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        assert_eq!(region.check(), Err(HeaderProblem::Uninitialised));
    }

    /// Round-trip through the page, including the grandmaster — the one
    /// field that is optional and eight bytes wide.
    #[test]
    fn a_published_clock_reads_back_exactly() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        region.initialise(127, 4242);
        let clock = PublishedClock {
            anchor_raw_ns: 1_000,
            anchor_ptp_ns: 24_031_000_000_000,
            freq_ppb: 10_000.0,
            error_ns: 52_800,
            heartbeat_raw_ns: 2_000,
            state: LockState::Locked,
            steps: 1,
            ever_locked: true,
            grandmaster: Some([0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74]),
            domain: 127,
            mechanism: Mechanism::Hardware,
            writer_pid: 4242,
        };
        region.publish(&clock);
        assert_eq!(region.check(), Ok(()));
        assert_eq!(region.read(), Some(clock));
    }

    /// The mechanism byte is the one the contract reserved, and a region
    /// written before it existed must read as "unknown" rather than as
    /// either answer.
    ///
    /// Every writer up to PTP-06 stored a zero there, so this is not a
    /// hypothetical: a v1 region from yesterday's build is exactly the
    /// page this test describes, and a reader that took zero for
    /// "software" would be printing a precision claim it was never told.
    #[test]
    fn a_region_written_before_the_mechanism_existed_reads_as_unknown() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        region.initialise(127, 1);
        assert_eq!(
            region.read().expect("a settled region").mechanism,
            Mechanism::Unknown
        );
        // And a value from a writer newer than this build is unknown too,
        // never the better of the two we happen to know.
        assert_eq!(Mechanism::from_u8(200), Mechanism::Unknown);
        assert_eq!(Mechanism::from_u8(1), Mechanism::Software);
        assert_eq!(Mechanism::from_u8(2), Mechanism::Hardware);
        for m in [Mechanism::Unknown, Mechanism::Software, Mechanism::Hardware] {
            assert_eq!(Mechanism::from_u8(m.as_u8()), m);
        }
    }

    /// The reader's affine map must agree with the follower's to the
    /// nanosecond — every RTP timestamp a migrated sender writes is this
    /// expression.
    #[test]
    fn the_estimate_is_the_followers_affine_map() {
        let clock = PublishedClock {
            anchor_raw_ns: 1_000,
            anchor_ptp_ns: 24_031_000_000_000,
            freq_ppb: 10_000.0, // +10 ppm
            ..PublishedClock::free_running(127)
        };
        assert_eq!(clock.estimate(1_000), 24_031_000_000_000);
        assert_eq!(clock.estimate(1_000 + 1_000_000_000), 24_032_000_010_000);
    }

    /// An unknown state from a newer writer degrades to "no lock", never
    /// to a lock we cannot interpret (ADR 0027 §5).
    #[test]
    fn an_unknown_lock_state_degrades_to_unlocked() {
        assert_eq!(LockState::from_u32(99), LockState::Unlocked);
        assert_eq!(LockState::from_u32(3), LockState::Locked);
    }

    /// Locked-but-never-locked is not a lock. Both halves of ADR 0027 §5
    /// live in one method so no consumer has to remember the second.
    #[test]
    fn is_locked_needs_both_halves() {
        let mut clock = PublishedClock::free_running(127);
        clock.state = LockState::Locked;
        assert!(!clock.is_locked(), "never locked is not locked");
        clock.ever_locked = true;
        assert!(clock.is_locked());
        clock.state = LockState::Settling;
        assert!(!clock.is_locked(), "holdover is not locked");
    }

    /// A writer that died between its two sequence stores leaves `seq`
    /// odd forever. The reader must give up and say so rather than spin a
    /// sender's hot path to a stop.
    #[test]
    fn a_sequence_lock_left_odd_is_reported_rather_than_spun_on() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        region.initialise(127, 1);
        // Exactly what a crash mid-publish leaves behind.
        region.seq.store(7, Ordering::Release);
        let started = std::time::Instant::now();
        assert_eq!(region.read(), None);
        // It must give up promptly — a sender's hot path is on this
        // thread — but not before waiting out a merely preempted writer.
        assert!(started.elapsed() >= STUCK_FOR);
        assert!(started.elapsed() < STUCK_FOR * 20);
    }

    /// Retiring a region makes it unreadable to anyone who maps it
    /// afterwards, whatever the filesystem still shows.
    #[test]
    fn a_retired_region_stops_being_a_clock() {
        let bytes = [0u8; REGION_LEN];
        let region = unsafe { &*(bytes.as_ptr() as *const ClockRegion) };
        region.initialise(127, 1);
        assert_eq!(region.check(), Ok(()));
        region.retire();
        assert_eq!(region.check(), Err(HeaderProblem::Uninitialised));
    }

    /// The invariant the whole protocol exists for: no reader ever sees
    /// an anchor from one update against a frequency from the next.
    #[test]
    fn the_seqlock_never_hands_out_a_torn_snapshot() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        // A page on the heap rather than a mapping: the protocol is the
        // same, and this test is about the protocol. The *cross-process*
        // half is `tests/cross_process.rs`.
        struct Page(Box<[u8; REGION_LEN]>);
        unsafe impl Send for Page {}
        unsafe impl Sync for Page {}
        impl Page {
            fn region(&self) -> &ClockRegion {
                unsafe { &*(self.0.as_ptr() as *const ClockRegion) }
            }
        }

        let page = Arc::new(Page(Box::new([0u8; REGION_LEN])));
        page.region().initialise(127, 1);
        // One publish before the readers start, so the invariant below
        // holds from the first look rather than from the writer's first
        // scheduling slice — the freshly initialised state deliberately
        // names no grandmaster.
        page.region().publish(&PublishedClock {
            anchor_ptp_ns: 0,
            grandmaster: Some(0u64.to_le_bytes()),
            state: LockState::Locked,
            ever_locked: true,
            ..PublishedClock::free_running(127)
        });
        let stop = Arc::new(AtomicBool::new(false));
        let writer_page = Arc::clone(&page);
        let writer_stop = Arc::clone(&stop);
        let published = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let writer_published = Arc::clone(&published);
        let writer = std::thread::spawn(move || {
            let mut i = 0i64;
            while !writer_stop.load(Ordering::Acquire) {
                // A yield between publishes, and it is load-bearing.
                //
                // Without it this writer publishes as fast as one core
                // can, and on a many-core x86 box the two threads
                // ping-pong the cache line so hard that the reader
                // almost never gets a clean window: the-brain took
                // **605 seconds** for this test where an M4 Mac took
                // 2.8. That is a property of a writer running flat out
                // and not of the protocol — the real one publishes eight
                // times a second and beats twenty — so the fix is to
                // make the writer merely *fast* rather than pathological.
                // It still lands inside the reader's window constantly;
                // the counter below is what keeps that honest.
                std::thread::yield_now();
                writer_published.fetch_add(1, Ordering::Relaxed);
                // Every published snapshot obeys ptp == raw * 2 and
                // error == raw, so a mixture of two is detectable.
                writer_page.region().publish(&PublishedClock {
                    anchor_raw_ns: i as u64,
                    anchor_ptp_ns: i * 2,
                    freq_ppb: i as f64,
                    error_ns: i as u64,
                    heartbeat_raw_ns: i as u64,
                    state: LockState::Locked,
                    steps: 0,
                    ever_locked: true,
                    grandmaster: Some((i as u64).to_le_bytes()),
                    domain: 127,
                    mechanism: Mechanism::Hardware,
                    writer_pid: 1,
                });
                i += 1;
            }
        });
        let mut anchors = std::collections::HashSet::new();
        for _ in 0..200_000 {
            let clock = page.region().read().expect("a live writer always settles");
            anchors.insert(clock.anchor_raw_ns);
            assert_eq!(clock.anchor_ptp_ns, clock.anchor_raw_ns as i64 * 2);
            assert_eq!(clock.error_ns, clock.anchor_raw_ns);
            assert_eq!(
                clock.grandmaster,
                Some(clock.anchor_raw_ns.to_le_bytes()),
                "the eight-byte identity tore"
            );
        }
        stop.store(true, Ordering::Release);
        writer.join().unwrap();
        // A test where the writer never ran would pass this vacuously,
        // so assert that it did — but assert it as *the reader saw the
        // page change underneath it*, not as a publish rate. A rate is a
        // property of the machine: inside a full-suite run, with sixty
        // test processes on the cores, this writer got 25 publishes in
        // where on an idle machine it gets tens of thousands, and an
        // earlier version of this guard duly failed the gate. Distinct
        // anchors is the same question asked in a way a busy machine
        // cannot answer wrongly.
        assert!(
            published.load(Ordering::Relaxed) > 0,
            "the writer never ran"
        );
        assert!(
            anchors.len() > 1,
            "the reader only ever saw one anchor ({} publishes) — the page \
             never changed underneath it, so nothing here was concurrent",
            published.load(Ordering::Relaxed)
        );
    }
}
