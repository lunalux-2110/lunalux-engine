//! LunaLux Pattern — test pattern / static image ST 2110-20 sender.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-pattern.md`. Generates color
//! bars, a solid color, a gradient with a burnt-in frame counter, or a
//! decoded PNG, packs it into 4:2:2 10-bit pgroups, and sends it as a real
//! stream through `lunalux-stream`'s `Engine`/`SenderConfig`/`Sender` path
//! (M4-02) — the same pacing and RTCP every other sender in this project
//! gets, none of it reimplemented here.

mod color;
mod image;
mod patterns;

use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::Rational;
use lunalux_stream::{Engine, SenderConfig, SenderStatsSnapshot};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::PixelGroup;

use patterns::Pattern;

/// LunaLux Pattern: a controllable, known ST 2110-20 test signal source.
#[derive(Parser)]
#[command(name = "pattern", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// SMPTE-order vertical colour bars.
    Bars {
        /// Bar amplitude: 100 (full) or 75 (the classic EBU/SMPTE bars).
        #[arg(long, default_value_t = 100)]
        level: u8,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A single flat colour, by name (white/yellow/cyan/green/magenta/red/
    /// blue/black) or `#RRGGBB` hex.
    Solid {
        #[arg(long)]
        color: String,
        #[command(flatten)]
        send: SendOpts,
    },
    /// A horizontal luma ramp with a burnt-in frame counter — every pixel
    /// differs from its neighbour, the pattern most likely to expose a
    /// reassembly bug.
    Gradient {
        #[command(flatten)]
        send: SendOpts,
    },
    /// A static PNG image (8-bit RGB only). `--size`, if given, must match
    /// the image's own dimensions.
    Image {
        path: PathBuf,
        #[command(flatten)]
        send: SendOpts,
    },
}

#[derive(Args)]
struct SendOpts {
    /// Frame geometry, WIDTHxHEIGHT (e.g. 1920x1080). Required except for
    /// `image`, which defaults to the PNG's own size.
    #[arg(long, value_parser = parse_size)]
    size: Option<(u32, u32)>,
    /// Frame rate, whole frames per second. Fractional rates are out of
    /// scope until the ImagePro arrives to prove them against.
    #[arg(long)]
    rate: u32,
    /// Destination: a multicast group or a unicast address, with port.
    #[arg(long)]
    dest: SocketAddrV4,
    /// Where to write the generated SDP: a file path, or `-` for stdout.
    #[arg(long, value_name = "PATH")]
    sdp_out: Option<String>,
    /// Overlay a moving diagonal band — reassembly stress content whose
    /// payload differs every frame and crosses packet boundaries as it
    /// moves.
    #[arg(long)]
    moving: bool,
    /// Stop after this many seconds (omit to run until interrupted).
    #[arg(long)]
    duration: Option<f64>,
    /// Send on this interface, by kernel name (e.g. `en7`).
    #[arg(long)]
    iface: Option<String>,
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Emit stats lines as JSON (one object per line) instead of text.
    #[arg(long)]
    json: bool,
    /// Multicast TTL (ignored for a unicast destination).
    #[arg(long)]
    ttl: Option<u32>,
    /// Enable multicast loopback (`IP_MULTICAST_LOOP`); off by default.
    #[arg(long)]
    multicast_loop: bool,
    /// Sender name, used in the generated SDP's `s=` line.
    #[arg(long, default_value = "lunalux-pattern")]
    name: String,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .split_once('x')
        .ok_or_else(|| format!("'{s}' is not WIDTHxHEIGHT (e.g. 1920x1080)"))?;
    let width: u32 = w
        .parse()
        .map_err(|_| format!("'{s}': '{w}' is not a valid width"))?;
    let height: u32 = h
        .parse()
        .map_err(|_| format!("'{s}': '{h}' is not a valid height"))?;
    if width == 0 || height == 0 {
        return Err(format!("'{s}': width and height must both be nonzero"));
    }
    Ok((width, height))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("pattern: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<ExitCode, String> {
    let (pattern, width, height, send) = match command {
        Command::Bars { level, send } => {
            let (width, height) = require_size(&send)?;
            (Pattern::bars(level, width), width, height, send)
        }
        Command::Solid { color, send } => {
            let (width, height) = require_size(&send)?;
            let (y, cb, cr) = color::parse_color(&color)?;
            (Pattern::solid(y, cb, cr, width), width, height, send)
        }
        Command::Gradient { send } => {
            let (width, height) = require_size(&send)?;
            (Pattern::gradient(width), width, height, send)
        }
        Command::Image { path, send } => {
            let (image_width, image_height, pgroups) = image::load(&path)?;
            if let Some((width, height)) = send.size {
                if (width, height) != (image_width, image_height) {
                    return Err(format!(
                        "--size {width}x{height} does not match {}'s own {image_width}x{image_height}",
                        path.display()
                    ));
                }
            }
            (Pattern::image(pgroups), image_width, image_height, send)
        }
    };
    run_send(pattern, width, height, send)
}

fn require_size(send: &SendOpts) -> Result<(u32, u32), String> {
    send.size
        .ok_or_else(|| "--size WIDTHxHEIGHT is required".to_string())
}

fn run_send(pattern: Pattern, width: u32, height: u32, send: SendOpts) -> Result<ExitCode, String> {
    let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
    let mut config = SenderConfig::new(
        send.dest,
        format,
        width,
        height,
        Rational::new(send.rate, 1),
    )
    .map_err(|e| e.to_string())?
    .with_name(&send.name);
    if let Some(iface) = &send.iface {
        config = config.with_interface(InterfaceSelector::Name(iface.clone()));
    }
    if let Some(ttl) = send.ttl {
        config = config.with_ttl(ttl);
    }
    if send.multicast_loop {
        config = config.with_multicast_loop(true);
    }
    let queue_capacity = config.frame_queue_capacity;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine.add_sender(config).map_err(|e| e.to_string())?;

    let sdp = sender.sdp();
    match send.sdp_out.as_deref() {
        Some("-") | None => print!("{sdp}"),
        Some(path) => std::fs::write(path, &sdp).map_err(|e| format!("{path}: {e}"))?,
    }
    eprintln!(
        "pattern: sending {width}x{height}@{} to {} as '{}'",
        send.rate,
        sender.destination(),
        sender.name()
    );

    let stats_interval = Duration::from_secs_f64(send.interval.max(0.01));
    let deadline = send
        .duration
        .map(|secs| Instant::now() + Duration::from_secs_f64(secs.max(0.0)));
    let start = Instant::now();
    let mut last_print = start;
    let mut tick: u64 = 0;
    let mut groups: Vec<PixelGroup> = Vec::new();

    loop {
        let Some(mut buf) = sender.acquire() else {
            std::thread::sleep(Duration::from_micros(200));
            continue;
        };
        patterns::render_frame(
            &pattern,
            buf.fill_mut(),
            width,
            height,
            tick,
            send.moving,
            &mut groups,
        );
        while sender.queued() >= queue_capacity {
            std::thread::sleep(Duration::from_micros(200));
        }
        let _ = sender.submit(buf);
        tick += 1;

        let now = Instant::now();
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                send.json,
                now.duration_since(start),
                sender.name(),
                &sender.stats(),
            );
            last_print = now;
        }
        if deadline.is_some_and(|dl| now >= dl) {
            break;
        }
    }

    engine.shutdown();
    Ok(ExitCode::SUCCESS)
}

fn print_stats(json: bool, elapsed: Duration, name: &str, stats: &SenderStatsSnapshot) {
    if json {
        println!(
            "{{\"elapsed_s\":{:.3},\"name\":\"{name}\",\"frames_sent\":{},\"frames_dropped\":{},\
             \"slots_skipped\":{},\"packets_queued\":{},\"payload_bytes\":{},\"tx_packets\":{},\
             \"tx_drops\":{},\"tx_packets_late\":{},\"rtcp_reports\":{},\"rtcp_dropped\":{},\
             \"unexplained_drops\":{}}}",
            elapsed.as_secs_f64(),
            stats.frames_sent,
            stats.frames_dropped(),
            stats.slots_skipped,
            stats.packets_queued,
            stats.payload_bytes,
            stats.tx.packets,
            stats.tx.drops(),
            stats.tx.packets_late,
            stats.rtcp_reports,
            stats.rtcp_dropped,
            stats.has_unexplained_drops(),
        );
    } else {
        println!(
            "[{:>8.2}s] {name}: frames {} sent / {} dropped / {} skipped | packets {} queued, \
             {} bytes | tx {} sent, {} late, {} drops | rtcp {} sent, {} dropped{}",
            elapsed.as_secs_f64(),
            stats.frames_sent,
            stats.frames_dropped(),
            stats.slots_skipped,
            stats.packets_queued,
            stats.payload_bytes,
            stats.tx.packets,
            stats.tx.packets_late,
            stats.tx.drops(),
            stats.rtcp_reports,
            stats.rtcp_dropped,
            if stats.has_unexplained_drops() {
                " [unexplained drops]"
            } else {
                ""
            },
        );
    }
}
