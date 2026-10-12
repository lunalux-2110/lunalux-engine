//! What one line of a run log can be.
//!
//! Two shapes, for two costs:
//!
//! - **Ticks** — [`Record::ReceiverTick`], [`Record::SenderTick`],
//!   [`Record::ViewerTick`] — are plain `Copy` data. They are the counters
//!   a tool already samples once a second, handed over as the snapshot
//!   struct rather than as the line the tool rendered from it, so a reader
//!   on another machine gets fields it can compute with instead of prose
//!   it has to parse. Putting one on the queue copies bytes and allocates
//!   nothing, which is what lets a tick be logged from a thread the
//!   hot-path rules cover.
//! - **Events** — [`Record::Event`] — are the transitions between them:
//!   a session joining, a signal lost, an interface coming back, a patch
//!   refused, a line that would otherwise have gone only to stderr. These
//!   carry free text, because the wording *is* the content (V-03's
//!   link-watch note is the card's own sentence, not a code), and they own
//!   `String`s. That is control-plane cost, paid at human cadence, behind
//!   the same gate.
//!
//! Every tick also carries a **`delta`** object: what each of the
//! counters worth watching did *since this stream's previous tick in this
//! file*, and how long that was (`since_ms`). S-01's reason for it is that
//! a session reading a run afterwards is looking for the interesting
//! second, and finding it in a file of totals means diffing every pair of
//! lines by hand first. The deltas are computed by the writer, from the
//! lines it has already written, so no producer pays for them and no call
//! site has to remember to.
//!
//! A delta is a finding aid, not a second set of counters: it carries the
//! ones that answer "did anything go wrong in this second", some of them
//! summed (`rx_drops`, `tx_drops`, `frames_dropped`), and the totals it
//! was derived from are on the same line. The first tick a stream writes
//! into a file has a delta equal to its totals, with `since_ms` equal to
//! its `elapsed_ms` — the stream did all of that since the run began.
//!
//! Field names inside a tick mirror the snapshot structs exactly —
//! `SessionStatsSnapshot`, `SenderStatsSnapshot`, `RxStatsSnapshot`,
//! `TxStatsSnapshot`. Those names are API (see each struct's docs), and a
//! log file that renamed them would be a second, drifting vocabulary for
//! the same counters.

use std::borrow::Cow;

use lunalux_net::{RxStatsSnapshot, TxPacerSnapshot, TxStatsSnapshot};
use lunalux_stream::{DrainSnapshot, SenderStatsSnapshot, SessionStatsSnapshot};

use crate::json::Line;
use crate::name::Name;

/// One line of the file.
///
/// Not boxed, for the reason [`crate::writer`]'s queue message is not: a
/// box would be an allocation on the producer's thread every tick, the
/// one cost L-01 says logging may not add (`no_alloc_logging` holds it).
/// A receiver tick is the large variant, and grew past clippy's line with
/// N-31's two-senders fields.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Record {
    /// A receiver session's counters at one tick.
    ReceiverTick {
        /// What the session is called — the SDP session name, usually.
        name: Name,
        /// Milliseconds since this session started, so a reader can line
        /// ticks up without trusting two machines' wall clocks.
        elapsed_ms: u64,
        stats: SessionStatsSnapshot,
        drain: DrainSnapshot,
    },
    /// A sender session's counters at one tick.
    SenderTick {
        name: Name,
        elapsed_ms: u64,
        stats: SenderStatsSnapshot,
        pacer: TxPacerSnapshot,
    },
    /// What the viewer's overlay is showing at one tick.
    ViewerTick {
        name: Name,
        elapsed_ms: u64,
        view: ViewerCounters,
    },
    /// A state transition, or anything that also reaches stderr.
    Event(Event),
}

/// The viewer overlay's counters, as plain data.
///
/// The viewer keeps these in `ViewStats`, which is a tool-local type full
/// of `Instant`s and a rolling window — none of which means anything on
/// another machine. This is the part that does: what the overlay would
/// have shown, in numbers, at this tick.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ViewerCounters {
    /// Frames actually put on the screen.
    pub frames_shown: u64,
    /// Frames the session assembled that the viewer never displayed,
    /// counted from jumps in the frame index.
    pub index_gaps: u64,
    /// The largest single jump — one hiccup versus chronically behind.
    pub largest_gap: u64,
    /// Frames displayed with holes in them.
    pub damaged_frames: u64,
    /// What the picture is, if one has arrived.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Frames per second reaching the screen.
    pub display_fps: Option<f64>,
    /// The stream's own rate as the viewer measures it.
    pub stream_fps: Option<f64>,
    /// `never_seen`, `live` or `lost` — V-01's three states, as the card
    /// itself names them.
    pub signal: &'static str,
    /// How long since a frame last reached the screen, if one ever has.
    pub since_last_frame_ms: Option<u64>,
}

/// A transition worth a line of its own.
#[derive(Debug, Clone)]
pub struct Event {
    /// A stable machine-readable tag: `session_join`, `signal_lost`,
    /// `link_watch`, `join_retaken`, `nmos_node`, `patch`, `stderr`. Grep keys, so they
    /// are `&'static str` and chosen once.
    pub kind: &'static str,
    /// What the event is about, when that is a nameable thing.
    pub subject: Name,
    /// The sentence a person would have been shown. Empty when the fields
    /// say everything.
    pub message: String,
    /// Anything else worth recording as data rather than prose.
    ///
    /// A key is borrowed when it is a name chosen in code, which is every
    /// Rust call site, and owned when it came from somewhere else — a C
    /// host naming its own stages through `lunalux-ffi` (TOOL-08). Either
    /// way it is only ever built behind an open gate.
    pub fields: Vec<(Cow<'static, str>, Value)>,
}

/// A field value on an [`Event`].
#[derive(Debug, Clone)]
pub enum Value {
    Str(String),
    U64(u64),
    I64(i64),
    F64(f64),
    Bool(bool),
    Null,
}

impl From<String> for Value {
    fn from(v: String) -> Value {
        Value::Str(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Value {
        Value::Str(v.to_string())
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Value {
        Value::U64(v)
    }
}

impl From<usize> for Value {
    fn from(v: usize) -> Value {
        Value::U64(v as u64)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Value {
        Value::I64(v)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Value {
        Value::F64(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Value {
        Value::Bool(v)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Value {
        match v {
            Some(v) => v.into(),
            None => Value::Null,
        }
    }
}

/// The previous tick of every stream in the file being written, so the
/// next one can say what changed.
///
/// Lives on the writer's side of the queue: it is per-*file* state (a new
/// file starts a new accounting) and it costs a producer nothing. Streams
/// are looked up by name with a linear scan, which is the right shape for
/// the handful a run has — the biggest geometry this project has measured
/// is three.
#[derive(Default)]
pub(crate) struct Deltas {
    receiver: Vec<(Name, u64, SessionStatsSnapshot)>,
    sender: Vec<(Name, u64, (SenderStatsSnapshot, TxPacerSnapshot))>,
    viewer: Vec<(Name, u64, ViewerCounters)>,
}

impl Deltas {
    /// The previous value for `name`, and the record of this one. `None`
    /// is a stream's first tick in this file.
    fn swap<T: Copy + Default>(
        table: &mut Vec<(Name, u64, T)>,
        name: &Name,
        elapsed_ms: u64,
        current: T,
    ) -> (u64, T) {
        for entry in table.iter_mut() {
            if entry.0.as_str() == name.as_str() {
                let previous = (entry.1, entry.2);
                *entry = (*name, elapsed_ms, current);
                return previous;
            }
        }
        table.push((*name, elapsed_ms, current));
        // A stream's first tick is measured from the run's start: it did
        // everything it has done so far in `elapsed_ms`, and saying so is
        // more use to a reader than a hole in the first line.
        (0, T::default())
    }
}

/// Milliseconds between two ticks, never zero-length and never negative:
/// `elapsed_ms` is the session's own clock, and a file can only carry a
/// stream's ticks in order.
fn since(elapsed_ms: u64, previous_ms: u64) -> u64 {
    elapsed_ms.saturating_sub(previous_ms)
}

impl Record {
    /// Writes this record into `line` as one JSON object.
    ///
    /// `at` is the wall-clock stamp and `uptime_ms` the milliseconds since
    /// the log was opened; both go on every line so a reader can order
    /// records by either the machine's clock or the run's own.
    pub(crate) fn write(&self, line: &mut Line, at: &str, uptime_ms: u64, deltas: &mut Deltas) {
        match self {
            Record::ReceiverTick {
                name,
                elapsed_ms,
                stats,
                drain,
            } => {
                line.object("receiver_tick");
                stamp(line, at, uptime_ms);
                line.str("name", name.as_str())
                    .u64("elapsed_ms", *elapsed_ms);
                write_session_stats(line, stats);
                write_drain(line, drain);
                let (previous_ms, previous) =
                    Deltas::swap(&mut deltas.receiver, name, *elapsed_ms, *stats);
                write_session_delta(line, stats, &previous, since(*elapsed_ms, previous_ms));
            }
            Record::SenderTick {
                name,
                elapsed_ms,
                stats,
                pacer,
            } => {
                line.object("sender_tick");
                stamp(line, at, uptime_ms);
                line.str("name", name.as_str())
                    .u64("elapsed_ms", *elapsed_ms);
                write_sender_stats(line, stats);
                write_pacer(line, pacer);
                let (previous_ms, (previous, previous_pacer)) =
                    Deltas::swap(&mut deltas.sender, name, *elapsed_ms, (*stats, *pacer));
                write_sender_delta(
                    line,
                    (stats, pacer),
                    (&previous, &previous_pacer),
                    since(*elapsed_ms, previous_ms),
                );
            }
            Record::ViewerTick {
                name,
                elapsed_ms,
                view,
            } => {
                line.object("viewer_tick");
                stamp(line, at, uptime_ms);
                line.str("name", name.as_str())
                    .u64("elapsed_ms", *elapsed_ms)
                    .u64("frames_shown", view.frames_shown)
                    .u64("index_gaps", view.index_gaps)
                    .u64("largest_gap", view.largest_gap)
                    .u64("damaged_frames", view.damaged_frames)
                    .opt_u64("width", view.width.map(u64::from))
                    .opt_u64("height", view.height.map(u64::from))
                    .str("signal", view.signal)
                    .opt_u64("since_last_frame_ms", view.since_last_frame_ms);
                match view.display_fps {
                    Some(fps) => line.f64("display_fps", fps),
                    None => line.null("display_fps"),
                };
                match view.stream_fps {
                    Some(fps) => line.f64("stream_fps", fps),
                    None => line.null("stream_fps"),
                };
                let (previous_ms, previous) =
                    Deltas::swap(&mut deltas.viewer, name, *elapsed_ms, *view);
                line.begin_object("delta")
                    .u64("since_ms", since(*elapsed_ms, previous_ms))
                    .u64(
                        "frames_shown",
                        view.frames_shown.saturating_sub(previous.frames_shown),
                    )
                    .u64(
                        "index_gaps",
                        view.index_gaps.saturating_sub(previous.index_gaps),
                    )
                    .u64(
                        "damaged_frames",
                        view.damaged_frames.saturating_sub(previous.damaged_frames),
                    )
                    .end_object();
            }
            Record::Event(event) => {
                line.object("event");
                stamp(line, at, uptime_ms);
                line.str("event", event.kind);
                if !event.subject.is_empty() {
                    line.str("subject", event.subject.as_str());
                }
                if !event.message.is_empty() {
                    line.str("message", &event.message);
                }
                for (key, value) in &event.fields {
                    match value {
                        Value::Str(v) => line.str(key, v),
                        Value::U64(v) => line.u64(key, *v),
                        Value::I64(v) => line.i64(key, *v),
                        Value::F64(v) => line.f64(key, *v),
                        Value::Bool(v) => line.bool(key, *v),
                        Value::Null => line.null(key),
                    };
                }
            }
        }
    }
}

fn stamp(line: &mut Line, at: &str, uptime_ms: u64) {
    line.str("at", at).u64("uptime_ms", uptime_ms);
}

/// Mirrors `SessionStatsSnapshot` field for field. Deliberately flat and
/// exhaustive: a counter this leaves out is a counter the machine reading
/// the file cannot see, and "which one did we drop?" is the question the
/// whole exercise exists to stop being asked after the fact.
fn write_session_stats(line: &mut Line, s: &SessionStatsSnapshot) {
    line.u64("packets_placed", s.packets_placed)
        .u64("packets_ignored_flow", s.packets_ignored_flow)
        .u64("packets_wrong_payload_type", s.packets_wrong_payload_type)
        .u64("packets_duplicate", s.packets_duplicate)
        .u64("packets_too_late", s.packets_too_late)
        .u64("packets_dropped_no_frame", s.packets_dropped_no_frame)
        .u64("packets_reordered", s.packets_reordered)
        .u64("packets_lost", s.packets_lost)
        .u64("packets_lost_at_join", s.packets_lost_at_join)
        .u64("loss_events", s.loss_events)
        .u64("parse_errors_rtp", s.parse_errors_rtp)
        .u64("parse_errors_srd", s.parse_errors_srd)
        .u64("placement_errors", s.placement_errors)
        .u64("frames_completed", s.frames_completed)
        .u64("frames_damaged", s.frames_damaged)
        .u64("frames_damaged_at_teardown", s.frames_damaged_at_teardown)
        .u64("frames_damaged_at_join", s.frames_damaged_at_join)
        .u64("frames_dropped_consumer", s.frames_dropped_consumer)
        .u64("frames_dropped_no_buffer", s.frames_dropped_no_buffer)
        .u64(
            "frames_dropped_partial_start",
            s.frames_dropped_partial_start,
        )
        .u64(
            "frames_dropped_raster_mismatch",
            s.frames_dropped_raster_mismatch,
        )
        .u64("frames_skipped_rate", s.frames_skipped_rate)
        .u64("packets_skipped_rate", s.packets_skipped_rate)
        .u64("frame_stride", u64::from(s.frame_stride.max(1)))
        .u64("sequence_resyncs", s.sequence_resyncs);
    match s.raster_mismatch {
        Some((width, height)) => {
            line.begin_object("raster_mismatch")
                .u64("width", u64::from(width))
                .u64("height", u64::from(height))
                .end_object();
        }
        None => {
            line.null("raster_mismatch");
        }
    }
    // N-31: two senders heard on the stream's group, by address.
    match s.two_senders {
        Some((first, other)) => {
            line.begin_object("two_senders")
                .str("first", &first.to_string())
                .str("other", &other.to_string())
                .end_object();
        }
        None => {
            line.null("two_senders");
        }
    }
    match s.last_loss {
        Some(loss) => {
            line.begin_object("last_loss")
                .u64("at_ext_seq", u64::from(loss.at_ext_seq))
                .u64("missing", u64::from(loss.missing))
                .end_object();
        }
        None => {
            line.null("last_loss");
        }
    }
    write_rx_stats(line, &s.rx);
    // `RateState`'s own `Display` is the vocabulary Probe already prints
    // ("settling", "locked"); going through it keeps the file and the
    // screen using one set of words for one state.
    let rate_state = s.rate.state.to_string();
    line.begin_object("rate")
        .str("state", &rate_state)
        .opt_u64("source_period_ns", s.rate.source_period_ns)
        .opt_i64("media_ppb", s.rate.media_ppb)
        .opt_i64("drift_ppb", s.rate.drift_ppb)
        .u64("baseline_frames", s.rate.baseline_frames)
        .u64("resets", s.rate.resets)
        .end_object();
    line.begin_object("latency")
        .u64("samples", s.latency.samples)
        .opt_u64("p50_ns", s.latency.p50_ns)
        .opt_u64("p99_ns", s.latency.p99_ns)
        .opt_u64("max_ns", s.latency.max_ns)
        .opt_u64("mean_ns", s.latency.mean_ns)
        .end_object();
}

/// What changed since this stream's previous tick.
///
/// The counters here are the ones that make a second worth looking at, not
/// every counter there is — the totals above are exhaustive and a reader
/// who wants a field that is not here can still diff two lines for it. Two
/// of them are sums (`rx_drops`, `parse_errors`) because "did the packet
/// source lose anything" is one question, and which of its five ways it
/// was is a question for the totals.
fn write_session_delta(
    line: &mut Line,
    s: &SessionStatsSnapshot,
    p: &SessionStatsSnapshot,
    since_ms: u64,
) {
    line.begin_object("delta")
        .u64("since_ms", since_ms)
        .u64(
            "packets_placed",
            s.packets_placed.saturating_sub(p.packets_placed),
        )
        .u64(
            "packets_lost",
            s.packets_lost.saturating_sub(p.packets_lost),
        )
        .u64(
            "packets_too_late",
            s.packets_too_late.saturating_sub(p.packets_too_late),
        )
        .u64(
            "packets_duplicate",
            s.packets_duplicate.saturating_sub(p.packets_duplicate),
        )
        .u64(
            "packets_reordered",
            s.packets_reordered.saturating_sub(p.packets_reordered),
        )
        .u64("loss_events", s.loss_events.saturating_sub(p.loss_events))
        .u64(
            "frames_completed",
            s.frames_completed.saturating_sub(p.frames_completed),
        )
        .u64(
            "frames_damaged",
            s.frames_damaged.saturating_sub(p.frames_damaged),
        )
        .u64(
            "frames_dropped_consumer",
            s.frames_dropped_consumer
                .saturating_sub(p.frames_dropped_consumer),
        )
        .u64(
            "frames_dropped_no_buffer",
            s.frames_dropped_no_buffer
                .saturating_sub(p.frames_dropped_no_buffer),
        )
        .u64(
            "sequence_resyncs",
            s.sequence_resyncs.saturating_sub(p.sequence_resyncs),
        )
        .u64(
            "parse_errors",
            parse_errors(s).saturating_sub(parse_errors(p)),
        )
        .u64("rx_packets", s.rx.packets.saturating_sub(p.rx.packets))
        .u64("rx_bytes", s.rx.bytes.saturating_sub(p.rx.bytes))
        .u64("rx_drops", rx_drops(&s.rx).saturating_sub(rx_drops(&p.rx)))
        .end_object();
}

/// Everything the packet source lost or could not use, as one number.
fn rx_drops(rx: &RxStatsSnapshot) -> u64 {
    rx.drops_pool_exhausted
        + rx.drops_queue_full
        + rx.drops_bad_checksum
        + rx.drops_bpf_kernel
        + rx.recv_errors
        + rx.truncated
}

/// Everything that arrived but did not parse or did not fit.
fn parse_errors(s: &SessionStatsSnapshot) -> u64 {
    s.parse_errors_rtp + s.parse_errors_srd + s.placement_errors
}

/// Every way a frame can fail to be sent, as one number.
fn sender_frame_drops(s: &SenderStatsSnapshot) -> u64 {
    s.frames_dropped_queue_full + s.frames_dropped_no_session + s.frames_dropped_at_teardown
}

/// Every way a packet can fail to leave, as one number.
fn sender_packet_drops(s: &SenderStatsSnapshot) -> u64 {
    s.packets_dropped_queue_full
        + s.packets_dropped_no_buffer
        + s.packetize_errors
        + s.tx.drops_send_blocked
        + s.tx.drops_send_error
        + s.tx.drops_unknown_flow
        + s.tx.drops_shutdown
        + s.tx.queue_full
        + s.tx.pool_exhausted
}

/// What changed since this sender's previous tick. Same rule as
/// [`write_session_delta`]: the counters that make a second interesting.
fn write_sender_delta(
    line: &mut Line,
    (s, pacer): (&SenderStatsSnapshot, &TxPacerSnapshot),
    (p, previous_pacer): (&SenderStatsSnapshot, &TxPacerSnapshot),
    since_ms: u64,
) {
    line.begin_object("delta")
        .u64("since_ms", since_ms)
        .u64("frames_sent", s.frames_sent.saturating_sub(p.frames_sent))
        .u64(
            "frames_dropped",
            sender_frame_drops(s).saturating_sub(sender_frame_drops(p)),
        )
        .u64(
            "slots_skipped",
            s.slots_skipped.saturating_sub(p.slots_skipped),
        )
        .u64(
            "packets_queued",
            s.packets_queued.saturating_sub(p.packets_queued),
        )
        .u64("tx_packets", s.tx.packets.saturating_sub(p.tx.packets))
        .u64("tx_bytes", s.tx.bytes.saturating_sub(p.tx.bytes))
        .u64(
            "tx_packets_late",
            s.tx.packets_late.saturating_sub(p.tx.packets_late),
        )
        .u64(
            "tx_drops",
            sender_packet_drops(s).saturating_sub(sender_packet_drops(p)),
        )
        .u64(
            "pacer_bursts",
            pacer.bursts.saturating_sub(previous_pacer.bursts),
        )
        .u64(
            "pacer_missed_boundaries",
            pacer
                .missed_boundaries
                .saturating_sub(previous_pacer.missed_boundaries),
        )
        .end_object();
}

fn write_rx_stats(line: &mut Line, rx: &RxStatsSnapshot) {
    line.begin_object("rx")
        .u64("packets", rx.packets)
        .u64("bytes", rx.bytes)
        .u64("drops_pool_exhausted", rx.drops_pool_exhausted)
        .u64("drops_queue_full", rx.drops_queue_full)
        .u64("recv_errors", rx.recv_errors)
        .u64("truncated", rx.truncated)
        .u64("rx_time_fallbacks", rx.rx_time_fallbacks)
        .u64("packets_ignored_flow", rx.packets_ignored_flow)
        .u64("drops_bad_checksum", rx.drops_bad_checksum)
        .u64("drops_bpf_kernel", rx.drops_bpf_kernel)
        .u64("rejoins", rx.rejoins)
        .end_object();
}

fn write_drain(line: &mut Line, d: &DrainSnapshot) {
    line.begin_object("drain")
        .u64("iterations", d.iterations)
        .u64("busy_ns", d.busy_ns)
        .u64("stalls", d.stalls)
        .u64("stall_max_ns", d.stall_max_ns)
        .u64("stall_total_ns", d.stall_total_ns)
        .u64("queue_depth_max", d.queue_depth_max as u64)
        .u64("frame_handoffs", d.frame_handoffs)
        .u64("frame_handoff_max_ns", d.frame_handoff_max_ns)
        .u64("frame_handoff_total_ns", d.frame_handoff_total_ns)
        .end_object();
}

fn write_sender_stats(line: &mut Line, s: &SenderStatsSnapshot) {
    line.u64("frames_submitted", s.frames_submitted)
        .u64("frames_sent", s.frames_sent)
        .u64("frames_dropped_queue_full", s.frames_dropped_queue_full)
        .u64("frames_dropped_no_session", s.frames_dropped_no_session)
        .u64("frames_dropped_at_teardown", s.frames_dropped_at_teardown)
        .u64("frames_sent_at_teardown", s.frames_sent_at_teardown)
        .u64("slots_skipped", s.slots_skipped)
        .u64("packets_queued", s.packets_queued)
        .u64("payload_bytes", s.payload_bytes)
        .u64("packets_dropped_queue_full", s.packets_dropped_queue_full)
        .u64("packets_dropped_no_buffer", s.packets_dropped_no_buffer)
        .u64("packetize_errors", s.packetize_errors)
        .u64("rtcp_reports", s.rtcp_reports)
        .u64("rtcp_dropped", s.rtcp_dropped);
    write_tx_stats(line, &s.tx);
}

fn write_tx_stats(line: &mut Line, tx: &TxStatsSnapshot) {
    line.begin_object("tx")
        .u64("packets", tx.packets)
        .u64("bytes", tx.bytes)
        .u64("packets_late", tx.packets_late)
        .u64("late_ns_total", tx.late_ns_total)
        .u64("late_ns_max", tx.late_ns_max)
        .u64("drops_send_blocked", tx.drops_send_blocked)
        .u64("drops_send_error", tx.drops_send_error)
        // The number and the sentence together (C-08): a script reads the
        // errno, a human reading the file over someone's shoulder reads
        // the note, and neither has to hold `errno.h`. `null` when there
        // has been no send error, so a clean run says so rather than
        // carrying a 0 a reader has to know to ignore.
        .opt_i64(
            "last_send_errno",
            (tx.last_send_errno != 0).then_some(i64::from(tx.last_send_errno)),
        )
        .opt_str("last_send_error", tx.send_error_note().as_deref())
        .u64("drops_unknown_flow", tx.drops_unknown_flow)
        .u64("drops_shutdown", tx.drops_shutdown)
        .u64("queue_full", tx.queue_full)
        .u64("pool_exhausted", tx.pool_exhausted)
        .end_object();
}

fn write_pacer(line: &mut Line, p: &TxPacerSnapshot) {
    line.begin_object("pacer")
        .u64("burst_period_ns", p.burst_period_ns)
        .u64("spin_margin_ns", p.spin_margin_ns)
        .u64("bursts", p.bursts)
        .u64("bursts_with_packets", p.bursts_with_packets)
        .u64("burst_packets_max", p.burst_packets_max)
        .u64("missed_boundaries", p.missed_boundaries)
        .u64("boundary_error_ns_total", p.boundary_error_ns_total)
        .u64("boundary_error_ns_max", p.boundary_error_ns_max)
        .u64("send_calls", p.send_calls)
        .u64("emit_ns_total", p.emit_ns_total)
        .u64("emit_ns_max", p.emit_ns_max)
        .u64("sleeps_skipped", p.sleeps_skipped)
        .u64("reservation_checks", p.reservation_checks)
        .u64("reservation_lost", p.reservation_lost)
        .u64("spin_iterations", p.spin_iterations)
        .u64("spin_ns", p.spin_ns)
        .end_object();
}
