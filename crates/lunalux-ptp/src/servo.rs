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
    /// enough to claim a lock.
    Settling,
    /// The last `lock_run` samples all lay within `lock_threshold_ns`.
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
    /// Proportional gain, dimensionless (applied to offset/interval).
    pub kp: f64,
    /// Integral gain, dimensionless.
    pub ki: f64,
    /// Offsets at or beyond this are corrected by stepping the estimate
    /// rather than slewing to it. The first sample always steps.
    pub step_threshold_ns: f64,
    /// The band that counts as locked.
    pub lock_threshold_ns: f64,
    /// How many consecutive in-band samples it takes to claim a lock.
    pub lock_run: u32,
    /// Length of the median pre-filter, in samples. 1 disables it.
    ///
    /// Packet delay noise is **one-sided** — a packet can be delayed by
    /// queueing but never delivered early — so the offset error it creates
    /// is a train of positive spikes, not symmetric noise. A mean would
    /// follow those spikes; a median steps over them. This is why the
    /// software path filters and the hardware path does not need to.
    pub median_len: usize,
    /// Frequency corrections are clamped here. A crystal that is out by
    /// more than this is broken, so a servo asking for it is chasing
    /// something that is not frequency.
    pub max_freq_ppb: f64,
}

impl ServoConfig {
    /// The defaults for a timestamp quality.
    ///
    /// The hardware numbers are the conventional aggressive PI pair for a
    /// clean stamp. The software numbers are an order of magnitude gentler
    /// and lean on the median filter: with 8 Sync/s and a 15-sample
    /// window, the filter spans about 1.9 s, which is short against the
    /// converter's oscillator drift and long against the burst noise that
    /// M7-01 measured.
    pub fn for_quality(q: TimestampQuality) -> ServoConfig {
        match q {
            TimestampQuality::Hardware => ServoConfig {
                kp: 0.7,
                ki: 0.3,
                step_threshold_ns: 1_000_000.0,
                lock_threshold_ns: 1_000.0,
                lock_run: 20,
                median_len: 1,
                max_freq_ppb: 100_000.0,
            },
            TimestampQuality::Software => ServoConfig {
                kp: 0.1,
                ki: 0.01,
                step_threshold_ns: 5_000_000.0,
                lock_threshold_ns: 100_000.0,
                lock_run: 20,
                median_len: 15,
                max_freq_ppb: 100_000.0,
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
        }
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
        self.freq_ppb -= self.cfg.ki * err_ppb;
        self.freq_ppb = self.freq_ppb.clamp(-self.cfg.max_freq_ppb, self.cfg.max_freq_ppb);

        let out = (self.freq_ppb - self.cfg.kp * err_ppb)
            .clamp(-self.cfg.max_freq_ppb, self.cfg.max_freq_ppb);

        if filtered.abs() <= self.cfg.lock_threshold_ns {
            self.in_band_run = self.in_band_run.saturating_add(1);
        } else {
            self.in_band_run = 0;
        }
        self.state = if self.in_band_run >= self.cfg.lock_run {
            LockState::Locked
        } else {
            LockState::Settling
        };

        ServoUpdate {
            filtered_offset_ns: filtered,
            freq_ppb: out,
            stepped_ns: None,
            state: self.state,
        }
    }

    /// Median of the last `median_len` raw offsets.
    fn filter(&mut self, offset_ns: f64) -> f64 {
        let n = self.cfg.median_len.max(1);
        if n == 1 {
            return offset_ns;
        }
        if self.window.len() == n {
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
