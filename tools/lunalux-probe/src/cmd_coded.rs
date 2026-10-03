//! `probe live` against an ST 2110-22 stream: the same tool, the same
//! flags, a compressed session underneath.
//!
//! Probe stays the consumer here exactly as it is on the uncompressed
//! path — everything below `Engine::add_coded_receiver` is C-02's session
//! code, and this module opens a registry, resolves a plugin, and reports
//! counters.
//!
//! # Which path a stream takes is the stream's to say
//!
//! Nothing a person typed decides it. A description whose `a=rtpmap`
//! encoding needs a codec is a compressed flow and gets a compressed
//! session; anything else takes the path Probe has always taken. That is
//! MV-02's rule, and it is why `--codec-dir` is a *place to look* rather
//! than a mode switch — pointing it at a directory cannot turn an
//! uncompressed stream into a compressed one, and forgetting it cannot
//! make a compressed stream be received as pixels (which is precisely
//! what C-06's other half stopped happening).
//!
//! # The three loss accounts, and which of them fail the run
//!
//! A compressed session counts three separate things, and collapsing
//! them would throw away the whole reason they are separate:
//!
//! - **packets lost** — the sequence numbers prove a datagram never
//!   arrived. Transport loss, the same number the -20 path reports.
//! - **coded units dropped whole** — a unit one of those packets belonged
//!   to, abandoned rather than handed to the decoder with a hole in it
//!   (`units_lost`), or refused by the decoder itself (`units_refused`).
//! - **frames delivered flagged damaged** — the frame was decoded anyway
//!   from the units that did arrive, with the missing regions filled
//!   deterministically by the codec, and delivered marked `Damaged`.
//!
//! **The first two fail the run; the third does not.** A damaged frame
//! here is the contracted outcome of loss rather than evidence of it:
//! frame-model.md's "delivered flagged, not withheld" and the codec ABI's
//! deterministic fill together make it a *defined* picture, and the loss
//! that caused it has already failed the run under its own name one line
//! above. Failing on it as well would double-count one event and would
//! also fail a run on any frame the decoder filled for a reason that was
//! not loss at all. It is reported on every line, which is what makes it
//! a number an operator can act on rather than an exit code they cannot
//! interpret.
//!
//! # The two lifecycle artifacts
//!
//! A receiver joining a live stream arrives mid-frame, and the coded
//! units whose first fragments went past before the socket existed can
//! never be completed. Stopping costs the mirror of it: the unit still
//! open when the teardown flush runs, and the frame it belonged to,
//! flushed and delivered flagged.
//!
//! frame-model.md ratifies both as *not* health signals, and **since
//! C-07 the session counts them itself** — `units_lost_at_join`,
//! `packets_lost_at_join`, `units_lost_at_teardown` and
//! `frames_damaged_at_teardown`, named and scoped exactly as the -20
//! path's are. So `units_lost` and `packets_lost` are already the health
//! numbers when this tool reads them, and there is nothing here to
//! subtract.
//!
//! C-06 measured those boundaries from outside instead, because the
//! counters did not exist: the teardown exactly (two readings either
//! side of the stop) and the join as a bounded guess (the counters
//! standing when the first frame arrived). That code is gone. It was
//! never wrong so much as *outside* — a tool inferring a session's own
//! lifecycle is the shape that goes wrong the moment a second consumer
//! wants the same answer, and `lunalux-view` is that consumer.
//!
//! See [`has_unexplained_drops`] for the exact set, and `probe live
//! --help`, which says it where the person running it will read it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_config::Config;
use lunalux_net::InterfaceSelector;
use lunalux_stream::{
    CodedReceiverConfig, CodedSessionStatsSnapshot, ConsumerFrames, Engine, StreamError,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};

use crate::cmd_live::{
    Consumer, LiveOptions, SdpInput, MIN_POLL_INTERVAL, SYNC_TEST_POLL_INTERVAL,
};
use crate::json;
use crate::sync_read::SyncReader;

/// The version of the `coded` JSON object this build emits.
///
/// The raw object has no such number because it is *the* stable schema —
/// documented, golden-tested, and consumed by scripts that predate this
/// path. The compressed one is new, sits beside it rather than inside it,
/// and says its own version so that a consumer can tell a field it does
/// not recognise from a field it should have. Bump it when a field's
/// meaning changes; adding a field does not.
pub const CODED_SCHEMA_VERSION: u32 = 1;

/// Whether this description is a compressed stream, and its configuration
/// if so.
///
/// `None` for an uncompressed one, which is not a failure of any kind —
/// it is the ordinary answer for every stream Probe has ever joined.
pub fn coded_config_for(
    description: &lunalux_sdp::model::StreamDescription,
) -> Option<CodedReceiverConfig> {
    CodedReceiverConfig::from_stream_description(description).ok()
}

/// Runs a compressed `probe live` to completion.
///
/// `Ok(true)` means nothing a bench should treat as a failed run; see
/// [`has_unexplained_drops`].
pub fn run(
    opts: &LiveOptions,
    sdp: &SdpInput,
    mut config: CodedReceiverConfig,
    settings: &Config,
) -> Result<bool, String> {
    if opts.width.is_some() || opts.height.is_some() {
        // Not a limitation worth working around: the geometry is what the
        // decoder instance is *created* with, so a typed override would
        // not reinterpret a picture, it would configure a codec to
        // produce a raster the sender never encoded. The raw path's
        // overrides exist because there a geometry is only an
        // interpretation of bytes that have already arrived.
        return Err(format!(
            "{}: --width/--height cannot override a compressed stream's geometry — the \
             description's {}x{} is what the decoder is configured with. They are the \
             uncompressed path's overrides",
            sdp.what, config.width, config.height
        ));
    }
    if (opts.png_every.is_some() || opts.png_on_damage) && opts.png_dir.is_none() {
        return Err("--png-every/--png-on-damage need --png-dir".to_string());
    }
    if let Some(dir) = &opts.png_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    // OBS-20: a sync test reads the flash off the decoded picture, packed,
    // and pairs it with the beep in the sound beside it — the uncompressed
    // path's audio half, started on this engine.
    let sync_audio = match &opts.sync_test {
        Some(_) if opts.consumer == Consumer::Gpu => {
            return Err(
                "--sync-test reads the flash off the decoded picture's pixels: use \
                 --consumer packed (or auto) with it"
                    .to_string(),
            )
        }
        Some(_) => {
            let outcome =
                lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
            Some(crate::cmd_live::sync_test_audio(
                &outcome.description,
                &sdp.what,
                opts,
                settings,
            )?)
        }
        None => None,
    };
    if sync_audio.is_none() && !opts.no_audio && has_audio(&sdp.text) {
        // Said rather than silently skipped: a description declaring
        // `m=audio` is describing a stream with audio in it, and a tool
        // that watched half of one without saying so would be the same
        // lie by omission this brief's other half removed. Receiving it
        // is a second session on the compressed path and is not in C-06.
        lunalux_log::say!(
            "probe live: this description declares an audio essence; the compressed path \
             receives video only, so no audio counters or A/V skew follow"
        );
    }
    if let Some(name) = settings.interface(opts.iface.as_deref()) {
        config.interface = InterfaceSelector::Name(name);
    }
    if let Some(pt) = opts.payload_type {
        config.payload_type = Some(pt);
    }

    let registry = load_registry(opts.codec_dir.as_deref())?;
    let plugin = resolve_plugin(&registry, &config.media_subtype)?;

    let (group, width, height) = (config.group, config.width, config.height);
    let rate = config.frame_rate;
    let subtype = config.media_subtype.clone();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let wants_png = opts.png_every.is_some() || opts.png_on_damage;
    let gpu = match (opts.consumer, wants_png) {
        (Consumer::Gpu, true) => {
            return Err(
                "--png-every/--png-on-damage need host pixels: use --consumer packed \
                        (or auto) with them"
                    .to_string(),
            )
        }
        (_, _) if sync_audio.is_some() => false,
        (Consumer::Gpu, false) => true,
        (Consumer::Packed, _) => false,
        // What the viewer on this platform takes (LX-09, V-06).
        (Consumer::Auto, png) => cfg!(any(target_os = "linux", target_os = "macos")) && !png,
    };
    config.consumer = if gpu {
        ConsumerFrames::Gpu
    } else {
        ConsumerFrames::Packed
    };
    let receiver = match engine.add_coded_receiver(config.clone(), plugin) {
        Ok(receiver) => receiver,
        // `auto` settles for what the machine can do, and says so; an
        // explicit `--consumer gpu` is refused rather than quietly
        // measuring a different path than the one asked for.
        Err(StreamError::GpuFrames { reason }) if opts.consumer == Consumer::Auto => {
            lunalux_log::say!(
                "probe live: GPU planes unavailable ({reason}); taking packed frames"
            );
            config.consumer = ConsumerFrames::Packed;
            engine
                .add_coded_receiver(config, plugin)
                .map_err(|e| e.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };
    let gpu_frames = receiver.gpu_frames();
    match gpu_frames {
        Some(_) => lunalux_log::say!(
            "probe live: consumer: GPU planes{} — nothing packed, nothing read back",
            gpu_device_note()
        ),
        None => lunalux_log::say!("probe live: consumer: packed ST 2110-20 frames in host memory"),
    }
    lunalux_log::say!(
        "probe live: joined \"{}\" (session {}) — video/{subtype}, decoding with {}",
        receiver.name(),
        receiver.id(),
        plugin.info().display_name,
    );
    if lunalux_log::is_on() {
        lunalux_log::event("session_join")
            .about(receiver.name())
            .message(format!("joined {group}"))
            .field("session", receiver.id().to_string())
            .field("bind", group.to_string())
            .field("width", u64::from(width))
            .field("height", u64::from(height))
            .field("media_subtype", subtype.clone())
            .field("codec", plugin.info().codec_id.clone())
            .field("codec_path", plugin.info().path.display().to_string())
            .field(
                "receive_path",
                receiver.receive_path().map(|p| p.to_string()),
            )
            .emit();
    }
    if let Some(path) = receiver.receive_path() {
        lunalux_log::say!("probe live: receive path: {path}");
    }
    match receiver.thread_policy() {
        Some(p) => lunalux_log::say!("probe live: session thread: {p}"),
        None => lunalux_log::say!(
            "probe live: session thread: ordinary priority (no reservation granted)"
        ),
    }
    // The RX loop's own, since LX-09 made it a separate question on Linux:
    // the thread that drains the socket is the one a busy machine starves
    // first, and whether it got SCHED_FIFO is what the dev install's
    // capabilities decide.
    match receiver.rx_thread_policy() {
        Some(p) => lunalux_log::say!("probe live: rx thread: {p}"),
        None => lunalux_log::say!(
            "probe live: rx thread: ordinary priority (no real-time class granted)"
        ),
    }
    // LX-15: the decode thread has its own rung, below the session's.
    match receiver.decode_thread_policy() {
        Some(p) => lunalux_log::say!("probe live: decode thread: {p}"),
        None => lunalux_log::say!(
            "probe live: decode thread: ordinary priority (no real-time class granted)"
        ),
    }

    let mut audio_side = match sync_audio {
        Some((audio, rtcp, sync)) => {
            crate::cmd_live::start_audio_side(&mut engine, Some(audio), rtcp, sync)?
        }
        None => None,
    };
    if let (Some(options), Some(side)) = (&opts.sync_test, audio_side.as_mut()) {
        let frame_ns = match rate.num {
            0 => 16_666_667,
            num => (1_000_000_000u64 * u64::from(rate.den) / u64::from(num)) as i64,
        };
        side.reader = Some(SyncReader::new(
            options,
            side.audio.format(),
            frame_ns,
            opts.json,
        )?);
        lunalux_log::say!(
            "probe live: reading a sync-test off the decoded picture: each flash against its \
             beep, by RTP timestamp and by arrival (positive: the sound is late)"
        );
    }

    let start = Instant::now();
    let stats_interval = Duration::from_secs_f64(opts.interval_secs.max(0.01));
    let poll_interval = stats_interval
        .min(match audio_side {
            Some(_) => SYNC_TEST_POLL_INTERVAL,
            None => MIN_POLL_INTERVAL,
        })
        .max(Duration::from_millis(1));
    let deadline = opts
        .duration_secs
        .map(|secs| start + Duration::from_secs_f64(secs.max(0.0)));
    let mut last_print = start;
    // The join boundary, watched at this loop's own resolution rather
    // than at the stats interval: a 1-second interval would put a whole
    // second of real loss on the join's side of the line.
    // R-50: whether the join took, said once each way, as `live` does.
    let mut join_words = crate::cmd_live::JoinWords::default();

    loop {
        match gpu_frames {
            // Taken and dropped: dropping hands the planes back to the
            // decoder, which is all a measuring consumer owes it.
            Some(frames) => drop(frames.try_recv_latest()),
            // A sync test reads every decoded frame, in order: the flash is
            // the first lit one, and a newest-wins take would skip it.
            None if audio_side.is_some() => {
                while let Some(frame) = receiver.frames().try_recv() {
                    if let Some(side) = audio_side.as_mut() {
                        side.note_video(&frame);
                    }
                    crate::cmd_live::maybe_write_png(opts, &frame)?;
                }
            }
            None => {
                if let Some((frame, _skipped)) = receiver.frames().try_recv_latest() {
                    crate::cmd_live::maybe_write_png(opts, &frame)?;
                }
            }
        }
        if let Some(side) = audio_side.as_mut() {
            side.drain();
        }
        let now = Instant::now();
        join_words.observe(now.duration_since(start), &receiver.stats().rx);
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                opts.json,
                now.duration_since(start),
                receiver.name(),
                &subtype,
                &receiver.stats(),
            );
            if let Some(side) = audio_side.as_ref() {
                crate::cmd_live::print_audio_stats(opts.json, now.duration_since(start), side);
            }
            last_print = now;
        }
        if deadline.is_some_and(|dl| now >= dl) {
            break;
        }
        let connected = match gpu_frames {
            Some(frames) => frames.is_connected(),
            None => receiver.frames().is_connected(),
        };
        if !connected {
            break;
        }
        std::thread::sleep(poll_interval);
    }

    let elapsed = start.elapsed();
    if lunalux_log::is_on() {
        lunalux_log::event("session_teardown")
            .about(receiver.name())
            .message("the session was stopped")
            .field("elapsed_ms", elapsed.as_millis() as u64)
            .emit();
    }
    // Stopped before the final read, so the teardown flush's own cost is
    // already in the counters when they are printed. `stats()` reads
    // through an `Arc` the session shares, so it keeps answering once the
    // thread has joined.
    //
    // C-06 read the counters on *both* sides of this line and subtracted,
    // because that difference was the only way to see the teardown's
    // cost. The session names it now, so one reading afterwards is the
    // whole of it.
    //
    // The compressed sessions have no per-session stop on `Engine` — that
    // surface is MV-05's — so the whole engine goes down, which here owns
    // exactly this one session.
    // The sound's session is stopped before the engine is, so its last
    // counters describe a finished session (the uncompressed path's order).
    if let Some(side) = audio_side.as_mut() {
        side.drain();
        side.finish(&mut engine);
    }
    engine.shutdown();
    let final_stats = receiver.stats();
    print_stats(opts.json, elapsed, receiver.name(), &subtype, &final_stats);
    let audio_clean = match audio_side.as_mut() {
        Some(side) => {
            crate::cmd_live::print_audio_stats(opts.json, elapsed, side);
            if let Some(reader) = side.reader.as_mut() {
                reader.finish();
            }
            !side.stats().has_unexplained_drops() && !side.rtcp_stats().has_unexplained_drops()
        }
        None => true,
    };
    let heard = join_words.finish(elapsed, &final_stats.rx);
    Ok(heard && !has_unexplained_drops(&final_stats) && audio_clean)
}

/// Which GPU the planes are on, for the consumer line.
#[cfg(target_os = "linux")]
fn gpu_device_note() -> String {
    match lunalux_surface::dmabuf_device_name() {
        Ok(name) => format!(" (dma-bufs on {name})"),
        Err(_) => String::new(),
    }
}

#[cfg(not(target_os = "linux"))]
fn gpu_device_note() -> String {
    " (IOSurfaces)".to_string()
}

/// Open the codec directory, saying everything the loader had to say
/// about it.
///
/// The notes are printed on every run rather than only on failure: "three
/// loaded, one skipped for an ABI version this host does not speak" is
/// exactly the state that looks like a working installation right up
/// until the one stream you needed arrives.
fn load_registry(codec_dir: Option<&Path>) -> Result<CodecRegistry, String> {
    let registry =
        CodecRegistry::load(codec_dir).map_err(|e| format!("looking for codec plugins: {e}"))?;
    for note in registry.notes() {
        lunalux_log::say!("probe live: {note}");
    }
    Ok(registry)
}

/// The plugin answering to this stream's media subtype, or a refusal that
/// names what was wanted and what was there.
///
/// Resolved by the **media subtype the stream declares**, never by a codec
/// id someone typed: the wire carries a media type and a plugin answers
/// for one.
fn resolve_plugin<'a>(
    registry: &'a CodecRegistry,
    media_subtype: &str,
) -> Result<&'a CodecPlugin, String> {
    registry.find_by_subtype(media_subtype).ok_or_else(|| {
        // Four short lines rather than one long sentence: this is read at
        // a bench, on a terminal, by someone who wants to know what to do
        // next.
        format!(
            "this stream is `video/{media_subtype}` and no plugin here decodes it.\n\
             \x20 looked in: {}\n\
             \x20 loaded:    {}\n\
             \x20 a plugin is a dylib in the codec directory. `probe codecs` lists what came \
             up there; --codec-dir points at another one.",
            match registry.directory() {
                Some(dir) => dir.display().to_string(),
                None => "nowhere — this user has no home directory and no --codec-dir was given"
                    .to_string(),
            },
            match registry.plugins().len() {
                0 => "nothing".to_string(),
                _ => registry
                    .plugins()
                    .iter()
                    .map(|p| format!("video/{}", p.info().media_subtype))
                    .collect::<Vec<_>>()
                    .join(", "),
            }
        )
    })
}

/// Whether a description declares an audio essence on a live port.
///
/// Reads the SDP text again rather than threading the parse through: this
/// is one line printed once per run, off the hot path entirely, and the
/// alternative is carrying a parsed description into this module for it.
fn has_audio(text: &str) -> bool {
    lunalux_sdp::parse(text).is_ok_and(|outcome| {
        outcome
            .description
            .media
            .iter()
            .any(|m| m.media_type == lunalux_sdp::model::MediaType::Audio && m.port != 0)
    })
}

/// Whether this session's counters show something a bench should treat as
/// a failed run.
///
/// **Included — the ruling's two, plus what the -20 path already fails
/// on:**
/// - `packets_lost`: transport loss, the same number and the same meaning
///   as on the uncompressed path.
/// - `units_lost`: coded units dropped whole because a packet of theirs
///   never arrived.
/// - `units_refused`: coded units the decoder itself would not take —
///   dropped whole, same as above, the codec's doing rather than the
///   network's.
/// - `frames_dropped_decode`: a frame the decoder refused outright. Not a
///   degraded picture but no picture at all, which is the one thing the
///   exclusion below is emphatically not about.
/// - `frames_dropped_decoder_behind` (LX-10): a frame received whole and
///   never decoded, because this machine's decoder was still busy with
///   earlier ones. The network did nothing wrong, but a picture is gone
///   and the machine is why.
/// - `frames_dropped_no_buffer`, `parse_errors_rtp`,
///   `parse_errors_payload`: the receiver failing to keep up, and
///   unreadable packets. `has_unexplained_drops` on the -20 path fails on
///   all three and none of them mean anything different here.
///
/// **Excluded on purpose:**
/// - `frames_damaged` — the contracted degradation. The loss that caused
///   it fails the run one line above, under its own name; see this
///   module's docs.
/// - `frames_dropped_consumer` — Probe drains the frame queue with
///   `try_recv_latest`, so a skipped frame is Probe's own sampling and
///   never the stream's fault. The -20 path excludes it for the same
///   reason.
/// - **the lifecycle artifacts** — what was lost before the first frame
///   arrived (since TEST-03 that includes `frames_dropped_partial_start`,
///   the frame the session joined part-way through, dropped whole as the
///   -20 path drops it) and what the session's own stop cost. Nothing here excludes
///   them, because since C-07 they were never in these counters to begin
///   with: the session keeps `units_lost_at_join`,
///   `packets_lost_at_join`, `units_lost_at_teardown` and
///   `frames_damaged_at_teardown` apart at the point it counts them,
///   exactly as the -20 and -30 paths do. Every figure is still reported
///   on the line and in the JSON, under its own name.
///
/// **`rx.drops()` and `rx.drops_bpf_kernel`, newly readable** (C-08).
/// This function used to carry a note saying they were not available:
/// `CodedSessionStatsSnapshot` had no `rx` sub-struct, so a compressed
/// run that lost packets in the pool or the kernel tap showed it only as
/// `packets_lost` — loss never hidden, but never attributed either. The
/// snapshot carries them now, and they are read here for the reason the
/// -20 path already reads them: those packets died in the tap's kernel
/// buffer before the RX thread could take them, so they are outside
/// `rx.drops()`, but they are still loss this receiver is responsible
/// for, and a run with a non-zero count is not a clean run.
pub fn has_unexplained_drops(s: &CodedSessionStatsSnapshot) -> bool {
    s.rx.drops() > 0
        || s.rx.drops_bpf_kernel > 0
        || s.packets_lost > 0
        || s.units_lost > 0
        || s.units_refused > 0
        || s.frames_dropped_decode > 0
        || s.frames_dropped_decoder_behind > 0
        || s.frames_dropped_no_buffer > 0
        || s.parse_errors_rtp > 0
        || s.parse_errors_payload > 0
}

fn print_stats(
    json: bool,
    elapsed: Duration,
    name: &str,
    media_subtype: &str,
    s: &CodedSessionStatsSnapshot,
) {
    if lunalux_log::is_on() {
        // The `Record` enum's typed receiver tick is the -20 snapshot's
        // shape (L-01), so a compressed tick goes in as an event with its
        // own fields rather than being flattened into a record that
        // cannot hold it. Same file, same reader, no counter renamed.
        lunalux_log::event("coded_tick")
            .about(name)
            .message(format!("video/{media_subtype}"))
            .field("elapsed_ms", elapsed.as_millis() as u64)
            .field("frames_delivered", s.frames_delivered)
            .field("frames_damaged", s.frames_damaged)
            .field("frames_dropped_decode", s.frames_dropped_decode)
            .field(
                "frames_dropped_decoder_behind",
                s.frames_dropped_decoder_behind,
            )
            .field("frames_dropped_no_buffer", s.frames_dropped_no_buffer)
            .field("frames_dropped_consumer", s.frames_dropped_consumer)
            .field(
                "frames_dropped_partial_start",
                s.frames_dropped_partial_start,
            )
            .field("packets_placed", s.packets_placed)
            .field("packets_lost", s.packets_lost)
            .field("units_decoded", s.units_decoded)
            .field("units_lost", s.units_lost)
            .field("units_lost_at_join", s.units_lost_at_join)
            .field("packets_lost_at_join", s.packets_lost_at_join)
            .field("units_lost_at_teardown", s.units_lost_at_teardown)
            .field("frames_damaged_at_teardown", s.frames_damaged_at_teardown)
            .field("units_refused", s.units_refused)
            .field("coded_bytes", s.coded_bytes)
            .field("decode_mean_ns", s.decode.mean_ns)
            .field("decode_worst_ns", s.decode.worst_ns)
            .field("decode_wait_mean_ns", s.decode_wait.mean_ns)
            .field("decode_wait_worst_ns", s.decode_wait.worst_ns)
            .field("pack_mean_ns", s.pack.mean_ns)
            .field("pack_worst_ns", s.pack.worst_ns)
            .emit();
    }
    if json {
        println!("{}", render_json(elapsed, name, media_subtype, s));
    } else {
        print!("{}", render_text(elapsed, name, media_subtype, s));
    }
}

/// One compact line per tick: the frame account, the three loss accounts
/// kept apart, and the trade a compressed essence exists to make — bits
/// against milliseconds.
fn render_text(
    elapsed: Duration,
    name: &str,
    media_subtype: &str,
    s: &CodedSessionStatsSnapshot,
) -> String {
    let seconds = elapsed.as_secs_f64().max(1e-9);
    format!(
        "[{:>8.2}s] {name} (video/{media_subtype}): frames {} delivered / {} damaged \
         ({} at_teardown) / {} decode-refused / {} dropped (consumer {}, no_buffer {}, \
         decoder_behind {}, partial_start {}) | \
         packets {} placed / {} lost ({} at_join) | \
         units {} decoded / {} lost ({} at_join, {} at_teardown) / {} refused | \
         {:.1} Mbps coded | \
         decode mean {:.2}ms worst {:.2}ms, waited mean {:.2}ms worst {:.2}ms | \
         pack mean {:.2}ms worst {:.2}ms | \
         rx {} pkts, {} drops, {} kernel-tap drops | \
         parse-errors rtp {} payload {}\n",
        elapsed.as_secs_f64(),
        s.frames_delivered,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_dropped_decode,
        s.frames_dropped_no_buffer
            + s.frames_dropped_consumer
            + s.frames_dropped_partial_start
            + s.frames_dropped_decoder_behind,
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_decoder_behind,
        s.frames_dropped_partial_start,
        s.packets_placed,
        s.packets_lost,
        s.packets_lost_at_join,
        s.units_decoded,
        s.units_lost,
        s.units_lost_at_join,
        s.units_lost_at_teardown,
        s.units_refused,
        (s.coded_bytes as f64 * 8.0) / seconds / 1e6,
        s.decode.mean_ms(),
        s.decode.worst_ms(),
        s.decode_wait.mean_ms(),
        s.decode_wait.worst_ms(),
        s.pack.mean_ms(),
        s.pack.worst_ms(),
        // The half of the loss story a compressed run could not tell
        // until C-08: packets lost *below* this session read identically
        // to packets lost on the wire, and the fixes are nothing alike.
        s.rx.packets,
        s.rx.drops(),
        s.rx.drops_bpf_kernel,
        s.parse_errors_rtp,
        s.parse_errors_payload,
    )
}

/// One JSON object per tick, newline-terminated, exactly as the
/// uncompressed line is.
///
/// **The shape, and why it is this shape.** The stable raw schema is
/// untouched: an uncompressed run emits byte-for-byte what it always
/// did, because nothing about a compressed stream reaches that renderer.
/// A compressed run emits a *different* object, marked `"kind":"coded"`
/// — the same way the audio tick marks itself `"kind":"audio"` — with
/// every counter nested under `coded` and a `coded_schema` version beside
/// it. So a consumer tailing a file of both can dispatch on `kind`
/// (absent means the raw video object, which is what it has always
/// meant), and one that does not know this object yet skips it whole
/// rather than half-reading it.
///
/// Field names mirror [`CodedSessionStatsSnapshot`] exactly, which is the
/// same rule the raw and audio schemas follow: a consumer should be
/// reading the ratified counter names and nothing else.
///
/// **`coded_schema` stays 1 across C-07.** The `at_join` and `at_teardown`
/// fields mean exactly what they meant when C-06 shipped them — what the
/// join cost and what the stop cost — and a consumer reading them needs
/// to change nothing. What changed is underneath: they were this tool's
/// own estimates of a boundary it could only watch from outside, and they
/// are now the session's own counts, taken where it already knew the
/// answer. The join figure in particular stops being a bounded guess and
/// becomes exact.
///
/// **And across LX-10**: `frames_dropped_decoder_behind` and
/// `decode_wait` are new fields, nothing old changed meaning.
///
/// **`coded_schema` stays 1 across C-08 too**, by the same rule: `rx` is
/// a *new* field and every existing one means exactly what it meant, so
/// a consumer that does not know about it skips it and reads the rest
/// unchanged. The number moves when a field's meaning changes, which
/// adding one cannot do.
///
/// `units_lost` and `packets_lost` narrowed in the same move — they are
/// the health numbers now, with the lifecycle artifacts kept out at the
/// point of counting rather than subtracted here. A consumer that was
/// reading them to mean "is this stream healthy" gets a better answer to
/// the same question; one that wants the gross total adds the named
/// fields back, which is the same arithmetic the -20 schema has always
/// asked for.
fn render_json(
    elapsed: Duration,
    name: &str,
    media_subtype: &str,
    s: &CodedSessionStatsSnapshot,
) -> String {
    format!(
        "{{\"kind\":\"coded\",\"coded_schema\":{CODED_SCHEMA_VERSION},\"elapsed_ms\":{},\
         \"name\":{},\"media_subtype\":{},\"coded\":{{\
         \"frames_delivered\":{},\"frames_damaged\":{},\"frames_dropped_no_buffer\":{},\
         \"frames_dropped_consumer\":{},\"frames_dropped_decode\":{},\"packets_placed\":{},\
         \"packets_lost\":{},\"packets_ignored_flow\":{},\"packets_wrong_payload_type\":{},\
         \"parse_errors_rtp\":{},\"parse_errors_payload\":{},\"units_decoded\":{},\
         \"units_lost\":{},\"units_refused\":{},\"coded_bytes\":{},\
         \"packets_lost_at_join\":{},\"units_lost_at_join\":{},\
         \"units_lost_at_teardown\":{},\"frames_damaged_at_teardown\":{},\
         \"frames_dropped_partial_start\":{},\"frames_dropped_decoder_behind\":{},\
         \"rx\":{},\"decode\":{},\"decode_wait\":{},\"pack\":{}}}}}\n",
        elapsed.as_millis() as u64,
        json::escape(name),
        json::escape(media_subtype),
        s.frames_delivered,
        s.frames_damaged,
        s.frames_dropped_no_buffer,
        s.frames_dropped_consumer,
        s.frames_dropped_decode,
        s.packets_placed,
        s.packets_lost,
        s.packets_ignored_flow,
        s.packets_wrong_payload_type,
        s.parse_errors_rtp,
        s.parse_errors_payload,
        s.units_decoded,
        s.units_lost,
        s.units_refused,
        s.coded_bytes,
        s.packets_lost_at_join,
        s.units_lost_at_join,
        s.units_lost_at_teardown,
        s.frames_damaged_at_teardown,
        s.frames_dropped_partial_start,
        s.frames_dropped_decoder_behind,
        rx_json(&s.rx),
        duration_json(&s.decode),
        duration_json(&s.decode_wait),
        duration_json(&s.pack),
    )
}

/// The packet source's counters, field for field as the raw schema
/// spells them (C-08).
///
/// Identical names on purpose: a script that already reads `rx` off a
/// `probe live --json` line for an uncompressed stream reads it off a
/// compressed one with no change at all, which is the whole value of a
/// compressed run finally carrying it.
fn rx_json(rx: &lunalux_net::RxStatsSnapshot) -> String {
    format!(
        "{{\"packets\":{},\"bytes\":{},\"drops_pool_exhausted\":{},\
         \"drops_queue_full\":{},\"recv_errors\":{},\"truncated\":{},\
         \"rx_time_fallbacks\":{},\"packets_ignored_flow\":{},\
         \"drops_bad_checksum\":{},\"drops_bpf_kernel\":{},\"rejoins\":{}}}",
        rx.packets,
        rx.bytes,
        rx.drops_pool_exhausted,
        rx.drops_queue_full,
        rx.recv_errors,
        rx.truncated,
        rx.rx_time_fallbacks,
        rx.packets_ignored_flow,
        rx.drops_bad_checksum,
        rx.drops_bpf_kernel,
        rx.rejoins,
    )
}

fn duration_json(d: &lunalux_stream::DurationSnapshot) -> String {
    format!(
        "{{\"count\":{},\"total_ns\":{},\"mean_ns\":{},\"worst_ns\":{}}}",
        d.count, d.total_ns, d.mean_ns, d.worst_ns
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> CodedSessionStatsSnapshot {
        CodedSessionStatsSnapshot::default()
    }

    #[test]
    fn a_clean_session_is_a_clean_run() {
        assert!(!has_unexplained_drops(&snapshot()));
    }

    /// The ruling, as the test that pins it: a frame decoded from the
    /// units that arrived and delivered flagged is the contracted
    /// degradation, and on its own it does not fail the run.
    #[test]
    fn a_damaged_frame_alone_is_reported_not_fatal() {
        let s = CodedSessionStatsSnapshot {
            frames_damaged: 12,
            ..snapshot()
        };
        assert!(!has_unexplained_drops(&s));
    }

    /// And Probe's own sampling is never the stream's fault.
    #[test]
    fn frames_probe_skipped_are_not_the_streams_fault() {
        let s = CodedSessionStatsSnapshot {
            frames_dropped_consumer: 300,
            ..snapshot()
        };
        assert!(!has_unexplained_drops(&s));
    }

    /// LX-10: a frame this machine's decoder was too busy to decode is not
    /// the network's fault, but it is a picture gone, and it fails the run
    /// under its own name — and says so on the line and in the JSON.
    #[test]
    fn a_decoder_that_fell_behind_fails_the_run_by_name() {
        let s = CodedSessionStatsSnapshot {
            frames_dropped_decoder_behind: 3,
            ..snapshot()
        };
        assert!(has_unexplained_drops(&s));
        let line = render_json(Duration::from_secs(1), "cam", "pyrowave", &s);
        assert!(
            line.contains("\"frames_dropped_decoder_behind\":3"),
            "{line}"
        );
        assert!(line.contains("\"decode_wait\":{"), "{line}");
        let text = render_text(Duration::from_secs(1), "cam", "pyrowave", &s);
        assert!(text.contains("decoder_behind 3"), "{text}");
    }

    /// The other half of the ruling: transport loss and units dropped
    /// whole each fail the run on their own.
    #[test]
    fn transport_loss_and_whole_units_each_fail_the_run() {
        for s in [
            CodedSessionStatsSnapshot {
                packets_lost: 1,
                ..snapshot()
            },
            CodedSessionStatsSnapshot {
                units_lost: 1,
                ..snapshot()
            },
            CodedSessionStatsSnapshot {
                units_refused: 1,
                ..snapshot()
            },
            CodedSessionStatsSnapshot {
                frames_dropped_decode: 1,
                ..snapshot()
            },
            CodedSessionStatsSnapshot {
                frames_dropped_no_buffer: 1,
                ..snapshot()
            },
            CodedSessionStatsSnapshot {
                parse_errors_payload: 1,
                ..snapshot()
            },
        ] {
            assert!(has_unexplained_drops(&s), "{s:?}");
        }
    }

    /// **What C-07 changed here, and the reason this tool has no
    /// arithmetic left.**
    ///
    /// C-06 measured both boundaries from outside and subtracted them,
    /// because `units_lost` was the gross total and a clean loopback run
    /// reported 15–20 of them purely from arriving mid-frame. The session
    /// now keeps the buckets apart at the point it counts them, so a
    /// lifecycle-only session reads as clean with nothing subtracted —
    /// and every figure is still there to be reported.
    #[test]
    fn a_session_that_only_joined_and_stopped_is_clean() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 47,
            units_decoded: 999,
            units_lost_at_join: 19,
            packets_lost_at_join: 4,
            units_lost_at_teardown: 1,
            frames_damaged_at_teardown: 1,
            frames_dropped_partial_start: 1,
            ..snapshot()
        };
        assert!(
            !has_unexplained_drops(&s),
            "a session whose only losses were starting and stopping is a clean run"
        );
        // TEST-03: the frame it joined part-way through, on the line and in
        // the JSON under the -20 path's name.
        let text = render_text(Duration::from_secs(1), "cam", "pyrowave", &s);
        assert!(text.contains("partial_start 1)"), "{text}");
        // And the run still *says* what those cost, rather than hiding it.
        let line = render_json(Duration::from_secs(1), "cam", "pyrowave", &s);
        assert!(line.contains("\"units_lost_at_join\":19"), "{line}");
        assert!(line.contains("\"packets_lost_at_join\":4"), "{line}");
        assert!(line.contains("\"units_lost_at_teardown\":1"), "{line}");
        assert!(line.contains("\"frames_damaged_at_teardown\":1"), "{line}");
        assert!(
            line.contains("\"frames_dropped_partial_start\":1"),
            "{line}"
        );
    }

    /// **The two must move independently.** Real mid-stream loss fails
    /// the run whatever the join and the teardown cost — which is the
    /// property the old outside-in subtraction could only approximate,
    /// because loss inside the join window was charged to the join.
    #[test]
    fn real_loss_fails_the_run_however_expensive_the_join_was() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 400,
            units_lost_at_join: 19,
            units_lost_at_teardown: 1,
            frames_damaged_at_teardown: 1,
            // One unit lost while the session was simply running.
            units_lost: 1,
            ..snapshot()
        };
        assert!(has_unexplained_drops(&s));
    }

    /// A real, lossy session: the damage is reported, and the run fails
    /// on the loss that caused it rather than on the damage itself.
    #[test]
    fn a_lossy_session_fails_on_the_loss_and_still_reports_the_damage() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 100,
            frames_damaged: 4,
            packets_lost: 9,
            units_lost: 4,
            ..snapshot()
        };
        assert!(has_unexplained_drops(&s));
        let line = render_json(Duration::from_secs(1), "cam", "pyrowave", &s);
        assert!(line.contains("\"frames_damaged\":4"), "{line}");
        assert!(line.contains("\"packets_lost\":9"), "{line}");
    }

    #[test]
    fn the_json_line_is_well_formed_and_versioned() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 7,
            units_decoded: 42,
            units_lost_at_join: 5,
            coded_bytes: 1_000_000,
            ..snapshot()
        };
        let line = render_json(Duration::from_millis(1500), "SDI 1", "pyrowave", &s);
        assert!(line.starts_with('{'));
        assert!(line.ends_with("}\n"));
        assert!(line.contains("\"kind\":\"coded\""), "{line}");
        // The schema number does not move: the fields mean what they
        // meant, they just stopped being this tool's estimates.
        assert!(line.contains("\"coded_schema\":1"), "{line}");
        assert!(line.contains("\"elapsed_ms\":1500"), "{line}");
        assert!(line.contains("\"name\":\"SDI 1\""), "{line}");
        assert!(line.contains("\"media_subtype\":\"pyrowave\""), "{line}");
        assert!(line.contains("\"coded\":{\"frames_delivered\":7"), "{line}");
        assert!(line.contains("\"units_decoded\":42"), "{line}");
        assert!(line.contains("\"units_lost\":0"), "{line}");
        assert!(line.contains("\"units_lost_at_join\":5"), "{line}");
        assert!(
            line.contains("\"decode\":{\"count\":0,\"total_ns\":0,\"mean_ns\":0,\"worst_ns\":0}"),
            "{line}"
        );
    }

    #[test]
    fn the_text_line_names_every_loss_account() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 100,
            frames_damaged: 2,
            packets_lost: 5,
            units_lost: 2,
            units_refused: 1,
            coded_bytes: 12_500_000,
            ..snapshot()
        };
        let text = render_text(Duration::from_secs(10), "cam", "pyrowave", &s);
        assert!(
            text.contains("100 delivered / 2 damaged (0 at_teardown)"),
            "{text}"
        );
        assert!(text.contains("5 lost (0 at_join)"), "{text}");
        assert!(
            text.contains("2 lost (0 at_join, 0 at_teardown) / 1 refused"),
            "{text}"
        );
        assert!(text.contains("10.0 Mbps coded"), "{text}");
    }

    /// A name with quotes in it must not break a line a script parses —
    /// the same property the raw renderer is pinned on.
    #[test]
    fn a_name_with_special_characters_does_not_break_the_json_line() {
        let line = render_json(
            Duration::ZERO,
            "weird \"name\"\nhere",
            "pyrowave",
            &snapshot(),
        );
        assert!(
            line.contains("\"name\":\"weird \\\"name\\\"\\nhere\""),
            "{line}"
        );
    }
}
