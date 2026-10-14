//! `ptpwatch` — run the follower, report how well it locked.
//!
//! The measurement half of PTP-01. It exists so the same follower,
//! compiled from the same source, can be pointed at the same grandmaster
//! from a Mac and from the-brain and produce numbers computed identically
//! — which is the only way "how much worse is the Mac" means anything.
//!
//! Two things it deliberately does not do:
//!
//! - **It does not touch media timing.** No `ts-refclk`, no sender, no
//!   change to ADR 0014's wallclock. PTP-01 measures; wiring the
//!   disciplined clock into the media path is the next brief, and should
//!   be cut on these numbers rather than before them.
//! - **It does not set any clock.** See `lunalux_ptp::servo`.
//!
//! Runs are capped at 45 seconds by default, per the project's bench rule.
//! `--seconds` past that requires `--long-run`, which is the written
//! authorisation the rule asks for and is a person's to give.
//!
//! # `--host-clock`: reading the machine's clock instead of making one
//!
//! Since ADR 0030 a LunaLux machine has **one** follower, in the node
//! service, publishing a disciplined clock every tool reads out of shared
//! memory. `--host-clock` is this tool from that side: it runs no
//! follower, opens no socket and joins no group — it maps the region and
//! prints what the machine's clock says, once every 250 ms.
//!
//! It is the answer to "is my clock locked, to what, on which domain" for
//! anyone with a terminal, and it is the second reader in PTP-03's
//! acceptance: two processes, one follower, and the published anchor
//! identical in both.
//!
//! # `--scan`: who is announcing, and on which domain
//!
//! ADR 0030 §9. PTP's worst question is "which domain is your facility
//! on?", and `--scan` answers it by listening: it opens a read-only
//! socket, hears Announce from every domain at once (the domain is a
//! header field, not an address), and prints what is there. It sends
//! nothing and disturbs nothing — the running follower does not notice
//! it, and neither does the network.

use std::net::Ipv4Addr;
use std::process::ExitCode;

use std::time::{Duration, Instant};

use clap::Parser;
use lunalux_ptp::follower::DelayRespMatch;
use lunalux_ptp::run::{self, RunConfig};
use lunalux_ptp::servo::{ServoConfig, TimestampQuality};
use lunalux_ptp::wire;
use lunalux_ptp_clock::HostClock;
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// The agent-attended bench cap. A person may exceed it with --long-run.
const AGENT_RUN_CAP_S: f64 = 45.0;

#[derive(Parser)]
#[command(name = "ptpwatch", version)]
struct Cli {
    /// Media interface to follow on (never the management NIC — ADR 0020).
    /// Required unless `--host-clock` is given, which runs no follower.
    #[arg(long)]
    interface: Option<String>,

    /// List every grandmaster announcing on this network, on every
    /// domain (ADR 0030 §9).
    ///
    /// For the question PTP handles worst: "which domain is this
    /// facility on?". Listens passively for `--seconds` and prints what
    /// it heard. Sends nothing, joins no clock, and does not disturb a
    /// running follower.
    #[arg(long)]
    scan: bool,

    /// Ask `--interface` what it can timestamp, and print the answer
    /// (ADR 0030 §4).
    ///
    /// Opens no socket, joins no group and starts no follower — it is
    /// the `ethtool -T` question asked the way the follower asks it, so
    /// "why is this machine saying software timestamps" is answerable
    /// before anything is switched on.
    #[arg(long)]
    stamping: bool,

    /// Read **this machine's** PTP clock instead of running a follower of
    /// your own (ADR 0030).
    ///
    /// Opens the shared clock region the node service publishes and
    /// prints what it says. No socket, no multicast group, no Delay_Req —
    /// and no second PTP port on the network, which is the whole reason
    /// the follower moved into the machine's service.
    #[arg(long)]
    host_clock: bool,

    /// PTP domain. SMPTE ST 2059-2 gear ships on 127.
    #[arg(long, default_value_t = wire::SMPTE_DEFAULT_DOMAIN)]
    domain: u8,

    /// How long to run, in seconds.
    #[arg(long, default_value_t = 45.0)]
    seconds: f64,

    /// Authorises a run longer than the 45 s agent cap. A person starts
    /// these; a session does not.
    #[arg(long)]
    long_run: bool,

    /// Timestamp source.
    ///
    /// `auto` — the default — asks for the best this platform can do and
    /// takes what the machine gives: hardware on a Linux NIC with a PHC,
    /// software everywhere else, with the report saying which and why
    /// (ADR 0030 §4 — displayed, not chosen). `hardware` is Linux-only
    /// and still falls back rather than failing; it is here so a run can
    /// be *asked for* explicitly in a log. `software` forces the kernel
    /// path, which is how a Linux box is measured against a Mac on equal
    /// terms.
    #[arg(long, default_value = "auto")]
    timestamps: Stamps,

    /// How Delay_Resp is matched to our Delay_Req. `strict` is
    /// spec-correct and is what the bench grandmaster honours; `tolerant`
    /// is a defensive mode for gear that mislabels responses. See
    /// lunalux_ptp::follower::DelayRespMatch.
    #[arg(long, default_value = "strict")]
    delay_match: Match,

    /// Mean seconds between Delay_Req transmissions. Software
    /// timestamping wants this short: the path-delay estimate is a
    /// minimum over recent measurements, and a minimum is only as good as
    /// the number of samples it is taken over.
    #[arg(long, default_value_t = 0.25)]
    delay_req_interval: f64,

    /// How many recent path-delay measurements the median filter keeps.
    #[arg(long, default_value_t = 64)]
    path_delay_filter: usize,

    /// Samples to discard before the steady-state window opens. Should be
    /// at least --acquire-samples, or the acquisition transient lands in
    /// the steady-state number.
    #[arg(long, default_value_t = 120)]
    warmup_samples: usize,

    /// Tracking proportional gain. Defaults to the profile for
    /// --timestamps.
    #[arg(long)]
    kp: Option<f64>,

    /// Tracking integral gain.
    #[arg(long)]
    ki: Option<f64>,

    /// Proportional gain while acquiring.
    #[arg(long)]
    acquire_kp: Option<f64>,

    /// Integral gain while acquiring.
    #[arg(long)]
    acquire_ki: Option<f64>,

    /// Samples after a step for which the acquisition gains apply.
    #[arg(long)]
    acquire_samples: Option<u64>,

    /// Median pre-filter length in samples; 1 disables it.
    #[arg(long)]
    median: Option<usize>,

    /// Offset band, in microseconds, that a clock must hold to claim a
    /// lock. The unlock band moves with it, keeping the profile's ratio,
    /// unless --unlock-band-us says otherwise.
    #[arg(long)]
    lock_band_us: Option<f64>,

    /// Offset band, in microseconds, that a locked clock must leave to lose
    /// the lock. Equal to --lock-band-us means no hysteresis, which is how
    /// a run reproduces the detector PTP-07 replaced.
    #[arg(long)]
    unlock_band_us: Option<f64>,

    /// How the offset is formed: `paired` (this Sync's forward leg against
    /// the latest Delay_Req's reverse leg) or `path-delay` (the forward leg
    /// less the filtered path delay). Defaults to the profile's: paired
    /// on software stamps (PTP-09), path-delay on hardware.
    #[arg(long)]
    offset_from: Option<OffsetFrom>,

    /// Samples of acquisition whose mean frequency tracking starts from;
    /// 0 hands over the last value. Defaults to the profile's (PTP-09).
    #[arg(long)]
    handover_mean: Option<u64>,

    /// PTP multicast group.
    #[arg(long, default_value_t = wire::PRIMARY_GROUP)]
    group: Ipv4Addr,

    /// Name for this machine in the report.
    #[arg(long)]
    machine: Option<String>,

    /// Also print every steady-state sample as CSV, for plotting and for
    /// re-deriving the summary elsewhere.
    #[arg(long)]
    csv: bool,

    /// Print one `event ...` line the moment the clock loses its lock,
    /// regains it, or steps — with the cause, and the facts around it:
    /// missed Syncs, how late the machine read one, the grandmaster's own
    /// time jumping, the path delay moving (PTP-09). With `--host-clock`,
    /// the machine's clock's changes of state, as its region shows them.
    #[arg(long)]
    events: bool,

    /// Write every PTP message received, with its stamps, and every
    /// Delay_Req sent, to this file — a recording `--replay` can run
    /// through another build or another tuning (PTP-09).
    #[arg(long, value_name = "FILE")]
    record: Option<std::path::PathBuf>,

    /// Run a `--record`ed wire through this build's follower instead of
    /// listening to the network: the same packets at the same instants,
    /// so the only thing that differs is the code and the tuning given
    /// here. Opens no socket.
    #[arg(long, value_name = "FILE")]
    replay: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Stamps {
    Auto,
    Hardware,
    Software,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum OffsetFrom {
    Paired,
    PathDelay,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Match {
    Strict,
    Tolerant,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match real_main(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ptpwatch: {e}");
            ExitCode::FAILURE
        }
    }
}

fn real_main(cli: Cli) -> Result<ExitCode, String> {
    if cli.seconds > AGENT_RUN_CAP_S && !cli.long_run {
        return Err(format!(
            "{:.0} s exceeds the {AGENT_RUN_CAP_S:.0} s bench cap. Pass --long-run to \
             authorise it; that is a person's call, not a session's.",
            cli.seconds
        ));
    }

    if cli.stamping {
        return report_stamping(&cli);
    }
    if cli.host_clock {
        return watch_host_clock(&cli);
    }
    if cli.scan {
        return scan_for_masters(&cli);
    }
    let interface = if cli.replay.is_some() {
        cli.interface
            .clone()
            .unwrap_or_else(|| "(replay)".to_string())
    } else {
        cli.interface.clone().ok_or(
            "--interface names the network to follow PTP on (or --host-clock to read this \
         machine's own clock, or --scan to find grandmasters)",
        )?
    };

    let asked = match cli.timestamps {
        // The best this platform can do. macOS has no PHC at all, so
        // asking for hardware there is asking for an error; Linux asks
        // and takes what the NIC turns out to have.
        Stamps::Auto if cfg!(target_os = "linux") => TimestampQuality::Hardware,
        Stamps::Auto => TimestampQuality::Software,
        Stamps::Hardware => TimestampQuality::Hardware,
        Stamps::Software => TimestampQuality::Software,
    };
    let mut cfg = RunConfig {
        interface,
        group: cli.group,
        domain: cli.domain,
        seconds: cli.seconds,
        quality: asked,
        servo: ServoConfig::for_quality(asked),
        match_mode: match cli.delay_match {
            Match::Strict => DelayRespMatch::Strict,
            Match::Tolerant => DelayRespMatch::Tolerant,
        },
        delay_req_interval_s: cli.delay_req_interval,
        path_delay_filter_len: cli.path_delay_filter.max(1),
        warmup_samples: cli.warmup_samples,
    };

    let machine = cli.machine.clone().unwrap_or_else(hostname);
    // **Open the socket before tuning the servo.** What was asked for is
    // not what was got: a Linux NIC with no PHC gives software
    // timestamps, and hardware gains on a 34 µs software stamp are a
    // loop chasing its own noise. The overrides below are applied after,
    // so an explicit `--kp` still wins over either profile. A replay has
    // no socket: the recording's own stamps are software unless
    // `--timestamps hardware` says otherwise.
    let mut io = match cli.replay {
        Some(_) => None,
        None => Some(lunalux_ptp::open_io(&cfg).map_err(|e| e.to_string())?),
    };
    cfg.quality = match (&io, cli.timestamps) {
        (Some(io), _) => io.quality(),
        (None, Stamps::Hardware) => TimestampQuality::Hardware,
        (None, _) => TimestampQuality::Software,
    };
    cfg.servo = ServoConfig::for_quality(cfg.quality);
    let servo = &mut cfg.servo;
    if let Some(v) = cli.kp {
        servo.kp = v;
    }
    if let Some(v) = cli.ki {
        servo.ki = v;
    }
    if let Some(v) = cli.acquire_kp {
        servo.acquire_kp = v;
    }
    if let Some(v) = cli.acquire_ki {
        servo.acquire_ki = v;
    }
    if let Some(v) = cli.acquire_samples {
        servo.acquire_samples = v;
    }
    if let Some(v) = cli.median {
        servo.median_len = v.max(1);
    }
    if let Some(v) = cli.lock_band_us {
        let ratio = servo.unlock_threshold_ns / servo.lock_threshold_ns;
        servo.lock_threshold_ns = v * 1_000.0;
        servo.unlock_threshold_ns = servo.lock_threshold_ns * ratio;
    }
    if let Some(v) = cli.unlock_band_us {
        servo.unlock_threshold_ns = v * 1_000.0;
    }
    if let Some(v) = cli.offset_from {
        servo.paired_legs = matches!(v, OffsetFrom::Paired);
    }
    if let Some(v) = cli.handover_mean {
        servo.handover_mean_samples = v;
    }

    let events = cli.events;
    let mut on_event = |event: &lunalux_ptp::lockwatch::ClockEvent, start: f64| {
        if events {
            use std::io::Write;
            println!("{}", event.line(start));
            let _ = std::io::stdout().flush();
        }
    };
    let summary = match (io.as_mut(), &cli.replay) {
        (Some(io), _) => {
            eprintln!(
                "ptpwatch: {} — listening {:.0} s",
                lunalux_ptp::sys::describe(io.as_ref()),
                cfg.seconds
            );
            let mut record = match &cli.record {
                Some(path) => Some(std::io::BufWriter::new(
                    std::fs::File::create(path)
                        .map_err(|e| format!("--record {}: {e}", path.display()))?,
                )),
                None => None,
            };
            let summary = run::run_watching(
                io.as_mut(),
                &cfg,
                &machine,
                &mut on_event,
                record.as_mut().map(|w| w as &mut dyn std::io::Write),
            )
            .map_err(|e| e.to_string())?;
            if let Some(mut w) = record {
                use std::io::Write;
                w.flush().map_err(|e| format!("--record: {e}"))?;
            }
            summary
        }
        (None, Some(path)) => {
            eprintln!("ptpwatch: replaying {}", path.display());
            let file = std::fs::File::open(path)
                .map_err(|e| format!("--replay {}: {e}", path.display()))?;
            run::replay(
                &mut std::io::BufReader::new(file),
                &cfg,
                &machine,
                &mut on_event,
            )
            .map_err(|e| e.to_string())?
        }
        (None, None) => unreachable!("a run without --replay opened a socket above"),
    };

    print!("{}", summary.render_text());
    if cli.csv {
        println!(
            "\nlocal_ns,offset_ns,filtered_offset_ns,path_delay_ns,freq_ppb,state,stepped,\
             sequence_id,syncs_missed,since_last_ns,read_lag_ns,origin_jump_ns,delay_sample_ns"
        );
        for s in &summary.series {
            println!(
                "{:.0},{:.1},{:.1},{:.1},{:.1},{},{},{},{},{:.0},{:.0},{:.0},{}",
                s.local_ns,
                s.offset_ns,
                s.filtered_offset_ns,
                s.path_delay_ns,
                s.freq_ppb,
                s.state.name(),
                s.stepped,
                s.seen.sequence_id,
                s.seen.syncs_missed,
                s.seen.since_last_ns,
                s.seen.read_lag_ns,
                s.seen.origin_jump_ns,
                s.seen
                    .delay_sample_ns
                    .map_or_else(String::new, |d| format!("{d:.0}")),
            );
        }
    }

    // A run that never locked is a failed measurement, and the exit code
    // should say so to whatever script started it.
    Ok(if summary.final_state.is_locked() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `--stamping`: what this NIC can do about timestamps, and what it
/// cannot.
///
/// The whole of ADR 0030 §4's "displayed, not chosen" from the other
/// side: before a follower exists, a person can find out what one would
/// get here and why. Exits non-zero when the answer is software, so a
/// bench script can assert either outcome.
fn report_stamping(cli: &Cli) -> Result<ExitCode, String> {
    let interface = cli
        .interface
        .clone()
        .ok_or("--stamping needs --interface: the network to ask about")?;

    #[cfg(target_os = "linux")]
    {
        use lunalux_ptp::sys::phc::TimestampSupport;
        let support = TimestampSupport::probe(&interface).map_err(|e| e.to_string())?;
        println!("interface={interface}");
        println!("phc_index={}", support.phc_index);
        println!("rx_hardware={}", support.rx_hardware);
        println!("tx_hardware={}", support.tx_hardware);
        println!("raw_hardware={}", support.raw_hardware);
        println!("ptp_v2_event_filter={}", support.ptp_v2_event_filter);
        match support.hardware_or_why_not() {
            Ok(index) => {
                println!("mechanism=hardware");
                println!("clock=/dev/ptp{index}");
                Ok(ExitCode::SUCCESS)
            }
            Err(why) => {
                println!("mechanism=software");
                println!("why={why}");
                Ok(ExitCode::FAILURE)
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        println!("interface={interface}");
        println!("phc_index=-1");
        println!("mechanism=software");
        println!(
            "why=this platform has no NIC PTP hardware clock and no hardware \
             timestamping at all (ADR 0027); the kernel stamps on the host CPU"
        );
        Ok(ExitCode::FAILURE)
    }
}

/// `--scan`: list every grandmaster announcing, on every domain.
///
/// One table, ordered the way a person reads it: the nearest, best
/// grandmaster first. **It elects nothing** — BMCA picks the master, the
/// operator picks the domain, and this only says what is out there.
fn scan_for_masters(cli: &Cli) -> Result<ExitCode, String> {
    let interface = cli
        .interface
        .clone()
        .ok_or("--scan needs --interface: the network to listen for grandmasters on")?;
    let seconds = if cli.seconds > lunalux_ptp::scan::MAX_SCAN_SECONDS {
        // The crate clamps anyway; saying so beats a silently shorter
        // scan than the one that was asked for.
        eprintln!(
            "ptpwatch: a scan is capped at {:.0}s; listening for that",
            lunalux_ptp::scan::MAX_SCAN_SECONDS
        );
        lunalux_ptp::scan::MAX_SCAN_SECONDS
    } else {
        cli.seconds
    };

    let mut cfg = lunalux_ptp::scan::ScanConfig::on(&interface);
    cfg.seconds = seconds;
    eprintln!(
        "ptpwatch: listening on {interface} for {:.0}s — every domain at once, sending nothing",
        seconds
    );
    let report = lunalux_ptp::scan::scan(&cfg).map_err(|e| e.to_string())?;

    println!(
        "heard {} PTP message(s), {} Announce, on domain(s) {}",
        report.messages,
        report.announces,
        if report.domains.is_empty() {
            "none".to_string()
        } else {
            report
                .domains
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    if report.unparsed > 0 {
        println!(
            "({} message(s) were not PTPv2 or were too short)",
            report.unparsed
        );
    }
    println!();

    if report.masters.is_empty() {
        if let Some(advice) = &report.advice {
            println!("{advice}");
        }
        // Nothing found is a failed search, and the exit code says so to
        // whatever script started this.
        return Ok(ExitCode::FAILURE);
    }

    println!(
        "{:<7} {:<24} {:>4} {:>4} {:>5} {:>5} {:>4} {:<9} {:>4} {:>7} FROM",
        "DOMAIN",
        "GRANDMASTER",
        "PRI1",
        "PRI2",
        "CLASS",
        "ACCUR",
        "STEP",
        "TIMESCALE",
        "SEEN",
        "EVERY"
    );
    for master in &report.masters {
        println!(
            "{:<7} {:<24} {:>4} {:>4} {:>5} {:>5} {:>4} {:<9} {:>4} {:>7} {}{}",
            master.domain,
            master.identity,
            master.priority1,
            master.priority2,
            master.clock_class,
            master.clock_accuracy,
            master.steps_removed,
            master.timescale.name(),
            master.announces,
            // How often it announces, which is the answer to "how long
            // should I have scanned for".
            match master.announce_interval_s {
                Some(every) if every < 1.0 => format!("{:.0}ms", every * 1000.0),
                Some(every) => format!("{every:.0}s"),
                None => "-".to_string(),
            },
            master.source,
            if master.is_grandmaster_itself() {
                String::new()
            } else {
                format!(" (relayed by {})", master.announced_by)
            }
        );
    }
    if let Some(advice) = &report.advice {
        println!();
        println!("{advice}");
    }
    println!();
    println!("Set the domain you want in LunaLux Bench's Settings, then switch PTP on.");
    Ok(ExitCode::SUCCESS)
}

/// `--host-clock`: print what this machine's PTP service is publishing.
///
/// Every line is `key=value`, so a person can read it and a shell script
/// can `grep` it without either of them parsing anything. `anchor_*` and
/// `freq_ppb` are the published estimate itself rather than a derivation
/// of it — two readers printing the same three numbers is what "one
/// follower, one clock" *means*, and it is checkable from outside.
fn watch_host_clock(cli: &Cli) -> Result<ExitCode, String> {
    let clock = HostClock::open().map_err(|e| e.to_string())?;
    let host = SystemTimeBase::new();
    eprintln!(
        "ptpwatch: reading this machine's PTP clock at {} — no follower, no socket",
        clock.path().display()
    );

    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(cli.seconds.max(0.0));
    let mut locked;
    // (locked, steps, error_us) at the last reading, and when the lock
    // was last lost — for `--events`.
    let mut last: Option<(bool, u32, f64)> = None;
    let mut lost_at: Option<Instant> = None;
    loop {
        let raw = host.raw_clock_ns().unwrap_or(0);
        match clock.read() {
            Ok(published) => {
                locked = published.is_locked();
                let error_us = published.error_ns as f64 / 1000.0;
                if cli.events {
                    let t = started.elapsed().as_secs_f64();
                    // Where the clock stood when the watch began: a watch
                    // started mid-settle would otherwise open on a
                    // `locked` line with no loss before it.
                    if last.is_none() {
                        println!(
                            "event start t={t:.3}s state={} error_us={error_us:.1} steps={}",
                            published.state.name(),
                            published.steps
                        );
                    }
                    if let Some((was_locked, was_steps, was_error_us)) = last {
                        if published.steps > was_steps {
                            println!(
                                "event step t={t:.3}s steps={} error_us={error_us:.1}",
                                published.steps
                            );
                        }
                        if was_locked && !locked {
                            lost_at = Some(Instant::now());
                            println!(
                                "event lock_lost t={t:.3}s state={} error_us={error_us:.1} \
                                 error_before_us={was_error_us:.1}",
                                published.state.name()
                            );
                        } else if !was_locked && locked {
                            let out = lost_at
                                .take()
                                .map(|at| format!(" out_for_s={:.1}", at.elapsed().as_secs_f64()))
                                .unwrap_or_default();
                            println!("event locked t={t:.3}s error_us={error_us:.1}{out}");
                        }
                    }
                    last = Some((locked, published.steps, error_us));
                }
                let gm = lunalux_ptp_clock::grandmaster_of(&published)
                    .map(|g| g.identity)
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "raw_ns={raw} ptp_ns={} state={} locked={} error_us={:.3} gm={gm} \
                     domain={} mechanism={} anchor_raw_ns={} anchor_ptp_ns={} \
                     freq_ppb={:.3} steps={} writer_pid={}",
                    published.estimate(raw),
                    published.state.name(),
                    published.is_locked(),
                    published.error_ns as f64 / 1000.0,
                    published.domain,
                    // PTP-06: the precision this clock may be claimed at
                    // differs by two orders of magnitude between the two,
                    // and it is in the region so a reader holding the
                    // clock never has to ask the control channel which
                    // one it is holding.
                    published.mechanism.name(),
                    published.anchor_raw_ns,
                    published.anchor_ptp_ns,
                    published.freq_ppb,
                    published.steps,
                    published.writer_pid,
                );
            }
            // Never fatal mid-run: a service switched off under a watcher
            // is exactly what a watcher is for.
            Err(e) => {
                locked = false;
                println!("raw_ns={raw} state=unavailable why=\"{e}\"");
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    // Same contract as a follower run: a clock that is not locked is a
    // failed measurement, and the exit code says so to whatever started
    // this.
    Ok(if locked {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// The bench cap is enforced in the tool, not left to the operator to
    /// remember — and the escape hatch exists, because the owner asked for
    /// a way to watch for longer than 45 s even if no session ever runs it.
    #[test]
    fn a_long_run_needs_explicit_authorisation() {
        let cli = Cli::try_parse_from(["ptpwatch", "--interface", "en5", "--seconds", "600"])
            .expect("parses");
        let err = real_main(cli).unwrap_err();
        assert!(err.contains("--long-run"), "unhelpful refusal: {err}");
    }

    /// The defaults are the SMPTE profile's, so a bare invocation against
    /// broadcast gear is the right invocation.
    #[test]
    fn the_defaults_are_the_smpte_profile() {
        let cli = Cli::try_parse_from(["ptpwatch", "--interface", "en5"]).expect("parses");
        assert_eq!(cli.domain, 127);
        assert_eq!(cli.group, wire::PRIMARY_GROUP);
        assert_eq!(cli.seconds, 45.0);
    }
}
