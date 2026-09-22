//! Reconciling the clock a packet was stamped on with the clock the
//! shared region is anchored in.
//!
//! # The problem this exists for
//!
//! `interfaces/ptp-shared-clock.md` is explicit: the region's
//! `anchor_raw_ns` is **the host's raw clock** — `mach_absolute_time` on
//! macOS, `CLOCK_MONOTONIC_RAW` on Linux — because that is the one clock
//! a writer in one process and a reader in another are guaranteed to be
//! looking at the same instant of.
//!
//! On macOS the follower already stamps packets on that clock, so there
//! is nothing to reconcile and [`ClockBridge::identity`] says so.
//!
//! On Linux with hardware timestamping there is. A Sync's arrival
//! instant is the NIC's **PHC** — a physically separate oscillator that
//! no `clock_gettime(CLOCK_MONOTONIC_RAW)` can read, free-running some
//! tens of parts per million away from the host's crystal. The servo
//! wants to stay in that domain, because it is the domain the
//! measurement is good in; the region has to be in the other one. So one
//! affine map bridges them, and the whole of this module is getting that
//! map right.
//!
//! **A wrong bridge is the specific failure worth fearing** (PTP-06's
//! brief says so): the lock state, the offset and the error would all
//! read perfectly while every timestamp a reader derived was wrong by
//! the PHC-to-host skew — tens of microseconds after a second, growing
//! without bound. It would look like a working clock.
//!
//! # How the map is built
//!
//! One sample is a **bracketed read**: host clock, then the other clock,
//! then the host clock again. The other clock's instant lies somewhere
//! between the two host readings, so the midpoint is the estimate and
//! the width of the bracket is what bounds its error. A PHC read crosses
//! PCIe and costs microseconds; a `CLOCK_REALTIME` read is a vDSO call
//! and costs tens of nanoseconds. Either way the bracket is measured
//! rather than assumed, and it is how a sample preempted by the
//! scheduler is recognised and thrown away.
//!
//! A single sample is then too noisy to anchor a sub-microsecond claim
//! on, so the bridge keeps a window of them and fits a line. Two
//! crystals are genuinely affine over any window this short, so the fit
//! is not a smoothing hack — it is the right model, and it divides the
//! random half of the noise by the square root of the sample count.
//!
//! # The precondition: both domains arrive rebased
//!
//! Everything here is `f64`, and an `f64` near 1.8e18 — which is what a
//! PHC initialised from wall-clock time reads — steps in **256 ns**.
//! Sub-microsecond arithmetic on numbers that size is arithmetic on
//! numbers that have already lost the answer. So the caller rebases
//! both clocks on an epoch captured when the socket opened
//! (`sys::linux`, `sys::phc::StampClock::read_bracketed`) and this
//! module only ever sees small values. The fit is centred as well, which
//! is correct practice and costs nothing — but centring recovers no bit
//! that the caller has already thrown away, and the rebasing is what
//! actually holds the precision.
//!
//! # What it refuses to do
//!
//! It never *steps* anything (ADR 0030 §4 — no PHC-stepping, and the
//! follower produces an estimate rather than setting a clock). And when
//! one of the two clocks jumps underneath it — `CLOCK_REALTIME` stepped
//! by NTP, or somebody starting a `phc2sys` on the NIC — it throws the
//! window away and starts again rather than fitting a line through a
//! discontinuity, counting the event so a report can say it happened.

use std::collections::VecDeque;

/// The affine map from a socket's timestamping domain onto the host's
/// raw clock.
///
/// `raw = raw0 + (stamp - stamp0) * (1 + ppb / 1e9)`
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawMap {
    /// An instant in the timestamping domain.
    pub stamp0_ns: f64,
    /// The host raw-clock instant of the same moment.
    pub raw0_ns: f64,
    /// Rate of the host's raw clock against the timestamping domain, in
    /// parts per billion. Zero means the two run at the same rate, which
    /// on macOS is true because they are the same clock.
    pub ppb: f64,
    /// How far the map may be off, nanoseconds — a bound this module
    /// measures rather than assumes, and which the service adds to the
    /// error it publishes so a region reader is never told a precision
    /// the reconciliation cannot support (ADR 0030 §10).
    pub uncertainty_ns: f64,
}

impl RawMap {
    /// The two domains are the same clock: nothing to convert, nothing
    /// to be uncertain about. This is macOS.
    pub const IDENTITY: RawMap = RawMap {
        stamp0_ns: 0.0,
        raw0_ns: 0.0,
        ppb: 0.0,
        uncertainty_ns: 0.0,
    };

    /// The host raw-clock instant of a timestamping-domain instant.
    pub fn raw_at(&self, stamp_ns: f64) -> f64 {
        self.raw0_ns + (stamp_ns - self.stamp0_ns) * (1.0 + self.ppb / 1e9)
    }

    /// Composes a rate measured *against the timestamping domain* into
    /// one against the host's raw clock.
    ///
    /// The follower's servo reports how fast grandmaster time runs
    /// against the clock its packets are stamped on. The region declares
    /// how fast it runs against the host's raw clock. Those are the same
    /// number only when the bridge is the identity, and the difference
    /// on a real NIC is tens of parts per million — which is the whole
    /// of "a clock that looks locked and is offset by the PHC-to-system
    /// skew", expressed as a rate.
    pub fn compose_ppb(&self, ptp_per_stamp_ppb: f64) -> f64 {
        // Exactly the input when the two domains run at the same rate,
        // rather than the input plus a rounding error. macOS takes this
        // branch every time, and PTP-01's published frequency must come
        // back bit-for-bit what the servo computed.
        if self.ppb == 0.0 {
            return ptp_per_stamp_ppb;
        }
        ((1.0 + ptp_per_stamp_ppb / 1e9) / (1.0 + self.ppb / 1e9) - 1.0) * 1e9
    }
}

/// One bracketed read of the two clocks.
#[derive(Debug, Clone, Copy)]
pub struct BridgeSample {
    /// Midpoint of the two host readings that bracketed the other one.
    pub raw_ns: f64,
    /// The timestamping domain's reading, taken between them.
    pub stamp_ns: f64,
    /// Width of the bracket — the cost of the read, and the bound on
    /// this sample's own error.
    pub bracket_ns: f64,
}

/// How the bridge is tuned.
#[derive(Debug, Clone, Copy)]
pub struct BridgeConfig {
    /// How much history the fit is taken over. Long enough that the rate
    /// is well determined, short enough that a slowly changing rate (two
    /// crystals warming up) is tracked rather than averaged away.
    pub window_s: f64,
    /// A residual past this means one of the clocks jumped, not that the
    /// sample was noisy. `CLOCK_REALTIME` can be stepped by NTP at any
    /// moment, and a line fitted across that step is a bridge that is
    /// wrong in both directions at once.
    pub step_threshold_ns: f64,
    /// Below this span the fit reports no rate at all — a slope taken
    /// over a baseline shorter than the noise is worse than assuming the
    /// two crystals agree, and the service re-anchors every publish, so
    /// an unknown rate costs it one publish interval of drift.
    pub rate_after_s: f64,
    /// Samples whose bracket is more than this multiple of the window's
    /// median are dropped: the read was preempted, and its midpoint is
    /// not where the other clock was.
    pub bracket_reject: f64,
}

impl Default for BridgeConfig {
    fn default() -> BridgeConfig {
        BridgeConfig {
            window_s: 30.0,
            step_threshold_ns: 1_000_000.0,
            rate_after_s: 2.0,
            bracket_reject: 4.0,
        }
    }
}

/// A running affine map between a timestamping domain and the host's raw
/// clock.
#[derive(Debug, Clone)]
pub struct ClockBridge {
    cfg: BridgeConfig,
    samples: VecDeque<BridgeSample>,
    map: RawMap,
    identity: bool,
    /// Times a clock jumped underneath the fit and the window was thrown
    /// away. Not a failure to hide: it is the one event that makes a
    /// bridge briefly wrong, and a report that did not name it would be
    /// unexplainable.
    pub resets: u64,
    /// Samples dropped for an over-wide bracket.
    pub rejected: u64,
    consecutive_rejects: u32,
}

/// How many rejections in a row mean the machine's read cost has really
/// changed, rather than that this one read was unlucky.
const REJECTS_BEFORE_BELIEVING: u32 = 16;

impl ClockBridge {
    /// A bridge for two domains that are the same clock — macOS, and the
    /// reason this module costs that platform nothing.
    pub fn identity() -> ClockBridge {
        ClockBridge {
            cfg: BridgeConfig::default(),
            samples: VecDeque::new(),
            map: RawMap::IDENTITY,
            identity: true,
            resets: 0,
            rejected: 0,
            consecutive_rejects: 0,
        }
    }

    /// A bridge that has to be measured.
    pub fn measured(cfg: BridgeConfig) -> ClockBridge {
        ClockBridge {
            cfg,
            samples: VecDeque::new(),
            map: RawMap::IDENTITY,
            identity: false,
            resets: 0,
            rejected: 0,
            consecutive_rejects: 0,
        }
    }

    /// Whether this bridge is the identity — the two domains are one
    /// clock and nothing here is doing anything.
    pub fn is_identity(&self) -> bool {
        self.identity
    }

    /// The map as it currently stands.
    pub fn map(&self) -> RawMap {
        self.map
    }

    /// How many samples the current fit rests on.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// The span the current fit is taken over, seconds.
    pub fn span_s(&self) -> f64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(first), Some(last)) => (last.raw_ns - first.raw_ns) / 1e9,
            _ => 0.0,
        }
    }

    /// Whether the fit has a measured rate yet, rather than assuming the
    /// two crystals agree.
    pub fn has_rate(&self) -> bool {
        !self.identity && self.span_s() >= self.cfg.rate_after_s
    }

    /// Folds in one bracketed read.
    ///
    /// Returns false if the sample was rejected — either as an
    /// over-preempted read, or as the discontinuity that threw the
    /// window away.
    pub fn push(&mut self, sample: BridgeSample) -> bool {
        if self.identity {
            return false;
        }
        // **The bracket is checked first, and the order matters.**
        //
        // A read the scheduler sat inside for four milliseconds has a
        // midpoint four milliseconds wide, which looks exactly like one
        // of the clocks stepping. Checking for a step first would have
        // every preempted read throw away a perfectly good window — so
        // the sample has to earn its place before it is allowed to have
        // an opinion about a discontinuity.
        if let Some(limit) = self.bracket_limit() {
            if sample.bracket_ns > limit {
                self.rejected += 1;
                self.consecutive_rejects += 1;
                // A machine whose read cost genuinely went up — a
                // downclocked CPU, a busier bus — would otherwise have
                // every sample rejected against a median from the
                // quieter past, and the bridge would quietly stop being
                // measured at all. After a run of them, believe the
                // machine rather than the history.
                if self.consecutive_rejects < REJECTS_BEFORE_BELIEVING {
                    return false;
                }
                self.samples.clear();
            }
        }
        self.consecutive_rejects = 0;
        // A jump, not noise: refuse to fit a line through it.
        if self.samples.len() >= 2 {
            let residual = sample.raw_ns - self.map.raw_at(sample.stamp_ns);
            if residual.abs() > self.cfg.step_threshold_ns {
                self.samples.clear();
                self.resets += 1;
            }
        }
        self.samples.push_back(sample);
        let window_ns = self.cfg.window_s * 1e9;
        while self
            .samples
            .front()
            .is_some_and(|first| sample.raw_ns - first.raw_ns > window_ns)
        {
            self.samples.pop_front();
        }
        self.refit();
        true
    }

    /// The widest bracket the window will currently accept, or `None`
    /// when there is no history to judge against.
    fn bracket_limit(&self) -> Option<f64> {
        if self.samples.is_empty() {
            return None;
        }
        Some(self.median_bracket() * self.cfg.bracket_reject)
    }

    fn median_bracket(&self) -> f64 {
        let mut brackets: Vec<f64> = self.samples.iter().map(|s| s.bracket_ns).collect();
        brackets.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        brackets[brackets.len() / 2]
    }

    /// Recomputes the map from the window.
    ///
    /// Every sample in it has already passed [`ClockBridge::
    /// bracket_limit`], so there is nothing left to filter here — this
    /// is arithmetic only.
    fn refit(&mut self) {
        let median_bracket = match self.samples.len() {
            0 => return,
            _ => self.median_bracket(),
        };
        let kept: Vec<BridgeSample> = self.samples.iter().copied().collect();
        if kept.len() == 1 {
            let only = kept[0];
            self.map = RawMap {
                stamp0_ns: only.stamp_ns,
                raw0_ns: only.raw_ns,
                ppb: 0.0,
                uncertainty_ns: only.bracket_ns / 2.0,
            };
            return;
        }

        // Centred least squares. Centring is not a nicety: a PHC reads
        // out as nanoseconds since some epoch of the driver's choosing,
        // which on this NIC is a number near 1.8e18, and an uncentred
        // normal equation on values that size loses every digit that
        // matters.
        let n = kept.len() as f64;
        let mean_stamp = kept.iter().map(|s| s.stamp_ns).sum::<f64>() / n;
        let mean_raw = kept.iter().map(|s| s.raw_ns).sum::<f64>() / n;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        for s in &kept {
            let dx = s.stamp_ns - mean_stamp;
            sxx += dx * dx;
            sxy += dx * (s.raw_ns - mean_raw);
        }
        let span_s = (kept[kept.len() - 1].raw_ns - kept[0].raw_ns) / 1e9;
        // A slope over a baseline shorter than the noise is worse than
        // no slope at all — the service re-anchors every publish, so the
        // cost of assuming the crystals agree is one publish interval's
        // drift and nothing accumulates.
        let slope = if span_s >= self.cfg.rate_after_s && sxx > 0.0 {
            sxy / sxx
        } else {
            1.0
        };
        let mut sqr = 0.0;
        for s in &kept {
            let predicted = mean_raw + (s.stamp_ns - mean_stamp) * slope;
            let r = s.raw_ns - predicted;
            sqr += r * r;
        }
        let rms = (sqr / n).sqrt();
        // Two different errors, and only one of them averages down. The
        // scatter is random and divides by the root of the count; the
        // bracket is a *systematic* bound — the other clock was read at
        // some unknown point inside it, and taking more samples does not
        // narrow that. So they are added rather than combined.
        let uncertainty_ns = median_bracket / 2.0 + rms / n.sqrt();
        self.map = RawMap {
            stamp0_ns: mean_stamp,
            raw0_ns: mean_raw,
            ppb: (slope - 1.0) * 1e9,
            uncertainty_ns,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rebased stamping domain, as the caller hands one over: small
    /// numbers relative to an epoch taken when the socket opened, never
    /// the 1.8e18 the PHC itself reads.
    fn stamp_at(i: f64) -> f64 {
        i * 250e6
    }

    /// macOS's whole story in one assertion: nothing is converted and
    /// nothing is claimed to be uncertain, because it is one clock.
    #[test]
    fn the_identity_bridge_converts_nothing() {
        let bridge = ClockBridge::identity();
        assert!(bridge.is_identity());
        let map = bridge.map();
        assert_eq!(map.raw_at(1_234_567_890.0), 1_234_567_890.0);
        assert_eq!(map.uncertainty_ns, 0.0);
        // And a rate against the stamping domain is already a rate
        // against the raw clock — bit for bit, not merely nearly.
        assert_eq!(map.compose_ppb(-37.5), -37.5);
        // An identity bridge also refuses samples outright: there is
        // nothing to measure, and a sample folded in would be a map
        // that stopped being the identity.
        let mut identity = ClockBridge::identity();
        assert!(!identity.push(BridgeSample {
            raw_ns: 1.0,
            stamp_ns: 2.0,
            bracket_ns: 3.0,
        }));
        assert_eq!(identity.map(), RawMap::IDENTITY);
    }

    /// The bridge must recover a rate offset of the size a real NIC has.
    ///
    /// A PHC and a host crystal sitting 40 ppm apart is ordinary. If the
    /// fit could not see that, the published anchor would be wrong by
    /// 40 µs after a second and would keep going — the "looks locked,
    /// is not" failure PTP-06's brief names.
    #[test]
    fn a_forty_ppm_skew_between_the_two_crystals_is_recovered() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        let truth_ppb = 40_000.0;
        // 30 s of samples at 4 Hz, with a 3 µs bracket and a deliberate
        // deterministic wobble inside it.
        for i in 0..120 {
            let i = i as f64;
            let wobble = ((i as i64 % 7) as f64 - 3.0) * 400.0;
            bridge.push(BridgeSample {
                raw_ns: 4.2e14 + stamp_at(i) * (1.0 + truth_ppb / 1e9) + wobble,
                stamp_ns: stamp_at(i),
                bracket_ns: 3_000.0,
            });
        }
        assert!(bridge.has_rate());
        let map = bridge.map();
        assert!(
            (map.ppb - truth_ppb).abs() < 200.0,
            "recovered {} ppb, wanted {truth_ppb}",
            map.ppb
        );
        // And the map lands on the line it was given, well inside a
        // microsecond, at an instant it was never handed.
        let at = stamp_at(60.5);
        let want = 4.2e14 + at * (1.0 + truth_ppb / 1e9);
        assert!(
            (map.raw_at(at) - want).abs() < 500.0,
            "off by {} ns",
            map.raw_at(at) - want
        );
    }

    /// **Why the caller rebases, stated as arithmetic.**
    ///
    /// A PHC initialised from wall-clock time reads about 1.8e18 ns, and
    /// an `f64` there steps in 256 ns. Every sub-microsecond number this
    /// brief publishes would be quantised by that before the bridge ever
    /// saw it — so `sys::phc` subtracts a whole-second epoch in integer
    /// nanoseconds first, and this is the test that says why.
    #[test]
    fn a_phc_epoch_is_rebased_because_an_f64_cannot_hold_it() {
        let epoch_ns: i64 = 1_800_000_000_000_000_000;
        // Two instants 100 ns apart, the way the kernel hands them over.
        let a = epoch_ns + 5_000_000_000;
        let b = a + 100;
        // Straight to `f64`, they are the same number.
        assert_eq!(a as f64, b as f64, "an f64 near 1.8e18 should quantise");
        // Rebased in integer nanoseconds first, they are 100 ns apart.
        assert_eq!((b - epoch_ns) as f64 - (a - epoch_ns) as f64, 100.0);

        // And the bridge, fed the rebased domain, holds a nanosecond.
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..80 {
            let stamp = stamp_at(i as f64);
            bridge.push(BridgeSample {
                raw_ns: stamp + 1_000.0,
                stamp_ns: stamp,
                bracket_ns: 100.0,
            });
        }
        let map = bridge.map();
        assert!(map.ppb.abs() < 1.0, "spurious rate {} ppb", map.ppb);
        let at = stamp_at(40.5);
        assert!(
            (map.raw_at(at) - (at + 1_000.0)).abs() < 1.0,
            "the fit lost {} ns",
            map.raw_at(at) - (at + 1_000.0)
        );
    }

    /// `CLOCK_REALTIME` can be stepped by NTP at any moment, and a line
    /// fitted through that step is a bridge wrong on both sides of it.
    /// The window is thrown away instead, and the event is counted.
    #[test]
    fn a_clock_stepping_underneath_the_fit_throws_the_window_away() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..40 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64),
                bracket_ns: 100.0,
            });
        }
        assert_eq!(bridge.resets, 0);
        // The stamping clock jumps forward half a second.
        bridge.push(BridgeSample {
            raw_ns: stamp_at(40.0),
            stamp_ns: stamp_at(40.0) + 500e6,
            bracket_ns: 100.0,
        });
        assert_eq!(bridge.resets, 1, "the step was fitted rather than noticed");
        assert_eq!(bridge.len(), 1, "the pre-step window survived the step");
        assert!(!bridge.has_rate(), "a rate was kept across a discontinuity");
        // It re-converges on the new relationship rather than staying broken.
        for i in 41..120 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64) + 500e6,
                bracket_ns: 100.0,
            });
        }
        assert_eq!(bridge.resets, 1);
        let map = bridge.map();
        assert!((map.raw_at(stamp_at(100.0) + 500e6) - stamp_at(100.0)).abs() < 100.0);
    }

    /// A read the scheduler landed in the middle of has a midpoint that
    /// is not where the other clock was. Its bracket says so, and the
    /// fit drops it rather than letting it pull the line.
    #[test]
    fn a_preempted_read_is_dropped_on_the_width_of_its_bracket() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..60 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64),
                bracket_ns: 2_000.0,
            });
        }
        let before = bridge.map();
        // A 4 ms bracket — a scheduling slice, not a PCIe read — whose
        // midpoint is 2 ms from the truth.
        let kept = bridge.push(BridgeSample {
            raw_ns: stamp_at(60.0) + 2_000_000.0,
            stamp_ns: stamp_at(60.0),
            bracket_ns: 4_000_000.0,
        });
        assert!(!kept, "an over-wide bracket was accepted into the fit");
        assert_eq!(bridge.rejected, 1);
        // And it must not have been mistaken for a *step*: a 2 ms
        // midpoint error looks exactly like one, and treating it as one
        // would throw away a window that was fine.
        assert_eq!(bridge.resets, 0, "a preempted read was read as a step");
        assert_eq!(bridge.len(), 60, "the window was thrown away");
        let after = bridge.map();
        let at = stamp_at(60.0);
        assert!(
            (after.raw_at(at) - before.raw_at(at)).abs() < 100.0,
            "the preempted read moved the map by {} ns",
            after.raw_at(at) - before.raw_at(at)
        );
    }

    /// A machine whose read cost genuinely went up — a downclocked CPU,
    /// a busier bus — must not have every sample rejected forever
    /// against a median from its quieter past. That is a bridge that has
    /// silently stopped being measured while still reporting a map.
    #[test]
    fn a_machine_that_got_slower_is_believed_rather_than_rejected_forever() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..40 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64),
                bracket_ns: 100.0,
            });
        }
        // Every read from here on costs 50 µs instead of 100 ns.
        let mut accepted = 0;
        for i in 40..80 {
            if bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64),
                bracket_ns: 50_000.0,
            }) {
                accepted += 1;
            }
        }
        assert!(
            accepted > 20,
            "only {accepted} of 40 samples were accepted after the read cost rose"
        );
        assert!(bridge.has_rate(), "the bridge stopped being measured");
        // And it says so, honestly, in the uncertainty it now reports.
        assert!(bridge.map().uncertainty_ns >= 25_000.0);
    }

    /// The uncertainty is a bound a consumer can add to a precision
    /// claim, so it must never read as better than the bracket the
    /// samples were taken with.
    #[test]
    fn the_uncertainty_never_reads_below_half_a_bracket() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..120 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64),
                bracket_ns: 3_000.0,
            });
        }
        assert!(bridge.map().uncertainty_ns >= 1_500.0);
        // A single sample is worth exactly its own bracket and no more.
        let mut one = ClockBridge::measured(BridgeConfig::default());
        one.push(BridgeSample {
            raw_ns: 0.0,
            stamp_ns: 7.0,
            bracket_ns: 900.0,
        });
        assert_eq!(one.map().uncertainty_ns, 450.0);
        assert_eq!(one.map().raw_at(7.0), 0.0);
    }

    /// Composing the two rates is the arithmetic that keeps a reader's
    /// extrapolation on the grandmaster rather than on the NIC's
    /// crystal — and the composition is a *difference*, so a follower
    /// 250 ppb slow against a PHC 40 ppm fast is 40250 ppb slow against
    /// the host. Getting that sign or that sum wrong is a clock that
    /// drifts at exactly the skew nobody accounted for.
    #[test]
    fn composing_the_two_rates_is_the_difference_of_them() {
        let map = RawMap {
            stamp0_ns: 0.0,
            raw0_ns: 0.0,
            ppb: 40_000.0,
            uncertainty_ns: 0.0,
        };
        let ptp_per_stamp = -250.0;
        let ptp_per_raw = map.compose_ppb(ptp_per_stamp);
        // To first order the difference, -40250; the exact ratio carries
        // a second-order term of a couple of parts per billion, which is
        // two nanoseconds a second and is kept rather than rounded away.
        assert!(
            (ptp_per_raw - (-40_250.0)).abs() < 2.0,
            "composed to {ptp_per_raw} ppb, wanted about -40250"
        );
        // One second of raw time, converted both ways, must land on the
        // same instant of grandmaster time — which is the property the
        // whole composition exists for.
        let raw_elapsed = 1e9;
        let stamp_elapsed = raw_elapsed / (1.0 + map.ppb / 1e9);
        let via_raw = raw_elapsed * (1.0 + ptp_per_raw / 1e9);
        let via_stamp = stamp_elapsed * (1.0 + ptp_per_stamp / 1e9);
        assert!(
            (via_raw - via_stamp).abs() < 1e-3,
            "{via_raw} vs {via_stamp}"
        );
    }

    /// Before the baseline is long enough the fit reports no rate at
    /// all, and still tracks the offset — the service re-anchors every
    /// publish, so an unknown rate costs it one interval of drift while
    /// a rate fitted to noise would cost it everything.
    #[test]
    fn a_short_baseline_reports_no_rate_but_still_tracks_the_offset() {
        let mut bridge = ClockBridge::measured(BridgeConfig::default());
        for i in 0..4 {
            bridge.push(BridgeSample {
                raw_ns: stamp_at(i as f64),
                stamp_ns: stamp_at(i as f64) + 777.0,
                bracket_ns: 100.0,
            });
        }
        assert!(!bridge.has_rate());
        assert_eq!(bridge.map().ppb, 0.0);
        let at = stamp_at(3.0) + 777.0;
        assert!((bridge.map().raw_at(at) - stamp_at(3.0)).abs() < 20.0);
    }
}
