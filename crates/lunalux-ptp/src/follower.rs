//! The follower: master selection, the two-way delay exchange, and the
//! offset samples that come out of it.
//!
//! Follower-only, by ADR 0027 and by construction. There is no Announce
//! transmitter here, no BMCA participation, no `Sync` path and no
//! `Delay_Resp` path — the only message this type will ever put on a wire
//! is a `Delay_Req`, and [`Follower::delay_req_due`] is the only place it
//! asks for one. LunaLux disciplines itself to the house clock and never
//! claims to be one.

use std::collections::VecDeque;

use crate::servo::{DisciplinedClock, LockState, PiServo, ServoConfig, ServoUpdate};
use crate::wire::{
    self, Announce, ClockId, DelayResp, Header, MessageType, PortIdentity, PtpTimestamp,
};

/// How a `Delay_Resp` is matched to the `Delay_Req` it answers.
///
/// IEEE 1588 says a response belongs to us when its `requestingPortIdentity`
/// is our port and its `sequenceId` is our request's. [`Strict`] is that
/// rule, it is what `ptp4l` does, and it is this crate's default because
/// the bench grandmaster honours it — for *our* requests.
///
/// # Why the option exists
///
/// PTP-01 measured the bench grandmaster (Blackmagic 2110 IP Converter,
/// `7c:2e:0d:ff:fe:1b:a4:74`) answering two different followers on the
/// same host, same MAC, same domain, minutes apart:
///
/// | request | response `requestingPortIdentity` | response `sequenceId` |
/// |---|---|---|
/// | ours — `PTPv2`, `controlField` 1 | ours, correctly echoed | ours, correctly echoed |
/// | `ptp4l` — `PTPv2.1`, `controlField` 0 | `7c:2e:0d:ff:fe:1b:be:15` — a different device | the grandmaster's own running Sync counter |
///
/// So the converter's Delay_Resp is well-formed only for a request encoded
/// the 1588-2008 way. Against `ptp4l`'s 1588-2019-style request it emits a
/// response `ptp4l` then correctly discards, which is why `ptp4l` reaches
/// `UNCALIBRATED` against this grandmaster and stays there forever with no
/// offset samples — the state LX-01 §3 handed over. **It is not the ARB
/// timescale**, which is what `ptp4l`'s log points at and which costs us
/// nothing (see [`Timescale`]).
///
/// Which of the two differing fields the converter actually trips over was
/// not isolated: `ptp_minor_version 0` did not take effect through the
/// config file in the installed `ptp4l`, so the two encodings could not be
/// varied one at a time. Both fields are recorded above rather than one
/// being asserted as the cause.
///
/// [`Tolerant`] therefore exists for gear that mislabels responses to
/// *well-formed* requests, which this grandmaster does not. It is a
/// defensive setting, not the one the bench needs.
///
/// [`Strict`]: DelayRespMatch::Strict
/// [`Tolerant`]: DelayRespMatch::Tolerant
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelayRespMatch {
    /// Identity and sequence must both match. Spec-correct, and what the
    /// bench grandmaster honours — the default.
    Strict,
    /// Accept the first `Delay_Resp` from the selected master that arrives
    /// while exactly one of our requests is outstanding, whatever it
    /// claims to be answering.
    ///
    /// The ambiguity this trades away is real but bounded: with one
    /// request in flight at a time, the only way to mispair is for another
    /// follower's response to arrive inside our window, which adds that
    /// follower's path delay to ours. The minimum filter over path-delay
    /// samples removes it, because a mispaired sample can only ever look
    /// *longer* than a correctly paired one.
    Tolerant,
}

impl DelayRespMatch {
    pub fn name(self) -> &'static str {
        match self {
            DelayRespMatch::Strict => "strict",
            DelayRespMatch::Tolerant => "tolerant",
        }
    }
}

/// The two clocks a received message is stamped against.
///
/// They are not the same clock, and conflating them is the kind of mistake
/// that produces a confident wrong number. On Linux with hardware
/// timestamping, `ts_ns` is the **NIC's PHC** — a free-running counter
/// that no `clock_gettime` can read — while `sched_ns` is
/// `CLOCK_MONOTONIC`. On macOS both happen to be the mach timebase.
///
/// `ts_ns` is the only thing the servo ever sees. `sched_ns` drives the
/// things that merely need to happen roughly on time: when to send the
/// next Delay_Req, and when to decide a master has gone quiet.
#[derive(Debug, Clone, Copy)]
pub struct Stamp {
    /// The timestamping domain the packet's own stamp lives in.
    pub ts_ns: f64,
    /// A plain monotonic read, for timeouts and pacing.
    pub sched_ns: f64,
}

/// Which timescale the grandmaster says it is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timescale {
    /// PTP/TAI, traceable — the `ptpTimescale` flag is set.
    Ptp,
    /// Arbitrary: a free-running counter on an epoch of the device's own
    /// choosing. Legal in IEEE 1588 and what the bench grandmaster does.
    ///
    /// It costs us nothing, because we estimate a virtual clock rather
    /// than set the system one (see [`crate::servo`]) — but it must be
    /// reported, because a sender may not claim `ts-refclk:ptp` traceable
    /// to TAI on the strength of a clock that is not.
    Arbitrary,
}

impl Timescale {
    pub fn name(self) -> &'static str {
        match self {
            Timescale::Ptp => "PTP",
            Timescale::Arbitrary => "ARB",
        }
    }
}

/// What the follower is told before it starts.
#[derive(Debug, Clone)]
pub struct FollowerConfig {
    /// PTP domain. SMPTE ST 2059-2 ships 127.
    pub domain: u8,
    /// Our own port identity, normally derived from the interface's MAC.
    pub identity: PortIdentity,
    /// Mean seconds between Delay_Req transmissions. The standard wants
    /// this randomised around the mean so a room full of followers does
    /// not synchronise; [`Follower::delay_req_due`] does that.
    pub delay_req_interval_s: f64,
    pub match_mode: DelayRespMatch,
    pub servo: ServoConfig,
    /// How many recent path-delay measurements the median filter keeps.
    pub path_delay_filter_len: usize,
    /// Announces older than this mean the master is gone.
    pub announce_timeout_s: f64,
}

/// One offset sample: everything one completed measurement produced.
#[derive(Debug, Clone, Copy)]
pub struct OffsetSample {
    /// Local timestamp domain, nanoseconds — the instant the Sync arrived.
    pub local_ns: f64,
    /// Our estimate of grandmaster time minus the grandmaster's actual
    /// time at that instant. Positive means we are ahead.
    pub offset_ns: f64,
    /// After the servo's median filter.
    pub filtered_offset_ns: f64,
    /// The filtered one-way path delay in use.
    pub path_delay_ns: f64,
    /// The servo's *frequency estimate* — the integral term — in parts
    /// per billion. Deliberately not the instantaneous command, which
    /// also carries the proportional term's phase kick and so swings with
    /// the measurement noise: reporting that as "frequency" made a stable
    /// loop look like a 150 ppm oscillation.
    pub freq_ppb: f64,
    pub state: LockState,
    pub stepped: bool,
}

/// What the currently selected master looks like.
#[derive(Debug, Clone, Copy)]
pub struct MasterInfo {
    pub identity: PortIdentity,
    pub grandmaster: ClockId,
    pub announce: Announce,
    pub timescale: Timescale,
    /// Local instant of the most recent Announce.
    pub last_announce_ns: f64,
}

/// Counters that make a run auditable — every one of these is a thing that
/// went wrong or a thing that was skipped, and a measurement is only worth
/// as much as these are explicable.
#[derive(Debug, Clone, Copy, Default)]
pub struct FollowerStats {
    pub announce_rx: u64,
    pub sync_rx: u64,
    pub follow_up_rx: u64,
    pub delay_resp_rx: u64,
    pub delay_req_tx: u64,
    /// Messages on a domain we were not asked to follow.
    pub other_domain: u64,
    /// Messages from a port that is not the selected master.
    pub not_from_master: u64,
    /// `Delay_Resp` whose `requestingPortIdentity` was not ours. Against
    /// the bench grandmaster this equals `delay_resp_rx`, which is the
    /// finding.
    pub delay_resp_wrong_identity: u64,
    /// `Delay_Resp` whose `sequenceId` did not echo our request's.
    pub delay_resp_wrong_sequence: u64,
    /// `Delay_Resp` dropped because nothing was outstanding.
    pub delay_resp_unsolicited: u64,
    /// Sync messages dropped because no path delay was known yet.
    pub sync_without_path_delay: u64,
    /// Two-step Syncs still waiting for their Follow_Up when the next
    /// Sync arrived.
    pub follow_up_missing: u64,
    pub steps: u64,
}

/// A Sync waiting to be turned into an offset — either complete (one-step)
/// or waiting on its Follow_Up.
#[derive(Debug, Clone, Copy)]
struct PendingSync {
    sequence_id: u16,
    /// `t2`, local domain.
    rx_local_ns: f64,
    /// `t1` from the Sync's own originTimestamp, or `None` until the
    /// Follow_Up arrives.
    origin_ns: Option<i128>,
    /// Accumulated `correctionField`, nanoseconds.
    correction_ns: f64,
}

/// An outstanding Delay_Req.
#[derive(Debug, Clone, Copy)]
struct PendingDelayReq {
    sequence_id: u16,
    /// `t3`, local domain.
    tx_local_ns: f64,
}

/// The follower.
pub struct Follower {
    cfg: FollowerConfig,
    master: Option<MasterInfo>,
    pending_sync: Option<PendingSync>,
    pending_delay_req: Option<PendingDelayReq>,
    next_delay_req_seq: u16,
    next_delay_req_at_ns: Option<f64>,
    path_delays: VecDeque<f64>,
    path_delay_ns: Option<f64>,
    /// `t2 - t1` from the most recent completed Sync, and `t4 - t3` from
    /// the most recent answered Delay_Req. Path delay is half their sum,
    /// so one of each is needed and the two are measured up to one Sync
    /// interval apart — 125 ms here, over which even a 100 ppm clock
    /// error moves the pair by ~12 us. That is second-order against this
    /// grandmaster's own +-50 us emission jitter (M7-01), but it is the
    /// reason the minimum filter exists rather than a mean.
    forward_leg: Option<f64>,
    reverse_leg: Option<f64>,
    servo: PiServo,
    clock: DisciplinedClock,
    last_sample_local_ns: Option<f64>,
    stats: FollowerStats,
    /// A cheap deterministic jitter source for Delay_Req spacing. The
    /// standard wants randomisation, not cryptography, and a dependency on
    /// an RNG crate for this would not survive ADR 0003's smell test.
    jitter: u32,
}

impl Follower {
    pub fn new(cfg: FollowerConfig) -> Follower {
        let servo = PiServo::new(cfg.servo);
        Follower {
            path_delays: VecDeque::with_capacity(cfg.path_delay_filter_len.max(1)),
            jitter: u32::from(cfg.identity.clock.0[7]).wrapping_mul(2_654_435_761) | 1,
            cfg,
            master: None,
            pending_sync: None,
            pending_delay_req: None,
            next_delay_req_seq: 0,
            next_delay_req_at_ns: None,
            path_delay_ns: None,
            forward_leg: None,
            reverse_leg: None,
            servo,
            clock: DisciplinedClock::new(),
            last_sample_local_ns: None,
            stats: FollowerStats::default(),
        }
    }

    pub fn config(&self) -> &FollowerConfig {
        &self.cfg
    }

    pub fn stats(&self) -> FollowerStats {
        self.stats
    }

    pub fn master(&self) -> Option<&MasterInfo> {
        self.master.as_ref()
    }

    pub fn state(&self) -> LockState {
        self.servo.state()
    }

    pub fn path_delay_ns(&self) -> Option<f64> {
        self.path_delay_ns
    }

    /// The disciplined estimate of grandmaster time at a local instant.
    /// Meaningful only once [`Follower::state`] is locked — ADR 0027 §4's
    /// rule that we never declare a lock we do not have lives at the call
    /// site, not here.
    pub fn estimate_ptp_ns(&self, local_ns: f64) -> i128 {
        self.clock.estimate(local_ns)
    }

    pub fn freq_ppb(&self) -> f64 {
        self.clock.freq_ppb()
    }

    /// Feeds one received PTP message and the [`Stamp`] it arrived with.
    ///
    /// Returns a sample when this message completed a measurement, which
    /// only a Sync (or the Follow_Up that finishes one) can do.
    pub fn on_message(&mut self, at: Stamp, msg: &[u8]) -> Option<OffsetSample> {
        let header = Header::parse(msg)?;
        if header.domain != self.cfg.domain {
            self.stats.other_domain += 1;
            return None;
        }

        match header.message_type {
            MessageType::Announce => {
                self.on_announce(at.sched_ns, msg, &header);
                None
            }
            MessageType::Sync => self.on_sync(at.ts_ns, msg, &header),
            MessageType::FollowUp => self.on_follow_up(msg, &header),
            MessageType::DelayResp => {
                self.on_delay_resp(msg, &header);
                None
            }
            _ => None,
        }
    }

    /// Master selection. One master is expected on a SMPTE bench, so this
    /// is the dataset comparison of IEEE 1588 Table 12 reduced to what a
    /// follower needs: better `priority1`, then `clockClass`, then
    /// `clockAccuracy`, then `offsetScaledLogVariance`, then `priority2`,
    /// then the lower `clockIdentity` as the tiebreak. Lower wins
    /// throughout.
    /// `sched_ns` rather than the timestamping domain: Announce receipt is
    /// a seconds-scale liveness check, and on Linux the PHC domain is not
    /// readable on demand to compare against.
    fn on_announce(&mut self, sched_ns: f64, msg: &[u8], header: &Header) {
        let Some(announce) = Announce::parse(msg) else {
            return;
        };
        self.stats.announce_rx += 1;

        let timescale = if header.flags.ptp_timescale() {
            Timescale::Ptp
        } else {
            Timescale::Arbitrary
        };
        let candidate = MasterInfo {
            identity: header.source(),
            grandmaster: announce.grandmaster,
            announce,
            timescale,
            last_announce_ns: sched_ns,
        };

        let replace = match &self.master {
            None => true,
            Some(current) => {
                if current.identity == candidate.identity {
                    true
                } else {
                    let timed_out =
                        sched_ns - current.last_announce_ns > self.cfg.announce_timeout_s * 1e9;
                    timed_out || better(&candidate.announce, &current.announce)
                }
            }
        };

        if replace {
            let changed = self
                .master
                .as_ref()
                .map(|m| m.identity != candidate.identity)
                .unwrap_or(true);
            self.master = Some(candidate);
            if changed {
                // A different clock is a different timescale and a
                // different path. Nothing measured against the old one
                // carries over.
                self.pending_sync = None;
                self.pending_delay_req = None;
                self.path_delays.clear();
                self.path_delay_ns = None;
                self.forward_leg = None;
                self.reverse_leg = None;
                self.servo = PiServo::new(self.cfg.servo);
                self.clock = DisciplinedClock::new();
                self.last_sample_local_ns = None;
            }
        }
    }

    fn on_sync(&mut self, local_ns: f64, msg: &[u8], header: &Header) -> Option<OffsetSample> {
        if !self.is_from_master(header) {
            return None;
        }
        self.stats.sync_rx += 1;

        if self
            .pending_sync
            .as_ref()
            .is_some_and(|p| p.origin_ns.is_none())
        {
            self.stats.follow_up_missing += 1;
        }

        let origin = if header.flags.two_step() {
            None
        } else {
            wire::leading_timestamp(msg, header).map(PtpTimestamp::to_ns)
        };

        self.pending_sync = Some(PendingSync {
            sequence_id: header.sequence_id,
            rx_local_ns: local_ns,
            origin_ns: origin,
            correction_ns: header.correction_ns,
        });

        if origin.is_some() {
            self.complete_sync()
        } else {
            None
        }
    }

    fn on_follow_up(&mut self, msg: &[u8], header: &Header) -> Option<OffsetSample> {
        if !self.is_from_master(header) {
            return None;
        }
        self.stats.follow_up_rx += 1;
        let pending = self.pending_sync.as_mut()?;
        if pending.sequence_id != header.sequence_id || pending.origin_ns.is_some() {
            return None;
        }
        pending.origin_ns = Some(wire::leading_timestamp(msg, header)?.to_ns());
        pending.correction_ns += header.correction_ns;
        self.complete_sync()
    }

    /// The delay exchange's second half. `t4` is the master's receive
    /// instant for the request we sent at `t3`.
    fn on_delay_resp(&mut self, msg: &[u8], header: &Header) {
        if !self.is_from_master(header) {
            return;
        }
        let Some(body) = DelayResp::parse(msg) else {
            return;
        };
        self.stats.delay_resp_rx += 1;

        let Some(outstanding) = self.pending_delay_req else {
            self.stats.delay_resp_unsolicited += 1;
            return;
        };

        // Record what the standard match *would* have said, always — the
        // counters are how the mislabelling shows up in a report instead
        // of being quietly absorbed by the tolerant path.
        let identity_ok = body.requesting == self.cfg.identity;
        let sequence_ok = header.sequence_id == outstanding.sequence_id;
        if !identity_ok {
            self.stats.delay_resp_wrong_identity += 1;
        }
        if !sequence_ok {
            self.stats.delay_resp_wrong_sequence += 1;
        }
        if self.cfg.match_mode == DelayRespMatch::Strict && !(identity_ok && sequence_ok) {
            return;
        }

        let t4 = body.receive_timestamp.to_ns();
        let t3 = outstanding.tx_local_ns;
        self.pending_delay_req = None;

        // The reverse path: master time at t4 minus local time at t3. Both
        // epochs are arbitrary, so this is huge; only its sum with the
        // forward leg is small, and that sum is the path delay.
        let reverse_ns = t4 as f64 - t3 - header.correction_ns;
        self.reverse_leg = Some(reverse_ns);
        self.update_path_delay();
    }

    /// Path delay needs one leg from each direction. The forward leg is
    /// kept by the most recent completed Sync; this combines them.
    fn update_path_delay(&mut self) {
        let (Some(forward), Some(reverse)) = (self.forward_leg, self.reverse_leg) else {
            return;
        };
        // forward = t2 - t1 = offset + delay; reverse = t4 - t3 = delay - offset.
        let delay = (forward + reverse) / 2.0;
        // A negative or absurd path delay is a mispaired response or a
        // clock that moved between the legs. Dropping it is right: the
        // minimum filter below would otherwise be poisoned permanently by
        // one bad sample, which is the classic way a PTP client ends up
        // confidently wrong.
        if !delay.is_finite() || !(0.0..=100_000_000.0).contains(&delay) {
            return;
        }
        if self.path_delays.len() >= self.cfg.path_delay_filter_len.max(1) {
            self.path_delays.pop_front();
        }
        self.path_delays.push_back(delay);
        // Median, not minimum — and this one was learned the hard way.
        //
        // The textbook choice is the minimum: path delay has a hard lower
        // bound and queueing can only add to it, so the smallest recent
        // measurement is the least contaminated. That is right when the
        // contamination is queueing. On a software-timestamped Mac it is
        // not: PTP-01 measured the stamping noise as roughly symmetric,
        // and a running minimum over a sliding window is *piecewise
        // constant* — it holds a low outlier until that sample ages out,
        // then jumps. Every one of those jumps lands in the offset
        // undivided, because offset is computed against this value. It
        // showed up as plateaus in the offset series wide enough that the
        // 95th and 99th percentiles were the same number.
        //
        // A median moves smoothly and is still robust to outliers. The
        // cost is a high bias on a genuinely congested link, where the
        // one-sided argument does hold; this bench is not that, and a
        // sender would not be trusting this clock on a link that was.
        let mut sorted: Vec<f64> = self.path_delays.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        self.path_delay_ns = if sorted.is_empty() {
            None
        } else {
            Some(sorted[sorted.len() / 2])
        };
    }

    /// Turns the pending Sync into an offset sample, if we know enough.
    fn complete_sync(&mut self) -> Option<OffsetSample> {
        let pending = self.pending_sync?;
        let origin = pending.origin_ns?;
        self.pending_sync = None;

        // t1 corrected for any transparent clock's residence time.
        let t1 = origin as f64 + pending.correction_ns;
        let t2 = pending.rx_local_ns;
        self.forward_leg = Some(t2 - t1);
        self.update_path_delay();

        let Some(path_delay) = self.path_delay_ns else {
            self.stats.sync_without_path_delay += 1;
            return None;
        };

        // Master time at the instant the Sync reached us.
        let master_at_t2 = origin + (pending.correction_ns + path_delay) as i128;
        // How wrong our estimate of it was. This is the servo's error
        // signal, and it is small — the enormous epoch difference lives in
        // the clock's anchor, not here.
        let error_ns = (self.clock.estimate(t2) - master_at_t2) as f64;

        let interval_s = self
            .last_sample_local_ns
            .map(|prev| (t2 - prev) / 1e9)
            .unwrap_or(0.125);
        self.last_sample_local_ns = Some(t2);

        let ServoUpdate {
            filtered_offset_ns,
            freq_ppb,
            stepped_ns,
            state,
        } = self.servo.update(error_ns, interval_s);

        if stepped_ns.is_some() {
            self.stats.steps += 1;
            self.clock.reset(t2, master_at_t2);
        } else {
            self.clock.set_freq(t2, freq_ppb);
        }

        Some(OffsetSample {
            local_ns: t2,
            offset_ns: error_ns,
            filtered_offset_ns,
            path_delay_ns: path_delay,
            freq_ppb: self.servo.freq_ppb(),
            state,
            stepped: stepped_ns.is_some(),
        })
    }

    fn is_from_master(&mut self, header: &Header) -> bool {
        match &self.master {
            Some(m) if m.identity == header.source() => true,
            _ => {
                self.stats.not_from_master += 1;
                false
            }
        }
    }

    /// Whether it is time to send a Delay_Req, and with what sequence
    /// number. Returns `None` until a master is selected — a follower with
    /// no master has nobody to ask.
    ///
    /// `sched_ns` is [`Stamp::sched_ns`], not the timestamping domain.
    ///
    /// The interval is randomised over [0.5, 1.5] of the configured mean,
    /// as the standard requires, so that a rack of followers does not
    /// converge on the same instant and beat on the grandmaster together.
    pub fn delay_req_due(&mut self, sched_ns: f64) -> Option<u16> {
        self.master.as_ref()?;
        if let Some(at) = self.next_delay_req_at_ns {
            if sched_ns < at {
                return None;
            }
        }
        // One request in flight at a time: the tolerant match depends on
        // it, and a follower gains nothing from pipelining them. If the
        // previous one was never answered, abandon it here rather than
        // wedging the exchange forever waiting.
        self.pending_delay_req = None;

        let seq = self.next_delay_req_seq;
        self.next_delay_req_seq = self.next_delay_req_seq.wrapping_add(1);
        self.jitter = self
            .jitter
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let frac = (self.jitter >> 8) as f64 / 16_777_216.0;
        let interval = self.cfg.delay_req_interval_s * (0.5 + frac);
        self.next_delay_req_at_ns = Some(sched_ns + interval * 1e9);
        Some(seq)
    }

    /// Builds the Delay_Req the caller should transmit.
    pub fn build_delay_req(&self, sequence_id: u16) -> [u8; wire::DELAY_REQ_LEN] {
        wire::build_delay_req(self.cfg.domain, self.cfg.identity, sequence_id)
    }

    /// Records that the Delay_Req went out, with the instant it left in
    /// the **timestamping** domain ([`Stamp::ts_ns`]) — `t3`. On Linux with hardware transmit timestamping this is the
    /// NIC's own stamp read back from the error queue; on macOS, where
    /// there is no transmit timestamping at all, it is a clock read either
    /// side of `sendto`, and the width of that read is a floor on the
    /// achievable accuracy.
    pub fn on_delay_req_sent(&mut self, sequence_id: u16, tx_local_ns: f64) {
        self.stats.delay_req_tx += 1;
        self.pending_delay_req = Some(PendingDelayReq {
            sequence_id,
            tx_local_ns,
        });
    }

    /// Drops the master if its Announces have stopped.
    pub fn check_announce_timeout(&mut self, sched_ns: f64) -> bool {
        let Some(master) = &self.master else {
            return false;
        };
        if sched_ns - master.last_announce_ns > self.cfg.announce_timeout_s * 1e9 {
            self.master = None;
            self.pending_sync = None;
            self.pending_delay_req = None;
            self.path_delays.clear();
            self.path_delay_ns = None;
            self.servo = PiServo::new(self.cfg.servo);
            self.clock = DisciplinedClock::new();
            self.last_sample_local_ns = None;
            return true;
        }
        false
    }
}

/// IEEE 1588 Table 12's dataset comparison, reduced to the fields that
/// order two grandmasters. Lower wins at every level.
fn better(a: &Announce, b: &Announce) -> bool {
    (
        a.priority1,
        a.clock_class,
        a.clock_accuracy,
        a.offset_scaled_log_variance,
        a.priority2,
        a.grandmaster,
    ) < (
        b.priority1,
        b.clock_class,
        b.clock_accuracy,
        b.offset_scaled_log_variance,
        b.priority2,
        b.grandmaster,
    )
}
