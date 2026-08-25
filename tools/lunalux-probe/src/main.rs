//! LunaLux Probe — the swiss-army-knife CLI for looking at ST 2110 streams.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-probe.md`. M1 scope was pcap
//! input only; M2 (`probe live`) adds a real `lunalux-stream` receiver
//! session, so Probe no longer needs a capture in hand to look at a stream.

mod analyze;
mod cmd_dump;
mod cmd_info;
mod cmd_live;
mod cmd_stats;
mod json;
mod png_writer;

use clap::{Parser, Subcommand};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// LunaLux Probe: CLI analyzer for ST 2110 streams — pcap or live, stats
/// and PNG frame dumps.
#[derive(Parser)]
#[command(name = "probe", version)]
struct Cli {
    /// Settings file to read instead of this machine's own
    /// (`~/Library/Application Support/LunaLux/config.toml` on macOS).
    /// Every flag below still overrides what it says.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Identify streams in a pcap: packet count, payload type, byte rate,
    /// inferred geometry and frame cadence.
    Info {
        pcap: PathBuf,
        /// Emit the stable machine-readable JSON form.
        #[arg(long)]
        json: bool,
    },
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
    /// Join a stream live via a real `lunalux-stream` receiver session:
    /// periodic stats lines, optional PNG snapshots, and an exit code that
    /// reflects whether anything unexplained was dropped.
    Live {
        /// SDP file describing the stream to join.
        sdp: Option<PathBuf>,
        /// Manual mode (no SDP): multicast group or unicast address.
        /// Defaults to the first group of the settings file's receive
        /// range. Manual mode still needs --width/--height.
        #[arg(long)]
        addr: Option<Ipv4Addr>,
        /// Manual mode: UDP port. Defaults to the settings file's receive
        /// port.
        #[arg(long)]
        port: Option<u16>,
        /// Manual mode: frame width in pixels.
        #[arg(long)]
        width: Option<u32>,
        /// Manual mode: frame height in pixels.
        #[arg(long)]
        height: Option<u32>,
        /// Accept only this RTP payload type (overrides the SDP's, if one
        /// was given).
        #[arg(long)]
        payload_type: Option<u8>,
        /// Join on this interface, by kernel name (e.g. `en7`). Defaults
        /// to the settings file's interface.
        #[arg(long)]
        iface: Option<String>,
        /// Seconds between stats lines.
        #[arg(long, default_value_t = 1.0)]
        interval: f64,
        /// Emit stats lines as JSON (one object per line) instead of text.
        #[arg(long)]
        json: bool,
        /// Write a PNG snapshot every N assembled frames.
        #[arg(long, value_name = "N")]
        png_every: Option<u64>,
        /// Write a PNG snapshot of every damaged frame.
        #[arg(long)]
        png_on_damage: bool,
        /// Output directory for PNG snapshots. Required with
        /// --png-every/--png-on-damage.
        #[arg(long, value_name = "DIR")]
        png_dir: Option<PathBuf>,
        /// Stop after this many seconds (omit to run until interrupted).
        #[arg(long)]
        duration: Option<f64>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command, cli.config.as_deref()) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("probe: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command, config_path: Option<&Path>) -> Result<ExitCode, String> {
    match command {
        Command::Info { pcap, json } => {
            let data = read_file(&pcap)?;
            let analysis = analyze::analyze(&data).map_err(|e| e.to_string())?;
            if json {
                print!("{}", cmd_info::render_json(&analysis));
            } else {
                print!("{}", cmd_info::render_text(&analysis));
            }
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
        Command::Live {
            sdp,
            addr,
            port,
            width,
            height,
            payload_type,
            iface,
            interval,
            json,
            png_every,
            png_on_damage,
            png_dir,
            duration,
        } => {
            // The settings file is read only for `live` — the pcap
            // subcommands touch no network and have nothing to resolve.
            // Read, never written: a CLI tool inventing a settings file as
            // a side effect of analysing a capture would be a surprise.
            let settings = lunalux_config::Config::open(config_path).map_err(|e| e.to_string())?;
            for warning in &settings.warnings {
                eprintln!("probe: {} — {warning}", settings.path.display());
            }
            let healthy = cmd_live::run(
                cmd_live::LiveOptions {
                    sdp,
                    addr,
                    port,
                    width,
                    height,
                    payload_type,
                    iface,
                    interval_secs: interval,
                    json,
                    png_every,
                    png_on_damage,
                    png_dir,
                    duration_secs: duration,
                },
                &settings.config,
            )?;
            Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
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
