//! LunaLux Probe — the swiss-army-knife CLI for looking at ST 2110 streams.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-probe.md`. M1 scope: classic
//! pcap input only (live capture arrives with `lunalux-stream` at M2).

mod analyze;
mod cmd_dump;
mod cmd_info;
mod cmd_stats;
mod pcap;
mod unwrap;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

/// LunaLux Probe: CLI analyzer for ST 2110 streams — pcap or live, stats
/// and PNG frame dumps.
#[derive(Parser)]
#[command(name = "probe", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Identify streams in a pcap: packet count, payload type, byte rate,
    /// inferred geometry and frame cadence.
    Info { pcap: PathBuf },
    /// Per-stream packet/frame counts, ext-seq loss detection, inter-packet
    /// timing, and bitrate.
    Stats {
        pcap: PathBuf,
        /// Emit the stable machine-readable JSON form.
        #[arg(long)]
        json: bool,
    },
    /// Depacketize video frames and write one PNG per frame.
    Dump {
        pcap: PathBuf,
        /// Output directory for PNG frames (created if missing).
        #[arg(long, value_name = "DIR")]
        png: PathBuf,
        /// Frame width in pixels; overrides SRD inference and --sdp.
        #[arg(long)]
        width: Option<u32>,
        /// Frame height in pixels; overrides SRD inference and --sdp.
        #[arg(long)]
        height: Option<u32>,
        /// SDP file to read geometry from (used when width/height aren't
        /// given explicitly and SRD inference isn't trusted).
        #[arg(long)]
        sdp: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("probe: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Info { pcap } => {
            let data = read_file(&pcap)?;
            let analysis = analyze::analyze(&data).map_err(|e| e.to_string())?;
            print!("{}", cmd_info::render_text(&analysis));
            Ok(())
        }
        Command::Stats { pcap, json } => {
            let data = read_file(&pcap)?;
            let analysis = analyze::analyze(&data).map_err(|e| e.to_string())?;
            let stats = cmd_stats::all_stream_stats(&analysis);
            if json {
                print!("{}", cmd_stats::render_json(&analysis, &stats));
            } else {
                print!("{}", cmd_stats::render_text(&analysis, &stats));
            }
            Ok(())
        }
        Command::Dump {
            pcap,
            png,
            width,
            height,
            sdp,
        } => {
            let data = read_file(&pcap)?;
            let analysis = analyze::analyze(&data).map_err(|e| e.to_string())?;
            let sdp_geometry = match sdp {
                Some(path) => Some(read_sdp_geometry(&path)?),
                None => None,
            };
            let over = cmd_dump::GeometryOverride { width, height };
            let results =
                cmd_dump::dump(&analysis, &png, over, sdp_geometry).map_err(|e| e.to_string())?;
            for (key, frames) in results {
                println!(
                    "stream {}:{} ssrc=0x{:08x}: wrote {} frame(s)",
                    key.dst_ip, key.dst_port, key.ssrc, frames
                );
            }
            Ok(())
        }
    }
}

fn read_file(path: &PathBuf) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn read_sdp_geometry(path: &PathBuf) -> Result<(u32, u32), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let outcome =
        lunalux_sdp::parse(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    outcome
        .description
        .media
        .iter()
        .find_map(|m| m.video_format.as_ref().map(|v| (v.width, v.height)))
        .ok_or_else(|| {
            format!(
                "{}: no video m= section with a typed fmtp width/height",
                path.display()
            )
        })
}
