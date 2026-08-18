//! `viewer-dev` — LunaLux's development viewer.
//!
//! ```text
//!   viewer-dev fixtures/bmd_1080p60_colorbars.pcap   replay a capture
//!   viewer-dev --sdp stream.sdp                      join a live stream
//!   viewer-dev --addr 239.10.10.1 --port 5004 \
//!              --width 1920 --height 1080            live, no SDP at hand
//!   viewer-dev --synthetic                           loopback test picture
//! ```
//!
//! What it is for is in the library crate's docs and in ADR 0004: proving
//! the wgpu video path, from wire-native pgroups to a picture, with the
//! conversion validated against the CPU reference. `main` is only argument
//! handling.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use lunalux_viewer_dev::snapshot::Snapshot;
use lunalux_viewer_dev::source::{self, SourceSpec};
use lunalux_viewer_dev::{app, pcap};

/// Default synthetic geometry: 64x36. Small and non-broadcast on purpose —
/// resolution independence is a manifesto point, and the cheapest way to
/// keep it honest is for the everyday development picture to be an odd
/// size.
const SYNTHETIC_SIZE: (u32, u32) = (64, 36);
const SYNTHETIC_FPS: u32 = 30;

/// LunaLux dev viewer: an ST 2110 stream in a window, with the pgroup → RGB
/// conversion running on the GPU.
#[derive(Parser)]
#[command(name = "viewer-dev", version)]
struct Cli {
    /// A pcap capture to replay, paced by its own timestamps. Its sidecar
    /// `.sdp` is used for geometry when there is one.
    pcap: Option<PathBuf>,

    /// SDP file describing a live stream to join.
    #[arg(long)]
    sdp: Option<PathBuf>,

    /// Generate a test stream on loopback and receive it — the live path
    /// with no hardware.
    #[arg(long)]
    synthetic: bool,

    /// Frame rate of the synthetic stream.
    #[arg(long, value_name = "FPS", default_value_t = SYNTHETIC_FPS)]
    synthetic_fps: u32,

    /// Multicast group or unicast address: live manual mode, or picking one
    /// stream out of a capture that holds several.
    #[arg(long)]
    addr: Option<Ipv4Addr>,

    /// UDP port, with `--addr`.
    #[arg(long)]
    port: Option<u16>,

    /// Frame width in pixels. Overrides an SDP; required in manual mode.
    #[arg(long)]
    width: Option<u32>,

    /// Frame height in pixels. Overrides an SDP; required in manual mode.
    #[arg(long)]
    height: Option<u32>,

    /// Accept only this RTP payload type (live mode).
    #[arg(long)]
    payload_type: Option<u8>,

    /// Join on this interface, by kernel name (e.g. `en7`).
    #[arg(long)]
    iface: Option<String>,

    /// Play a capture once instead of looping it.
    #[arg(long)]
    once: bool,

    /// List the streams a capture contains and exit, without opening a
    /// window.
    #[arg(long)]
    list: bool,

    /// Close after this many seconds, printing the session counters. Makes
    /// a run repeatable instead of something to close by hand.
    #[arg(long, value_name = "SECONDS")]
    duration: Option<f64>,

    /// Write what the window is showing to this PNG, once the picture has
    /// settled. Press `s` in the window for another.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,
}

/// How long to let the viewer run before a `--snapshot` fires. Long enough
/// for the stream to be running and for the overlay's rate meters, which
/// publish once a second, to show numbers rather than dashes.
const SNAPSHOT_WARMUP: std::time::Duration = std::time::Duration::from_millis(2500);

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("viewer-dev: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    if let (true, Some(path)) = (cli.list, cli.pcap.as_ref()) {
        return list_streams(path);
    }
    if cli.list {
        return Err("--list needs a capture file to list the streams of".to_string());
    }

    let spec = resolve(&cli)?;
    let source = source::start(&spec)?;
    eprintln!("viewer-dev: {}", source.description());

    let duration = cli
        .duration
        .map(|secs| std::time::Duration::from_secs_f64(secs.max(0.0)));
    let snapshot = cli
        .snapshot
        .clone()
        .map(|path| Snapshot::new(path, SNAPSHOT_WARMUP));
    let stats = app::run(source, duration, snapshot)?;
    // The counters are the honest account of what was received; printing
    // them on exit means a session that looked fine but was quietly losing
    // packets does not get away with it.
    eprintln!(
        "viewer-dev: {} frames ok, {} damaged, {} dropped ({} consumer, {} no buffer, \
         {} partial start); {} packets placed, {} lost in {} events; rx {} packets, {} drops, \
         {} resyncs",
        stats.frames_completed,
        stats.frames_damaged,
        stats.frames_dropped(),
        stats.frames_dropped_consumer,
        stats.frames_dropped_no_buffer,
        stats.frames_dropped_partial_start,
        stats.packets_placed,
        stats.packets_lost,
        stats.loss_events,
        stats.rx.packets,
        stats.rx.drops(),
        stats.sequence_resyncs,
    );
    Ok(())
}

/// Which source the flags describe. Ambiguity is an error rather than a
/// precedence rule nobody remembers.
fn resolve(cli: &Cli) -> Result<SourceSpec, String> {
    let named_sources = [cli.pcap.is_some(), cli.sdp.is_some(), cli.synthetic]
        .iter()
        .filter(|on| **on)
        .count();
    if named_sources > 1 {
        return Err(
            "give one source: a capture file, --sdp, or --synthetic (not several)".to_string(),
        );
    }

    if cli.synthetic {
        return Ok(SourceSpec::Synthetic {
            width: cli.width.unwrap_or(SYNTHETIC_SIZE.0),
            height: cli.height.unwrap_or(SYNTHETIC_SIZE.1),
            fps: cli.synthetic_fps,
        });
    }
    if let Some(path) = &cli.pcap {
        return Ok(SourceSpec::Pcap {
            path: path.clone(),
            sdp: cli.sdp.clone(),
            addr: cli.addr,
            port: cli.port,
            width: cli.width,
            height: cli.height,
            looping: !cli.once,
        });
    }
    if cli.sdp.is_some() || cli.addr.is_some() {
        return Ok(SourceSpec::Live {
            sdp: cli.sdp.clone(),
            addr: cli.addr,
            port: cli.port,
            width: cli.width,
            height: cli.height,
            payload_type: cli.payload_type,
            iface: cli.iface.clone(),
        });
    }
    Err(
        "nothing to show: give a capture file, --sdp <file>, --addr/--port/--width/--height, \
         or --synthetic"
            .to_string(),
    )
}

fn list_streams(path: &PathBuf) -> Result<(), String> {
    let data = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let found =
        pcap::destinations(&data).map_err(|e| format!("reading {}: {e}", path.display()))?;
    if found.is_empty() {
        println!("{}: no IPv4/UDP packets", path.display());
        return Ok(());
    }
    println!("{}:", path.display());
    for ((ip, port), packets) in found {
        println!("  {ip}:{port}  {packets} packets");
    }
    Ok(())
}
