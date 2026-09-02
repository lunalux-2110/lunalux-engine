//! `probe live`: joins a stream via a real `lunalux-stream` receiver
//! session and reports what Probe reports — stats, loss, cadence — live,
//! plus PNG snapshots on demand.
//!
//! Probe stays the *consumer* here, never a second implementation of the
//! receive path: everything below `Engine::add_receiver` is the exact code
//! M2-02 shipped and M2-HW-01 will point at real hardware.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_config::Config;
use lunalux_log::{Name, Record};
use lunalux_net::InterfaceSelector;
use lunalux_stream::{
    DrainSnapshot, Engine, ReceiverConfig, SessionStatsSnapshot, VideoFrame,
    DEFAULT_FRAME_POOL_FRAMES, DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES,
    DEFAULT_PACKET_POOL_BUFFERS, DEFAULT_PACKET_QUEUE_CAPACITY,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::json;
use crate::png_writer;

/// Poll the frame queue at least this often, so the bounded newest-wins
/// queue (3 frames by default) does not silently evict frames faster than
/// `--png-every`/`--png-on-damage` can see them at typical frame rates.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// An SDP `probe live` was given, and what to call it in a message.
///
/// The *text*, not a path: an SDP reaches an operator as a file a tool
/// wrote, as a stream this machine has saved, or as something pasted out
/// of an email, and none of those should be a different code path (R-03).
/// `what` is how a refusal names it — `fixtures/x.sdp`, `the SDP on
/// standard input`, `the saved stream "Camera 1"` — so one message works
/// for all three.
#[derive(Debug, Clone)]
pub struct SdpInput {
    pub what: String,
    pub text: String,
}

/// What the command line asked for. Every network field is an `Option`
/// because the answer may come from the settings file instead — see
/// [`resolve_config`], which is where the precedence rule is applied.
pub struct LiveOptions {
    pub sdp: Option<SdpInput>,
    pub addr: Option<Ipv4Addr>,
    pub port: Option<u16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub payload_type: Option<u8>,
    pub iface: Option<String>,
    pub interval_secs: f64,
    pub json: bool,
    pub png_every: Option<u64>,
    pub png_on_damage: bool,
    pub png_dir: Option<PathBuf>,
    pub duration_secs: Option<f64>,
}

/// Runs `probe live` to completion (or forever, without `--duration`).
/// `Ok(true)` means the session's counters showed nothing M2-HW-01 should
/// treat as a failed run; `Ok(false)` means they did. `Err` is a setup
/// failure (bad SDP, unreceivable stream, can't bind).
pub fn run(opts: LiveOptions, settings: &Config) -> Result<bool, String> {
    let config = resolve_config(&opts, settings)?;

    if (opts.png_every.is_some() || opts.png_on_damage) && opts.png_dir.is_none() {
        return Err("--png-every/--png-on-damage need --png-dir".to_string());
    }
    if let Some(dir) = &opts.png_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }

    // Read off before the config is handed to the engine, which takes it
    // by value: these three are what the log header cannot infer.
    let (bind, width, height) = (config.bind, config.width, config.height);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine.add_receiver(config).map_err(|e| e.to_string())?;
    lunalux_log::say!(
        "probe live: joined \"{}\" (session {})",
        receiver.name(),
        receiver.id()
    );
    // The session's own line in the file, as data rather than as the
    // sentence above: what was joined, where, and over which backend —
    // the three things a reader on another machine cannot infer.
    if lunalux_log::is_on() {
        lunalux_log::event("session_join")
            .about(receiver.name())
            .message(format!("joined {bind}"))
            .field("session", receiver.id().to_string())
            .field("bind", bind.to_string())
            .field("width", u64::from(width))
            .field("height", u64::from(height))
            .field(
                "receive_path",
                receiver.receive_path().map(|p| p.to_string()),
            )
            .emit();
    }
    // Which backend the packets are coming over, printed before the first
    // stats line so it lands in every artifact. On Darwin this is the
    // difference between a clean 1080p60 and half of it (ADR 0012), and a
    // bench run that did not record it cannot be interpreted afterwards.
    if let Some(path) = receiver.receive_path() {
        lunalux_log::say!("probe live: receive path: {path}");
    }
    if let Some(note) = receiver.receive_path_note() {
        lunalux_log::say!("probe live: {note}");
    }
    // And how the session thread is scheduled, for the same reason: M2-10
    // measured the difference between a reservation and ordinary priority
    // as the difference between a queue that stays near empty and one that
    // overflows on a busy machine.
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
    // V-03's link watch, as a transition rather than as a state: the file
    // should carry the moment the interface went and the moment it came
    // back, in the wording the viewer's no-signal card uses, not one line
    // a second repeating that nothing has changed.
    let mut last_link_note: Option<String> = None;

    loop {
        if let Some((frame, _skipped)) = receiver.frames().try_recv_latest() {
            maybe_write_png(&opts, &frame)?;
        }

        let now = Instant::now();
        if now.duration_since(last_print) >= stats_interval {
            print_stats(
                opts.json,
                now.duration_since(start),
                receiver.name(),
                &receiver.stats(),
                &receiver.drain(),
            );
            // On the tick and not on every poll: `link()` and `note()`
            // both build a `String`, and this loop comes round every 20 ms.
            // A second's delay in noticing a cable is nothing next to the
            // two seconds V-01 waits before calling a signal lost.
            if lunalux_log::is_on() {
                note_link_change(&receiver, &mut last_link_note);
            }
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
    // Read before the session is stopped and the last drain pass recorded:
    // both handles keep working afterwards, but the counters and the drain
    // figures should describe the same instant.
    let final_stats = engine
        .stop_session(receiver.id())
        .unwrap_or_else(|| receiver.stats());
    let final_drain = receiver.drain();
    print_stats(
        opts.json,
        elapsed,
        receiver.name(),
        &final_stats,
        &final_drain,
    );

    Ok(!has_unexplained_drops(&final_stats))
}

/// Applies the project's precedence rule (flag, then settings file, then
/// discovery, then a built-in default) to everything `probe live` needs.
///
/// Manual mode is still chosen by the *absence of an SDP*, and it still
/// needs `--width`/`--height` — geometry is the one thing no settings file
/// can know. What the file does supply is where to listen, so
/// `probe live --width 1920 --height 1080` works on a configured machine
/// without repeating its own multicast group on every invocation.
fn resolve_config(opts: &LiveOptions, settings: &Config) -> Result<ReceiverConfig, String> {
    let mut config = match &opts.sdp {
        Some(sdp) => {
            let outcome =
                lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
            // The parser has produced these since M1-03 and nothing has
            // ever put one in front of a person (R-03). They are what
            // explains a stream that "should work" and does not, so they
            // are said before the join rather than dropped.
            for warning in &outcome.warnings {
                lunalux_log::say!("probe live: {}: {warning}", sdp.what);
            }
            ReceiverConfig::from_stream_description(&outcome.description)
                .map_err(|e| format!("{}: {e}", sdp.what))?
        }
        None => {
            let width = opts
                .width
                .ok_or_else(|| "probe live: manual mode needs --width".to_string())?;
            let height = opts
                .height
                .ok_or_else(|| "probe live: manual mode needs --height".to_string())?;
            let bind = settings.receive_destination(opts.addr, opts.port);
            manual_config(*bind.ip(), bind.port(), width, height)
        }
    };

    // An SDP describes a stream, never which of this machine's interfaces
    // to hear it on; that answer is the flag's, then the file's.
    if let Some(name) = settings.interface(opts.iface.as_deref()) {
        config = config.with_interface(InterfaceSelector::Name(name));
    }
    if opts.payload_type.is_some() {
        config = config.with_payload_type(opts.payload_type);
    }
    Ok(config)
}

/// A `ReceiverConfig` built from `--addr/--port/--width/--height` alone,
/// for the field case where no SDP file is at hand. Colorimetry and frame
/// rate are unknowable without one: colorimetry is reported
/// [`Colorimetry::Unspecified`] (per frame-model.md, it never changes a
/// transported byte) and the frame rate is left at 0/1 (frame_rate is
/// reporting-only — the receive path never assumes it).
fn manual_config(addr: Ipv4Addr, port: u16, width: u32, height: u32) -> ReceiverConfig {
    ReceiverConfig {
        name: format!("{addr}:{port}"),
        bind: SocketAddrV4::new(addr, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: None,
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width,
        height,
        frame_rate: lunalux_sdp::model::Rational::new(0, 1),
        frame_pool_frames: DEFAULT_FRAME_POOL_FRAMES,
        frame_queue_capacity: DEFAULT_FRAME_QUEUE_CAPACITY,
        packet_pool_buffers: DEFAULT_PACKET_POOL_BUFFERS,
        packet_buffer_bytes: DEFAULT_PACKET_BUFFER_BYTES,
        packet_queue_capacity: DEFAULT_PACKET_QUEUE_CAPACITY,
    }
}

fn maybe_write_png(opts: &LiveOptions, frame: &VideoFrame) -> Result<(), String> {
    let due_by_count = opts
        .png_every
        .is_some_and(|n| n > 0 && frame.index.is_multiple_of(n));
    let due_by_damage = opts.png_on_damage && !frame.is_complete();
    if !due_by_count && !due_by_damage {
        return Ok(());
    }
    let Some(dir) = &opts.png_dir else {
        return Ok(());
    };

    let suffix = if frame.is_complete() { "" } else { "_damaged" };
    let path = dir.join(format!("frame_{:08}{suffix}.png", frame.index));
    let rgb =
        png_writer::frame_to_rgb_bytes(&frame.data, frame.width, frame.height, frame.row_bytes());
    png_writer::write_png(&path, frame.width, frame.height, &rgb)?;
    lunalux_log::say!("probe live: wrote {}", path.display());
    Ok(())
}

/// Whether this session's counters show something M2-HW-01 should treat as
/// a failed run: real reception trouble, not the expected cost of how
/// Probe itself watches the stream.
///
/// Excluded on purpose:
/// - `frames_dropped_consumer` — Probe drains the frame queue with
///   `try_recv_latest`, which is allowed by design to skip frames (a stats
///   tool or a PNG-every-N dump is never obligated to see every one).
/// - `frames_dropped_partial_start` — frame-model.md's ratified policy 6:
///   a live join always costs at least the one frame that was already in
///   flight when the session started; that is not evidence of a broken
///   stream.
/// - `frames_damaged_at_teardown` — frame-model.md's ratified policy 7: the
///   one frame in flight when the session stops is flushed damaged rather
///   than dropped silently; that is `probe live` (or any receiver) ending,
///   not the stream misbehaving.
/// - `packets_lost_at_join` / `frames_damaged_at_join` (M4-15) — the group
///   join, the tap and the session becoming live are not one instant, so the
///   transient can cost more than the single frame policy 6 already
///   excludes; bounded, so this cannot hide loss that outlasts the join.
///
/// Included on purpose: `rx.drops_bpf_kernel`. Those frames died in the
/// tap's kernel buffer before the RX thread could read them, so they are
/// outside `rx.drops()` — but they are still loss the receiver is
/// responsible for (the reader did not keep up), and a run with a
/// non-zero count is not a clean run.
fn has_unexplained_drops(s: &SessionStatsSnapshot) -> bool {
    s.rx.drops() > 0
        || s.rx.drops_bpf_kernel > 0
        || s.packets_lost > 0
        || s.frames_damaged > 0
        || s.frames_dropped_no_buffer > 0
        || s.sequence_resyncs > 0
        || s.parse_errors_rtp > 0
        || s.parse_errors_srd > 0
        || s.placement_errors > 0
}

/// Logs the link watch's verdict when it changes, in the wording the
/// viewer's no-signal card uses (V-03). Only the changes: a file that
/// repeated "the interface is fine" once a second would bury the one line
/// that matters.
fn note_link_change(receiver: &lunalux_stream::Receiver, last: &mut Option<String>) {
    let note = receiver.link().and_then(|link| link.note());
    if note == *last {
        return;
    }
    let said = note
        .clone()
        .unwrap_or_else(|| "the interface is present and nothing has happened to it".to_string());
    lunalux_log::event("link_watch")
        .about(receiver.name())
        .message(said)
        .emit();
    *last = note;
}

fn print_stats(
    json: bool,
    elapsed: Duration,
    name: &str,
    snap: &SessionStatsSnapshot,
    drain: &DrainSnapshot,
) {
    // The gate first, and the record built only behind it: with `--log`
    // off this is one relaxed atomic load and nothing else, which is the
    // whole of what L-01 lets logging cost a run that did not ask for it.
    // The snapshot is `Copy`, so the record costs a memcpy and no
    // allocation even when the gate is open.
    if lunalux_log::is_on() {
        lunalux_log::log(Record::ReceiverTick {
            name: Name::new(name),
            elapsed_ms: elapsed.as_millis() as u64,
            stats: *snap,
            drain: *drain,
        });
    }
    if json {
        println!("{}", render_json(elapsed, name, snap, drain));
    } else {
        print!("{}", render_text(elapsed, name, snap, drain));
    }
}

/// One compact, human-readable line per stats tick.
fn render_text(
    elapsed: Duration,
    name: &str,
    s: &SessionStatsSnapshot,
    d: &DrainSnapshot,
) -> String {
    format!(
        "[{:>8.2}s] {name}: frames {} ok / {} damaged / {} at_teardown / {} at_join / {} dropped \
         (consumer {}, no_buffer {}, partial_start {}) | packets {} placed / {} lost ({} at_join, \
         {} events) | rx {} pkts, \
         {} drops, {} kernel-tap drops, {} fallbacks | resyncs {} | {} | latency p50 {} p99 {} | \
         session {} stalls (worst {}), rx queue peak {}\n",
        elapsed.as_secs_f64(),
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_damaged_at_join,
        s.frames_dropped(),
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_partial_start,
        s.packets_placed,
        s.packets_lost,
        s.packets_lost_at_join,
        s.loss_events,
        s.rx.packets,
        s.rx.drops(),
        s.rx.drops_bpf_kernel,
        s.rx.rx_time_fallbacks,
        s.sequence_resyncs,
        render_rate(&s.rate),
        millis(s.latency.p50_ns),
        millis(s.latency.p99_ns),
        d.stalls,
        millis(Some(d.stall_max_ns)),
        d.queue_depth_max,
    )
}

/// The clock line: what the sender's rate measured out at, and how far its
/// clock is from ours (ADR 0010 decision 1). Dashes while the estimator is
/// still gathering a baseline — the state is printed alongside so a dash
/// reads as "not yet", not as "zero".
fn render_rate(rate: &lunalux_stream::RateEstimate) -> String {
    match (rate.source_fps(), rate.drift_ppm()) {
        (Some(fps), Some(drift)) => format!(
            "rate {fps:.4} fps, drift {drift:+.1} ppm, media {} ({}{})",
            match rate.media_ppm() {
                Some(media) => format!("{media:+.1} ppm"),
                None => "-- ppm".to_string(),
            },
            rate.state,
            if rate.resets > 0 {
                format!(", {} resets", rate.resets)
            } else {
                String::new()
            }
        ),
        _ => format!("rate -- ({})", rate.state),
    }
}

fn millis(ns: Option<u64>) -> String {
    match ns {
        Some(ns) => format!("{:.1}ms", ns as f64 / 1e6),
        None => "--".to_string(),
    }
}

/// A `u64` or JSON `null`.
fn json_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

/// An `i64` or JSON `null`.
fn json_i64(value: Option<i64>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

/// One JSON object per stats tick, newline-terminated (JSON Lines) so a
/// consumer can tail and parse `probe live --json` line by line. Field
/// names mirror [`SessionStatsSnapshot`] exactly — the ratified counter
/// names frame-model.md fixes.
fn render_json(
    elapsed: Duration,
    name: &str,
    s: &SessionStatsSnapshot,
    d: &DrainSnapshot,
) -> String {
    let last_loss = match s.last_loss {
        Some(l) => format!(
            "{{\"at_ext_seq\":{},\"missing\":{}}}",
            l.at_ext_seq, l.missing
        ),
        None => "null".to_string(),
    };
    // The two structured members mirror `SessionStatsSnapshot`'s own
    // sub-structs, field for field, exactly as `rx` already does.
    let rate = format!(
        "{{\"state\":\"{}\",\"source_period_ns\":{},\"media_ppb\":{},\"drift_ppb\":{},\
         \"baseline_frames\":{},\"resets\":{}}}",
        s.rate.state,
        json_u64(s.rate.source_period_ns),
        json_i64(s.rate.media_ppb),
        json_i64(s.rate.drift_ppb),
        s.rate.baseline_frames,
        s.rate.resets,
    );
    // Why the drain figures are here at all: M2-09's residual loss was
    // entirely `rx.drops_queue_full`, and nothing in the artifact could say
    // whether the session thread had been starved, blocked, or simply
    // outrun. Now it can.
    let drain = format!(
        "{{\"iterations\":{},\"busy_ns\":{},\"stalls\":{},\"stall_max_ns\":{},\
         \"stall_total_ns\":{},\"queue_depth_max\":{},\"frame_handoffs\":{},\
         \"frame_handoff_max_ns\":{},\"frame_handoff_total_ns\":{}}}",
        d.iterations,
        d.busy_ns,
        d.stalls,
        d.stall_max_ns,
        d.stall_total_ns,
        d.queue_depth_max,
        d.frame_handoffs,
        d.frame_handoff_max_ns,
        d.frame_handoff_total_ns,
    );
    let latency = format!(
        "{{\"samples\":{},\"p50_ns\":{},\"p99_ns\":{},\"max_ns\":{},\"mean_ns\":{}}}",
        s.latency.samples,
        json_u64(s.latency.p50_ns),
        json_u64(s.latency.p99_ns),
        json_u64(s.latency.max_ns),
        json_u64(s.latency.mean_ns),
    );
    format!(
        "{{\"elapsed_ms\":{},\"name\":{},\"packets_placed\":{},\"packets_ignored_flow\":{},\
         \"packets_wrong_payload_type\":{},\"packets_duplicate\":{},\"packets_too_late\":{},\
         \"packets_dropped_no_frame\":{},\"packets_reordered\":{},\"packets_lost\":{},\
         \"packets_lost_at_join\":{},\
         \"loss_events\":{},\"last_loss\":{last_loss},\"parse_errors_rtp\":{},\
         \"parse_errors_srd\":{},\"placement_errors\":{},\"frames_completed\":{},\
         \"frames_damaged\":{},\"frames_damaged_at_teardown\":{},\"frames_damaged_at_join\":{},\
         \"frames_dropped_consumer\":{},\"frames_dropped_no_buffer\":{},\
         \"frames_dropped_partial_start\":{},\"sequence_resyncs\":{},\
         \"rx\":{{\"packets\":{},\"bytes\":{},\"drops_pool_exhausted\":{},\
         \"drops_queue_full\":{},\"recv_errors\":{},\"truncated\":{},\"rx_time_fallbacks\":{},\
         \"packets_ignored_flow\":{},\"drops_bad_checksum\":{},\"drops_bpf_kernel\":{}}},\
         \"rate\":{rate},\"latency\":{latency},\"drain\":{drain}}}\n",
        elapsed.as_millis() as u64,
        json::escape(name),
        s.packets_placed,
        s.packets_ignored_flow,
        s.packets_wrong_payload_type,
        s.packets_duplicate,
        s.packets_too_late,
        s.packets_dropped_no_frame,
        s.packets_reordered,
        s.packets_lost,
        s.packets_lost_at_join,
        s.loss_events,
        s.parse_errors_rtp,
        s.parse_errors_srd,
        s.placement_errors,
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_damaged_at_join,
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_partial_start,
        s.sequence_resyncs,
        s.rx.packets,
        s.rx.bytes,
        s.rx.drops_pool_exhausted,
        s.rx.drops_queue_full,
        s.rx.recv_errors,
        s.rx.truncated,
        s.rx.rx_time_fallbacks,
        s.rx.packets_ignored_flow,
        s.rx.drops_bad_checksum,
        s.rx.drops_bpf_kernel,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_drops_at_all_is_explained() {
        assert!(!has_unexplained_drops(&SessionStatsSnapshot::default()));
    }

    #[test]
    fn partial_start_and_consumer_drops_alone_are_explained() {
        let s = SessionStatsSnapshot {
            frames_dropped_partial_start: 1,
            frames_dropped_consumer: 5,
            ..Default::default()
        };
        assert!(!has_unexplained_drops(&s));
    }

    #[test]
    fn a_teardown_flushed_frame_alone_is_explained() {
        let s = SessionStatsSnapshot {
            frames_damaged_at_teardown: 1,
            ..Default::default()
        };
        assert!(!has_unexplained_drops(&s));
    }

    #[test]
    fn packet_loss_is_unexplained() {
        let s = SessionStatsSnapshot {
            packets_lost: 1,
            ..Default::default()
        };
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn a_damaged_frame_is_unexplained() {
        let s = SessionStatsSnapshot {
            frames_damaged: 1,
            ..Default::default()
        };
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn rx_level_drops_are_unexplained() {
        let mut s = SessionStatsSnapshot::default();
        s.rx.drops_queue_full = 1;
        assert!(has_unexplained_drops(&s));
    }

    #[test]
    fn json_line_is_well_formed_and_carries_ratified_field_names() {
        let s = SessionStatsSnapshot::default();
        let line = render_json(
            Duration::from_millis(1500),
            "SDI 1",
            &s,
            &DrainSnapshot::default(),
        );
        assert!(line.starts_with('{'));
        assert!(line.ends_with("}\n"));
        assert!(line.contains("\"elapsed_ms\":1500"));
        assert!(line.contains("\"name\":\"SDI 1\""));
        assert!(line.contains("\"frames_completed\":0"));
        assert!(line.contains("\"frames_damaged_at_teardown\":0"));
        assert!(line.contains("\"last_loss\":null"));
        assert!(line.contains("\"rx\":{"));
        // The clock figures: absent means null, never a confident zero.
        assert!(line.contains("\"rate\":{\"state\":\"settling\""));
        assert!(line.contains("\"drift_ppb\":null"));
        assert!(line.contains("\"latency\":{\"samples\":0"));
        assert!(line.contains("\"p99_ns\":null"));
    }

    /// A measured session prints its clock figures rather than dashes,
    /// and the text line names all three (ADR 0010 decision 1).
    #[test]
    fn a_measured_rate_and_latency_reach_both_renderings() {
        let s = SessionStatsSnapshot {
            rate: lunalux_stream::RateEstimate {
                state: lunalux_stream::RateState::Locked,
                source_period_ns: Some(16_683_333),
                media_ppb: Some(-999_001),
                drift_ppb: Some(50_400),
                baseline_frames: 1234,
                resets: 2,
            },
            latency: lunalux_stream::LatencySnapshot {
                samples: 600,
                p50_ns: Some(16_700_000),
                p99_ns: Some(19_100_000),
                max_ns: Some(23_400_000),
                mean_ns: Some(16_800_000),
            },
            ..Default::default()
        };

        // A session thread that stalled twice, for the queue-pressure half
        // of the line: these are the figures M2-10 added, and a run that
        // reported them as zero when they were not would be worse than one
        // that never reported them.
        let d = DrainSnapshot {
            iterations: 100_000,
            busy_ns: 330_000_000,
            stalls: 2,
            stall_max_ns: 10_110_000,
            stall_total_ns: 15_000_000,
            queue_depth_max: 3792,
            frame_handoffs: 300,
            frame_handoff_max_ns: 117_200,
            frame_handoff_total_ns: 960_000,
        };
        let text = render_text(Duration::from_secs(5), "SDI 1", &s, &d);
        assert!(text.contains("rate 59.9401 fps"), "{text}");
        assert!(text.contains("drift +50.4 ppm"), "{text}");
        assert!(text.contains("media -999.0 ppm"), "{text}");
        assert!(text.contains("locked, 2 resets"), "{text}");
        assert!(text.contains("latency p50 16.7ms p99 19.1ms"), "{text}");
        assert!(text.contains("session 2 stalls (worst 10.1ms)"), "{text}");
        assert!(text.contains("rx queue peak 3792"), "{text}");

        let json = render_json(Duration::from_secs(5), "SDI 1", &s, &d);
        assert!(json.contains("\"drift_ppb\":50400"), "{json}");
        assert!(json.contains("\"media_ppb\":-999001"), "{json}");
        assert!(json.contains("\"baseline_frames\":1234"), "{json}");
        assert!(json.contains("\"p99_ns\":19100000"), "{json}");
        assert!(json.contains("\"drain\":{\"iterations\":100000"), "{json}");
        assert!(json.contains("\"stall_max_ns\":10110000"), "{json}");
        assert!(json.contains("\"queue_depth_max\":3792"), "{json}");
        assert!(json.ends_with("}\n"), "{json}");
    }

    #[test]
    fn a_name_with_special_characters_does_not_break_the_json_line() {
        let s = SessionStatsSnapshot::default();
        let line = render_json(
            Duration::ZERO,
            "weird \"name\"\nhere",
            &s,
            &DrainSnapshot::default(),
        );
        assert!(line.contains("\"name\":\"weird \\\"name\\\"\\nhere\""));
    }
}
