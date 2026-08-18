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

use lunalux_net::InterfaceSelector;
use lunalux_stream::{
    Engine, ReceiverConfig, SessionStatsSnapshot, VideoFrame, DEFAULT_FRAME_POOL_FRAMES,
    DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS,
    DEFAULT_PACKET_QUEUE_CAPACITY,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::json;
use crate::png_writer;

/// Poll the frame queue at least this often, so the bounded newest-wins
/// queue (3 frames by default) does not silently evict frames faster than
/// `--png-every`/`--png-on-damage` can see them at typical frame rates.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub struct LiveOptions {
    pub sdp: Option<PathBuf>,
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
pub fn run(opts: LiveOptions) -> Result<bool, String> {
    let config = resolve_config(&opts)?;

    if (opts.png_every.is_some() || opts.png_on_damage) && opts.png_dir.is_none() {
        return Err("--png-every/--png-on-damage need --png-dir".to_string());
    }
    if let Some(dir) = &opts.png_dir {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let receiver = engine.add_receiver(config).map_err(|e| e.to_string())?;
    eprintln!(
        "probe live: joined \"{}\" (session {})",
        receiver.name(),
        receiver.id()
    );

    let start = Instant::now();
    let stats_interval = Duration::from_secs_f64(opts.interval_secs.max(0.01));
    let poll_interval = stats_interval
        .min(MIN_POLL_INTERVAL)
        .max(Duration::from_millis(1));
    let deadline = opts
        .duration_secs
        .map(|secs| start + Duration::from_secs_f64(secs.max(0.0)));
    let mut last_print = start;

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
    let final_stats = engine
        .stop_session(receiver.id())
        .unwrap_or_else(|| receiver.stats());
    print_stats(opts.json, elapsed, receiver.name(), &final_stats);

    Ok(!has_unexplained_drops(&final_stats))
}

fn resolve_config(opts: &LiveOptions) -> Result<ReceiverConfig, String> {
    let interface = match &opts.iface {
        Some(name) => InterfaceSelector::Name(name.clone()),
        None => InterfaceSelector::Default,
    };

    let mut config = match &opts.sdp {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            let outcome = lunalux_sdp::parse(&text)
                .map_err(|e| format!("parsing {}: {e}", path.display()))?;
            ReceiverConfig::from_stream_description(&outcome.description)
                .map_err(|e| e.to_string())?
        }
        None => {
            let addr = opts.addr.ok_or_else(|| {
                "probe live: give an SDP file, or --addr/--port/--width/--height for manual mode"
                    .to_string()
            })?;
            let port = opts
                .port
                .ok_or_else(|| "probe live: --addr needs --port".to_string())?;
            let width = opts
                .width
                .ok_or_else(|| "probe live: manual mode needs --width".to_string())?;
            let height = opts
                .height
                .ok_or_else(|| "probe live: manual mode needs --height".to_string())?;
            manual_config(addr, port, width, height)
        }
    };

    if opts.iface.is_some() {
        config = config.with_interface(interface);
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
    eprintln!("probe live: wrote {}", path.display());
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
///   a live join always costs the one frame that was already in flight
///   when the session started; that is not evidence of a broken stream.
/// - `frames_damaged_at_teardown` — frame-model.md's ratified policy 7: the
///   one frame in flight when the session stops is flushed damaged rather
///   than dropped silently; that is `probe live` (or any receiver) ending,
///   not the stream misbehaving.
fn has_unexplained_drops(s: &SessionStatsSnapshot) -> bool {
    s.rx.drops() > 0
        || s.packets_lost > 0
        || s.frames_damaged > 0
        || s.frames_dropped_no_buffer > 0
        || s.sequence_resyncs > 0
        || s.parse_errors_rtp > 0
        || s.parse_errors_srd > 0
        || s.placement_errors > 0
}

fn print_stats(json: bool, elapsed: Duration, name: &str, snap: &SessionStatsSnapshot) {
    if json {
        println!("{}", render_json(elapsed, name, snap));
    } else {
        print!("{}", render_text(elapsed, name, snap));
    }
}

/// One compact, human-readable line per stats tick.
fn render_text(elapsed: Duration, name: &str, s: &SessionStatsSnapshot) -> String {
    format!(
        "[{:>8.2}s] {name}: frames {} ok / {} damaged / {} at_teardown / {} dropped (consumer {}, \
         no_buffer {}, partial_start {}) | packets {} placed / {} lost ({} events) | rx {} pkts, \
         {} drops, {} fallbacks | resyncs {}\n",
        elapsed.as_secs_f64(),
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
        s.frames_dropped(),
        s.frames_dropped_consumer,
        s.frames_dropped_no_buffer,
        s.frames_dropped_partial_start,
        s.packets_placed,
        s.packets_lost,
        s.loss_events,
        s.rx.packets,
        s.rx.drops(),
        s.rx.rx_time_fallbacks,
        s.sequence_resyncs,
    )
}

/// One JSON object per stats tick, newline-terminated (JSON Lines) so a
/// consumer can tail and parse `probe live --json` line by line. Field
/// names mirror [`SessionStatsSnapshot`] exactly — the ratified counter
/// names frame-model.md fixes.
fn render_json(elapsed: Duration, name: &str, s: &SessionStatsSnapshot) -> String {
    let last_loss = match s.last_loss {
        Some(l) => format!(
            "{{\"at_ext_seq\":{},\"missing\":{}}}",
            l.at_ext_seq, l.missing
        ),
        None => "null".to_string(),
    };
    format!(
        "{{\"elapsed_ms\":{},\"name\":{},\"packets_placed\":{},\"packets_ignored_flow\":{},\
         \"packets_wrong_payload_type\":{},\"packets_duplicate\":{},\"packets_too_late\":{},\
         \"packets_dropped_no_frame\":{},\"packets_reordered\":{},\"packets_lost\":{},\
         \"loss_events\":{},\"last_loss\":{last_loss},\"parse_errors_rtp\":{},\
         \"parse_errors_srd\":{},\"placement_errors\":{},\"frames_completed\":{},\
         \"frames_damaged\":{},\"frames_damaged_at_teardown\":{},\
         \"frames_dropped_consumer\":{},\"frames_dropped_no_buffer\":{},\
         \"frames_dropped_partial_start\":{},\"sequence_resyncs\":{},\
         \"rx\":{{\"packets\":{},\"bytes\":{},\"drops_pool_exhausted\":{},\
         \"drops_queue_full\":{},\"recv_errors\":{},\"truncated\":{},\"rx_time_fallbacks\":{}}}}}\n",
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
        s.loss_events,
        s.parse_errors_rtp,
        s.parse_errors_srd,
        s.placement_errors,
        s.frames_completed,
        s.frames_damaged,
        s.frames_damaged_at_teardown,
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
        let line = render_json(Duration::from_millis(1500), "SDI 1", &s);
        assert!(line.starts_with('{'));
        assert!(line.ends_with("}\n"));
        assert!(line.contains("\"elapsed_ms\":1500"));
        assert!(line.contains("\"name\":\"SDI 1\""));
        assert!(line.contains("\"frames_completed\":0"));
        assert!(line.contains("\"frames_damaged_at_teardown\":0"));
        assert!(line.contains("\"last_loss\":null"));
        assert!(line.contains("\"rx\":{"));
    }

    #[test]
    fn a_name_with_special_characters_does_not_break_the_json_line() {
        let s = SessionStatsSnapshot::default();
        let line = render_json(Duration::ZERO, "weird \"name\"\nhere", &s);
        assert!(line.contains("\"name\":\"weird \\\"name\\\"\\nhere\""));
    }
}
