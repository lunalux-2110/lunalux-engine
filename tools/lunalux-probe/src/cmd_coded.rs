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
//! # The two lifecycle artifacts, which this tool has to measure itself
//!
//! A receiver joining a live stream arrives mid-frame, and the coded
//! units whose first fragments went past before the socket existed can
//! never be completed. Stopping costs the mirror of it: the unit still
//! open when the teardown flush runs. Both are counted `units_lost` —
//! indistinguishable, in the snapshot, from a unit a cable fault
//! destroyed an hour later.
//!
//! The uncompressed path does not have this problem. frame-model.md
//! ratified both artifacts as *not* health signals, and M4-15 and M2-05
//! gave the -20 session `packets_lost_at_join` and
//! `frames_damaged_at_teardown` to say so, which `probe live` simply
//! excludes. **`CodedSessionStatsSnapshot` has neither**, so Probe
//! establishes both boundaries from outside — see [`Lifecycle`] for how,
//! and for which of the two is exact and which is only bounded. Every
//! figure is reported under its own name rather than quietly subtracted.
//!
//! These counters belong on the session, where MV-05 owns the shape; see
//! this brief's SESSION-NOTES.
//!
//! See [`has_unexplained_drops`] for the exact set, and `probe live
//! --help`, which says it where the person running it will read it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_config::Config;
use lunalux_net::InterfaceSelector;
use lunalux_stream::{CodedReceiverConfig, CodedSessionStatsSnapshot, Engine};
use lunalux_timebase::{SystemTimeBase, TimeBase};

use crate::cmd_live::{LiveOptions, SdpInput, MIN_POLL_INTERVAL};
use crate::json;

/// The version of the `coded` JSON object this build emits.
///
/// The raw object has no such number because it is *the* stable schema —
/// documented, golden-tested, and consumed by scripts that predate this
/// path. The compressed one is new, sits beside it rather than inside it,
/// and says its own version so that a consumer can tell a field it does
/// not recognise from a field it should have. Bump it when a field's
/// meaning changes; adding a field does not.
pub const CODED_SCHEMA_VERSION: u32 = 1;

/// The two lifecycle artifacts of a compressed session, measured from
/// outside because the session does not count them from inside.
///
/// frame-model.md ratifies both as *not* health signals, and the
/// uncompressed path has a counter for each — `packets_lost_at_join` and
/// `frames_damaged_at_teardown`. `CodedSessionStatsSnapshot` has neither,
/// so `probe live` establishes them itself:
///
/// - **the join**: whatever the loss counters stood at when the first
///   frame was delivered. A receiver arrives mid-frame and cannot
///   complete the coded units whose leading fragments went past before
///   its socket existed.
/// - **the teardown**: the difference the session's own stop makes,
///   taken by reading the counters immediately before `shutdown()` and
///   again after the thread has joined. The unit still open when the
///   flush runs was never going to complete — that is this tool ending,
///   not the stream misbehaving.
///
/// The teardown figure is exact by construction: nothing but the stop
/// happens between the two reads. The join figure is a boundary rather
/// than a fact, bounded by one frame period plus one poll interval — it
/// cannot hide loss that outlasts the join, but loss *inside* that window
/// is attributed to it. Both are reported under their own names rather
/// than quietly subtracted.
#[derive(Debug, Clone, Copy, Default)]
pub struct Lifecycle {
    /// Packets the sequence numbers proved missing before the first
    /// frame.
    pub join_packets_lost: u64,
    /// Coded units abandoned before the first frame.
    pub join_units_lost: u64,
    /// Whether a frame has been delivered yet, i.e. whether the two
    /// figures above are final. Until it is true nothing is excused: a
    /// run where no frame ever arrived has no join to blame.
    pub joined: bool,
    /// Packets counted lost by the teardown flush.
    pub teardown_packets_lost: u64,
    /// Coded units the teardown flush abandoned — the one still open
    /// when the session was told to stop.
    pub teardown_units_lost: u64,
    /// The frame flushed damaged at teardown (frame-model.md policy 7).
    pub teardown_frames_damaged: u64,
}

impl Lifecycle {
    /// Set the join boundary the first time a frame has been delivered.
    fn observe_join(&mut self, s: &CodedSessionStatsSnapshot) {
        if self.joined || s.frames_delivered == 0 {
            return;
        }
        self.join_packets_lost = s.packets_lost;
        self.join_units_lost = s.units_lost;
        self.joined = true;
    }

    /// What stopping the session cost, from the two readings either side
    /// of it.
    fn observe_teardown(
        &mut self,
        before: &CodedSessionStatsSnapshot,
        after: &CodedSessionStatsSnapshot,
    ) {
        self.teardown_packets_lost = after.packets_lost.saturating_sub(before.packets_lost);
        self.teardown_units_lost = after.units_lost.saturating_sub(before.units_lost);
        self.teardown_frames_damaged = after.frames_damaged.saturating_sub(before.frames_damaged);
    }

    /// Packets lost while the session was simply running — neither the
    /// join nor the stop. This is the number that gates the exit code.
    fn packets_lost_net(&self, s: &CodedSessionStatsSnapshot) -> u64 {
        s.packets_lost
            .saturating_sub(self.join_packets_lost)
            .saturating_sub(self.teardown_packets_lost)
    }

    /// The same for coded units dropped whole.
    fn units_lost_net(&self, s: &CodedSessionStatsSnapshot) -> u64 {
        s.units_lost
            .saturating_sub(self.join_units_lost)
            .saturating_sub(self.teardown_units_lost)
    }
}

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
    if !opts.no_audio && has_audio(&sdp.text) {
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
    // `CodedReceiverConfig` takes the session name verbatim, and RFC 4566
    // spells "no name" as a single space — so a description that declines
    // to name itself would print a blank where every other line has a
    // stream in it. The uncompressed path falls back to the address for
    // exactly this; done here rather than in `lunalux-stream`, whose
    // compressed half is MV-05's this week.
    if config.name.trim().is_empty() {
        config.name = config.group.to_string();
    }

    let registry = load_registry(opts.codec_dir.as_deref())?;
    let plugin = resolve_plugin(&registry, &config.media_subtype)?;

    let (group, width, height) = (config.group, config.width, config.height);
    let subtype = config.media_subtype.clone();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine
        .add_coded_receiver(config, plugin)
        .map_err(|e| e.to_string())?;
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
        Some(p) => lunalux_log::say!(
            "probe live: session thread: {} µs reserved per {} µs period (constraint {} µs)",
            p.computation_ns / 1_000,
            p.period_ns / 1_000,
            p.constraint_ns / 1_000
        ),
        None => lunalux_log::say!(
            "probe live: session thread: ordinary priority (no reservation granted)"
        ),
    }

    let start = Instant::now();
    let stats_interval = Duration::from_secs_f64(opts.interval_secs.max(0.01));
    let poll_interval = stats_interval
        .min(MIN_POLL_INTERVAL)
        .max(Duration::from_millis(1));
    let deadline = opts
        .duration_secs
        .map(|secs| start + Duration::from_secs_f64(secs.max(0.0)));
    let mut last_print = start;
    // The join boundary, watched at this loop's own resolution rather
    // than at the stats interval: a 1-second interval would put a whole
    // second of real loss on the join's side of the line.
    let mut lifecycle = Lifecycle::default();

    loop {
        if let Some((frame, _skipped)) = receiver.frames().try_recv_latest() {
            crate::cmd_live::maybe_write_png(opts, &frame)?;
        }
        let now = Instant::now();
        if !lifecycle.joined {
            lifecycle.observe_join(&receiver.stats());
        }
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                opts.json,
                now.duration_since(start),
                receiver.name(),
                &subtype,
                &receiver.stats(),
                &lifecycle,
            );
            last_print = now;
        }
        if deadline.is_some_and(|dl| now >= dl) {
            break;
        }
        if !receiver.frames().is_connected() {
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
    // Read on both sides of the stop, which is what makes the teardown
    // figures exact: nothing but the session ending happens between these
    // two lines. `stats()` reads through an `Arc` the session shares, so
    // it keeps answering once the thread has joined.
    //
    // The compressed sessions have no per-session stop on `Engine` — that
    // surface is MV-05's — so the whole engine goes down, which here owns
    // exactly this one session.
    let before_teardown = receiver.stats();
    engine.shutdown();
    let final_stats = receiver.stats();
    lifecycle.observe_join(&final_stats);
    lifecycle.observe_teardown(&before_teardown, &final_stats);
    print_stats(
        opts.json,
        elapsed,
        receiver.name(),
        &subtype,
        &final_stats,
        &lifecycle,
    );
    Ok(!has_unexplained_drops(&final_stats, &lifecycle))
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
/// - **the two lifecycle artifacts** — what was lost before the first
///   frame arrived and what the session's own stop cost. These are the
///   compressed analogues of `packets_lost_at_join` and
///   `frames_damaged_at_teardown`, which frame-model.md ratified as not
///   being health signals and which the uncompressed path excludes by
///   name. Every figure is still reported, under its own name; only the
///   loss in between gates the exit. See [`Lifecycle`].
///
/// **Not available to check, and worth naming rather than quietly
/// omitting:** `CodedSessionStatsSnapshot` carries no `rx` sub-struct, so
/// the RX-thread drops the uncompressed path fails on (`rx.drops()`,
/// `rx.drops_bpf_kernel`) cannot be seen from here. A compressed run that
/// lost packets in the pool or the kernel tap still shows it as
/// `packets_lost`, so this cannot hide loss — but it cannot attribute it
/// either.
pub fn has_unexplained_drops(s: &CodedSessionStatsSnapshot, life: &Lifecycle) -> bool {
    life.packets_lost_net(s) > 0
        || life.units_lost_net(s) > 0
        || s.units_refused > 0
        || s.frames_dropped_decode > 0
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
    life: &Lifecycle,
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
            .field("frames_dropped_no_buffer", s.frames_dropped_no_buffer)
            .field("frames_dropped_consumer", s.frames_dropped_consumer)
            .field("packets_placed", s.packets_placed)
            .field("packets_lost", s.packets_lost)
            .field("units_decoded", s.units_decoded)
            .field("units_lost", s.units_lost)
            .field("units_lost_at_join", life.join_units_lost)
            .field("packets_lost_at_join", life.join_packets_lost)
            .field("units_lost_at_teardown", life.teardown_units_lost)
            .field("frames_damaged_at_teardown", life.teardown_frames_damaged)
            .field("units_refused", s.units_refused)
            .field("coded_bytes", s.coded_bytes)
            .field("decode_mean_ns", s.decode.mean_ns)
            .field("decode_worst_ns", s.decode.worst_ns)
            .field("pack_mean_ns", s.pack.mean_ns)
            .field("pack_worst_ns", s.pack.worst_ns)
            .emit();
    }
    if json {
        println!("{}", render_json(elapsed, name, media_subtype, s, life));
    } else {
        print!("{}", render_text(elapsed, name, media_subtype, s, life));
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
    life: &Lifecycle,
) -> String {
    let seconds = elapsed.as_secs_f64().max(1e-9);
    format!(
        "[{:>8.2}s] {name} (video/{media_subtype}): frames {} delivered / {} damaged \
         ({} at_teardown) / {} decode-refused / {} dropped (consumer {}, no_buffer {}) | \
         packets {} placed / {} lost ({} at_join) | \
         units {} decoded / {} lost ({} at_join, {} at_teardown) / {} refused | \
         {:.1} Mbps coded | \
         decode mean {:.2}ms worst {:.2}ms | pack mean {:.2}ms worst {:.2}ms | \
         parse-errors rtp {} payload {}\n",
        elapsed.as_secs_f64(),
        s.frames_delivered,
        s.frames_damaged,
        life.teardown_frames_damaged,
        s.frames_dropped_decode,
        s.frames_dropped_no_buffer + s.frames_dropped_consumer,
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.packets_placed,
        s.packets_lost,
        life.join_packets_lost,
        s.units_decoded,
        s.units_lost,
        life.join_units_lost,
        life.teardown_units_lost,
        s.units_refused,
        (s.coded_bytes as f64 * 8.0) / seconds / 1e6,
        s.decode.mean_ms(),
        s.decode.worst_ms(),
        s.pack.mean_ms(),
        s.pack.worst_ms(),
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
fn render_json(
    elapsed: Duration,
    name: &str,
    media_subtype: &str,
    s: &CodedSessionStatsSnapshot,
    life: &Lifecycle,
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
         \"decode\":{},\"pack\":{}}}}}\n",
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
        life.join_packets_lost,
        life.join_units_lost,
        life.teardown_units_lost,
        life.teardown_frames_damaged,
        duration_json(&s.decode),
        duration_json(&s.pack),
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

    /// A session that joined and stopped with nothing lost at either end
    /// — the ordinary case, and the one that makes the exclusions a
    /// no-op.
    fn clean_lifecycle() -> Lifecycle {
        Lifecycle {
            joined: true,
            ..Lifecycle::default()
        }
    }

    #[test]
    fn a_clean_session_is_a_clean_run() {
        assert!(!has_unexplained_drops(&snapshot(), &clean_lifecycle()));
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
        assert!(!has_unexplained_drops(&s, &clean_lifecycle()));
    }

    /// And Probe's own sampling is never the stream's fault.
    #[test]
    fn frames_probe_skipped_are_not_the_streams_fault() {
        let s = CodedSessionStatsSnapshot {
            frames_dropped_consumer: 300,
            ..snapshot()
        };
        assert!(!has_unexplained_drops(&s, &clean_lifecycle()));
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
            assert!(has_unexplained_drops(&s, &clean_lifecycle()), "{s:?}");
        }
    }

    /// **The measured case, both ends of it.** A clean loopback run
    /// against the null codec abandons the units whose leading fragments
    /// went past before the socket existed — 3 to 19 of them, measured
    /// across runs — and the teardown flush abandons exactly one more.
    /// Failing on either would make the exit code useless on the
    /// compressed path: every single run would be a failure.
    #[test]
    fn the_join_and_the_teardown_do_not_fail_an_otherwise_clean_run() {
        let mut life = Lifecycle::default();
        life.observe_join(&CodedSessionStatsSnapshot {
            frames_delivered: 1,
            units_lost: 15,
            ..snapshot()
        });
        assert!(life.joined);
        assert_eq!(life.join_units_lost, 15);

        // The two readings either side of `shutdown()`: the flush
        // abandoned one open unit and flushed its frame damaged.
        let before = CodedSessionStatsSnapshot {
            frames_delivered: 20,
            units_lost: 15,
            ..snapshot()
        };
        let after = CodedSessionStatsSnapshot {
            frames_delivered: 20,
            frames_damaged: 1,
            units_lost: 16,
            ..snapshot()
        };
        life.observe_teardown(&before, &after);
        assert_eq!(life.teardown_units_lost, 1);
        assert_eq!(life.teardown_frames_damaged, 1);

        assert!(!has_unexplained_drops(&after, &life));
    }

    /// And neither artifact excuses anything in between: one more unit
    /// lost while the session was simply running is a failed run.
    #[test]
    fn loss_between_the_join_and_the_stop_still_fails_the_run() {
        let mut life = Lifecycle::default();
        life.observe_join(&CodedSessionStatsSnapshot {
            frames_delivered: 1,
            units_lost: 5,
            ..snapshot()
        });
        let before = CodedSessionStatsSnapshot {
            frames_delivered: 400,
            units_lost: 6,
            ..snapshot()
        };
        let after = CodedSessionStatsSnapshot {
            units_lost: 7,
            ..before
        };
        life.observe_teardown(&before, &after);
        assert_eq!(life.teardown_units_lost, 1);
        // 7 lost: 5 at the join, 1 at the stop, and one that is neither.
        assert!(has_unexplained_drops(&after, &life));
    }

    /// A run where no frame ever arrived excuses nothing at the join end:
    /// the boundary is never established.
    #[test]
    fn a_run_with_no_frames_at_all_excuses_nothing() {
        let mut life = Lifecycle::default();
        let s = CodedSessionStatsSnapshot {
            packets_lost: 900,
            units_lost: 20,
            ..snapshot()
        };
        life.observe_join(&s);
        assert!(!life.joined, "no frame, no join boundary");
        assert!(has_unexplained_drops(&s, &life));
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
        assert!(has_unexplained_drops(&s, &clean_lifecycle()));
        let line = render_json(
            Duration::from_secs(1),
            "cam",
            "pyrowave",
            &s,
            &clean_lifecycle(),
        );
        assert!(line.contains("\"frames_damaged\":4"), "{line}");
        assert!(line.contains("\"packets_lost\":9"), "{line}");
    }

    #[test]
    fn the_json_line_is_well_formed_and_versioned() {
        let s = CodedSessionStatsSnapshot {
            frames_delivered: 7,
            units_decoded: 42,
            units_lost: 5,
            coded_bytes: 1_000_000,
            ..snapshot()
        };
        let mut life = Lifecycle::default();
        life.observe_join(&s);
        let line = render_json(Duration::from_millis(1500), "SDI 1", "pyrowave", &s, &life);
        assert!(line.starts_with('{'));
        assert!(line.ends_with("}\n"));
        assert!(line.contains("\"kind\":\"coded\""), "{line}");
        assert!(line.contains("\"coded_schema\":1"), "{line}");
        assert!(line.contains("\"elapsed_ms\":1500"), "{line}");
        assert!(line.contains("\"name\":\"SDI 1\""), "{line}");
        assert!(line.contains("\"media_subtype\":\"pyrowave\""), "{line}");
        assert!(line.contains("\"coded\":{\"frames_delivered\":7"), "{line}");
        assert!(line.contains("\"units_decoded\":42"), "{line}");
        // The lifecycle figures are reported rather than quietly
        // subtracted: `units_lost` still says 5, and the join says so
        // beside it.
        assert!(line.contains("\"units_lost\":5"), "{line}");
        assert!(line.contains("\"units_lost_at_join\":5"), "{line}");
        assert!(line.contains("\"units_lost_at_teardown\":0"), "{line}");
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
        let text = render_text(
            Duration::from_secs(10),
            "cam",
            "pyrowave",
            &s,
            &clean_lifecycle(),
        );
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
            &clean_lifecycle(),
        );
        assert!(
            line.contains("\"name\":\"weird \\\"name\\\"\\nhere\""),
            "{line}"
        );
    }
}
