//! What a receiver says it is actually getting (N-13).
//!
//! Before this, nothing told a controller what a receiver received. IS-05
//! `master_enable` on a receiver says it was *told* to listen; N-11 judged
//! "no signal" from the far end, off the sender's own `master_enable`; and
//! TOOL-06 estimated a receiver row's rate from its SDP. A receiver patched
//! to a live sender that gets nothing — a network fault, a switch that
//! dropped the group — read "receiving" on all three.
//!
//! So a receiver now reports, once a second, what arrived: bytes and frames
//! per second, packets lost, frames damaged, and how long ago its last
//! frame was. Every receiver kind reports the same way — a viewer window,
//! a wall tile, an OBS source — because every one of them has the same
//! session counters, and this module is the one place those counters are
//! turned into the report.
//!
//! # Counters in, a report out
//!
//! A receiver hands a [`Meter`] its session's running totals
//! ([`Counters`]) as often as it likes — a frame tick, a half-second ask —
//! and the meter keeps the two facts the totals alone cannot give: *when*
//! the frame count last moved, and the rate over the last second. The
//! report is read off the meter whenever it is due
//! ([`Meter::report`]), so how often a receiver samples and how often it
//! reports are independent: sampling faster only makes the last-frame age
//! sharper.
//!
//! # A report ages in transit
//!
//! A report is true *as of when it was made*. The node service keeps each
//! one with the moment it arrived and hands it on [`aged`](ReceiverReport::aged)
//! by the time since, so a receiver that stopped reporting altogether — a
//! window that hung, an app that was killed — reads as having had no frame
//! for longer and longer, not as frozen at its last good second.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Patched and no frame for this long is **no signal** — N-11's rule, now
/// judged by the receiver itself.
///
/// Two seconds stays (MV-23): reports go out once a second
/// ([`REPORT_EVERY`]), so Connections cannot say "no signal" faster than
/// that, and a report must not flap on one late second. **The screen does
/// not wait for this.** A wall tile or viewer window goes black with NO
/// SIGNAL a tenth of a second after its last frame, by its own rule
/// (`lunalux-view`'s `viewstats::no_picture_after`) — an engineer switches
/// from the picture, not from this report.
pub const NO_SIGNAL_AFTER: Duration = Duration::from_secs(2);

/// How often a receiver's report is sent. Once a second is what the brief
/// asked for, and it is the utilization sampler's cadence, so a row's rate
/// and a NIC's rate describe the same second.
pub const REPORT_EVERY: Duration = Duration::from_secs(1);

/// A report older than this carries no rate: whatever was arriving when it
/// was made, nobody has said it still is.
const RATE_GOES_STALE: Duration = Duration::from_secs(3);

/// Ethernet (14), IPv4 (20) and UDP (8) headers — what a UDP payload count
/// is short of the bytes a NIC counter moves, per packet. The RTP header is
/// already inside the payload a receiver counts.
pub const WIRE_OVERHEAD_BYTES: u64 = 42;

/// A receiving session's running totals, as its own counters keep them.
///
/// Totals rather than rates, because every receiver already has totals and
/// none of them agrees on a sampling interval. A total going *down* is a
/// new session (the stream was changed or rejoined), and the meter starts
/// again rather than reporting a negative rate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// UDP payload bytes received — RTP header included, IP and UDP not.
    pub payload_bytes: u64,
    /// Datagrams received.
    pub packets: u64,
    /// Frames delivered, whole or damaged.
    pub frames: u64,
    /// Packets found missing.
    pub packets_lost: u64,
    /// Frames delivered with holes in them.
    pub frames_damaged: u64,
    /// The picture the stream is actually sending, when the session has
    /// found it smaller than the raster it was declared (MV-16) — not a
    /// total, the session's current word.
    pub raster_mismatch: Option<(u32, u32)>,
    /// Two senders heard on the stream's group, `(first, other)`, as the
    /// session judges it now (N-31) — not a total, the session's word.
    pub two_senders: Option<(Ipv4Addr, Ipv4Addr)>,
    /// What the screen did with the frames (TOOL-09), for a receiver that
    /// has one — a wall tile, a Viewer window. `None` for one that does
    /// not draw (an OBS source, a sound).
    pub picture: Option<Picture>,
}

/// A picture's dropouts, by the screen's own rule (MV-23: black a tenth
/// of a second after its last frame) — what the Events table lists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Picture {
    /// Times the picture went black after showing.
    pub dropouts: u64,
    /// Of those, times frames were still arriving and were not drawn in
    /// time: the machine fell behind, not the stream.
    pub not_drawn: u64,
    /// Black time across the dropouts that have ended, in milliseconds.
    pub black_ms: u64,
    /// How long the picture has been black now, when it is.
    pub black_now: Option<Duration>,
}

impl Picture {
    /// Counted from `start`: what happened since then. The dropout in
    /// progress stays as it is.
    fn since(&self, start: &Picture) -> Picture {
        Picture {
            dropouts: self.dropouts.saturating_sub(start.dropouts),
            not_drawn: self.not_drawn.saturating_sub(start.not_drawn),
            black_ms: self.black_ms.saturating_sub(start.black_ms),
            black_now: self.black_now,
        }
    }
}

impl Counters {
    fn went_backwards_from(&self, before: &Counters) -> bool {
        self.payload_bytes < before.payload_bytes
            || self.packets < before.packets
            || self.frames < before.frames
            || self.packets_lost < before.packets_lost
            || self.frames_damaged < before.frames_damaged
    }
}

/// What one receiver is getting, as of one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReceiverReport {
    /// How long the receiver has been listening to the stream it is on.
    /// `None` when it is not listening to anything at all — a window with
    /// nothing routed, or one whose stream could not be opened.
    pub listening: Option<Duration>,
    /// Bytes per second over the last second, **as the wire carries them**
    /// (payload plus [`WIRE_OVERHEAD_BYTES`] per packet), so the figure
    /// compares with a NIC's counter.
    pub bytes_per_s: f64,
    /// Frames per second over the last second, whole or damaged.
    pub frames_per_s: f64,
    /// Packets lost since it began listening to this stream.
    pub packets_lost: u64,
    /// Frames damaged since it began listening to this stream.
    pub frames_damaged: u64,
    /// How long ago the last frame arrived. `None` when no frame has
    /// arrived on this stream yet.
    pub last_frame_age: Option<Duration>,
    /// The picture actually arriving, `(width, height)`, when it is smaller
    /// than the stream's description (MV-16). Its frames are not shown, so
    /// this is no signal, and [`reason`](Self::reason) says why.
    pub raster_mismatch: Option<(u32, u32)>,
    /// Not one packet, byte or frame since the join (R-50). A join that
    /// did not take, or a sender that is not sending: either way the
    /// receiver has had nothing at all, which is more than "no signal"
    /// says, and [`reason`](Self::reason) says it.
    pub nothing_arrived: bool,
    /// Two senders on the stream's group, `(first, other)` (N-31): their
    /// packets interleave into one stream. Frames may still arrive, so this
    /// is a reason that can stand beside a signal.
    pub two_senders: Option<(Ipv4Addr, Ipv4Addr)>,
    /// The picture's dropouts since it began listening to this stream
    /// (TOOL-09), when the receiver draws one.
    pub picture: Option<Picture>,
}

impl ReceiverReport {
    /// What a receiver listening to nothing reports.
    pub const NOT_LISTENING: ReceiverReport = ReceiverReport {
        listening: None,
        bytes_per_s: 0.0,
        frames_per_s: 0.0,
        packets_lost: 0,
        frames_damaged: 0,
        last_frame_age: None,
        raster_mismatch: None,
        nothing_arrived: false,
        two_senders: None,
        picture: None,
    };

    /// Whether frames are arriving, by the receiver's own account.
    ///
    /// - `Some(true)` — a frame within [`NO_SIGNAL_AFTER`].
    /// - `Some(false)` — **no signal**: listening to nothing, or listening
    ///   and no frame for [`NO_SIGNAL_AFTER`] (counted from the join when
    ///   no frame has come yet).
    /// - `None` — joined less than [`NO_SIGNAL_AFTER`] ago and no frame
    ///   yet: too early to say, and a caller falls back to whatever else it
    ///   knows rather than calling a stream that is still arriving dead.
    ///
    /// A stream whose picture is smaller than its description is no signal
    /// at once (MV-16): its frames arrive, and none of them is shown.
    pub fn signal(&self) -> Option<bool> {
        let Some(listening) = self.listening else {
            return Some(false);
        };
        if self.raster_mismatch.is_some() {
            return Some(false);
        }
        match self.last_frame_age {
            Some(age) => Some(age < NO_SIGNAL_AFTER),
            None if listening >= NO_SIGNAL_AFTER => Some(false),
            None => None,
        }
    }

    /// Whether the receiver is listening to a stream at all. Distinct from
    /// [`signal`](Self::signal)`== Some(false)`: a receiver with no stream
    /// open has no signal, but a caller that knows a stream was routed to
    /// it may want to say "could not open" rather than "nothing arriving".
    pub fn is_listening(&self) -> bool {
        self.listening.is_some()
    }

    /// This report as it stands `elapsed` after it was made: every age
    /// longer by that much, and the rates gone once it is too old to vouch
    /// for them.
    pub fn aged(&self, elapsed: Duration) -> ReceiverReport {
        let stale = elapsed >= RATE_GOES_STALE;
        ReceiverReport {
            listening: self.listening.map(|d| d + elapsed),
            last_frame_age: self.last_frame_age.map(|d| d + elapsed),
            bytes_per_s: if stale { 0.0 } else { self.bytes_per_s },
            picture: self.picture.map(|picture| Picture {
                black_now: picture.black_now.map(|d| d + elapsed),
                ..picture
            }),
            frames_per_s: if stale { 0.0 } else { self.frames_per_s },
            ..*self
        }
    }

    /// Why this receiver has no signal, when it knows more than "nothing
    /// is arriving" — for an operator, in the words the tile uses.
    ///
    /// Two things are known: a picture smaller than its description
    /// (MV-16), and a join that has had nothing at all (R-50). A stream
    /// that arrived and then stopped needs no why — "no signal" is the
    /// whole of it.
    pub fn reason(&self) -> Option<String> {
        if let Some(raster) = self.raster_mismatch {
            return Some(raster_mismatch_reason(raster));
        }
        // N-31: the one reason that is true while frames still arrive.
        if let Some(pair) = self.two_senders {
            return Some(two_senders_reason(pair));
        }
        (self.nothing_arrived && self.signal() == Some(false)).then(|| NOTHING_ARRIVING.to_string())
    }

    /// Bits per second, the unit a utilization document speaks.
    pub fn bits_per_s(&self) -> f64 {
        self.bytes_per_s * 8.0
    }
}

/// The report, as it crosses the node service and as the utilization
/// document carries it. Durations in milliseconds; `null` where the report
/// says "none" — never a zero standing in for one.
pub fn report_json(report: &ReceiverReport) -> Value {
    json!({
        "listening_ms": report.listening.map(millis),
        "bytes_per_s": report.bytes_per_s.round(),
        "frames_per_s": (report.frames_per_s * 100.0).round() / 100.0,
        "packets_lost": report.packets_lost,
        "frames_damaged": report.frames_damaged,
        "last_frame_age_ms": report.last_frame_age.map(millis),
        "raster_mismatch": report
            .raster_mismatch
            .map(|(width, height)| json!({ "width": width, "height": height })),
        "nothing_arrived": report.nothing_arrived,
        "two_senders": report
            .two_senders
            .map(|(first, other)| json!([first.to_string(), other.to_string()])),
        "picture": report.picture.map(|picture| json!({
            "dropouts": picture.dropouts,
            "not_drawn": picture.not_drawn,
            "black_ms": picture.black_ms,
            "black_now_ms": picture.black_now.map(millis),
        })),
        "signal": report.signal(),
        "reason": report.reason(),
    })
}

/// Reads back what [`report_json`] wrote. A field that is missing or the
/// wrong shape is read as the report's "none" — a receiver that sends less
/// than this knows is still believed about what it did send.
pub fn report_of(value: &Value) -> ReceiverReport {
    let duration = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_u64)
            .map(Duration::from_millis)
    };
    let rate = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_f64)
            .filter(|r| r.is_finite() && *r >= 0.0)
            .unwrap_or(0.0)
    };
    let count = |field: &str| value.get(field).and_then(Value::as_u64).unwrap_or(0);
    ReceiverReport {
        listening: duration("listening_ms"),
        bytes_per_s: rate("bytes_per_s"),
        frames_per_s: rate("frames_per_s"),
        packets_lost: count("packets_lost"),
        frames_damaged: count("frames_damaged"),
        last_frame_age: duration("last_frame_age_ms"),
        raster_mismatch: value.get("raster_mismatch").and_then(|raster| {
            let side = |field: &str| {
                raster
                    .get(field)
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
            };
            Some((side("width")?, side("height")?))
        }),
        // Missing (a receiver older than R-50) reads as "something came",
        // so an old report never gains a reason it did not give.
        nothing_arrived: value
            .get("nothing_arrived")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        two_senders: value.get("two_senders").and_then(|pair| {
            let address = |n: usize| pair.get(n)?.as_str()?.parse::<Ipv4Addr>().ok();
            Some((address(0)?, address(1)?))
        }),
        // Missing (a receiver older than TOOL-09, or one with no screen)
        // reads as "not said", never as "no dropouts".
        picture: value
            .get("picture")
            .filter(|p| p.is_object())
            .map(|picture| {
                let count = |field: &str| picture.get(field).and_then(Value::as_u64).unwrap_or(0);
                Picture {
                    dropouts: count("dropouts"),
                    not_drawn: count("not_drawn"),
                    black_ms: count("black_ms"),
                    black_now: picture
                        .get("black_now_ms")
                        .and_then(Value::as_u64)
                        .map(Duration::from_millis),
                }
            }),
    }
}

/// What a row and a report say when a receiver has joined and had not one
/// packet since (R-50). The brief's words.
pub const NOTHING_ARRIVING: &str = "Joined, nothing arriving.";

/// What a tile, a row and a report say when a stream's picture is smaller
/// than its description (MV-16). Short, and ending in what to do.
pub fn raster_mismatch_reason((width, height): (u32, u32)) -> String {
    format!("The stream is sending {width}x{height}, smaller than its description. Re-route it.")
}

/// What a tile, a row and a report say when two senders are heard on one
/// group (N-31). The group is the reader's to add: the row and the tile
/// each know it, and say "two senders on <group>".
pub fn two_senders_reason((first, other): (Ipv4Addr, Ipv4Addr)) -> String {
    format!("Two senders on this group: {first} and {other}.")
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// One receiver's counters, turned into [`ReceiverReport`]s.
///
/// Fed with [`sample`](Self::sample) as often as the receiver likes; read
/// with [`report`](Self::report) when a report is due.
#[derive(Debug, Clone, Default)]
pub struct Meter {
    stream: Option<Stream>,
}

#[derive(Debug, Clone)]
struct Stream {
    /// When this stream was joined — or, for a meter first fed mid-stream,
    /// when it was first heard of.
    since: Instant,
    /// The totals at `since`, so loss and damage count from the join.
    at_join: Counters,
    /// The newest sample.
    latest: (Instant, Counters),
    /// When the frame count last moved.
    last_frame: Option<Instant>,
    /// The start of the rate window.
    base: (Instant, Counters),
    /// The rate over the last complete window: bytes/s (wire), frames/s.
    rate: Option<(f64, f64)>,
}

impl Meter {
    /// A meter that has heard nothing — it reports "not listening" until
    /// it is fed.
    pub fn new() -> Meter {
        Meter::default()
    }

    /// Records what the receiver's counters say `now`. `None` is "not
    /// listening to anything", which ends the stream the meter was
    /// following.
    pub fn sample(&mut self, now: Instant, counters: Option<Counters>) {
        let Some(counters) = counters else {
            self.stream = None;
            return;
        };
        let fresh = |since: Instant| Stream {
            since,
            at_join: counters,
            latest: (now, counters),
            last_frame: None,
            base: (now, counters),
            rate: None,
        };
        let stream = match &mut self.stream {
            Some(stream) if !counters.went_backwards_from(&stream.latest.1) => stream,
            // Heard of for the first time, or a new session under the same
            // receiver: counting starts again from here.
            _ => {
                self.stream = Some(fresh(now));
                return;
            }
        };
        if counters.frames > stream.latest.1.frames {
            stream.last_frame = Some(now);
        }
        stream.latest = (now, counters);
        let (base_at, base) = stream.base;
        let span = now.saturating_duration_since(base_at);
        if span >= REPORT_EVERY {
            let seconds = span.as_secs_f64();
            let bytes = (counters.payload_bytes - base.payload_bytes)
                + (counters.packets - base.packets) * WIRE_OVERHEAD_BYTES;
            let frames = counters.frames - base.frames;
            stream.rate = Some((bytes as f64 / seconds, frames as f64 / seconds));
            stream.base = (now, counters);
        }
    }

    /// The report as of `now`.
    pub fn report(&self, now: Instant) -> ReceiverReport {
        let Some(stream) = &self.stream else {
            return ReceiverReport::NOT_LISTENING;
        };
        let (bytes_per_s, frames_per_s) = stream.rate.unwrap_or((0.0, 0.0));
        let report = ReceiverReport {
            listening: Some(stream.latest.0.saturating_duration_since(stream.since)),
            bytes_per_s,
            frames_per_s,
            packets_lost: stream.latest.1.packets_lost - stream.at_join.packets_lost,
            frames_damaged: stream.latest.1.frames_damaged - stream.at_join.frames_damaged,
            last_frame_age: stream
                .last_frame
                .map(|at| stream.latest.0.saturating_duration_since(at)),
            raster_mismatch: stream.latest.1.raster_mismatch,
            nothing_arrived: stream.latest.1.packets == stream.at_join.packets
                && stream.latest.1.payload_bytes == stream.at_join.payload_bytes
                && stream.latest.1.frames == stream.at_join.frames,
            two_senders: stream.latest.1.two_senders,
            picture: stream
                .latest
                .1
                .picture
                .map(|now| match &stream.at_join.picture {
                    Some(start) => now.since(start),
                    None => now,
                }),
        };
        // Made as of the newest sample and aged from there, so a receiver
        // that stops sampling ages exactly as one that stops reporting.
        report.aged(now.saturating_duration_since(stream.latest.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(frames: u64) -> Counters {
        Counters {
            payload_bytes: frames * 1_000,
            packets: frames * 10,
            frames,
            packets_lost: 0,
            frames_damaged: 0,
            raster_mismatch: None,
            two_senders: None,
            picture: None,
        }
    }

    /// TOOL-09: a picture's dropouts are counted from the join, the one in
    /// progress is carried and ages with the report, it crosses the wire,
    /// and a receiver with no screen says nothing rather than "none".
    #[test]
    fn a_pictures_dropouts_count_from_the_join_and_cross_the_wire() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let with = |frames: u64, picture: Picture| Counters {
            picture: Some(picture),
            ..counters(frames)
        };
        let mut meter = Meter::new();
        let before = Picture {
            dropouts: 2,
            not_drawn: 1,
            black_ms: 300,
            black_now: None,
        };
        meter.sample(at(0), Some(with(10, before)));
        let now = Picture {
            dropouts: 4,
            not_drawn: 1,
            black_ms: 1_300,
            black_now: Some(Duration::from_millis(250)),
        };
        meter.sample(at(1_000), Some(with(70, now)));
        let report = meter.report(at(1_000));
        assert_eq!(
            report.picture,
            Some(Picture {
                dropouts: 2,
                not_drawn: 0,
                black_ms: 1_000,
                black_now: Some(Duration::from_millis(250)),
            })
        );
        let aged = report.aged(Duration::from_millis(500));
        assert_eq!(
            aged.picture.unwrap().black_now,
            Some(Duration::from_millis(750))
        );
        assert_eq!(report_of(&report_json(&report)), report);

        let mut blind = Meter::new();
        blind.sample(at(0), Some(counters(10)));
        let report = blind.report(at(0));
        assert_eq!(report.picture, None);
        assert!(report_json(&report)["picture"].is_null());
        assert_eq!(report_of(&report_json(&report)).picture, None);
    }

    /// N-31: two senders on one group is said while frames still arrive,
    /// names both, crosses the wire, and is absent from an older report.
    #[test]
    fn two_senders_is_a_reason_beside_a_signal_and_survives_the_wire() {
        let (first, other) = (Ipv4Addr::new(10, 0, 0, 100), Ipv4Addr::new(10, 0, 0, 99));
        let t0 = Instant::now();
        let mut meter = Meter::new();
        for tick in 0..=10u64 {
            meter.sample(
                t0 + Duration::from_millis(tick * 100),
                Some(Counters {
                    two_senders: Some((first, other)),
                    ..counters(tick)
                }),
            );
        }
        let report = meter.report(t0 + Duration::from_millis(1_000));
        assert_eq!(report.signal(), Some(true), "frames arrive");
        assert_eq!(
            report.reason().as_deref(),
            Some("Two senders on this group: 10.0.0.100 and 10.0.0.99.")
        );
        let back = report_of(&report_json(&report));
        assert_eq!(back.two_senders, Some((first, other)));
        let older = report_of(&json!({ "listening_ms": 1000 }));
        assert_eq!(older.two_senders, None);
    }

    /// R-50: a receiver that has had not one packet since its join says
    /// so, from the moment it is no signal; one whose frames stopped does
    /// not claim nothing ever came.
    #[test]
    fn a_join_that_had_nothing_says_joined_nothing_arriving() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        for tick in 0..=19u64 {
            meter.sample(
                t0 + Duration::from_millis(tick * 100),
                Some(Counters::default()),
            );
        }
        let early = meter.report(t0 + Duration::from_millis(1_900));
        assert!(early.nothing_arrived);
        assert_eq!(early.signal(), None, "too early to say");
        assert_eq!(early.reason(), None, "and so no reason yet");

        meter.sample(t0 + Duration::from_secs(2), Some(Counters::default()));
        let report = meter.report(t0 + Duration::from_secs(2));
        assert_eq!(report.signal(), Some(false));
        assert_eq!(
            report.reason().as_deref(),
            Some("Joined, nothing arriving.")
        );

        // Across the node service and back.
        let back = report_of(&report_json(&report));
        assert!(back.nothing_arrived);
        assert_eq!(back.reason().as_deref(), Some(NOTHING_ARRIVING));

        // A report from before R-50 has no such field, and gains no reason.
        let mut old = report_json(&report);
        old.as_object_mut()
            .expect("an object")
            .remove("nothing_arrived");
        assert!(!report_of(&old).nothing_arrived);

        // Frames that came and stopped: no signal, and no claim that
        // nothing ever arrived.
        let mut stopped = Meter::new();
        stopped.sample(t0, Some(Counters::default()));
        stopped.sample(t0 + Duration::from_millis(100), Some(counters(3)));
        let report = stopped.report(t0 + Duration::from_secs(5));
        assert_eq!(report.signal(), Some(false));
        assert!(!report.nothing_arrived);
        assert_eq!(report.reason(), None);
    }

    /// MV-16: a stream smaller than its description delivers no frame, and
    /// its report says why at once rather than two seconds later.
    #[test]
    fn a_raster_mismatch_is_no_signal_with_a_reason() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        for tick in 0..=10u64 {
            meter.sample(t0 + Duration::from_millis(tick * 100), Some(counters(tick)));
        }
        let short = Counters {
            raster_mismatch: Some((1280, 720)),
            ..counters(10)
        };
        let now = t0 + Duration::from_millis(1_100);
        meter.sample(now, Some(short));
        let report = meter.report(now);
        assert_eq!(report.signal(), Some(false), "{report:?}");
        assert_eq!(
            report.reason().as_deref(),
            Some("The stream is sending 1280x720, smaller than its description. Re-route it.")
        );
        // Across the node service and back.
        let json = report_json(&report);
        assert_eq!(json["signal"], false);
        assert_eq!(json["raster_mismatch"]["width"], 1280);
        assert_eq!(report_of(&json).raster_mismatch, Some((1280, 720)));
        assert_eq!(report_of(&json).signal(), Some(false));

        // The right raster again: the next sample clears it.
        meter.sample(now + Duration::from_millis(100), Some(counters(11)));
        let report = meter.report(now + Duration::from_millis(100));
        assert_eq!(report.signal(), Some(true), "{report:?}");
        assert_eq!(report.reason(), None);
        assert!(report_json(&report)["raster_mismatch"].is_null());
    }

    #[test]
    fn a_meter_that_has_heard_nothing_is_not_listening() {
        let report = Meter::new().report(Instant::now());
        assert_eq!(report, ReceiverReport::NOT_LISTENING);
        assert_eq!(report.signal(), Some(false));
        assert!(!report.is_listening());
    }

    #[test]
    fn frames_arriving_are_a_signal_with_a_rate() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        // 50 frames a second, sampled every 100 ms, for two seconds.
        for tick in 0..=20u64 {
            meter.sample(
                t0 + Duration::from_millis(tick * 100),
                Some(counters(tick * 5)),
            );
        }
        let report = meter.report(t0 + Duration::from_secs(2));
        assert_eq!(report.signal(), Some(true), "{report:?}");
        assert_eq!(report.last_frame_age, Some(Duration::ZERO));
        assert!((report.frames_per_s - 50.0).abs() < 0.01, "{report:?}");
        // 5 frames × (1000 payload + 10 packets × 42) per 100 ms.
        assert!(
            (report.bytes_per_s - 71_000.0).abs() < 1.0,
            "wire bytes, headers included: {report:?}"
        );
    }

    /// The acceptance case in miniature: the sender is killed, the counters
    /// stop, and the receiver's own report says no signal two seconds after
    /// its last frame — however often it happens to be sampled.
    #[test]
    fn frames_stopping_is_no_signal_two_seconds_after_the_last() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        for tick in 0..=10u64 {
            meter.sample(t0 + Duration::from_millis(tick * 100), Some(counters(tick)));
        }
        // The last frame arrived at t0+1s. Sampling carries on every
        // 100 ms and finds nothing new; the first report to say no signal
        // is the one two seconds after that frame.
        let mut first_dead = None;
        for tick in 11..=40u64 {
            let now = t0 + Duration::from_millis(tick * 100);
            meter.sample(now, Some(counters(10)));
            if first_dead.is_none() && meter.report(now).signal() == Some(false) {
                first_dead = Some(tick * 100);
            }
        }
        assert_eq!(first_dead, Some(3_000));
        let now = t0 + Duration::from_secs(4);
        assert_eq!(
            meter.report(now).last_frame_age,
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            meter.report(now).frames_per_s,
            0.0,
            "the last window had no frames"
        );
    }

    #[test]
    fn a_receiver_that_stops_sampling_ages_all_the_same() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        meter.sample(t0, Some(counters(0)));
        meter.sample(t0 + Duration::from_millis(500), Some(counters(25)));
        // Nothing sampled after that — a hung window.
        let report = meter.report(t0 + Duration::from_millis(2_600));
        assert_eq!(report.last_frame_age, Some(Duration::from_millis(2_100)));
        assert_eq!(report.signal(), Some(false));
    }

    #[test]
    fn a_fresh_join_is_not_called_dead_before_its_first_frame_is_due() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        meter.sample(t0, Some(counters(0)));
        meter.sample(t0 + Duration::from_millis(800), Some(counters(0)));
        assert_eq!(
            meter.report(t0 + Duration::from_millis(800)).signal(),
            None,
            "too early to say"
        );
        meter.sample(t0 + Duration::from_secs(2), Some(counters(0)));
        assert_eq!(
            meter.report(t0 + Duration::from_secs(2)).signal(),
            Some(false),
            "joined two seconds ago and nothing has come"
        );
    }

    #[test]
    fn loss_and_damage_count_from_the_join_and_a_new_session_starts_again() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        // Heard of mid-stream, with totals already on the counters.
        let mut c = Counters {
            packets_lost: 40,
            frames_damaged: 3,
            ..counters(100)
        };
        meter.sample(t0, Some(c));
        c.frames += 5;
        c.packets_lost += 7;
        c.frames_damaged += 1;
        meter.sample(t0 + Duration::from_millis(100), Some(c));
        let report = meter.report(t0 + Duration::from_millis(100));
        assert_eq!((report.packets_lost, report.frames_damaged), (7, 1));

        // The stream is changed: a new session, whose totals start low.
        meter.sample(t0 + Duration::from_millis(200), Some(counters(1)));
        let report = meter.report(t0 + Duration::from_millis(200));
        assert_eq!((report.packets_lost, report.frames_damaged), (0, 0));
        assert_eq!(report.listening, Some(Duration::ZERO));
        assert_eq!(report.last_frame_age, None);
    }

    #[test]
    fn listening_to_nothing_ends_the_stream() {
        let t0 = Instant::now();
        let mut meter = Meter::new();
        meter.sample(t0, Some(counters(1)));
        meter.sample(t0 + Duration::from_millis(100), None);
        assert_eq!(
            meter.report(t0 + Duration::from_millis(100)),
            ReceiverReport::NOT_LISTENING
        );
    }

    #[test]
    fn an_aged_report_loses_its_rate_once_nobody_vouches_for_it() {
        let report = ReceiverReport {
            listening: Some(Duration::from_secs(10)),
            bytes_per_s: 1e9,
            frames_per_s: 60.0,
            packets_lost: 1,
            frames_damaged: 0,
            last_frame_age: Some(Duration::from_millis(10)),
            raster_mismatch: None,
            nothing_arrived: false,
            two_senders: None,
            picture: None,
        };
        let soon = report.aged(Duration::from_millis(900));
        assert_eq!(soon.bytes_per_s, 1e9);
        assert_eq!(soon.last_frame_age, Some(Duration::from_millis(910)));
        assert_eq!(soon.signal(), Some(true));
        let late = report.aged(Duration::from_secs(3));
        assert_eq!((late.bytes_per_s, late.frames_per_s), (0.0, 0.0));
        assert_eq!(late.signal(), Some(false));
    }

    #[test]
    fn a_report_survives_the_wire_whole() {
        let report = ReceiverReport {
            listening: Some(Duration::from_millis(12_345)),
            bytes_per_s: 327_000_000.0,
            frames_per_s: 59.94,
            packets_lost: 12,
            frames_damaged: 2,
            last_frame_age: Some(Duration::from_millis(16)),
            raster_mismatch: None,
            nothing_arrived: false,
            two_senders: None,
            picture: None,
        };
        assert_eq!(report_of(&report_json(&report)), report);
        assert_eq!(
            report_of(&report_json(&ReceiverReport::NOT_LISTENING)),
            ReceiverReport::NOT_LISTENING
        );
        let json = report_json(&report);
        assert_eq!(json["signal"], true);
        assert_eq!(
            report_json(&ReceiverReport::NOT_LISTENING)["listening_ms"],
            Value::Null
        );
    }
}
