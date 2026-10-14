//! Running a follower against a live wire, and the summary that comes out.
//!
//! The summary is the deliverable of PTP-01, so it is built here rather
//! than in the tool: the Mac and the-brain must produce the *same* numbers
//! computed the *same* way, or comparing them proves nothing.

use std::io::{self, BufRead, Write};
use std::net::Ipv4Addr;

use crate::follower::{
    DelayRespMatch, Follower, FollowerConfig, FollowerStats, OffsetSample, Stamp,
};
use crate::lockwatch::{ClockEvent, LockWatch};
use crate::servo::{LockState, TimestampQuality};
use crate::sys::{PtpIo, Received};
use crate::wire::{Header, MessageType, PortIdentity};

/// One run's settings.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub interface: String,
    pub group: Ipv4Addr,
    pub domain: u8,
    pub seconds: f64,
    pub quality: TimestampQuality,
    /// Servo tuning. Defaults to [`crate::servo::ServoConfig::for_quality`];
    /// the tool exposes every field so a tuning run is reproducible from
    /// its own command line rather than from a rebuild.
    pub servo: crate::servo::ServoConfig,
    pub match_mode: DelayRespMatch,
    pub delay_req_interval_s: f64,
    /// How many recent path-delay measurements the median filter keeps.
    pub path_delay_filter_len: usize,
    /// Samples before the steady-state window opens. Everything before
    /// this is the servo converging, and including it in a steady-state
    /// number would be dishonest in our own favour.
    pub warmup_samples: usize,
}

/// Percentile and spread summary of one series.
#[derive(Debug, Clone, Copy, Default)]
pub struct Spread {
    pub count: usize,
    pub mean: f64,
    pub median: f64,
    pub p95: f64,
    pub p99: f64,
    pub min: f64,
    pub max: f64,
    /// Standard deviation — the number a servo's wander is usually quoted
    /// as.
    pub stddev: f64,
    /// Peak-to-peak.
    pub range: f64,
}

impl Spread {
    /// Summarises a series. Percentiles by nearest-rank on a sorted copy;
    /// never a bare mean (conventions.md's testing rule applied to
    /// measurement).
    pub fn of(values: &[f64]) -> Spread {
        if values.is_empty() {
            return Spread::default();
        }
        let mut v = values.to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = v.len();
        let at = |q: f64| -> f64 {
            let idx = ((q * n as f64).ceil() as usize).clamp(1, n) - 1;
            v[idx]
        };
        let mean = v.iter().sum::<f64>() / n as f64;
        let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        Spread {
            count: n,
            mean,
            median: at(0.5),
            p95: at(0.95),
            p99: at(0.99),
            min: v[0],
            max: v[n - 1],
            stddev: var.sqrt(),
            range: v[n - 1] - v[0],
        }
    }
}

/// Everything one run produced.
#[derive(Debug, Clone)]
pub struct RunSummary {
    pub machine: String,
    pub interface: String,
    /// The timestamping this run **got**, which on Linux may be worse
    /// than it asked for — a NIC with no PHC is a software follower and
    /// [`RunSummary::timestamp_note`] says which capability was missing.
    pub quality: TimestampQuality,
    /// Why the quality is what it is, when it is not what was asked for.
    /// Printed in the report's head, because a report labelled "software
    /// timestamps" on a box with a 10G card sends its reader after the
    /// wrong question.
    pub timestamp_note: Option<String>,
    /// Servo tuning. Defaults to [`crate::servo::ServoConfig::for_quality`];
    /// the tool exposes every field so a tuning run is reproducible from
    /// its own command line rather than from a rebuild.
    pub servo: crate::servo::ServoConfig,
    pub match_mode: DelayRespMatch,
    pub domain: u8,
    pub duration_s: f64,
    pub identity: String,
    /// The master, once one was selected.
    pub master: Option<String>,
    pub grandmaster: Option<String>,
    pub timescale: Option<&'static str>,
    pub clock_class: Option<u8>,
    pub time_source: Option<&'static str>,
    pub final_state: LockState,
    /// Seconds from the first sample to the first `LOCKED`, if it locked.
    pub time_to_lock_s: Option<f64>,
    /// Fraction of post-warmup samples in the `LOCKED` state.
    pub locked_fraction: f64,
    pub samples: usize,
    /// Steady-state (post-warmup) offset from master, nanoseconds, signed.
    /// Its median is the *systematic* part — on a software-timestamped
    /// host that is mostly transmit/receive stamping asymmetry, and it is
    /// a bias rather than noise.
    pub offset: Spread,
    /// The same samples as magnitudes. This is the one to quote as "how
    /// far off can it be": percentiles of a signed series that is not
    /// centred on zero say nothing useful about the worst case, and
    /// taking `abs()` of a signed percentile — which an earlier draft of
    /// this report did — can even print p95 as larger than p99.
    pub abs_offset: Spread,
    /// Steady-state path delay, nanoseconds.
    pub path_delay: Spread,
    /// Steady-state frequency correction, parts per billion.
    pub freq_ppb: Spread,
    /// Wander: the peak-to-peak of the steady-state offset, which is the
    /// number that decides whether audio embedding can work.
    pub wander_ns: f64,
    pub stats: FollowerStats,
    /// Sync messages dropped because the platform gave no usable
    /// timestamp for them. Non-zero here invalidates a run.
    pub unstamped_syncs: u64,
    pub delay_reqs_without_tx_stamp: u64,
    /// Every post-warmup sample, for plotting and for re-deriving any of
    /// the above.
    pub series: Vec<OffsetSample>,
    /// Every lock lost, regained or step, with its cause (PTP-09), and
    /// the local instant of the run's first sample they are timed from.
    pub events: Vec<ClockEvent>,
    pub first_sample_ns: Option<f64>,
}

impl RunSummary {
    /// The report a person reads.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "lunalux-ptp follower — {} on {} ({} timestamps)\n",
            self.machine,
            self.interface,
            self.quality.name()
        ));
        if let Some(note) = &self.timestamp_note {
            out.push_str(&format!("  ! {note}\n"));
        }
        out.push_str(&format!(
            "  domain {}   identity {}   delay-resp match: {}   {:.1} s\n",
            self.domain,
            self.identity,
            self.match_mode.name(),
            self.duration_s
        ));
        out.push_str(&format!(
            "  servo: acquire kp {} ki {} for {} samples, then kp {} ki {}; median {}; lock band {}{}\n",
            self.servo.acquire_kp,
            self.servo.acquire_ki,
            self.servo.acquire_samples,
            self.servo.kp,
            self.servo.ki,
            self.servo.median_len,
            fmt_ns(self.servo.lock_threshold_ns),
            if self.servo.unlock_threshold_ns > self.servo.lock_threshold_ns {
                format!(", unlocks past {}", fmt_ns(self.servo.unlock_threshold_ns))
            } else {
                String::new()
            },
        ));
        out.push_str(&format!(
            "  offset from {}; tracking starts from {}\n",
            if self.servo.paired_legs {
                "paired legs"
            } else {
                "the filtered path delay"
            },
            if self.servo.handover_mean_samples > 0 {
                format!(
                    "acquisition's mean over {} samples",
                    self.servo.handover_mean_samples
                )
            } else {
                "acquisition's last value".to_string()
            },
        ));
        match (&self.master, &self.grandmaster) {
            (Some(m), Some(g)) => {
                out.push_str(&format!("  master {m}   grandmaster {g}\n"));
                out.push_str(&format!(
                    "  timescale {}   clockClass {}   timeSource {}\n",
                    self.timescale.unwrap_or("?"),
                    self.clock_class
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into()),
                    self.time_source.unwrap_or("?"),
                ));
            }
            _ => out.push_str("  no master selected\n"),
        }
        out.push_str(&format!(
            "\n  state {}   samples {}   locked for {:.0}% of the window",
            self.final_state.name(),
            self.samples,
            self.locked_fraction * 100.0
        ));
        match self.time_to_lock_s {
            Some(t) => out.push_str(&format!("   lock in {t:.1} s\n")),
            None => out.push_str("   never locked\n"),
        }

        if self.offset.count > 0 {
            out.push_str("\n  steady-state offset from master\n");
            out.push_str(&format!(
                "    median {}   mean {}   (the systematic part)\n",
                fmt_ns(self.offset.median),
                fmt_ns(self.offset.mean),
            ));
            out.push_str(&format!(
                "    |offset|  median {}   p95 {}   p99 {}   max {}\n",
                fmt_ns(self.abs_offset.median),
                fmt_ns(self.abs_offset.p95),
                fmt_ns(self.abs_offset.p99),
                fmt_ns(self.abs_offset.max),
            ));
            out.push_str(&format!(
                "    min {}   max {}   stddev {}   peak-to-peak {}\n",
                fmt_ns(self.offset.min),
                fmt_ns(self.offset.max),
                fmt_ns(self.offset.stddev),
                fmt_ns(self.wander_ns),
            ));
            out.push_str(&format!(
                "\n  path delay   median {}   min {}   max {}\n",
                fmt_ns(self.path_delay.median),
                fmt_ns(self.path_delay.min),
                fmt_ns(self.path_delay.max),
            ));
            out.push_str(&format!(
                "  frequency    median {:+.2} ppm   peak-to-peak {:.2} ppm\n",
                self.freq_ppb.median / 1000.0,
                self.freq_ppb.range / 1000.0,
            ));
        }

        let s = &self.stats;
        out.push_str(&format!(
            "\n  wire   announce {}   sync {}   follow_up {}   delay_req {}   delay_resp {}\n",
            s.announce_rx, s.sync_rx, s.follow_up_rx, s.delay_req_tx, s.delay_resp_rx
        ));
        out.push_str(&format!(
            "  delay_resp mislabelled: {} wrong identity, {} wrong sequence, {} unsolicited\n",
            s.delay_resp_wrong_identity, s.delay_resp_wrong_sequence, s.delay_resp_unsolicited
        ));
        out.push_str(&format!(
            "  dropped: {} sync before path delay, {} sync unstamped, {} delay_req unstamped, {} steps\n",
            s.sync_without_path_delay, self.unstamped_syncs, self.delay_reqs_without_tx_stamp, s.steps
        ));
        if s.delay_resp_rx > 0 && s.delay_resp_wrong_identity == s.delay_resp_rx {
            out.push_str(
                "\n  NOTE: every Delay_Resp carried the wrong requestingPortIdentity.\n\
                 \x20       A spec-strict follower discards all of them and never obtains\n\
                 \x20       a path delay. This run completed only because it used tolerant\n\
                 \x20       matching; re-run with --delay-match strict to see the failure.\n",
            );
        }
        out
    }
}

/// Nanoseconds in whichever unit reads best.
pub fn fmt_ns(ns: f64) -> String {
    let a = ns.abs();
    if a < 1_000.0 {
        format!("{ns:.0} ns")
    } else if a < 1_000_000.0 {
        format!("{:.2} us", ns / 1_000.0)
    } else if a < 1_000_000_000.0 {
        format!("{:.3} ms", ns / 1_000_000.0)
    } else {
        format!("{:.3} s", ns / 1_000_000_000.0)
    }
}

/// Runs a follower against `io` for the configured duration.
///
/// The loop is deliberately plain: poll, drain, feed, send a Delay_Req
/// when one is due. No threads and no async — a PTP follower handles
/// twelve packets a second and the simplest possible structure is the one
/// least likely to add jitter of its own to the thing it measures.
pub fn run(io: &mut dyn PtpIo, cfg: &RunConfig, machine: &str) -> io::Result<RunSummary> {
    run_watching(io, cfg, machine, &mut |_, _| {}, None)
}

/// [`run`], handing each [`ClockEvent`] to `on_event` as it happens, with
/// the run's first-sample instant to time it from — so a person watching
/// sees a lock lost when it is lost, not 45 s later — and writing the
/// wire to `record` when given one ([`replay`] reads it back).
pub fn run_watching(
    io: &mut dyn PtpIo,
    cfg: &RunConfig,
    machine: &str,
    on_event: &mut dyn FnMut(&ClockEvent, f64),
    mut record: Option<&mut dyn Write>,
) -> io::Result<RunSummary> {
    let identity = io.identity();
    let mut driver = Driver::new(cfg, identity);
    if let Some(out) = record.as_deref_mut() {
        writeln!(
            out,
            "# lunalux-ptp recording v1 — PTP-09; `ptpwatch --replay` reads it"
        )?;
        writeln!(
            out,
            "identity {} {} {}",
            hex(&identity.clock.0),
            identity.port,
            io.quality().name()
        )?;
    }

    let start = io.sched_now_ns();
    let deadline = start + cfg.seconds * 1e9;
    let mut buf = [0u8; 2_048];

    while io.sched_now_ns() < deadline {
        io.wait(50)?;
        while let Some(got) = io.recv(&mut buf)? {
            let msg = &buf[..got.len];
            if let Some(out) = record.as_deref_mut() {
                writeln!(
                    out,
                    "rx {:.3} {:.3} {} {} {}",
                    got.ts_ns,
                    got.sched_ns,
                    got.read_lag_ns
                        .map_or("-".to_string(), |l| format!("{l:.3}")),
                    u8::from(got.kernel_stamped),
                    hex(msg)
                )?;
            }
            driver.received(&got, msg, on_event);
        }

        let now = io.sched_now_ns();
        driver.follower.check_announce_timeout(now);
        if let Some(seq) = driver.follower.delay_req_due(now) {
            let msg = driver.follower.build_delay_req(seq);
            match io.send_delay_req(&msg)? {
                Some(t3) => {
                    if let Some(out) = record.as_deref_mut() {
                        writeln!(out, "tx {seq} {t3:.3} {now:.3}")?;
                    }
                    driver.follower.on_delay_req_sent(seq, t3);
                }
                None => driver.reqs_without_tx_stamp += 1,
            }
        }
    }

    let duration_s = (io.sched_now_ns() - start) / 1e9;
    Ok(driver.finish(
        cfg,
        machine,
        identity,
        io.quality(),
        io.timestamp_note().map(str::to_string),
        duration_s,
    ))
}

/// Re-runs a recorded wire ([`run_watching`]'s `record`) through this
/// build's follower, with `cfg`'s servo and filters (PTP-09).
///
/// Every packet arrives with the stamps it had, and every Delay_Req
/// leaves when it left, so the only thing that differs from the live run
/// is the code — which is what a fix is measured by. `cfg.seconds` and
/// the interface are ignored: the recording says what happened.
pub fn replay(
    input: &mut dyn BufRead,
    cfg: &RunConfig,
    machine: &str,
    on_event: &mut dyn FnMut(&ClockEvent, f64),
) -> io::Result<RunSummary> {
    let bad = |line: usize, why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("recording line {line}: {why}"),
        )
    };
    let mut driver: Option<Driver> = None;
    let mut identity = None;
    let mut quality = TimestampQuality::Software;
    let mut first_sched: Option<f64> = None;
    let mut last_sched = 0.0_f64;
    let mut buf = Vec::with_capacity(2_048);

    for (n, line) in input.lines().enumerate() {
        let line = line?;
        let n = n + 1;
        let mut f = line.split_whitespace();
        match f.next() {
            None | Some("#") => {}
            Some(w) if w.starts_with('#') => {}
            Some("identity") => {
                let clock = unhex(f.next().unwrap_or(""))
                    .and_then(|b| <[u8; 8]>::try_from(b).ok())
                    .ok_or_else(|| bad(n, "identity clock"))?;
                let port = f
                    .next()
                    .and_then(|p| p.parse().ok())
                    .ok_or_else(|| bad(n, "identity port"))?;
                if f.next() == Some("hardware") {
                    quality = TimestampQuality::Hardware;
                }
                let id = PortIdentity {
                    clock: crate::wire::ClockId(clock),
                    port,
                };
                identity = Some(id);
                driver = Some(Driver::new(cfg, id));
            }
            Some("rx") => {
                let d = driver
                    .as_mut()
                    .ok_or_else(|| bad(n, "rx before identity"))?;
                let num = |v: Option<&str>| v.and_then(|v| v.parse::<f64>().ok());
                let ts_ns = num(f.next()).ok_or_else(|| bad(n, "rx ts"))?;
                let sched_ns = num(f.next()).ok_or_else(|| bad(n, "rx sched"))?;
                let read_lag_ns = num(f.next());
                let kernel_stamped = f.next() == Some("1");
                buf.clear();
                buf.extend(unhex(f.next().unwrap_or("")).ok_or_else(|| bad(n, "rx bytes"))?);
                first_sched.get_or_insert(sched_ns);
                last_sched = sched_ns;
                let got = Received {
                    len: buf.len(),
                    ts_ns,
                    sched_ns,
                    kernel_stamped,
                    read_lag_ns,
                };
                d.received(&got, &buf, on_event);
                d.follower.check_announce_timeout(sched_ns);
            }
            Some("tx") => {
                let d = driver
                    .as_mut()
                    .ok_or_else(|| bad(n, "tx before identity"))?;
                let seq = f
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .ok_or_else(|| bad(n, "tx sequence"))?;
                let t3 = f
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                    .ok_or_else(|| bad(n, "tx t3"))?;
                d.follower.on_delay_req_sent(seq, t3);
            }
            Some(other) => return Err(bad(n, &format!("unknown line kind {other:?}"))),
        }
    }

    let (driver, identity) = match (driver, identity) {
        (Some(d), Some(i)) => (d, i),
        _ => return Err(bad(0, "no identity line: not a recording")),
    };
    let duration_s = first_sched.map_or(0.0, |f| (last_sched - f) / 1e9);
    Ok(driver.finish(cfg, machine, identity, quality, None, duration_s))
}

/// What a run and a replay share: the follower, and everything counted
/// as its samples come out.
struct Driver {
    follower: Follower,
    watch: LockWatch,
    series: Vec<OffsetSample>,
    events: Vec<ClockEvent>,
    unstamped_syncs: u64,
    reqs_without_tx_stamp: u64,
    first_sample_ns: Option<f64>,
    first_lock_ns: Option<f64>,
    master_seen: Option<(String, String, &'static str, u8, &'static str)>,
}

impl Driver {
    fn new(cfg: &RunConfig, identity: PortIdentity) -> Driver {
        let servo = cfg.servo;
        Driver {
            follower: Follower::new(FollowerConfig {
                domain: cfg.domain,
                identity,
                delay_req_interval_s: cfg.delay_req_interval_s,
                match_mode: cfg.match_mode,
                servo,
                path_delay_filter_len: cfg.path_delay_filter_len,
                announce_timeout_s: 5.0,
            }),
            watch: LockWatch::new(servo.unlock_threshold_ns.max(servo.lock_threshold_ns)),
            series: Vec::new(),
            events: Vec::new(),
            unstamped_syncs: 0,
            reqs_without_tx_stamp: 0,
            first_sample_ns: None,
            first_lock_ns: None,
            master_seen: None,
        }
    }

    fn received(&mut self, got: &Received, msg: &[u8], on_event: &mut dyn FnMut(&ClockEvent, f64)) {
        // A Sync we cannot stamp in the run's own timestamping domain
        // is not a weaker sample, it is a sample from a different
        // clock. Drop it and count it.
        if !got.kernel_stamped && is_event_with_timestamp(msg) {
            self.unstamped_syncs += 1;
            return;
        }
        let at = Stamp {
            ts_ns: got.ts_ns,
            sched_ns: got.sched_ns,
            read_lag_ns: got.read_lag_ns,
        };
        if let Some(sample) = self.follower.on_message(at, msg) {
            if self.first_sample_ns.is_none() {
                self.first_sample_ns = Some(got.sched_ns);
            }
            if sample.state == LockState::Locked && self.first_lock_ns.is_none() {
                self.first_lock_ns = Some(got.sched_ns);
            }
            let start = self.series.first().map_or(sample.local_ns, |s| s.local_ns);
            for event in self.watch.on_sample(&sample) {
                on_event(&event, start);
                self.events.push(event);
            }
            self.series.push(sample);
        }
        if self.master_seen.is_none() {
            self.master_seen = self.follower.master().map(|m| {
                (
                    m.identity.to_string(),
                    m.grandmaster.to_string(),
                    m.timescale.name(),
                    m.announce.clock_class,
                    m.announce.time_source_name(),
                )
            });
        }
    }

    fn finish(
        self,
        cfg: &RunConfig,
        machine: &str,
        identity: PortIdentity,
        quality: TimestampQuality,
        timestamp_note: Option<String>,
        duration_s: f64,
    ) -> RunSummary {
        let series = self.series;
        let steady: Vec<&OffsetSample> = series.iter().skip(cfg.warmup_samples).collect();
        let offsets: Vec<f64> = steady.iter().map(|s| s.filtered_offset_ns).collect();
        let delays: Vec<f64> = steady.iter().map(|s| s.path_delay_ns).collect();
        let freqs: Vec<f64> = steady.iter().map(|s| s.freq_ppb).collect();
        let locked = steady.iter().filter(|s| s.state.is_locked()).count();

        let offset = Spread::of(&offsets);
        let abs_offset = Spread::of(&offsets.iter().map(|o| o.abs()).collect::<Vec<_>>());
        let master_seen = self.master_seen;
        RunSummary {
            machine: machine.to_string(),
            interface: cfg.interface.clone(),
            // What the socket **got**, never what the caller asked for.
            quality,
            timestamp_note,
            servo: cfg.servo,
            match_mode: cfg.match_mode,
            domain: cfg.domain,
            duration_s,
            identity: identity.to_string(),
            master: master_seen.as_ref().map(|m| m.0.clone()),
            grandmaster: master_seen.as_ref().map(|m| m.1.clone()),
            timescale: master_seen.as_ref().map(|m| m.2),
            clock_class: master_seen.as_ref().map(|m| m.3),
            time_source: master_seen.as_ref().map(|m| m.4),
            final_state: self.follower.state(),
            time_to_lock_s: match (self.first_sample_ns, self.first_lock_ns) {
                (Some(a), Some(b)) => Some((b - a) / 1e9),
                _ => None,
            },
            locked_fraction: if steady.is_empty() {
                0.0
            } else {
                locked as f64 / steady.len() as f64
            },
            samples: series.len(),
            wander_ns: offset.range,
            offset,
            abs_offset,
            path_delay: Spread::of(&delays),
            freq_ppb: Spread::of(&freqs),
            stats: self.follower.stats(),
            unstamped_syncs: self.unstamped_syncs,
            delay_reqs_without_tx_stamp: self.reqs_without_tx_stamp,
            series: steady.iter().map(|s| **s).collect(),
            first_sample_ns: series.first().map(|s| s.local_ns),
            events: self.events,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Whether a message's arrival instant is one the servo will use, and so
/// one that must carry a real stamp. Only Sync and Follow_Up qualify;
/// Announce and Delay_Resp are read for their contents, not their arrival.
fn is_event_with_timestamp(msg: &[u8]) -> bool {
    Header::parse(msg)
        .map(|h| matches!(h.message_type, MessageType::Sync))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Percentiles are nearest-rank on the sorted series, and the spread
    /// fields must agree with each other.
    #[test]
    fn a_spread_summarises_a_known_series() {
        let v: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        let s = Spread::of(&v);
        assert_eq!(s.count, 100);
        assert_eq!(s.min, 1.0);
        assert_eq!(s.max, 100.0);
        assert_eq!(s.median, 50.0);
        assert_eq!(s.p95, 95.0);
        assert_eq!(s.p99, 99.0);
        assert_eq!(s.range, 99.0);
        assert!((s.mean - 50.5).abs() < 1e-9);
    }

    /// An empty series must not panic or invent numbers.
    #[test]
    fn an_empty_spread_is_all_zero_rather_than_a_panic() {
        let s = Spread::of(&[]);
        assert_eq!(s.count, 0);
        assert_eq!(s.median, 0.0);
    }

    /// The unit chosen must track the magnitude, because a report full of
    /// raw nanoseconds is a report nobody reads.
    #[test]
    fn nanoseconds_are_formatted_at_a_readable_scale() {
        assert_eq!(fmt_ns(450.0), "450 ns");
        assert_eq!(fmt_ns(12_500.0), "12.50 us");
        assert_eq!(fmt_ns(-12_500.0), "-12.50 us");
        assert_eq!(fmt_ns(3_400_000.0), "3.400 ms");
    }
}
