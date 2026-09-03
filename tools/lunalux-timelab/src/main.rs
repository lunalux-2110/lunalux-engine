//! LunaLux Timelab — what the macOS clock and timer stack actually delivers.
//!
//! Research instrument for the timing track
//! (`../lunalux-meta/goals/timing-research.md` question 1; ADR 0006). Each
//! subcommand is one rerunnable experiment:
//!
//! - `timelab clocks` — resolution, read cost and pairwise drift of every
//!   clock a macOS process can read.
//! - `timelab sleep` — wakeup error for four wait strategies across the
//!   intervals a paced ST 2110 sender cares about, at several thread
//!   priorities.
//! - `timelab constraint-sweep` — which parameter of the Mach
//!   time-constraint policy the grant floor binds on, and what a granted
//!   small-budget reservation actually delivers.
//! - `timelab socket-ts` — whether the kernel's UDP receive timestamp beats
//!   a userspace clock read after `recvmsg`.
//! - `timelab ptp` — what PTP is on the media network, and how far this
//!   Mac's clock is from whatever is mastering it.
//!
//! Every subcommand prints a human-readable report and, with `--json`, a
//! machine-readable document carrying the machine, the moment and the exact
//! configuration that produced it — the form committed under
//! `results/<date>-<machine>/` so a number can always be traced back.
//!
//! Methodology is uniform: warmup is discarded, results are percentiles
//! (never a bare mean), repeat counts are configurable, and macOS APIs are
//! named in the module that calls them.
//!
//! macOS-only by construction. The binary builds everywhere so CI stays
//! cross-platform, but on other targets it exits with a diagnostic rather
//! than pretending to measure something.

use clap::{Parser, Subcommand, ValueEnum};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;

// The measurement modules use these; the non-macOS stub does not, and a
// tool that only builds on one platform is not worth splitting the helpers
// out of.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod json;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod report;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod stats;

// The PTP wire parser and its analysis are platform-independent and stay
// compiled everywhere, so their tests (including the fixture replay) run on
// every CI target — only the live capture below is macOS-only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod ptp;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod ptp_pcap;

#[cfg(target_os = "macos")]
mod cmd_clocks;
#[cfg(target_os = "macos")]
mod cmd_constraint;
#[cfg(target_os = "macos")]
mod cmd_ptp;
#[cfg(target_os = "macos")]
mod cmd_sleep;
#[cfg(target_os = "macos")]
mod cmd_socket_ts;
#[cfg(target_os = "macos")]
mod pacing;
#[cfg(target_os = "macos")]
mod sys;

/// LunaLux Timelab: measures macOS clock, timer and socket-timestamp
/// behaviour for the timing research track.
#[derive(Parser)]
#[command(name = "timelab", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Clock resolution, read cost and pairwise drift.
    Clocks {
        /// Total clock reads used for the read-cost measurement.
        #[arg(long, default_value_t = 1_000_000)]
        reads: usize,
        /// Reads per timed batch.
        #[arg(long, default_value_t = 1_000)]
        batch: usize,
        /// Batches discarded before recording starts.
        #[arg(long, default_value_t = 50)]
        warmup_batches: usize,
        /// Back-to-back reads used for the resolution measurement.
        #[arg(long, default_value_t = 200_000)]
        resolution_reads: usize,
        /// Window the drift measurement spans, in seconds.
        #[arg(long, default_value_t = 10)]
        drift_secs: u64,
        /// Sample points across that window.
        #[arg(long, default_value_t = 101)]
        drift_samples: usize,
        #[arg(long)]
        json: bool,
    },
    /// Wakeup error for each wait strategy, interval and thread priority.
    Sleep {
        /// Target intervals in nanoseconds. Defaults are the 1080p59.94
        /// packet cadence plus the decade steps around it.
        #[arg(long, value_delimiter = ',', default_values_t = [3_704u64, 10_000, 100_000, 1_000_000])]
        interval_ns: Vec<u64>,
        /// Wait strategies to measure.
        #[arg(long, value_delimiter = ',', value_enum, default_values_t = MethodArg::value_variants().to_vec())]
        method: Vec<MethodArg>,
        /// Thread priorities to measure at.
        #[arg(long, value_delimiter = ',', value_enum, default_values_t = PriorityArg::value_variants().to_vec())]
        priority: Vec<PriorityArg>,
        /// Recorded wakeups per combination, before the time cap.
        #[arg(long, default_value_t = 50_000)]
        samples: usize,
        /// Wakeups discarded before recording starts.
        #[arg(long, default_value_t = 200)]
        warmup: usize,
        /// Ceiling on one combination's wall time.
        #[arg(long, default_value_t = 2.0)]
        max_run_secs: f64,
        /// How early spin-hybrid stops sleeping and starts spinning.
        #[arg(long, default_value_t = 100_000)]
        spin_margin_ns: u64,
        #[arg(long)]
        json: bool,
    },
    /// Which parameter the Mach time-constraint grant floor binds on.
    ConstraintSweep {
        /// Grid `period` values, nanoseconds.
        #[arg(long, value_delimiter = ',', default_values_t = [3_704u64, 10_000, 25_000, 50_000, 100_000, 250_000, 1_000_000, 10_000_000])]
        period_ns: Vec<u64>,
        /// Grid `computation` values, nanoseconds — swept independently of
        /// the period, which is the whole point of this subcommand.
        #[arg(long, value_delimiter = ',', default_values_t = [1_000u64, 5_000, 10_000, 25_000, 50_000, 100_000, 500_000])]
        computation_ns: Vec<u64>,
        /// What to put in `constraint` for each grid cell.
        #[arg(long, value_delimiter = ',', value_enum, default_values_t = ConstraintModeArg::value_variants().to_vec())]
        constraint_mode: Vec<ConstraintModeArg>,
        /// Whether to map the grid with `preemptible` set, clear, or both.
        #[arg(long, value_enum, default_value_t = PreemptibleArg::Both)]
        preemptible: PreemptibleArg,
        /// Periods the pacing phase measures. The two below TR-01's 100 us
        /// floor are there to be measured whenever the kernel grants them.
        #[arg(long, value_delimiter = ',', default_values_t = [25_000u64, 50_000, 100_000, 200_000, 500_000, 1_000_000])]
        pace_period_ns: Vec<u64>,
        /// Computation budgets the pacing phase declares.
        #[arg(long, value_delimiter = ',', default_values_t = [10_000u64, 25_000, 50_000, 100_000])]
        pace_computation_ns: Vec<u64>,
        /// Fractions of the declared budget the paced thread spends. Values
        /// above 1.0 overrun it deliberately.
        #[arg(long, value_delimiter = ',', default_values_t = [0.1f64, 0.5, 1.5])]
        budget_use: Vec<f64>,
        /// Skip the pure-spin control row (a thread that never sleeps) on
        /// each granted reservation.
        #[arg(long)]
        no_spin_control: bool,
        /// Recorded wakeups per pacing run, before the time cap.
        #[arg(long, default_value_t = 50_000)]
        samples: usize,
        /// Wakeups discarded before recording starts.
        #[arg(long, default_value_t = 200)]
        warmup: usize,
        /// Ceiling on one pacing run's wall time.
        #[arg(long, default_value_t = 2.0)]
        max_run_secs: f64,
        /// Bisection stops when the bracket is this narrow; 0 means one
        /// mach tick.
        #[arg(long, default_value_t = 0)]
        bisect_tolerance_ns: u64,
        /// Map grants and boundaries only — skip the pacing phase.
        #[arg(long)]
        no_pacing: bool,
        #[arg(long)]
        json: bool,
    },
    /// Kernel UDP receive timestamps vs a post-recvmsg clock read.
    SocketTs {
        /// Recorded packets per pass.
        #[arg(long, default_value_t = 5_000)]
        packets: usize,
        /// Packets discarded before recording starts.
        #[arg(long, default_value_t = 200)]
        warmup: usize,
        /// Sender pacing interval in nanoseconds.
        #[arg(long, default_value_t = 100_000)]
        interval_ns: u64,
        /// Datagram size; 1440 is a realistic ST 2110-20 packet.
        #[arg(long, default_value_t = 1_440)]
        payload_bytes: usize,
        /// Busy-spin threads for the loaded pass. 0 uses one per logical CPU.
        #[arg(long, default_value_t = 0)]
        load_spin_threads: usize,
        /// Loopback flood senders for the loaded pass.
        #[arg(long, default_value_t = 2)]
        load_flood_threads: usize,
        /// Only run the idle passes.
        #[arg(long)]
        no_load: bool,
        #[arg(long)]
        json: bool,
    },
    /// What PTP is on the network, and our clock's offset from it.
    Ptp {
        /// Interface to listen on — the media network (ADR 0020).
        #[arg(long, default_value = "en5")]
        iface: String,
        /// PTP multicast group. The peer-delay group is always joined
        /// alongside it.
        #[arg(long, default_value_t = ptp::PRIMARY_GROUP)]
        group: Ipv4Addr,
        /// Seconds to listen. 45 is the project's cap on an unattended
        /// bench run; longer needs the owner's say-so.
        #[arg(long, default_value_t = 45)]
        secs: u64,
        /// Analyze only this PTP domain (SMPTE ST 2059-2 uses 127).
        /// Omitted, every domain heard is reported.
        #[arg(long)]
        domain: Option<u8>,
        /// Replay a capture instead of listening. Measures against the
        /// capture's wall-clock timestamps, not the media timebase.
        #[arg(long)]
        pcap: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

/// Wait strategies, as CLI values.
#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
enum MethodArg {
    ThreadSleep,
    Nanosleep,
    MachWaitUntil,
    SpinHybrid,
    Spin,
}

/// Thread priorities, as CLI values.
#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
enum PriorityArg {
    Default,
    QosUserInteractive,
    TimeConstraint,
}

/// What a grid cell puts in the policy's `constraint` field, as CLI values.
#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ConstraintModeArg {
    Computation,
    HalfPeriod,
    Period,
    TwicePeriod,
}

/// Which values of the policy's `preemptible` flag to map.
#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
enum PreemptibleArg {
    No,
    Yes,
    Both,
}

#[cfg(target_os = "macos")]
impl PreemptibleArg {
    fn values(self) -> Vec<bool> {
        match self {
            PreemptibleArg::No => vec![false],
            PreemptibleArg::Yes => vec![true],
            PreemptibleArg::Both => vec![false, true],
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("timelab: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn run(command: Command) -> Result<(), String> {
    use crate::sys::machine::Machine;

    let machine = Machine::detect();
    match command {
        Command::Clocks {
            reads,
            batch,
            warmup_batches,
            resolution_reads,
            drift_secs,
            drift_samples,
            json,
        } => {
            let cfg = cmd_clocks::Config {
                reads,
                batch,
                warmup_batches,
                resolution_reads,
                drift_secs,
                drift_samples,
            };
            let report = cmd_clocks::run(&cfg);
            emit(
                "clocks",
                &machine,
                cfg.to_json(),
                cmd_clocks::to_json(&report),
                cmd_clocks::render_text(&report),
                json,
            );
            Ok(())
        }
        Command::Sleep {
            interval_ns,
            method,
            priority,
            samples,
            warmup,
            max_run_secs,
            spin_margin_ns,
            json,
        } => {
            let cfg = cmd_sleep::Config {
                intervals_ns: interval_ns,
                methods: method.into_iter().map(MethodArg::into_method).collect(),
                priorities: priority.into_iter().map(PriorityArg::into_kind).collect(),
                samples,
                warmup,
                max_run_secs,
                spin_margin_ns,
            };
            let report = cmd_sleep::run(&cfg);
            emit(
                "sleep",
                &machine,
                cfg.to_json(),
                cmd_sleep::to_json(&report),
                cmd_sleep::render_text(&report),
                json,
            );
            Ok(())
        }
        Command::ConstraintSweep {
            period_ns,
            computation_ns,
            constraint_mode,
            preemptible,
            pace_period_ns,
            pace_computation_ns,
            budget_use,
            no_spin_control,
            samples,
            warmup,
            max_run_secs,
            bisect_tolerance_ns,
            no_pacing,
            json,
        } => {
            let cfg = cmd_constraint::Config {
                periods_ns: period_ns,
                computations_ns: computation_ns,
                constraint_modes: constraint_mode
                    .into_iter()
                    .map(ConstraintModeArg::into_mode)
                    .collect(),
                preemptible: preemptible.values(),
                pace_periods_ns: pace_period_ns,
                pace_computations_ns: pace_computation_ns,
                budget_use,
                spin_control: !no_spin_control,
                samples,
                warmup,
                max_run_secs,
                bisect_tolerance_ns,
                run_pacing: !no_pacing,
            };
            let report = cmd_constraint::run(&cfg);
            emit(
                "constraint-sweep",
                &machine,
                cfg.to_json(),
                cmd_constraint::to_json(&report),
                cmd_constraint::render_text(&report),
                json,
            );
            Ok(())
        }
        Command::SocketTs {
            packets,
            warmup,
            interval_ns,
            payload_bytes,
            load_spin_threads,
            load_flood_threads,
            no_load,
            json,
        } => {
            let cfg = cmd_socket_ts::Config {
                packets,
                warmup,
                interval_ns,
                payload_bytes,
                load_spin_threads: if load_spin_threads == 0 {
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4)
                } else {
                    load_spin_threads
                },
                load_flood_threads,
                run_loaded: !no_load,
            };
            let report = cmd_socket_ts::run(&cfg).map_err(|e| e.to_string())?;
            emit(
                "socket-ts",
                &machine,
                cfg.to_json(),
                cmd_socket_ts::to_json(&report),
                cmd_socket_ts::render_text(&report),
                json,
            );
            Ok(())
        }
        Command::Ptp {
            iface,
            group,
            secs,
            domain,
            pcap,
            json,
        } => {
            let cfg = cmd_ptp::Config {
                interface: iface,
                group,
                secs,
                domain,
                pcap,
            };
            let report = cmd_ptp::run(&cfg)?;
            emit(
                "ptp",
                &machine,
                cfg.to_json(),
                cmd_ptp::to_json(&report),
                cmd_ptp::render_text(&report),
                json,
            );
            Ok(())
        }
    }
}

/// One place decides text-vs-JSON, so no subcommand can forget the machine
/// block.
#[cfg(target_os = "macos")]
fn emit(
    command: &str,
    machine: &crate::sys::machine::Machine,
    config: json::Json,
    results: json::Json,
    text: String,
    as_json: bool,
) {
    if as_json {
        print!(
            "{}",
            report::envelope(command, machine.to_json(), config, results).to_pretty_string()
        );
    } else {
        print!("{}", machine.render_text());
        println!();
        print!("{text}");
    }
}

#[cfg(target_os = "macos")]
impl MethodArg {
    fn into_method(self) -> cmd_sleep::Method {
        match self {
            MethodArg::ThreadSleep => cmd_sleep::Method::ThreadSleep,
            MethodArg::Nanosleep => cmd_sleep::Method::Nanosleep,
            MethodArg::MachWaitUntil => cmd_sleep::Method::MachWaitUntil,
            MethodArg::SpinHybrid => cmd_sleep::Method::SpinHybrid,
            MethodArg::Spin => cmd_sleep::Method::Spin,
        }
    }
}

#[cfg(target_os = "macos")]
impl ConstraintModeArg {
    fn into_mode(self) -> cmd_constraint::ConstraintMode {
        use cmd_constraint::ConstraintMode;
        match self {
            ConstraintModeArg::Computation => ConstraintMode::EqComputation,
            ConstraintModeArg::HalfPeriod => ConstraintMode::HalfPeriod,
            ConstraintModeArg::Period => ConstraintMode::EqPeriod,
            ConstraintModeArg::TwicePeriod => ConstraintMode::TwicePeriod,
        }
    }
}

#[cfg(target_os = "macos")]
impl PriorityArg {
    fn into_kind(self) -> sys::priority::PriorityKind {
        match self {
            PriorityArg::Default => sys::priority::PriorityKind::Default,
            PriorityArg::QosUserInteractive => sys::priority::PriorityKind::QosUserInteractive,
            PriorityArg::TimeConstraint => sys::priority::PriorityKind::TimeConstraint,
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn run(_command: Command) -> Result<(), String> {
    Err(
        "this tool measures Darwin clock and timer APIs and only runs on macOS \
         (Linux timing is timing-research.md question 5)"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn sleep_defaults_include_the_packet_cadence() {
        let cli = Cli::try_parse_from(["timelab", "sleep"]).unwrap();
        let Command::Sleep {
            interval_ns,
            method,
            priority,
            ..
        } = cli.command
        else {
            panic!("expected the sleep subcommand");
        };
        assert!(interval_ns.contains(&3_704));
        assert_eq!(method.len(), 5);
        assert_eq!(priority.len(), 3);
    }

    #[test]
    fn comma_separated_lists_parse() {
        let cli = Cli::try_parse_from([
            "timelab",
            "sleep",
            "--interval-ns",
            "1000,2000",
            "--method",
            "spin",
        ])
        .unwrap();
        let Command::Sleep {
            interval_ns,
            method,
            ..
        } = cli.command
        else {
            panic!("expected the sleep subcommand");
        };
        assert_eq!(interval_ns, vec![1_000, 2_000]);
        assert_eq!(method, vec![MethodArg::Spin]);
    }
}
