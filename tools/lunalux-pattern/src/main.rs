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
mod overlay;
mod parent_watch;
mod patterns;

use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use lunalux_config::Config;
use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::Rational;
use lunalux_stream::{Engine, SenderConfig, SenderStatsSnapshot, TxPacerSnapshot};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use overlay::{Overlay, OverlayPosition};
use patterns::{FrameContext, Pattern};

/// LunaLux Pattern: a controllable, known ST 2110-20 test signal source.
#[derive(Parser)]
#[command(name = "pattern", version)]
struct Cli {
    /// Settings file to read instead of this machine's own
    /// (`~/Library/Application Support/LunaLux/config.toml` on macOS).
    /// Every flag below still overrides what it says.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Exit as soon as this pid is gone (P-03). Set automatically by
    /// `lunalux-bench` on every process it launches, so a sender never
    /// outlives a Bench that crashed instead of quitting; not meant to be
    /// typed by hand.
    #[arg(long, value_name = "PID", global = true, hide = true)]
    watch_parent: Option<u32>,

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
    /// Defaults to the first group of the settings file's send range.
    #[arg(long)]
    dest: Option<SocketAddrV4>,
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
    /// Send on this interface, by kernel name (e.g. `en7`). Defaults to
    /// the settings file's interface.
    #[arg(long)]
    iface: Option<String>,
    /// Seconds between stats lines.
    #[arg(long, default_value_t = 1.0)]
    interval: f64,
    /// Emit stats lines as JSON (one object per line) instead of text.
    #[arg(long)]
    json: bool,
    /// Multicast TTL (ignored for a unicast destination). Defaults to the
    /// settings file's send TTL.
    #[arg(long)]
    ttl: Option<u32>,
    /// Enable multicast loopback (`IP_MULTICAST_LOOP`); off by default.
    #[arg(long)]
    multicast_loop: bool,
    /// Sender name, used in the generated SDP's `s=` line.
    #[arg(long, default_value = "lunalux-pattern")]
    name: String,
    /// Where to burn in the sender identity and running clock, or `off` to
    /// disable it. `off` reproduces this pattern's pre-overlay pixels
    /// exactly, which is what the golden-vector self-interop tests rely
    /// on.
    #[arg(long, value_enum, default_value_t = OverlayArg::TopLeft)]
    overlay: OverlayArg,
}

/// `--overlay`'s CLI spelling. `Off` has no [`OverlayPosition`] counterpart
/// — there is nothing to draw for it, so [`OverlayArg::position`] maps it
/// to `None` rather than growing the position enum with a variant that
/// would have to be rejected everywhere else it's used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OverlayArg {
    Off,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl OverlayArg {
    fn position(self) -> Option<OverlayPosition> {
        match self {
            OverlayArg::Off => None,
            OverlayArg::TopLeft => Some(OverlayPosition::TopLeft),
            OverlayArg::TopRight => Some(OverlayPosition::TopRight),
            OverlayArg::BottomLeft => Some(OverlayPosition::BottomLeft),
            OverlayArg::BottomRight => Some(OverlayPosition::BottomRight),
        }
    }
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
    if let Some(parent_pid) = cli.watch_parent {
        parent_watch::watch(parent_pid);
    }
    match run(cli.command, cli.config.as_deref()) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("pattern: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command, config_path: Option<&Path>) -> Result<ExitCode, String> {
    // Read, never written: a CLI tool should not leave a settings file
    // behind as a side effect of sending one test pattern. LunaLux Bench,
    // the operator-facing app, is what creates it on first run.
    let settings = Config::open(config_path).map_err(|e| e.to_string())?;
    for warning in &settings.warnings {
        eprintln!("pattern: {} — {warning}", settings.path.display());
    }
    let settings = &settings.config;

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
    run_send(pattern, width, height, send, settings)
}

fn require_size(send: &SendOpts) -> Result<(u32, u32), String> {
    send.size
        .ok_or_else(|| "--size WIDTHxHEIGHT is required".to_string())
}

/// Sends the pattern, with everything the command line left unsaid taken
/// from `settings` — the project's precedence rule, applied in the one
/// place this tool needs it.
fn run_send(
    pattern: Pattern,
    width: u32,
    height: u32,
    send: SendOpts,
    settings: &Config,
) -> Result<ExitCode, String> {
    let format = VideoFormat::ycbcr422_10(Colorimetry::Bt709);
    let mut config = SenderConfig::new(
        settings.send_destination(send.dest),
        format,
        width,
        height,
        Rational::new(send.rate, 1),
    )
    .map_err(|e| e.to_string())?
    .with_name(&send.name)
    .with_ttl(settings.send_ttl(send.ttl));
    if let Some(iface) = settings.interface(send.iface.as_deref()) {
        config = config.with_interface(InterfaceSelector::Name(iface));
    }
    if send.multicast_loop {
        config = config.with_multicast_loop(true);
    }
    let queue_capacity = config.frame_queue_capacity;

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine.add_sender(config).map_err(|e| e.to_string())?;

    let overlay = send.overlay.position().map(|position| {
        let lines = [
            send.name.clone(),
            format!("{} {}", hostname(), sender.local_addr().ip()),
            format!("TO {}", sender.destination()),
            format!("{width}X{height} @ {}  {}", send.rate, format.pixel),
        ];
        Overlay::new(position, lines)
    });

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
    // The bare pattern, packed once for the whole run. Everything a frame
    // costs after this is the part of it that moves (P-01).
    let mut cache = patterns::FrameCache::new(&pattern, width, height);

    loop {
        let Some(mut buf) = sender.acquire() else {
            std::thread::sleep(Duration::from_micros(200));
            continue;
        };
        let ctx = FrameContext {
            tick,
            elapsed: Instant::now().duration_since(start),
            moving: send.moving,
            overlay: overlay.as_ref(),
        };
        patterns::render_frame(&pattern, buf.fill_mut(), &ctx, &mut cache);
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
                &sender.pacer(),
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

/// This host's name, for the overlay's identity block. `gethostname(3)` has
/// no std equivalent (std deliberately stays off raw syscalls it can't make
/// portable), so this is the one FFI call in an otherwise pure-std binary —
/// the same justification `lunalux-net` already gives `libc` for
/// `getifaddrs`.
fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is a valid, correctly-sized `c_char` buffer for the
    // duration of the call; `gethostname` writes at most `buf.len()` bytes
    // into it and nothing else.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) == 0 };
    if !ok {
        return "unknown-host".to_string();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// One stats line. `pacer` is reported alongside the stream counters
/// because P-01 made the sender's *cost* part of what a run has to show:
/// `tx_send_calls` is what proves the datagrams are leaving in batches
/// rather than one syscall at a time, and it is a fact about this machine
/// rather than about the stream — hence a separate argument, not a field
/// of the snapshot.
fn print_stats(
    json: bool,
    elapsed: Duration,
    name: &str,
    stats: &SenderStatsSnapshot,
    pacer: &TxPacerSnapshot,
) {
    let per_syscall = pacer.datagrams_per_syscall(&stats.tx).unwrap_or(0.0);
    if json {
        println!(
            "{{\"elapsed_s\":{:.3},\"name\":\"{name}\",\"frames_sent\":{},\"frames_dropped\":{},\
             \"slots_skipped\":{},\"packets_queued\":{},\"payload_bytes\":{},\"tx_packets\":{},\
             \"tx_drops\":{},\"tx_packets_late\":{},\"tx_send_calls\":{},\
             \"tx_datagrams_per_syscall\":{:.2},\"rtcp_reports\":{},\"rtcp_dropped\":{},\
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
            pacer.send_calls,
            per_syscall,
            stats.rtcp_reports,
            stats.rtcp_dropped,
            stats.has_unexplained_drops(),
        );
    } else {
        println!(
            "[{:>8.2}s] {name}: frames {} sent / {} dropped / {} skipped | packets {} queued, \
             {} bytes | tx {} sent, {} late, {} drops, {:.1}/syscall | rtcp {} sent, \
             {} dropped{}",
            elapsed.as_secs_f64(),
            stats.frames_sent,
            stats.frames_dropped(),
            stats.slots_skipped,
            stats.packets_queued,
            stats.payload_bytes,
            stats.tx.packets,
            stats.tx.packets_late,
            stats.tx.drops(),
            per_syscall,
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
