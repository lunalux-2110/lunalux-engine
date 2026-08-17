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
//! - `timelab socket-ts` — whether the kernel's UDP receive timestamp beats
//!   a userspace clock read after `recvmsg`.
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

#[cfg(target_os = "macos")]
mod cmd_clocks;
#[cfg(target_os = "macos")]
mod cmd_sleep;
#[cfg(target_os = "macos")]
mod cmd_socket_ts;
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
