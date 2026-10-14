//! The control loop: a PI servo, and the virtual clock it steers.
//!
//! # We discipline a clock of our own, never the operating system's
//!
//! Every general-purpose PTP daemon exists to drag the *system* clock onto
//! the grandmaster, through `clock_adjtime` or a NIC's PHC. LunaLux does
//! neither, for three independent reasons, and the whole shape of this
//! module follows from it:
//!
//! - macOS has no PHC and no supported way for an application to slew the
//!   system clock (ADR 0027). There is nothing to discipline.
//! - `research/01` banned NTP-disciplined clocks from media timing, and
//!   M7-01 watched that ban bite a real measurement. Writing PTP into the
//!   same clock `ntpd` is slewing would recreate the problem.
//! - The bench grandmaster runs an **arbitrary (ARB) timescale** — its
//!   "time" is a free-running counter since it booted, about 24 000 s when
//!   PTP-01 measured it, not TAI. A daemon that tried to set the system
//!   clock from it would step the box back to 1970. `ptp4l` says
//!   "foreign master not using PTP timescale" for exactly this reason.
//!
//! So [`DisciplinedClock`] is an *estimator*: an affine map from the local
//! monotonic timestamp domain (mach ticks on Darwin, the NIC's PHC on
//! Linux) onto the grandmaster's timescale, whatever that timescale
//! happens to mean. Nothing outside this process is modified, no
//! privilege is needed for it, and ARB becomes a label we report rather
//! than a problem we have.

/// How good the timestamps feeding the servo are, which is the single
/// biggest determinant of how hard it may be driven.
///
/// This is not cosmetic. Hardware stamps are taken at the MAC and carry
/// tens of nanoseconds of noise; a software stamp is taken in the kernel's
/// receive path after the packet has queued behind whatever else the
/// machine was doing, and M7-01 measured that noise at **83 µs p99 through
/// BPF and 356 µs p99 through the socket** on an idle Mac. A loop tuned
/// for the first will chase the second's noise into the ground.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampQuality {
    /// Stamped by the NIC (Linux `SOF_TIMESTAMPING_*_HARDWARE`).
    Hardware,
    /// Stamped by the kernel on the host CPU (Darwin
    /// `SO_TIMESTAMP_MONOTONIC`, Linux `SOF_TIMESTAMPING_*_SOFTWARE`).
    Software,
}

impl TimestampQuality {
    pub fn name(self) -> &'static str {
        match self {
            TimestampQuality::Hardware => "hardware",
            TimestampQuality::Software => "software",
        }
    }
}

/// Where the loop is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// No usable offset sample yet — no master, or the delay exchange has
    /// not completed once.
    Unlocked,
    /// A step was just applied; the loop restarts from it.
    Stepping,
    /// Running, but the offset has not stayed inside the lock band long
    /// enough to claim a lock — or it did, and has since left the wider
    /// unlock band.
    Settling,
    /// `lock_run` consecutive samples lay within `lock_threshold_ns`, and
    /// none since has gone past `unlock_threshold_ns`.
    Locked,
}

impl LockState {
    pub fn name(self) -> &'static str {
        match self {
            LockState::Unlocked => "UNLOCKED",
            LockState::Stepping => "STEPPING",
            LockState::Settling => "SETTLING",
            LockState::Locked => "LOCKED",
        }
    }

    pub fn is_locked(self) -> bool {
        matches!(self, LockState::Locked)
    }
}

/// Servo tuning. The defaults come from [`TimestampQuality`]; a caller can
/// override any of it, and the tool does so from the command line, because
/// "what gains does software timestamping actually want" is one of the
/// questions PTP-01 exists to answer.
#[derive(Debug, Clone, Copy)]
pub struct ServoConfig {
    /// Proportional gain once tracking, dimensionless (applied to
    /// offset/interval).
    pub kp: f64,
    /// Integral gain once tracking, dimensionless.
    pub ki: f64,
    /// Proportional gain while acquiring.
    pub acquire_kp: f64,
    /// Integral gain while acquiring.
    pub acquire_ki: f64,
    /// Median pre-filter length while acquiring. Shorter than the
    /// tracking filter, and it has to be: filter group delay and loop
    /// bandwidth are not independent choices. See [`ServoConfig::stable`].
    pub acquire_median_len: usize,
    /// Samples after a step during which the acquisition gains apply.
    ///
    /// A single gain cannot serve both jobs. Pulling in an unknown
    /// frequency error wants a loop fast enough to converge in seconds;
    /// holding a clock steady afterwards wants one slow enough not to
    /// follow the measurement noise. Running fast then slow is how a
    /// 45-second bench run can both converge and report a steady-state
    /// number that means something — and the project's runs are 45
    /// seconds by standing rule.
    pub acquire_samples: u64,
    /// Offsets at or beyond this are corrected by stepping the estimate
    /// rather than slewing to it. The first sample always steps.
    pub step_threshold_ns: f64,
    /// The band a clock must hold, for `lock_run` samples, to claim a lock.
    pub lock_threshold_ns: f64,
    /// The band a locked clock must leave to lose the lock. Never narrower
    /// than `lock_threshold_ns`; equal to it means no hysteresis.
    ///
    /// Without this gap the label is a comparator on a noisy signal, and
    /// it chatters. PTP-07 is the bench finding: the Mac's offset wanders
    /// across a threshold set inside its own noise, and before this field
    /// existed one filtered sample past it dropped the page from LOCKED to
    /// SETTLING — every few seconds, on a clock that was fine.
    ///
    /// The hysteresis is in *amplitude*, not in a count of out-of-band
    /// samples, and that is decided by the median filter. The servo acts
    /// on a median of 31 samples — about four seconds — so its excursions
    /// are already seconds long, not single samples. A count-based exit
    /// would need dozens of samples to ride them out, and would then hold
    /// a genuinely lost lock for just as long. A wider band ignores
    /// wander inside it and lets go at once on anything past it.
    pub unlock_threshold_ns: f64,
    /// How many consecutive in-band samples it takes to claim a lock.
    pub lock_run: u32,
    /// Length of the median pre-filter, in samples. 1 disables it.
    ///
    /// The filter sits *before* the step check, so a step needs a
    /// sustained excursion rather than one wild sample — a single
    /// badly-delayed packet cannot throw the clock.
    ///
    /// A median rather than a mean, and the reason is measured rather than
    /// assumed. The textbook argument for filtering PTP offsets is that
    /// packet delay is **one-sided** — a packet can be delayed but never
    /// delivered early — so the error is a train of positive spikes a mean
    /// would follow. PTP-01 opened the loop on this Mac and found the
    /// software-stamp noise is in fact **roughly symmetric**: 34 µs
    /// standard deviation about the drift line, with a 178 µs low tail
    /// against an 83 µs high tail. It is kernel scheduling jitter in the
    /// receive path, not queueing.
    ///
    /// The median wins anyway, and by a wide margin: over the same
    /// recorded series a median of 63 left 8.2 µs of residual where a
    /// minimum of 64 left 29.6 µs. A minimum filter is the wrong tool for
    /// symmetric noise — it chases the low tail. The *path delay* filter
    /// in [`crate::follower`] is still a minimum, because the quantity it
    /// estimates genuinely does have a hard lower bound.
    pub median_len: usize,
    /// Frequency corrections are clamped here. A crystal that is out by
    /// more than this is broken, so a servo asking for it is chasing
    /// something that is not frequency.
    pub max_freq_ppb: f64,
    /// How the follower forms the offset this servo acts on (PTP-09).
    ///
    /// `false` is the textbook form: this Sync's forward leg less the
    /// filtered path delay. `true` pairs this Sync's forward leg with the
    /// latest Delay_Req's reverse leg, both against the disciplined clock,
    /// and takes half their difference — so a latency that changes in
    /// *both* directions at once cancels in that same sample.
    ///
    /// On a Mac that matters. A machine that gets busy, or goes idle,
    /// stamps and sends its packets 100–200 µs sooner or later (PTP-09
    /// measured prawnstar's path delay at 329 µs idle and 150 µs with
    /// every core busy). The forward leg moves at once; a median path
    /// delay follows seconds later; until it does, the whole move lands
    /// in the offset — −204 µs on the engine, a lost lock, and a
    /// frequency kicked 18 ppm the wrong way. Paired, only the part of
    /// the change that is *not* common to both directions moves the
    /// offset, and that part is real.
    ///
    /// Hardware stamps have no such swing, and the-brain's lock was
    /// certified on the textbook form (PTP-06), so it keeps it.
    pub paired_legs: bool,
    /// When acquisition hands over to tracking, start tracking from the
    /// **mean** frequency over this many of acquisition's last samples
    /// rather than the integral's last value. 0 keeps the last value.
    ///
    /// Acquisition's gains are hot so it converges in seconds, and on
    /// software stamps its integral swings ±10 ppm sample to sample about
    /// the true frequency. The tracking loop is a hundred times slower:
    /// handed one of those swings, it spends half a minute walking it
    /// back, and the offset it carries while it does is the swing times
    /// `T/kp` — 120–150 µs for 10 ppm. PTP-09 watched a fresh follower
    /// handed −14.5 ppm against a true −5 lose its lock for 25 s. The
    /// mean of the swings is the frequency they swing about.
    ///
    /// Non-zero also means **no lock is claimed during acquisition**. A
    /// clock whose frequency is still swinging, and is about to be
    /// replaced at the handover, can sit in the band for 20 samples by
    /// chance and leave it a second later — PTP-09 watched exactly that
    /// at 5 s into a run. In-band samples still count, so a clock that is
    /// in the band when acquisition ends locks at the handover.
    pub handover_mean_samples: u64,
}

impl ServoConfig {
    /// The damping factor and natural period this tuning implies.
    ///
    /// A PI phase loop is a second-order system. With a sample interval
    /// `T`, damping is `kp / (2*sqrt(ki))` and the natural period is
    /// `2*pi*T / sqrt(ki)`. Both matter, because a median pre-filter of
    /// length `n` adds about `n*T/2` of group delay *inside* the loop,
    /// and a loop whose natural period is only a few times its own
    /// internal delay oscillates.
    ///
    /// PTP-01 learned this from the wire rather than the textbook: at
    /// `kp` 0.02 / `ki` 0.0005 with a 63-sample filter, the follower on
    /// the Mac produced a clean 30-second sinusoid of +-270 us with the
    /// frequency estimate swinging +-45 ppm in quadrature — the formulas
    /// below predict a 35-second natural period and 0.45 damping, which
    /// is exactly what came back. Retune with this, not by feel.
    pub fn stable(&self, interval_s: f64) -> (f64, f64) {
        let damping = self.kp / (2.0 * self.ki.max(f64::MIN_POSITIVE).sqrt());
        let natural_period_s = 2.0 * std::f64::consts::PI * interval_s / self.ki.sqrt();
        (damping, natural_period_s)
    }

    /// The defaults for a timestamp quality.
    ///
    /// These are tuned for *this bench's* grandmaster, and that matters.
    /// A textbook PI pair for hardware timestamping (kp 0.7, ki 0.3 — what
    /// `ptp4l` computes here) assumes a grandmaster whose Sync timestamps
    /// carry nanoseconds of noise. This one's do not: M7-01 found its
    /// `originTimestamp` is *synthetic*, advancing by exactly 125 000 000 ns
    /// every Sync, so its real emission jitter lands in the measurement
    /// unfilterable. Driven at textbook gains against it, the servo chased
    /// that noise into a 62 ppm frequency swing — measured, not guessed.
    /// The tracking gains here are an order of magnitude gentler.
    ///
    /// The software numbers are gentler again and lean much harder on the
    /// median filter, because PTP-01 measured this Mac's raw offset noise
    /// at 34 us standard deviation against the-brain's 946 ns — a factor
    /// of 36, and the whole subject of ADR 0027.
    ///
    /// The lock thresholds say "good enough to be useful on this bench",
    /// not "good enough in principle" — and every report prints the
    /// measured spread next to the label, so the verdict never rests on
    /// the threshold alone.
    pub fn for_quality(q: TimestampQuality) -> ServoConfig {
        match q {
            TimestampQuality::Hardware => ServoConfig {
                kp: 0.05,
                // 0.00125 rather than a rounder number so that
                // `stable()` returns a damping factor of 0.707 — the
                // conventional critically-damped-ish target — against a
                // 22 s natural period.
                ki: 0.00125,
                acquire_kp: 0.3,
                acquire_ki: 0.03,
                acquire_samples: 80,
                acquire_median_len: 1,
                step_threshold_ns: 1_000_000.0,
                lock_threshold_ns: 5_000.0,
                // No hysteresis, deliberately: PTP-06 measured this
                // profile's offset at a p99 of ~0.5 us, a tenth of the
                // band, so the label has nothing to chatter on. Its lock
                // behaviour stays exactly what the-brain was certified at.
                unlock_threshold_ns: 5_000.0,
                lock_run: 20,
                median_len: 5,
                max_freq_ppb: 100_000.0,
                // As certified on the-brain (PTP-06): unchanged by PTP-09.
                paired_legs: false,
                handover_mean_samples: 0,
            },
            TimestampQuality::Software => ServoConfig {
                // Damping, not speed, is what this loop needs. See
                // `stable()` for the arithmetic; these give a damping
                // factor near 0.7 against a 31-sample filter.
                kp: 0.01,
                ki: 0.00005,
                acquire_kp: 0.1,
                acquire_ki: 0.002,
                acquire_samples: 80,
                acquire_median_len: 5,
                step_threshold_ns: 5_000_000.0,
                // PTP-01 measured this Mac at ±50 us and set the band
                // there, which put the threshold inside the noise rather
                // than outside it: the 2026-09-23 bench pass watched the
                // offset wander ±50-85 us and the label flip every few
                // seconds. 75 us is where a healthy software lock sits;
                // twice that before letting go is the classic lock
                // detector's gap, and still thirty times short of the
                // step threshold.
                lock_threshold_ns: 75_000.0,
                unlock_threshold_ns: 150_000.0,
                lock_run: 20,
                // 31 samples is ~3.9 s at 8 Sync/s and ~1.9 s of group
                // delay, leaving about 15 us of the raw 34 us noise. A
                // 63-sample filter leaves only 8 us — and made the loop
                // oscillate, because its 3.9 s of delay was a quarter of
                // the loop's own natural period. The quieter filter was
                // not worth the instability.
                median_len: 31,
                max_freq_ppb: 100_000.0,
                paired_legs: true,
                // The second half of acquisition: about five seconds, a
                // little over a quarter of its natural period either side
                // of the last sample.
                handover_mean_samples: 40,
            },
        }
    }
}

/// What one servo update decided.
#[derive(Debug, Clone, Copy)]
pub struct ServoUpdate {
    /// The offset the servo actually acted on, after the median filter.
    pub filtered_offset_ns: f64,
    /// The rate the virtual clock should now run at relative to the raw
    /// local clock, in parts per billion. Positive means run faster. This
    /// is the command, ready to apply — the caller does no sign algebra.
    pub freq_ppb: f64,
    /// Set when the estimate was stepped rather than slewed.
    pub stepped_ns: Option<f64>,
    pub state: LockState,
}

/// A proportional-integral servo over offset-from-master.
///
/// Written for this project rather than taken from a daemon: `linuxptp`'s
/// is GPLv2 and the engine takes no copyleft (ADR 0003), and the
/// permissive PTP crates are built around `clock_adjtime`, which is the
/// part we do not want. The loop itself is textbook — the judgement here
/// is in the gain schedule and the one-sided-noise filter above, not in
/// the arithmetic.
#[derive(Debug, Clone)]
pub struct PiServo {
    cfg: ServoConfig,
    /// The integral term, and the servo's output frequency, in ppb.
    freq_ppb: f64,
    window: Vec<f64>,
    state: LockState,
    in_band_run: u32,
    samples: u64,
    /// Samples since the last step, which is what decides whether the
    /// acquisition or the tracking gains apply.
    since_step: u64,
    /// Acquisition's recent frequency estimates, for the handover's mean.
    acquired: std::collections::VecDeque<f64>,
}

impl PiServo {
    pub fn new(cfg: ServoConfig) -> PiServo {
        PiServo {
            cfg,
            freq_ppb: 0.0,
            window: Vec::with_capacity(cfg.median_len.max(1)),
            state: LockState::Unlocked,
            in_band_run: 0,
            samples: 0,
            since_step: 0,
            acquired: std::collections::VecDeque::new(),
        }
    }

    /// Whether the loop is still pulling in rather than holding on.
    pub fn acquiring(&self) -> bool {
        self.since_step < self.cfg.acquire_samples
    }

    pub fn config(&self) -> &ServoConfig {
        &self.cfg
    }

    pub fn state(&self) -> LockState {
        self.state
    }

    pub fn freq_ppb(&self) -> f64 {
        self.freq_ppb
    }

    /// Feeds one offset-from-master sample, measured `interval_s` after the
    /// previous one.
    ///
    /// `offset_ns` is positive when the local estimate is *ahead* of the
    /// master, so a positive offset must slow the clock down — which is
    /// why the gains enter negatively below.
    pub fn update(&mut self, offset_ns: f64, interval_s: f64) -> ServoUpdate {
        self.samples += 1;
        self.since_step = self.since_step.saturating_add(1);

        let filtered = self.filter(offset_ns);

        // The first sample, and any wild excursion, is a step: slewing a
        // multi-millisecond error at a legal frequency correction would
        // take minutes, and a re-locking follower should not spend minutes
        // reporting a number that is knowably wrong.
        let first = self.samples == 1;
        if first || filtered.abs() >= self.cfg.step_threshold_ns {
            // The integral term survives a step. Frequency error does not
            // change because phase jumped, and throwing it away would make
            // every step cost a full re-convergence.
            if first {
                self.freq_ppb = 0.0;
            }
            self.window.clear();
            self.window.push(0.0);
            self.in_band_run = 0;
            self.since_step = 0;
            self.acquired.clear();
            self.state = LockState::Stepping;
            return ServoUpdate {
                filtered_offset_ns: filtered,
                freq_ppb: self.freq_ppb,
                stepped_ns: Some(filtered),
                state: self.state,
            };
        }

        // An interval of zero or worse would divide by zero; a sample that
        // arrives out of order is noise, not information.
        let t = if interval_s > 1e-9 { interval_s } else { 1e-9 };

        // The error expressed as the rate that would erase it over one
        // interval. 1 ns/s is 1 ppb exactly, which is what makes the units
        // work out without a conversion constant.
        let err_ppb = filtered / t;

        // The integral term is the standing frequency estimate; the
        // proportional term is a phase correction expressed as a rate,
        // which is why it is not accumulated. Applied for one interval it
        // erases `kp` of the remaining phase error.
        let (kp, ki) = if self.acquiring() {
            (self.cfg.acquire_kp, self.cfg.acquire_ki)
        } else {
            (self.cfg.kp, self.cfg.ki)
        };
        // The handover: tracking starts from what acquisition's swings
        // were swinging about, not from wherever the last one left it.
        if self.since_step == self.cfg.acquire_samples && !self.acquired.is_empty() {
            self.freq_ppb = self.acquired.iter().sum::<f64>() / self.acquired.len() as f64;
            self.acquired.clear();
        }
        self.freq_ppb -= ki * err_ppb;
        self.freq_ppb = self
            .freq_ppb
            .clamp(-self.cfg.max_freq_ppb, self.cfg.max_freq_ppb);
        if self.acquiring() && self.cfg.handover_mean_samples > 0 {
            if self.acquired.len() as u64 >= self.cfg.handover_mean_samples {
                self.acquired.pop_front();
            }
            self.acquired.push_back(self.freq_ppb);
        }

        let out =
            (self.freq_ppb - kp * err_ppb).clamp(-self.cfg.max_freq_ppb, self.cfg.max_freq_ppb);

        self.state = self.lock_detect(filtered.abs());

        ServoUpdate {
            filtered_offset_ns: filtered,
            freq_ppb: out,
            stepped_ns: None,
            state: self.state,
        }
    }

    /// The lock detector: a Schmitt trigger on |filtered offset|.
    ///
    /// It only labels the loop and never steers it, so a recorded run's
    /// filtered offsets replay through it to exactly the verdict the live
    /// servo would have given.
    fn lock_detect(&mut self, abs_offset_ns: f64) -> LockState {
        if self.state == LockState::Locked {
            let unlock = self.cfg.unlock_threshold_ns.max(self.cfg.lock_threshold_ns);
            if abs_offset_ns <= unlock {
                return LockState::Locked;
            }
            self.in_band_run = 0;
            return LockState::Settling;
        }
        if abs_offset_ns <= self.cfg.lock_threshold_ns {
            self.in_band_run = self.in_band_run.saturating_add(1);
        } else {
            self.in_band_run = 0;
        }
        let still_acquiring = self.acquiring() && self.cfg.handover_mean_samples > 0;
        if self.in_band_run >= self.cfg.lock_run && !still_acquiring {
            LockState::Locked
        } else {
            LockState::Settling
        }
    }

    /// Median of the last `median_len` raw offsets — or
    /// `acquire_median_len` of them while the loop is still pulling in.
    fn filter(&mut self, offset_ns: f64) -> f64 {
        let n = if self.acquiring() {
            self.cfg.acquire_median_len.max(1)
        } else {
            self.cfg.median_len.max(1)
        };
        if n == 1 {
            return offset_ns;
        }
        while self.window.len() >= n {
            self.window.remove(0);
        }
        self.window.push(offset_ns);
        let mut sorted = self.window.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = sorted.len() / 2;
        if sorted.len() % 2 == 1 {
            sorted[mid]
        } else {
            (sorted[mid - 1] + sorted[mid]) / 2.0
        }
    }
}

/// The estimate of grandmaster time, as an affine function of the local
/// timestamp domain.
///
/// `ptp_ns(local) = anchor_ptp + (local - anchor_local) * (1 + freq_ppb/1e9)`
///
/// Held in `f64` nanoseconds relative to an anchor rather than absolute
/// `i128`: an absolute PTP instant on an ARB timescale is an arbitrary
/// enormous number, and 53 bits of mantissa is 9e15 ns — a hundred days —
/// of sub-nanosecond headroom on the *differences*, which is all the servo
/// and the reporting ever use.
#[derive(Debug, Clone, Copy)]
pub struct DisciplinedClock {
    anchor_local_ns: f64,
    anchor_ptp_ns: i128,
    freq_ppb: f64,
}

impl Default for DisciplinedClock {
    fn default() -> Self {
        DisciplinedClock::new()
    }
}

impl DisciplinedClock {
    pub fn new() -> DisciplinedClock {
        DisciplinedClock {
            anchor_local_ns: 0.0,
            anchor_ptp_ns: 0,
            freq_ppb: 0.0,
        }
    }

    /// Re-anchors: at local instant `local_ns`, grandmaster time is
    /// `ptp_ns`. Used on a step, and once at startup.
    pub fn reset(&mut self, local_ns: f64, ptp_ns: i128) {
        self.anchor_local_ns = local_ns;
        self.anchor_ptp_ns = ptp_ns;
    }

    /// Applies the servo's frequency correction, re-anchoring at
    /// `local_ns` first so the change in rate does not retroactively move
    /// the estimate of the past.
    pub fn set_freq(&mut self, local_ns: f64, freq_ppb: f64) {
        let now = self.estimate(local_ns);
        self.anchor_local_ns = local_ns;
        self.anchor_ptp_ns = now;
        self.freq_ppb = freq_ppb;
    }

    /// Nudges the estimate by `phase_ns` without changing its rate.
    pub fn shift(&mut self, phase_ns: f64) {
        self.anchor_ptp_ns += phase_ns as i128;
    }

    pub fn freq_ppb(&self) -> f64 {
        self.freq_ppb
    }

    /// The estimate of grandmaster time at a local instant.
    pub fn estimate(&self, local_ns: f64) -> i128 {
        let elapsed = local_ns - self.anchor_local_ns;
        self.anchor_ptp_ns + (elapsed * (1.0 + self.freq_ppb / 1e9)) as i128
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives the servo against a synthetic local clock running fast by a
    /// known amount, and asserts it finds that frequency and locks. This
    /// is the loop's whole job, tested without a network.
    #[test]
    fn the_servo_converges_on_a_known_frequency_error() {
        let cfg = ServoConfig::for_quality(TimestampQuality::Hardware);
        let mut servo = PiServo::new(cfg);
        let mut clock = DisciplinedClock::new();

        let interval = 0.125_f64;
        // The raw local clock runs 12 ppm fast relative to the master.
        let true_ppb = 12_000.0;
        let mut local_ns = 0.0_f64;
        // The master starts on its own arbitrary epoch, a long way off.
        let mut master_ns: i128 = 24_031_000_000_000;

        let mut last = LockState::Unlocked;
        for _ in 0..600 {
            let offset = (clock.estimate(local_ns) - master_ns) as f64;
            let up = servo.update(offset, interval);
            if up.stepped_ns.is_some() {
                clock.reset(local_ns, master_ns);
            } else {
                clock.set_freq(local_ns, up.freq_ppb);
            }
            last = up.state;

            master_ns += (interval * 1e9) as i128;
            local_ns += interval * 1e9 * (1.0 + true_ppb / 1e9);
        }

        assert_eq!(last, LockState::Locked, "the servo must reach a lock");
        let residual = (clock.estimate(local_ns) - master_ns).abs();
        assert!(
            residual < 1_000,
            "locked estimate should be within 1 us of the master, was {residual} ns"
        );
        // It must have found the frequency error, not just chased phase:
        // the virtual clock runs ~12 ppm slow against the raw local one.
        let found = clock.freq_ppb();
        assert!(
            (found + true_ppb).abs() < 500.0,
            "expected about {} ppb of correction, servo settled at {found}",
            -true_ppb
        );
    }

    /// The software profile's median filter must reject the one-sided
    /// delay spikes that software timestamping produces, rather than
    /// following them.
    #[test]
    fn the_median_filter_steps_over_one_sided_delay_spikes() {
        let cfg = ServoConfig::for_quality(TimestampQuality::Software);
        assert!(cfg.median_len > 1, "the software profile must filter");
        let mut servo = PiServo::new(cfg);

        // Prime past the first-sample step.
        servo.update(0.0, 0.125);
        // A steady 1 us offset, interrupted by 400 us arrival spikes on
        // one sample in three — the shape M7-01 measured.
        let mut acted_on = Vec::new();
        for i in 0..60 {
            let raw = if i % 3 == 0 { 400_000.0 } else { 1_000.0 };
            acted_on.push(servo.update(raw, 0.125).filtered_offset_ns);
        }
        let worst = acted_on
            .iter()
            .skip(cfg.median_len)
            .fold(0.0_f64, |m, v| m.max(v.abs()));
        assert!(
            worst < 10_000.0,
            "the filter let a spike through: worst acted-on offset {worst} ns"
        );
    }

    /// Acquisition must actually be hotter than tracking, and must hand
    /// over after the configured number of samples. Without the handover
    /// a 45-second run either never converges or never settles.
    #[test]
    fn the_loop_acquires_fast_then_hands_over_to_the_tracking_gains() {
        let cfg = ServoConfig::for_quality(TimestampQuality::Hardware);
        assert!(cfg.acquire_ki > cfg.ki, "acquisition must pull harder");
        assert!(cfg.acquire_kp > cfg.kp);

        let mut servo = PiServo::new(cfg);
        servo.update(0.0, 0.125);
        assert!(servo.acquiring(), "the sample after a step is acquisition");
        for _ in 0..cfg.acquire_samples {
            servo.update(100.0, 0.125);
        }
        assert!(!servo.acquiring(), "must hand over after acquire_samples");

        // And a step puts it back into acquisition, because a step means
        // the frequency estimate may no longer be about the same clock.
        // It takes a *persistent* excursion to get there: the median
        // filter deliberately refuses to step on one wild sample, which is
        // the behaviour that stops a single delayed packet from throwing
        // the clock.
        for _ in 0..cfg.median_len {
            servo.update(cfg.step_threshold_ns * 2.0, 0.125);
        }
        assert!(
            servo.acquiring(),
            "a sustained excursion restarts acquisition"
        );
    }

    /// The shipped profiles must be damped, and their filters must be
    /// short against their own natural period. This is the check that
    /// would have caught the 30-second oscillation PTP-01 measured on the
    /// Mac before it ever reached the wire.
    #[test]
    fn the_shipped_profiles_are_damped_against_their_own_filter_delay() {
        let interval = 0.125_f64;
        for q in [TimestampQuality::Hardware, TimestampQuality::Software] {
            let cfg = ServoConfig::for_quality(q);
            let (damping, period) = cfg.stable(interval);
            assert!(
                damping >= 0.6,
                "{} profile is underdamped: {damping:.2}",
                q.name()
            );
            // Group delay of a median of n is about n/2 samples.
            let filter_delay = cfg.median_len as f64 * interval / 2.0;
            assert!(
                period > 8.0 * filter_delay,
                "{} profile: natural period {period:.1} s is too close to its own \
                 {filter_delay:.1} s of filter delay — this is the oscillation",
                q.name()
            );
            let acq_delay = cfg.acquire_median_len as f64 * interval / 2.0;
            let acq_period = 2.0 * std::f64::consts::PI * interval / cfg.acquire_ki.sqrt();
            assert!(
                acq_period > 8.0 * acq_delay,
                "{} acquisition oscillates: {acq_period:.1} s against {acq_delay:.1} s",
                q.name()
            );
        }
    }

    /// A step must not be reported as a lock, and the first sample is
    /// always a step.
    #[test]
    fn the_first_sample_steps_and_is_not_a_lock() {
        let mut servo = PiServo::new(ServoConfig::for_quality(TimestampQuality::Hardware));
        let up = servo.update(48_000_000.0, 0.125);
        assert_eq!(up.state, LockState::Stepping);
        assert!(up.stepped_ns.is_some());
        assert!(!up.state.is_locked());
    }

    /// A profile with the median filter off, so the lock detector sees
    /// exactly the offsets a test feeds it.
    fn unfiltered(q: TimestampQuality) -> ServoConfig {
        let mut cfg = ServoConfig::for_quality(q);
        cfg.median_len = 1;
        cfg.acquire_median_len = 1;
        // Tracking from the first sample: these tests are about the
        // lock detector, not acquisition.
        cfg.acquire_samples = 0;
        cfg
    }

    /// The lock labels a filtered offset series, sample by sample.
    fn labels(cfg: ServoConfig, offsets: impl IntoIterator<Item = f64>) -> Vec<LockState> {
        let mut servo = PiServo::new(cfg);
        servo.update(0.0, 0.125);
        offsets
            .into_iter()
            .map(|o| servo.update(o, 0.125).state)
            .collect()
    }

    /// How many times a label series changes its mind.
    fn flips(states: &[LockState]) -> usize {
        states.windows(2).filter(|w| w[0] != w[1]).count()
    }

    /// Settles quietly, then wanders the way the 2026-09-23 bench pass
    /// watched the Mac wander: a slow swing through ±85 us, crossing the
    /// old 50 us band on every half cycle.
    fn bench_wander() -> impl Iterator<Item = f64> {
        let settle = std::iter::repeat_n(10_000.0, 40);
        // A 16-second swing at 8 samples a second, for a minute: slow
        // enough that the old detector re-locked between excursions, which
        // is what made it flip rather than merely drop.
        let wander = (0..480).map(|i| 85_000.0 * (i as f64 * std::f64::consts::TAU / 128.0).sin());
        settle.chain(wander)
    }

    /// **The PTP-07 finding, as a test.** The software lock holds through
    /// the wander a healthy Mac clock really does, where the old
    /// detector flipped on every excursion past 50 us.
    #[test]
    fn a_software_lock_holds_through_normal_mac_wander() {
        let now = labels(unfiltered(TimestampQuality::Software), bench_wander());
        assert!(now[39].is_locked(), "a quiet clock must lock");
        assert!(
            now[39..].iter().all(|s| s.is_locked()),
            "wander inside the unlock band must not unlock: {} flips",
            flips(&now)
        );

        // And the old detector, on the same samples, is the bug.
        let mut old = unfiltered(TimestampQuality::Software);
        old.lock_threshold_ns = 50_000.0;
        old.unlock_threshold_ns = 50_000.0;
        let then = labels(old, bench_wander());
        assert!(
            flips(&then) >= 6,
            "the no-hysteresis 50 us band should chatter here, flipped {}",
            flips(&then)
        );
    }

    /// A real excursion still unlocks, and at once: hysteresis must not
    /// turn into a lock that hides a clock which has gone.
    #[test]
    fn an_excursion_past_the_unlock_band_unlocks_on_the_first_sample() {
        let cfg = unfiltered(TimestampQuality::Software);
        let quiet = std::iter::repeat_n(10_000.0, 40);
        let gone = std::iter::repeat_n(cfg.unlock_threshold_ns * 1.5, 5);
        let back = std::iter::repeat_n(10_000.0, 40);
        let states = labels(cfg, quiet.chain(gone).chain(back));

        assert!(states[39].is_locked());
        assert_eq!(
            states[40],
            LockState::Settling,
            "first sample past the band"
        );
        // Re-locking takes a full run in the *lock* band again, not merely
        // a return inside the unlock band.
        let relock = &states[45..];
        let run = cfg.lock_run as usize;
        assert!(relock[..run - 1].iter().all(|s| !s.is_locked()));
        assert!(relock[run - 1].is_locked());
    }

    /// Between the two bands a clock that is not already locked must not
    /// become locked — the wide band is for holding, never for claiming.
    #[test]
    fn the_unlock_band_never_claims_a_lock() {
        let cfg = unfiltered(TimestampQuality::Software);
        let between = (cfg.lock_threshold_ns + cfg.unlock_threshold_ns) / 2.0;
        let states = labels(cfg, std::iter::repeat_n(between, 200));
        assert!(states.iter().all(|s| !s.is_locked()));
    }

    /// The hardware profile's detector is exactly what the-brain was
    /// certified against in PTP-06: 5 us, no hysteresis. It never needed
    /// any — its noise is a tenth of the band.
    #[test]
    fn the_hardware_lock_detector_is_unchanged() {
        let cfg = ServoConfig::for_quality(TimestampQuality::Hardware);
        assert_eq!(cfg.lock_threshold_ns, 5_000.0);
        assert_eq!(cfg.unlock_threshold_ns, cfg.lock_threshold_ns);
        assert_eq!(cfg.lock_run, 20);

        let cfg = unfiltered(TimestampQuality::Hardware);
        let quiet = std::iter::repeat_n(500.0, 40);
        let states = labels(cfg, quiet.chain([5_001.0]));
        assert!(states[39].is_locked());
        assert_eq!(
            states[40],
            LockState::Settling,
            "one sample past 5 us, as before"
        );
    }

    /// An unlock band set narrower than the lock band is a configuration
    /// mistake; it must behave as no hysteresis rather than as a lock
    /// that drops on samples inside the band that claimed it.
    #[test]
    fn an_unlock_band_narrower_than_the_lock_band_means_no_hysteresis() {
        let mut cfg = unfiltered(TimestampQuality::Software);
        cfg.unlock_threshold_ns = 1_000.0;
        let states = labels(cfg, std::iter::repeat_n(60_000.0, 60));
        assert!(states[59].is_locked());
    }

    /// PTP-09: tracking starts from what acquisition's frequency swung
    /// about, not from wherever its last swing left it.
    #[test]
    fn tracking_starts_from_acquisitions_mean_frequency() {
        let mut cfg = ServoConfig::for_quality(TimestampQuality::Software);
        cfg.median_len = 1;
        cfg.acquire_median_len = 1;
        let mut servo = PiServo::new(cfg);
        servo.update(0.0, 0.125);
        // Offsets alternating ±100 us push the integral up and down about
        // its starting point; the last one leaves it at an extreme.
        let mut extremes = Vec::new();
        for i in 1..cfg.acquire_samples {
            let o = if i % 2 == 0 { 100_000.0 } else { -100_000.0 };
            servo.update(o, 0.125);
            extremes.push(servo.freq_ppb());
        }
        let window = &extremes[extremes.len() - cfg.handover_mean_samples as usize..];
        let mean = window.iter().sum::<f64>() / window.len() as f64;
        let last = *extremes.last().unwrap();
        assert!((last - mean).abs() > 500.0, "the swing should be wide");
        // The handover sample: zero error, so the integral is what it was
        // handed.
        servo.update(0.0, 0.125);
        assert!(!servo.acquiring());
        assert!(
            (servo.freq_ppb() - mean).abs() < 1.0,
            "handed {} rather than the mean {mean}",
            servo.freq_ppb()
        );

        // With the handover off, the last swing is what tracking gets.
        let mut off = cfg;
        off.handover_mean_samples = 0;
        let mut servo = PiServo::new(off);
        servo.update(0.0, 0.125);
        for i in 1..off.acquire_samples {
            servo.update(if i % 2 == 0 { 100_000.0 } else { -100_000.0 }, 0.125);
        }
        servo.update(0.0, 0.125);
        assert!((servo.freq_ppb() - last).abs() < 1.0);
    }

    /// PTP-09: a software clock claims no lock while acquiring, and locks
    /// at the handover when it is already in the band.
    #[test]
    fn a_software_clock_claims_no_lock_while_acquiring() {
        let mut cfg = ServoConfig::for_quality(TimestampQuality::Software);
        cfg.median_len = 1;
        cfg.acquire_median_len = 1;
        let mut servo = PiServo::new(cfg);
        servo.update(0.0, 0.125);
        let mut states = Vec::new();
        for _ in 0..cfg.acquire_samples + 5 {
            states.push(servo.update(1_000.0, 0.125).state);
        }
        let acquiring = cfg.acquire_samples as usize - 1;
        assert!(states[..acquiring].iter().all(|s| !s.is_locked()));
        assert!(states[acquiring].is_locked(), "locks at the handover");

        // The hardware profile locks as it always did.
        let mut hw = ServoConfig::for_quality(TimestampQuality::Hardware);
        hw.median_len = 1;
        let mut servo = PiServo::new(hw);
        servo.update(0.0, 0.125);
        let early: Vec<_> = (0..25).map(|_| servo.update(100.0, 0.125).state).collect();
        assert!(early[hw.lock_run as usize - 1].is_locked());
    }

    /// Frequency corrections stay inside the configured envelope even when
    /// the input is absurd.
    #[test]
    fn the_frequency_correction_is_clamped_to_a_sane_envelope() {
        let mut cfg = ServoConfig::for_quality(TimestampQuality::Hardware);
        cfg.step_threshold_ns = f64::INFINITY;
        let max = cfg.max_freq_ppb;
        let mut servo = PiServo::new(cfg);
        servo.update(0.0, 0.125);
        for _ in 0..50 {
            let up = servo.update(1e9, 0.125);
            assert!(up.freq_ppb.abs() <= max, "{} exceeded {max}", up.freq_ppb);
        }
    }

    /// The clock's affine map must be exact where it matters: at the
    /// anchor, and in the rate it applies away from it.
    #[test]
    fn the_disciplined_clock_maps_local_time_onto_the_master() {
        let mut clock = DisciplinedClock::new();
        clock.reset(1_000.0, 24_031_000_000_000);
        assert_eq!(clock.estimate(1_000.0), 24_031_000_000_000);

        // +10 ppm, one second of local time later.
        clock.set_freq(1_000.0, 10_000.0);
        let one_s_later = 1_000.0 + 1e9;
        let est = clock.estimate(one_s_later);
        let advanced = est - 24_031_000_000_000;
        assert_eq!(advanced, 1_000_010_000, "10 ppm over 1 s is 10 us");
    }
}
