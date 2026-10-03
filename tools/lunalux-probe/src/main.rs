//! LunaLux Probe — the swiss-army-knife CLI for looking at ST 2110 streams.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-probe.md`. M1 scope was pcap
//! input only; M2 (`probe live`) adds a real `lunalux-stream` receiver
//! session, so Probe no longer needs a capture in hand to look at a stream.
//!
//! ```text
//!   probe live stream.sdp          join the stream an SDP file describes
//!   pbpaste | probe live -         ...one from the clipboard
//!   probe live --stream "Cam 1"    ...one this machine has saved
//!   probe live --list-streams      what this machine has saved
//! ```

mod analyze;
mod cmd_codecs;
mod cmd_coded;
mod cmd_dump;
mod cmd_info;
mod cmd_live;
mod cmd_stats;
mod json;
mod png_writer;
mod sync_read;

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
    ///
    /// Uncompressed (ST 2110-20) or compressed (ST 2110-22) is the
    /// stream's to say, never a flag's: a description whose a=rtpmap
    /// encoding needs a codec opens a compressed session, and --codec-dir
    /// says where to find the plugin. Everything else takes the
    /// uncompressed path.
    ///
    /// WHICH NUMBERS GATE THE EXIT CODE
    ///
    /// Both: a run in which nothing at all arrived. It measured nothing,
    /// and says so ("joined, nothing arriving") rather than passing as a
    /// clean run of zeros.
    ///
    /// Uncompressed: any RX drop, packets_lost, frames_damaged,
    /// frames_dropped_no_buffer, sequence_resyncs, an RTP/SRD parse error
    /// or a placement error. Frames Probe itself skipped, the frame in
    /// flight at join or at teardown, and the bounded join transient are
    /// excluded — they are this tool starting and stopping, not the
    /// stream misbehaving.
    ///
    /// Compressed: packets_lost, units_lost, units_refused (coded units
    /// dropped whole), frames_dropped_decode, frames_dropped_no_buffer
    /// and the two parse-error counters. frames_damaged does NOT fail the
    /// run: a compressed frame decoded from the units that did arrive,
    /// with the rest filled deterministically by the codec and delivered
    /// flagged, is the contracted degradation — and the loss that caused
    /// it has already failed the run under its own name. It is reported
    /// on every line.
    ///
    /// Also excluded on the compressed path: the two lifecycle artifacts.
    /// A receiver joins mid-frame and cannot complete the coded units
    /// already in flight, and stopping abandons the one unit still open.
    /// Those are the same at_join and at_teardown allowances the
    /// uncompressed path makes. Every figure is reported on the line
    /// under its own name; only the loss in between fails the run.
    Live {
        /// SDP file describing the stream to join, or `-` to read the SDP
        /// from standard input — for the one an operator was handed in an
        /// email and has on the clipboard rather than on disk.
        sdp: Option<PathBuf>,
        /// Name of a stream saved on this machine (LunaLux Bench's "Save
        /// this stream", or a `.sdp` dropped into the streams folder by
        /// hand). `--list-streams` shows what there is.
        #[arg(long, value_name = "NAME", conflicts_with = "sdp")]
        stream: Option<String>,
        /// List the streams saved on this machine and exit.
        #[arg(long)]
        list_streams: bool,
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
        /// Watch only the video essence of a description that has both.
        ///
        /// An audio session is a second thread, a second socket and a
        /// second pool. Receiving it is the default — a description that
        /// declares `m=audio` is describing a stream with audio in it —
        /// but a run measuring the video path alone need not pay for it.
        #[arg(long)]
        no_audio: bool,
        /// Where to look for codec plugins. Defaults to this machine's
        /// installed codec directory
        /// (`~/Library/Application Support/LunaLux/codecs` on a Mac,
        /// `~/.local/share/lunalux/codecs` on Linux).
        ///
        /// Only consulted for a **compressed** stream: an SDP whose
        /// encoding needs a codec — `video/pyrowave` — opens a compressed
        /// session, and anything else takes the uncompressed path. Which
        /// kind a stream is, is the stream's to say, not a flag's. Run
        /// `probe codecs` to see what a directory loads.
        #[arg(long, value_name = "DIR")]
        codec_dir: Option<PathBuf>,
        /// How a compressed stream's decoded frames are taken, which is
        /// what the `decode` and `pack` figures measure.
        ///
        /// `auto` is what this platform's viewer does — GPU planes on Linux
        /// (LX-09) and macOS (V-06). `gpu` leaves the decoded planes
        /// on the GPU, so nothing is packed or read back; `packed` is the
        /// path every consumer took before, and the one `--png-*` needs.
        /// Ignored for an uncompressed stream.
        #[arg(long, value_enum, default_value_t = cmd_live::Consumer::Auto)]
        consumer: cmd_live::Consumer,
        /// Write this run's diagnostics to a JSON Lines file: `--log` for
        /// the default location under this machine's results folder, or
        /// `--log <path>` for a file of your choosing. Off unless asked
        /// for, and costs the receive path nothing when off.
        #[arg(long, value_name = "PATH", num_args = 0..=1)]
        log: Option<Option<PathBuf>>,
        /// Read a `pattern sync-test` stream's lip-sync off the wire: each
        /// flash in the picture against the beep in the sound, by RTP
        /// timestamp (what a receiver that aligns by timestamp plays) and
        /// by arrival (what one that plays on arrival plays). One line a
        /// pair and a summary; positive means the sound is late.
        ///
        /// Needs a description with both essences. A compressed picture
        /// (PyroWave out of OBS) is decoded and packed, and the flash read
        /// off the decoded frame (OBS-20); `--consumer gpu` is refused with
        /// it. It reads every frame rather than the newest, and polls every
        /// 2 ms.
        #[arg(long)]
        sync_test: bool,
        /// With --sync-test: blips to a bar, as the pattern was given it.
        /// Says which circle is the accent.
        #[arg(long, value_name = "N", default_value_t = 4, requires = "sync_test")]
        per_bar: u32,
        /// With --sync-test: write each pair and the summary to this JSON
        /// Lines file as well.
        #[arg(long, value_name = "PATH", requires = "sync_test")]
        sync_out: Option<PathBuf>,
    },
    /// List the codec plugins this machine can load, and name every
    /// candidate that did not load and why.
    ///
    /// The answer to "this compressed stream shows no picture": either
    /// nothing here answers to its media subtype, or something that
    /// should have is in the directory refusing to load. From the
    /// outside those look identical.
    Codecs {
        /// Look in this directory instead of the installed one.
        #[arg(long, value_name = "DIR")]
        codec_dir: Option<PathBuf>,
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
            stream,
            list_streams,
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
            no_audio,
            codec_dir,
            consumer,
            log,
            sync_test,
            per_bar,
            sync_out,
        } => {
            // The settings file is read only for `live` — the pcap
            // subcommands touch no network and have nothing to resolve.
            // Read, never written: a CLI tool inventing a settings file as
            // a side effect of analysing a capture would be a surprise.
            let settings = lunalux_config::Config::open(config_path).map_err(|e| e.to_string())?;
            for warning in &settings.warnings {
                eprintln!("probe: {} — {warning}", settings.path.display());
            }
            let library = settings.config.stream_library(None);
            if list_streams {
                print!("{}", list_saved_streams(&library));
                return Ok(ExitCode::SUCCESS);
            }
            let sdp = read_sdp_input(sdp.as_deref(), stream.as_deref(), &library)?;
            // Opened before the session so the header, and every line
            // after it, describes the run from its first moment. Closed
            // below whichever way the run ends, so the file an operator
            // carries away is a complete account and not a truncated one.
            if let Some(dest) = &log {
                start_log(dest.as_deref(), &settings, &sdp, iface.as_deref());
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
                    no_audio,
                    codec_dir,
                    consumer,
                    sync_test: sync_test.then_some(sync_read::SyncTestOptions {
                        per_bar,
                        out: sync_out,
                    }),
                },
                &settings.config,
            );
            lunalux_log::stop();
            let healthy = healthy?;
            Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        // No settings file is read: a codec directory is either the flag's
        // or the installed one, and there is no third answer for a
        // settings file to give. Listing what a machine can decode should
        // work on a machine that has never been configured.
        Command::Codecs { codec_dir } => {
            print!("{}", cmd_codecs::render(codec_dir.as_deref())?);
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Opens this run's log, with everything Probe has already resolved
/// written into the header.
///
/// The rule L-01 sets is that the file must make sense on a machine that
/// has never seen this one, so what goes in is the *answers* — the
/// interface actually chosen, the receive location actually used — not the
/// flags that were typed. Reconstructing those after the fact is precisely
/// what R-28 and P-05 had to do.
fn start_log(
    dest: Option<&Path>,
    settings: &lunalux_config::Loaded,
    sdp: &Option<cmd_live::SdpInput>,
    iface: Option<&str>,
) {
    let results = settings.config.results_dir(None);
    let options =
        lunalux_log::LogOptions::new(lunalux_log::log_dir(&results), "probe", lunalux_log::BUILD)
            .at(dest.map(Path::to_path_buf))
            .setting("results", results.display().to_string())
            .setting("settings_file", settings.path.display().to_string())
            .maybe_setting("interface", settings.config.interface(iface))
            .setting(
                "sdp",
                match sdp {
                    Some(sdp) => sdp.what.clone(),
                    None => "none (manual mode)".to_string(),
                },
            );
    lunalux_log::start_or_say(options);
}

/// Which SDP `probe live` was pointed at: a file, standard input, a stream
/// saved on this machine, or none of them (manual mode).
///
/// All three named forms are equal citizens (R-03) — an SDP reaches an
/// operator as a file, as a saved stream or as text on a clipboard, and
/// which of those it was should not change what Probe can do with it.
fn read_sdp_input(
    sdp: Option<&Path>,
    stream: Option<&str>,
    library: &lunalux_config::StreamLibrary,
) -> Result<Option<cmd_live::SdpInput>, String> {
    if let Some(name) = stream {
        let saved = library.load(name)?;
        return Ok(Some(cmd_live::SdpInput {
            what: format!("the saved stream \"{}\"", saved.name),
            text: saved.sdp,
        }));
    }
    let Some(path) = sdp else {
        return Ok(None);
    };
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .map_err(|e| format!("reading the SDP from standard input: {e}"))?;
        if text.trim().is_empty() {
            return Err(
                "nothing arrived on standard input — pipe the SDP text in, or give \
                        a file"
                    .to_string(),
            );
        }
        return Ok(Some(cmd_live::SdpInput {
            what: "the SDP on standard input".to_string(),
            text,
        }));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    Ok(Some(cmd_live::SdpInput {
        what: path.display().to_string(),
        text,
    }))
}

/// The saved streams, one per line with where they live — enough for a
/// `--stream` argument and for finding the file to edit.
fn list_saved_streams(library: &lunalux_config::StreamLibrary) -> String {
    let streams = library.list();
    if streams.is_empty() {
        return format!(
            "no streams saved on this machine (they would live in {})\n",
            library.directory().display()
        );
    }
    let mut out = format!("{}:\n", library.directory().display());
    for stream in streams {
        out.push_str(&format!("  {}\n", stream.name));
    }
    out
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
