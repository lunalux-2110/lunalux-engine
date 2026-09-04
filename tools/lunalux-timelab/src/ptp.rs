//! IEEE 1588-2008 (PTPv2) wire parsing and passive clock comparison.
//!
//! Read-only, by design: M7-01 is reconnaissance, so nothing here sends a
//! packet, answers a Delay_Req or disciplines anything. It answers two
//! questions from traffic that is already on the wire —
//!
//! - *what is announcing itself as the clock?* (domain, message census,
//!   rates, the Announce data set BMCA runs on, correction fields), and
//! - *how far off is this Mac?* (the frequency offset between the master's
//!   Sync origin timestamps and our own receive timestamps, plus the
//!   arrival jitter that bounds how well any client could ever do).
//!
//! Both live capture and a pcap file feed the same [`Analyzer`], so a
//! committed fixture re-derives the same numbers years later — the timing
//! track's method rule (`goals/timing-research.md`).
//!
//! # What the offset numbers are and are not
//!
//! A passive listener sees only one direction, so it cannot separate the
//! master's clock offset from the network's path delay: the *absolute*
//! offset it reports carries one one-way delay inside it, uncorrected.
//! What survives that limitation is the *rate*: path delay is near-constant
//! on an idle link, so the slope of (master time − our time) over a run is
//! the frequency error in parts per million, and the scatter about that
//! slope is packet delay variation. Those two numbers are the honest
//! product of listening without a delay mechanism.

use std::collections::HashMap;
use std::fmt;
use std::net::Ipv4Addr;

use crate::json::Json;
use crate::stats::{fmt_ns, Summary};

/// Multicast group for PTP over IPv4 (IEEE 1588-2008 Annex D) — everything
/// except peer-delay messages, which use `224.0.0.107`.
pub const PRIMARY_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);

/// Peer-delay multicast group, used by the P2P delay mechanism.
pub const PDELAY_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 107);

/// Event messages (Sync, Delay_Req, Pdelay_Req/Resp) — the ones whose
/// transmit and receive instants matter.
pub const EVENT_PORT: u16 = 319;

/// General messages (Announce, Follow_Up, Delay_Resp, Signaling,
/// Management).
pub const GENERAL_PORT: u16 = 320;

/// Every PTPv2 message starts with this many bytes of common header.
pub const HEADER_LEN: usize = 34;

/// The SMPTE ST 2059-2 default domain. Not a constant of IEEE 1588 (whose
/// default is 0) — it is what broadcast gear ships with.
pub const SMPTE_DEFAULT_DOMAIN: u8 = 127;

/// PTPv2 message types (Table 19).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MessageType {
    Sync,
    DelayReq,
    PdelayReq,
    PdelayResp,
    FollowUp,
    DelayResp,
    PdelayRespFollowUp,
    Announce,
    Signaling,
    Management,
    /// A message type this version of the standard does not define.
    Unknown(u8),
}

impl MessageType {
    fn from_nibble(n: u8) -> MessageType {
        match n {
            0x0 => MessageType::Sync,
            0x1 => MessageType::DelayReq,
            0x2 => MessageType::PdelayReq,
            0x3 => MessageType::PdelayResp,
            0x8 => MessageType::FollowUp,
            0x9 => MessageType::DelayResp,
            0xA => MessageType::PdelayRespFollowUp,
            0xB => MessageType::Announce,
            0xC => MessageType::Signaling,
            0xD => MessageType::Management,
            other => MessageType::Unknown(other),
        }
    }

    /// Name as the standard spells it, for reports.
    pub fn name(self) -> String {
        match self {
            MessageType::Sync => "Sync".to_string(),
            MessageType::DelayReq => "Delay_Req".to_string(),
            MessageType::PdelayReq => "Pdelay_Req".to_string(),
            MessageType::PdelayResp => "Pdelay_Resp".to_string(),
            MessageType::FollowUp => "Follow_Up".to_string(),
            MessageType::DelayResp => "Delay_Resp".to_string(),
            MessageType::PdelayRespFollowUp => "Pdelay_Resp_Follow_Up".to_string(),
            MessageType::Announce => "Announce".to_string(),
            MessageType::Signaling => "Signaling".to_string(),
            MessageType::Management => "Management".to_string(),
            MessageType::Unknown(n) => format!("unknown(0x{n:x})"),
        }
    }

    /// Whether the message carries a timestamp in the first ten bytes of
    /// its body (Sync, Follow_Up, Delay_Req, Announce all do).
    fn has_leading_timestamp(self) -> bool {
        matches!(
            self,
            MessageType::Sync
                | MessageType::FollowUp
                | MessageType::DelayReq
                | MessageType::Announce
        )
    }
}

/// An 80-bit `PortIdentity`'s clock half: the EUI-64 a device derives from
/// its MAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockId(pub [u8; 8]);

impl fmt::Display for ClockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ":")?;
            }
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl ClockId {
    /// The MAC this identity was derived from, if it follows the usual
    /// EUI-64 padding (`xx:xx:xx:ff:fe:xx:xx:xx`). Devices that do
    /// something else get `None` rather than a fabricated address.
    pub fn mac(&self) -> Option<String> {
        let b = self.0;
        if b[3] != 0xff || b[4] != 0xfe {
            return None;
        }
        Some(format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            b[0], b[1], b[2], b[5], b[6], b[7]
        ))
    }
}

/// The 16-bit `flagField`, kept whole so a report can show what was set
/// even when we have no opinion about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags(pub u16);

impl Flags {
    /// Octet 6 of the header (the "first" flag byte).
    fn octet0(self) -> u8 {
        (self.0 >> 8) as u8
    }

    /// Octet 7 of the header.
    fn octet1(self) -> u8 {
        self.0 as u8
    }

    pub fn alternate_master(self) -> bool {
        self.octet0() & 0x01 != 0
    }
    /// Set when the origin timestamp arrives in a separate Follow_Up.
    pub fn two_step(self) -> bool {
        self.octet0() & 0x02 != 0
    }
    pub fn unicast(self) -> bool {
        self.octet0() & 0x04 != 0
    }
    pub fn leap61(self) -> bool {
        self.octet1() & 0x01 != 0
    }
    pub fn leap59(self) -> bool {
        self.octet1() & 0x02 != 0
    }
    pub fn current_utc_offset_valid(self) -> bool {
        self.octet1() & 0x04 != 0
    }
    /// Clear means the device is running an arbitrary (ARB) timescale, not
    /// PTP/TAI — which decides whether its `currentUtcOffset` means
    /// anything.
    pub fn ptp_timescale(self) -> bool {
        self.octet1() & 0x08 != 0
    }
    pub fn time_traceable(self) -> bool {
        self.octet1() & 0x10 != 0
    }
    pub fn frequency_traceable(self) -> bool {
        self.octet1() & 0x20 != 0
    }

    /// Set flag names, in header order; empty when the field is zero.
    pub fn names(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.alternate_master() {
            out.push("alternateMaster");
        }
        if self.two_step() {
            out.push("twoStep");
        }
        if self.unicast() {
            out.push("unicast");
        }
        if self.leap61() {
            out.push("leap61");
        }
        if self.leap59() {
            out.push("leap59");
        }
        if self.current_utc_offset_valid() {
            out.push("currentUtcOffsetValid");
        }
        if self.ptp_timescale() {
            out.push("ptpTimescale");
        }
        if self.time_traceable() {
            out.push("timeTraceable");
        }
        if self.frequency_traceable() {
            out.push("frequencyTraceable");
        }
        out
    }
}

/// A PTP `Timestamp`: 48-bit seconds plus nanoseconds, on whatever
/// timescale the sender's `ptpTimescale` flag declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtpTimestamp {
    pub seconds: u64,
    pub nanos: u32,
}

impl PtpTimestamp {
    /// Flattened to nanoseconds. `u128` because 48-bit seconds overflow
    /// `u64` nanoseconds in the year 2554 — cheap honesty in a parser.
    pub fn to_ns(self) -> u128 {
        self.seconds as u128 * 1_000_000_000 + self.nanos as u128
    }
}

/// The common header every PTPv2 message carries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Header {
    pub message_type: MessageType,
    /// `versionPTP`, 2 for everything we expect to see.
    pub version: u8,
    pub message_length: u16,
    pub domain: u8,
    pub flags: Flags,
    /// `correctionField` in nanoseconds (the wire carries 2^-16 ns units).
    /// Non-zero means something in the path — a transparent clock — added
    /// its residence time.
    pub correction_ns: f64,
    pub source_clock: ClockId,
    pub source_port: u16,
    pub sequence_id: u16,
    /// `logMessageInterval`: the base-2 log of the seconds between
    /// messages of this type. 0x7F means "unspecified".
    pub log_message_interval: i8,
}

impl Header {
    /// Parses the 34-byte common header. `None` for anything too short or
    /// not PTPv2 — malformed input is a value, never a panic
    /// (conventions.md).
    pub fn parse(msg: &[u8]) -> Option<Header> {
        if msg.len() < HEADER_LEN {
            return None;
        }
        let version = msg[1] & 0x0F;
        if version != 2 {
            return None;
        }
        let correction_raw = i64::from_be_bytes(msg[8..16].try_into().ok()?);
        let mut clock = [0u8; 8];
        clock.copy_from_slice(&msg[20..28]);
        Some(Header {
            message_type: MessageType::from_nibble(msg[0] & 0x0F),
            version,
            message_length: u16::from_be_bytes([msg[2], msg[3]]),
            domain: msg[4],
            flags: Flags(u16::from_be_bytes([msg[6], msg[7]])),
            // 2^-16 ns units, and the field is signed.
            correction_ns: correction_raw as f64 / 65_536.0,
            source_clock: ClockId(clock),
            source_port: u16::from_be_bytes([msg[28], msg[29]]),
            sequence_id: u16::from_be_bytes([msg[30], msg[31]]),
            log_message_interval: msg[33] as i8,
        })
    }
}

/// Seconds encoded by a `logMessageInterval` field: 2^n, or `None` for
/// the 0x7F "unspecified" encoding the standard reserves.
pub fn log_interval_secs(log_interval: i8) -> Option<f64> {
    if log_interval == 0x7F {
        None
    } else {
        Some(2f64.powi(log_interval as i32))
    }
}

/// The `originTimestamp` / `preciseOriginTimestamp` in the first ten bytes
/// of a Sync, Follow_Up, Delay_Req or Announce body.
pub fn leading_timestamp(msg: &[u8], header: &Header) -> Option<PtpTimestamp> {
    if !header.message_type.has_leading_timestamp() || msg.len() < HEADER_LEN + 10 {
        return None;
    }
    let b = &msg[HEADER_LEN..HEADER_LEN + 10];
    let seconds = ((b[0] as u64) << 40)
        | ((b[1] as u64) << 32)
        | ((b[2] as u64) << 24)
        | ((b[3] as u64) << 16)
        | ((b[4] as u64) << 8)
        | (b[5] as u64);
    Some(PtpTimestamp {
        seconds,
        nanos: u32::from_be_bytes([b[6], b[7], b[8], b[9]]),
    })
}

/// The Announce body — the data set the Best Master Clock Algorithm
/// compares, which is the whole reason a receiver cares about Announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announce {
    pub current_utc_offset: i16,
    pub priority1: u8,
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub offset_scaled_log_variance: u16,
    pub priority2: u8,
    pub grandmaster: ClockId,
    pub steps_removed: u16,
    pub time_source: u8,
}

impl Announce {
    /// Parses the body that follows the common header. `None` if the
    /// message is short.
    pub fn parse(msg: &[u8]) -> Option<Announce> {
        // 34 header + 10 originTimestamp + 20 announce fields.
        if msg.len() < 64 {
            return None;
        }
        let b = &msg[HEADER_LEN + 10..];
        let mut gm = [0u8; 8];
        gm.copy_from_slice(&b[9..17]);
        Some(Announce {
            current_utc_offset: i16::from_be_bytes([b[0], b[1]]),
            priority1: b[3],
            clock_class: b[4],
            clock_accuracy: b[5],
            offset_scaled_log_variance: u16::from_be_bytes([b[6], b[7]]),
            priority2: b[8],
            grandmaster: ClockId(gm),
            steps_removed: u16::from_be_bytes([b[17], b[18]]),
            time_source: b[19],
        })
    }

    /// What `clockClass` says about traceability (IEEE 1588 Table 5).
    pub fn clock_class_name(&self) -> &'static str {
        match self.clock_class {
            6 => "locked to primary reference (PTP timescale)",
            7 => "holdover from primary reference",
            13 => "locked to application-specific reference (ARB)",
            14 => "holdover from application-specific reference",
            52 | 187 => "holdover out of spec, degraded A",
            58 | 193 => "holdover out of spec, degraded B",
            248 => "default — not traceable to any reference",
            255 => "slave-only",
            _ => "reserved/profile-specific",
        }
    }

    /// `clockAccuracy` as the bound it encodes (Table 6).
    pub fn clock_accuracy_name(&self) -> &'static str {
        match self.clock_accuracy {
            0x20 => "25 ns",
            0x21 => "100 ns",
            0x22 => "250 ns",
            0x23 => "1 us",
            0x24 => "2.5 us",
            0x25 => "10 us",
            0x26 => "25 us",
            0x27 => "100 us",
            0x28 => "250 us",
            0x29 => "1 ms",
            0x2A => "2.5 ms",
            0x2B => "10 ms",
            0x2C => "25 ms",
            0x2D => "100 ms",
            0x2E => "250 ms",
            0x2F => "1 s",
            0x30 => "10 s",
            0x31 => "worse than 10 s",
            0xFE => "unknown",
            _ => "reserved",
        }
    }

    /// `timeSource` (Table 7).
    pub fn time_source_name(&self) -> &'static str {
        match self.time_source {
            0x10 => "atomic clock",
            0x20 => "GPS",
            0x30 => "terrestrial radio",
            0x40 => "PTP",
            0x50 => "NTP",
            0x60 => "hand set",
            0x90 => "other",
            0xA0 => "internal oscillator",
            _ => "reserved",
        }
    }

    fn to_json(self) -> Json {
        Json::obj([
            ("grandmaster", Json::str(self.grandmaster.to_string())),
            ("priority1", Json::Int(self.priority1 as i64)),
            ("priority2", Json::Int(self.priority2 as i64)),
            ("clock_class", Json::Int(self.clock_class as i64)),
            ("clock_class_meaning", Json::str(self.clock_class_name())),
            ("clock_accuracy", Json::Int(self.clock_accuracy as i64)),
            (
                "clock_accuracy_meaning",
                Json::str(self.clock_accuracy_name()),
            ),
            (
                "offset_scaled_log_variance",
                Json::Int(self.offset_scaled_log_variance as i64),
            ),
            ("steps_removed", Json::Int(self.steps_removed as i64)),
            ("time_source", Json::Int(self.time_source as i64)),
            ("time_source_meaning", Json::str(self.time_source_name())),
            (
                "current_utc_offset",
                Json::Int(self.current_utc_offset as i64),
            ),
        ])
    }
}

/// Which clock the caller's `local_ns` readings came from — it decides
/// whether an absolute offset can be stated at all.
#[derive(Debug, Clone)]
pub struct LocalClock {
    /// How the report names it, e.g. `SCM_TIMESTAMP_MONOTONIC (mach)`.
    pub name: String,
    /// `(local_ns, unix_ns)` read close together, when the caller can
    /// relate its local clock to the Unix epoch. Without it the analysis
    /// reports rate only, which is the honest answer for a clock whose
    /// epoch is process start.
    pub unix_anchor: Option<(f64, f64)>,
}

/// One PTP port heard on the wire, with everything observed about it.
#[derive(Debug, Clone)]
pub struct SourceStats {
    pub clock: ClockId,
    pub port: u16,
    pub addresses: Vec<Ipv4Addr>,
    pub domains: Vec<u8>,
    pub counts: Vec<(MessageType, u64)>,
    pub first_local_ns: f64,
    pub last_local_ns: f64,
    /// Latest `logMessageInterval` seen per message type.
    pub log_intervals: Vec<(MessageType, i8)>,
    pub two_step: bool,
    /// Flag names seen set on any message from this port.
    pub flags_seen: Vec<&'static str>,
    pub corrections_nonzero: u64,
    pub correction_max_abs_ns: f64,
    /// Sequence-id discontinuities per message type: a resend, a reset or
    /// a packet we lost.
    pub sequence_gaps: u64,
    pub latest_announce: Option<Announce>,
    /// How many distinct Announce data sets this port sent — more than one
    /// means the grandmaster or its quality changed mid-run.
    pub announce_variants: usize,
}

impl SourceStats {
    fn total(&self) -> u64 {
        self.counts.iter().map(|(_, n)| *n).sum()
    }

    /// How many messages of one type this port sent.
    pub fn count_of(&self, kind: MessageType) -> u64 {
        self.counts
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    /// Messages of one type per second, over this port's own window.
    pub fn rate_per_s(&self, kind: MessageType) -> f64 {
        let span = (self.last_local_ns - self.first_local_ns) / 1e9;
        if span <= 0.0 {
            return f64::NAN;
        }
        self.count_of(kind) as f64 / span
    }

    fn to_json(&self) -> Json {
        Json::obj([
            ("clock_identity", Json::str(self.clock.to_string())),
            (
                "derived_mac",
                self.clock.mac().map(Json::str).unwrap_or(Json::Null),
            ),
            ("port_number", Json::Int(self.port as i64)),
            (
                "addresses",
                Json::Arr(
                    self.addresses
                        .iter()
                        .map(|a| Json::str(a.to_string()))
                        .collect(),
                ),
            ),
            (
                "domains",
                Json::Arr(self.domains.iter().map(|d| Json::Int(*d as i64)).collect()),
            ),
            (
                "messages",
                Json::Obj(
                    self.counts
                        .iter()
                        .map(|(k, n)| {
                            (
                                k.name(),
                                Json::obj([
                                    ("count", Json::Int(*n as i64)),
                                    ("per_second", Json::num(self.rate_per_s(*k))),
                                ]),
                            )
                        })
                        .collect(),
                ),
            ),
            (
                "log_message_intervals",
                Json::Obj(
                    self.log_intervals
                        .iter()
                        .map(|(k, v)| (k.name(), Json::Int(*v as i64)))
                        .collect(),
                ),
            ),
            ("two_step", Json::Bool(self.two_step)),
            (
                "flags_seen",
                Json::Arr(self.flags_seen.iter().map(|f| Json::str(*f)).collect()),
            ),
            (
                "correction_field",
                Json::obj([
                    (
                        "nonzero_messages",
                        Json::Int(self.corrections_nonzero as i64),
                    ),
                    ("max_abs_ns", Json::num(self.correction_max_abs_ns)),
                ]),
            ),
            ("sequence_gaps", Json::Int(self.sequence_gaps as i64)),
            (
                "announce_variants",
                Json::Int(self.announce_variants as i64),
            ),
            (
                "announce",
                self.latest_announce
                    .map(Announce::to_json)
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

/// A straight line fitted to (local time, offset) pairs.
#[derive(Debug, Clone, PartialEq)]
pub struct Fit {
    pub n: usize,
    pub span_secs: f64,
    /// Frequency error of the master's clock relative to ours: positive
    /// means the master's seconds are longer than ours (our clock runs
    /// fast).
    pub ppm: f64,
    /// Offset at the first sample, in nanoseconds, relative to the first
    /// sample's own offset — always 0 for the raw fit; kept so the JSON
    /// carries the intercept the residuals are measured from.
    pub intercept_ns: f64,
    /// Signed residuals about the fitted line: what a servo would still
    /// have to chase after perfect frequency correction.
    pub residuals: Option<Summary>,
}

impl Fit {
    /// Least squares of `offset_ns` against `local_ns`, both relative to
    /// their own first sample. `None` for fewer than two points or a
    /// degenerate x-span.
    fn of(points: &[(f64, f64)]) -> Option<Fit> {
        if points.len() < 2 {
            return None;
        }
        let n = points.len() as f64;
        let x0 = points[0].0;
        let xs: Vec<f64> = points.iter().map(|(x, _)| x - x0).collect();
        let ys: Vec<f64> = points.iter().map(|(_, y)| *y).collect();
        let mean_x = xs.iter().sum::<f64>() / n;
        let mean_y = ys.iter().sum::<f64>() / n;
        let mut sxx = 0.0;
        let mut sxy = 0.0;
        for (x, y) in xs.iter().zip(ys.iter()) {
            sxx += (x - mean_x) * (x - mean_x);
            sxy += (x - mean_x) * (y - mean_y);
        }
        if sxx <= 0.0 {
            return None;
        }
        let slope = sxy / sxx;
        let intercept = mean_y - slope * mean_x;
        let mut residuals: Vec<f64> = xs
            .iter()
            .zip(ys.iter())
            .map(|(x, y)| y - (intercept + slope * x))
            .collect();
        Some(Fit {
            n: points.len(),
            span_secs: (xs[xs.len() - 1] - xs[0]) / 1e9,
            // slope is ns of offset per ns of local time — dimensionless,
            // so parts per million is a factor of 1e6.
            ppm: slope * 1e6,
            intercept_ns: intercept,
            residuals: Summary::of(&mut residuals),
        })
    }

    fn to_json(&self) -> Json {
        Json::obj([
            ("n", Json::Int(self.n as i64)),
            ("span_secs", Json::num(self.span_secs)),
            ("ppm", Json::num(self.ppm)),
            ("intercept_ns", Json::num(self.intercept_ns)),
            (
                "residual_ns",
                self.residuals
                    .as_ref()
                    .map(Summary::to_json)
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

/// The clock comparison for one master.
#[derive(Debug, Clone)]
pub struct ClockTrack {
    pub master: ClockId,
    pub samples: usize,
    /// Syncs whose Follow_Up never arrived (two-step masters only).
    pub unmatched_syncs: usize,
    /// Fit through every sample.
    pub raw: Option<Fit>,
    /// Fit through the least-delayed sample of each one-second window —
    /// the standard defence against queuing delay, and the number a real
    /// client's servo would see.
    pub min_filtered: Option<Fit>,
    /// Per-interval error: master's inter-Sync gap minus ours. This is the
    /// arrival jitter (PDV) that bounds any software client.
    pub interval_error_ns: Option<Summary>,
    /// Measured inter-arrival spacing of Syncs, for comparison with the
    /// advertised `logMessageInterval`.
    pub arrival_interval_ns: Option<Summary>,
    /// Master time minus our time at the first and last sample, when the
    /// caller could anchor its clock to the Unix epoch. Contains one
    /// uncorrected one-way path delay — see the module docs.
    pub absolute_offset_ns: Option<(f64, f64)>,
}

impl ClockTrack {
    fn to_json(&self) -> Json {
        Json::obj([
            ("master", Json::str(self.master.to_string())),
            ("samples", Json::Int(self.samples as i64)),
            ("unmatched_syncs", Json::Int(self.unmatched_syncs as i64)),
            (
                "raw_fit",
                self.raw.as_ref().map(Fit::to_json).unwrap_or(Json::Null),
            ),
            (
                "min_filtered_fit",
                self.min_filtered
                    .as_ref()
                    .map(Fit::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "interval_error_ns",
                self.interval_error_ns
                    .as_ref()
                    .map(Summary::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "arrival_interval_ns",
                self.arrival_interval_ns
                    .as_ref()
                    .map(Summary::to_json)
                    .unwrap_or(Json::Null),
            ),
            (
                "absolute_offset_ns",
                match self.absolute_offset_ns {
                    Some((first, last)) => Json::obj([
                        ("first_sample", Json::num(first)),
                        ("last_sample", Json::num(last)),
                    ]),
                    None => Json::Null,
                },
            ),
        ])
    }
}

/// Everything one run observed.
#[derive(Debug, Clone)]
pub struct Analysis {
    pub local_clock: LocalClock,
    pub messages_seen: u64,
    pub messages_parsed: u64,
    pub messages_rejected: u64,
    pub domains_seen: Vec<u8>,
    pub sources: Vec<SourceStats>,
    pub track: Option<ClockTrack>,
    pub span_secs: f64,
}

/// Streaming ingest: feed it every PTP message, live or from a file.
pub struct Analyzer {
    domain_filter: Option<u8>,
    seen: u64,
    parsed: u64,
    rejected: u64,
    sources: Vec<Source>,
    local_clock: LocalClock,
    first_local_ns: Option<f64>,
    last_local_ns: f64,
}

/// Per-source accumulation, in a shape that is cheap to update.
struct Source {
    clock: ClockId,
    port: u16,
    addresses: Vec<Ipv4Addr>,
    domains: Vec<u8>,
    counts: HashMap<MessageType, u64>,
    log_intervals: HashMap<MessageType, i8>,
    last_sequence: HashMap<MessageType, u16>,
    sequence_gaps: u64,
    first_local_ns: f64,
    last_local_ns: f64,
    two_step: bool,
    flags_seen: Vec<&'static str>,
    corrections_nonzero: u64,
    correction_max_abs_ns: f64,
    announces: Vec<Announce>,
    /// (local receive ns, master origin ns *relative to this source's
    /// first sample*) for each usable Sync. Relative because a real
    /// grandmaster's origin timestamp is ~1.8e18 ns, well past the 2^53
    /// where `f64` stops counting nanoseconds exactly — the subtraction
    /// happens in `i128`, before any float sees it.
    samples: Vec<(f64, f64)>,
    /// The origin timestamp `samples` is relative to.
    first_master_ns: Option<i128>,
    /// Two-step masters: Sync receive times awaiting their Follow_Up.
    pending_sync: HashMap<u16, f64>,
    unmatched_syncs: usize,
}

impl Analyzer {
    /// `domain` limits the analysis to one PTP domain; `None` accepts all
    /// of them (and the report says which were seen).
    pub fn new(domain: Option<u8>, local_clock: LocalClock) -> Analyzer {
        Analyzer {
            domain_filter: domain,
            seen: 0,
            parsed: 0,
            rejected: 0,
            sources: Vec::new(),
            local_clock,
            first_local_ns: None,
            last_local_ns: 0.0,
        }
    }

    /// Observes one PTP message received at `local_ns` from `from`.
    pub fn observe(&mut self, local_ns: f64, from: Ipv4Addr, msg: &[u8]) {
        self.seen += 1;
        let Some(header) = Header::parse(msg) else {
            self.rejected += 1;
            return;
        };
        if let Some(domain) = self.domain_filter {
            if header.domain != domain {
                self.rejected += 1;
                return;
            }
        }
        self.parsed += 1;
        self.first_local_ns.get_or_insert(local_ns);
        self.last_local_ns = local_ns;

        let idx = match self
            .sources
            .iter()
            .position(|s| s.clock == header.source_clock && s.port == header.source_port)
        {
            Some(i) => i,
            None => {
                self.sources.push(Source::new(&header, local_ns));
                self.sources.len() - 1
            }
        };
        self.sources[idx].observe(local_ns, from, &header, msg);
    }

    /// Closes the run and computes the fits.
    pub fn finish(self) -> Analysis {
        let mut domains: Vec<u8> = self
            .sources
            .iter()
            .flat_map(|s| s.domains.iter().copied())
            .collect();
        domains.sort_unstable();
        domains.dedup();

        // The master, for the clock comparison, is whichever port supplied
        // the most usable Sync samples — an observation, not an election.
        let track = self
            .sources
            .iter()
            .max_by_key(|s| s.samples.len())
            .filter(|s| s.samples.len() >= 2)
            .map(|s| s.track(&self.local_clock));

        let span_secs = match self.first_local_ns {
            Some(first) => (self.last_local_ns - first) / 1e9,
            None => 0.0,
        };
        let mut sources: Vec<SourceStats> = self.sources.iter().map(Source::finish).collect();
        sources.sort_by_key(|s| std::cmp::Reverse(s.total()));

        Analysis {
            local_clock: self.local_clock,
            messages_seen: self.seen,
            messages_parsed: self.parsed,
            messages_rejected: self.rejected,
            domains_seen: domains,
            sources,
            track,
            span_secs,
        }
    }
}

impl Source {
    fn new(header: &Header, local_ns: f64) -> Source {
        Source {
            clock: header.source_clock,
            port: header.source_port,
            addresses: Vec::new(),
            domains: Vec::new(),
            counts: HashMap::new(),
            log_intervals: HashMap::new(),
            last_sequence: HashMap::new(),
            sequence_gaps: 0,
            first_local_ns: local_ns,
            last_local_ns: local_ns,
            two_step: false,
            flags_seen: Vec::new(),
            corrections_nonzero: 0,
            correction_max_abs_ns: 0.0,
            announces: Vec::new(),
            samples: Vec::new(),
            first_master_ns: None,
            pending_sync: HashMap::new(),
            unmatched_syncs: 0,
        }
    }

    fn observe(&mut self, local_ns: f64, from: Ipv4Addr, header: &Header, msg: &[u8]) {
        self.last_local_ns = local_ns;
        if !from.is_unspecified() && !self.addresses.contains(&from) {
            self.addresses.push(from);
        }
        if !self.domains.contains(&header.domain) {
            self.domains.push(header.domain);
        }
        *self.counts.entry(header.message_type).or_insert(0) += 1;
        self.log_intervals
            .insert(header.message_type, header.log_message_interval);
        for name in header.flags.names() {
            if !self.flags_seen.contains(&name) {
                self.flags_seen.push(name);
            }
        }
        if header.flags.two_step() {
            self.two_step = true;
        }
        if header.correction_ns != 0.0 {
            self.corrections_nonzero += 1;
            self.correction_max_abs_ns = self.correction_max_abs_ns.max(header.correction_ns.abs());
        }
        if let Some(prev) = self
            .last_sequence
            .insert(header.message_type, header.sequence_id)
        {
            if header.sequence_id != prev.wrapping_add(1) {
                self.sequence_gaps += 1;
            }
        }

        match header.message_type {
            MessageType::Announce => {
                if let Some(announce) = Announce::parse(msg) {
                    if !self.announces.contains(&announce) {
                        self.announces.push(announce);
                    }
                }
            }
            MessageType::Sync => {
                if header.flags.two_step() {
                    // The origin timestamp is coming in a Follow_Up; what
                    // matters from the Sync is when *we* saw it.
                    self.pending_sync.insert(header.sequence_id, local_ns);
                } else if let Some(ts) = leading_timestamp(msg, header) {
                    // One-step: the master stamped it on the way out, and
                    // any transparent clock in the path added its residence
                    // time to correctionField — subtracting it puts the
                    // sample back on the master's own timeline.
                    self.push_sample(local_ns, ts, header.correction_ns);
                }
            }
            MessageType::FollowUp => {
                if let (Some(sync_local), Some(ts)) = (
                    self.pending_sync.remove(&header.sequence_id),
                    leading_timestamp(msg, header),
                ) {
                    self.push_sample(sync_local, ts, header.correction_ns);
                }
            }
            _ => {}
        }
    }

    /// Records one paired (our receive instant, master origin instant).
    /// The master side is stored relative to this source's first sample —
    /// see [`Source::first_master_ns`].
    fn push_sample(&mut self, local_ns: f64, ts: PtpTimestamp, correction_ns: f64) {
        let absolute = ts.to_ns() as i128;
        let base = *self.first_master_ns.get_or_insert(absolute);
        self.samples
            .push((local_ns, (absolute - base) as f64 + correction_ns));
    }

    /// Offset series: master time minus our time, both relative to the
    /// first sample so the difference of two large epochs never has to fit
    /// in an `f64` mantissa.
    fn offsets(&self) -> Vec<(f64, f64)> {
        let (l0, m0) = self.samples[0];
        self.samples
            .iter()
            .map(|(l, m)| (*l, (m - m0) - (l - l0)))
            .collect()
    }

    fn track(&self, local: &LocalClock) -> ClockTrack {
        let offsets = self.offsets();
        let raw = Fit::of(&offsets);

        // One point per second: the smallest offset in the window is the
        // packet that queued least.
        let mut min_filtered_points: Vec<(f64, f64)> = Vec::new();
        let start = offsets[0].0;
        let mut window_start = start;
        let mut best: Option<(f64, f64)> = None;
        for (x, y) in offsets.iter().copied() {
            if x - window_start >= 1e9 {
                if let Some(point) = best.take() {
                    min_filtered_points.push(point);
                }
                window_start = x;
            }
            match best {
                Some((_, by)) if by <= y => {}
                _ => best = Some((x, y)),
            }
        }
        if let Some(point) = best {
            min_filtered_points.push(point);
        }

        let mut interval_error: Vec<f64> = Vec::new();
        let mut arrival: Vec<f64> = Vec::new();
        for pair in self.samples.windows(2) {
            let (l0, m0) = pair[0];
            let (l1, m1) = pair[1];
            arrival.push(l1 - l0);
            interval_error.push((m1 - m0) - (l1 - l0));
        }

        // Absolute offset is only ever quoted to microseconds — it
        // carries a whole one-way path delay — so the ~256 ns granularity
        // `f64` has left at 1.8e18 costs nothing here.
        let base = self.first_master_ns.unwrap_or(0) as f64;
        let absolute = local.unix_anchor.map(|(anchor_local, anchor_unix)| {
            let at = |(l, m): (f64, f64)| (base + m) - (anchor_unix + (l - anchor_local));
            (
                at(self.samples[0]),
                at(self.samples[self.samples.len() - 1]),
            )
        });

        ClockTrack {
            master: self.clock,
            samples: self.samples.len(),
            unmatched_syncs: self.unmatched_syncs + self.pending_sync.len(),
            raw,
            min_filtered: Fit::of(&min_filtered_points),
            interval_error_ns: Summary::of(&mut interval_error),
            arrival_interval_ns: Summary::of(&mut arrival),
            absolute_offset_ns: absolute,
        }
    }

    fn finish(&self) -> SourceStats {
        let mut counts: Vec<(MessageType, u64)> =
            self.counts.iter().map(|(k, v)| (*k, *v)).collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut log_intervals: Vec<(MessageType, i8)> =
            self.log_intervals.iter().map(|(k, v)| (*k, *v)).collect();
        log_intervals.sort_by_key(|(k, _)| *k);
        let mut domains = self.domains.clone();
        domains.sort_unstable();
        SourceStats {
            clock: self.clock,
            port: self.port,
            addresses: self.addresses.clone(),
            domains,
            counts,
            first_local_ns: self.first_local_ns,
            last_local_ns: self.last_local_ns,
            log_intervals,
            two_step: self.two_step,
            flags_seen: self.flags_seen.clone(),
            corrections_nonzero: self.corrections_nonzero,
            correction_max_abs_ns: self.correction_max_abs_ns,
            sequence_gaps: self.sequence_gaps,
            latest_announce: self.announces.last().copied(),
            announce_variants: self.announces.len(),
        }
    }
}

impl Analysis {
    pub fn to_json(&self) -> Json {
        Json::obj([
            (
                "local_clock",
                Json::obj([
                    ("name", Json::str(self.local_clock.name.clone())),
                    (
                        "unix_anchored",
                        Json::Bool(self.local_clock.unix_anchor.is_some()),
                    ),
                ]),
            ),
            ("span_secs", Json::num(self.span_secs)),
            ("messages_seen", Json::Int(self.messages_seen as i64)),
            ("messages_parsed", Json::Int(self.messages_parsed as i64)),
            (
                "messages_rejected",
                Json::Int(self.messages_rejected as i64),
            ),
            (
                "domains_seen",
                Json::Arr(
                    self.domains_seen
                        .iter()
                        .map(|d| Json::Int(*d as i64))
                        .collect(),
                ),
            ),
            (
                "sources",
                Json::Arr(self.sources.iter().map(SourceStats::to_json).collect()),
            ),
            (
                "clock_track",
                self.track
                    .as_ref()
                    .map(ClockTrack::to_json)
                    .unwrap_or(Json::Null),
            ),
        ])
    }

    /// The human-readable report.
    pub fn render_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();

        let _ = writeln!(out, "PTP traffic");
        let _ = writeln!(
            out,
            "  window          {:.1} s, {} messages ({} parsed, {} rejected)",
            self.span_secs, self.messages_seen, self.messages_parsed, self.messages_rejected
        );
        let _ = writeln!(
            out,
            "  domains seen    {}{}",
            if self.domains_seen.is_empty() {
                "none".to_string()
            } else {
                self.domains_seen
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            if self.domains_seen.contains(&SMPTE_DEFAULT_DOMAIN) {
                "   (127 is the SMPTE ST 2059-2 default domain)"
            } else {
                ""
            }
        );
        let _ = writeln!(out, "  local clock     {}", self.local_clock.name);
        let _ = writeln!(out);

        if self.sources.is_empty() {
            let _ = writeln!(out, "No PTP sources heard.");
            return out;
        }

        for source in &self.sources {
            let _ = writeln!(out, "Source {} port {}", source.clock, source.port);
            if let Some(mac) = source.clock.mac() {
                let _ = writeln!(out, "  derived MAC     {mac}");
            }
            let _ = writeln!(
                out,
                "  addresses       {}",
                source
                    .addresses
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            for (kind, count) in &source.counts {
                let interval = source
                    .log_intervals
                    .iter()
                    .find(|(k, _)| k == kind)
                    .map(|(_, v)| match log_interval_secs(*v) {
                        Some(secs) => format!("2^{v} s = {secs:.3} s"),
                        None => "unspecified".to_string(),
                    })
                    .unwrap_or_else(|| "-".to_string());
                let _ = writeln!(
                    out,
                    "  {:<22} {:>6}  {:>6.2}/s  advertised {}",
                    kind.name(),
                    count,
                    source.rate_per_s(*kind),
                    interval
                );
            }
            let _ = writeln!(
                out,
                "  flags           {}",
                if source.flags_seen.is_empty() {
                    "none set".to_string()
                } else {
                    source.flags_seen.join(", ")
                }
            );
            let _ = writeln!(
                out,
                "  step mode       {}",
                if source.two_step {
                    "two-step"
                } else {
                    "one-step"
                }
            );
            let _ = writeln!(
                out,
                "  correctionField {} non-zero (max {})   <- non-zero means a transparent clock is in the path",
                source.corrections_nonzero,
                fmt_ns(source.correction_max_abs_ns)
            );
            let _ = writeln!(out, "  sequence gaps   {}", source.sequence_gaps);
            if let Some(a) = source.latest_announce {
                let _ = writeln!(
                    out,
                    "  grandmaster     {} (steps removed {})",
                    a.grandmaster, a.steps_removed
                );
                let _ = writeln!(
                    out,
                    "  BMCA data set   priority1 {}, clockClass {} ({}), accuracy 0x{:02x} ({}), variance 0x{:04x}, priority2 {}",
                    a.priority1,
                    a.clock_class,
                    a.clock_class_name(),
                    a.clock_accuracy,
                    a.clock_accuracy_name(),
                    a.offset_scaled_log_variance,
                    a.priority2
                );
                let _ = writeln!(
                    out,
                    "  time source     0x{:02x} ({}), currentUtcOffset {}",
                    a.time_source,
                    a.time_source_name(),
                    a.current_utc_offset
                );
                if source.announce_variants > 1 {
                    let _ = writeln!(
                        out,
                        "  NOTE            {} distinct Announce data sets in this window — the master or its quality changed",
                        source.announce_variants
                    );
                }
            }
            let _ = writeln!(out);
        }

        match &self.track {
            None => {
                let _ = writeln!(
                    out,
                    "Clock comparison: not enough Sync messages to fit a rate."
                );
            }
            Some(track) => {
                let _ = writeln!(out, "Clock comparison vs {}", track.master);
                let _ = writeln!(
                    out,
                    "  samples         {} Sync ({} unmatched)",
                    track.samples, track.unmatched_syncs
                );
                if let Some(summary) = &track.arrival_interval_ns {
                    let _ = writeln!(out, "  arrival spacing {}", summary.render_ns());
                }
                if let Some(summary) = &track.interval_error_ns {
                    let _ = writeln!(
                        out,
                        "  PDV per Sync    {}   <- master's gap minus ours; the floor any client must filter",
                        summary.render_ns()
                    );
                }
                if let Some(fit) = &track.raw {
                    let _ = writeln!(
                        out,
                        "  frequency       {:+.3} ppm over {:.1} s ({} samples, all)",
                        fit.ppm, fit.span_secs, fit.n
                    );
                    if let Some(res) = &fit.residuals {
                        let _ = writeln!(out, "  residual        {}", res.render_ns());
                    }
                }
                if let Some(fit) = &track.min_filtered {
                    let _ = writeln!(
                        out,
                        "  frequency       {:+.3} ppm over {:.1} s ({} samples, 1 s min-filtered)",
                        fit.ppm, fit.span_secs, fit.n
                    );
                    if let Some(res) = &fit.residuals {
                        let _ = writeln!(out, "  wander          {}", res.render_ns());
                    }
                }
                let _ = writeln!(
                    out,
                    "  sign            positive ppm = the master's second is longer than ours (our clock runs fast)"
                );
                match track.absolute_offset_ns {
                    Some((first, last)) => {
                        let _ = writeln!(
                            out,
                            "  absolute offset {} -> {} (master minus us; includes one uncorrected one-way delay)",
                            fmt_ns(first),
                            fmt_ns(last)
                        );
                    }
                    None => {
                        let _ = writeln!(
                            out,
                            "  absolute offset not stated — this local clock has no epoch to compare against"
                        );
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-step Sync from the Blackmagic converter, byte for byte as
    /// `fixtures/bmd_ptp_60s.pcap` carries it.
    fn sync_message(seq: u16, seconds: u64, nanos: u32) -> Vec<u8> {
        let mut m = vec![0u8; 44];
        m[0] = 0x00; // Sync
        m[1] = 0x02; // PTPv2
        m[2..4].copy_from_slice(&44u16.to_be_bytes());
        m[4] = SMPTE_DEFAULT_DOMAIN;
        m[20..28].copy_from_slice(&[0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74]);
        m[28..30].copy_from_slice(&1u16.to_be_bytes());
        m[30..32].copy_from_slice(&seq.to_be_bytes());
        m[33] = 253u8 as i8 as u8; // logMessageInterval -3 => 8/s
        m[34..40].copy_from_slice(&seconds.to_be_bytes()[2..8]);
        m[40..44].copy_from_slice(&nanos.to_be_bytes());
        m
    }

    fn announce_message(seq: u16) -> Vec<u8> {
        let mut m = vec![0u8; 64];
        m[0] = 0x0B; // Announce
        m[1] = 0x02;
        m[2..4].copy_from_slice(&64u16.to_be_bytes());
        m[4] = SMPTE_DEFAULT_DOMAIN;
        m[20..28].copy_from_slice(&[0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74]);
        m[28..30].copy_from_slice(&1u16.to_be_bytes());
        m[30..32].copy_from_slice(&seq.to_be_bytes());
        m[32] = 5; // controlField "other"
        m[33] = 254u8 as i8 as u8; // -2 => 4/s
        m[44..46].copy_from_slice(&37i16.to_be_bytes()); // currentUtcOffset
        m[47] = 127; // priority1
        m[48] = 248; // clockClass
        m[49] = 0xFE; // accuracy unknown
        m[50..52].copy_from_slice(&0xFFFFu16.to_be_bytes());
        m[52] = 128; // priority2
        m[53..61].copy_from_slice(&[0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74]);
        m[61..63].copy_from_slice(&0u16.to_be_bytes()); // stepsRemoved
        m[63] = 0xA0; // internal oscillator
        m
    }

    #[test]
    fn a_sync_header_parses() {
        let h = Header::parse(&sync_message(7, 32_421, 375_000_415)).expect("valid header");
        assert_eq!(h.message_type, MessageType::Sync);
        assert_eq!(h.version, 2);
        assert_eq!(h.domain, SMPTE_DEFAULT_DOMAIN);
        assert_eq!(h.sequence_id, 7);
        assert_eq!(h.log_message_interval, -3);
        assert_eq!(log_interval_secs(h.log_message_interval), Some(0.125));
        assert_eq!(h.source_clock.to_string(), "7c:2e:0d:ff:fe:1b:a4:74");
        assert_eq!(h.source_clock.mac().as_deref(), Some("7c:2e:0d:1b:a4:74"));
    }

    #[test]
    fn a_short_or_non_v2_message_is_a_none_not_a_panic() {
        assert!(Header::parse(&[]).is_none());
        assert!(Header::parse(&[0u8; HEADER_LEN - 1]).is_none());
        let mut v1 = sync_message(1, 0, 0);
        v1[1] = 0x01;
        assert!(Header::parse(&v1).is_none());
        // Truncated body: the header still parses, the timestamp does not.
        let short = &sync_message(1, 5, 6)[..HEADER_LEN + 4];
        let h = Header::parse(short).expect("header is intact");
        assert!(leading_timestamp(short, &h).is_none());
    }

    #[test]
    fn the_origin_timestamp_is_48_bit_seconds_plus_nanos() {
        let m = sync_message(1, 32_421, 375_000_415);
        let h = Header::parse(&m).expect("valid");
        let ts = leading_timestamp(&m, &h).expect("sync carries one");
        assert_eq!(ts.seconds, 32_421);
        assert_eq!(ts.nanos, 375_000_415);
        assert_eq!(ts.to_ns(), 32_421_375_000_415);
    }

    #[test]
    fn the_correction_field_is_signed_and_scaled_by_2_pow_16() {
        let mut m = sync_message(1, 0, 0);
        m[8..16].copy_from_slice(&((-3i64) * 65_536).to_be_bytes());
        let h = Header::parse(&m).expect("valid");
        assert_eq!(h.correction_ns, -3.0);
        m[8..16].copy_from_slice(&(1500i64 * 65_536).to_be_bytes());
        assert_eq!(Header::parse(&m).expect("valid").correction_ns, 1500.0);
    }

    #[test]
    fn flags_decode_to_their_names() {
        let f = Flags(0x0208); // twoStep + ptpTimescale
        assert!(f.two_step());
        assert!(f.ptp_timescale());
        assert!(!f.unicast());
        assert_eq!(f.names(), vec!["twoStep", "ptpTimescale"]);
        assert!(Flags(0).names().is_empty());
    }

    #[test]
    fn an_announce_body_parses_into_the_bmca_data_set() {
        let a = Announce::parse(&announce_message(3)).expect("valid announce");
        assert_eq!(a.priority1, 127);
        assert_eq!(a.priority2, 128);
        assert_eq!(a.clock_class, 248);
        assert_eq!(
            a.clock_class_name(),
            "default — not traceable to any reference"
        );
        assert_eq!(a.clock_accuracy_name(), "unknown");
        assert_eq!(a.time_source_name(), "internal oscillator");
        assert_eq!(a.steps_removed, 0);
        assert_eq!(a.current_utc_offset, 37);
        assert_eq!(a.grandmaster.to_string(), "7c:2e:0d:ff:fe:1b:a4:74");
    }

    /// A master whose seconds are 10 ppm longer than ours must come back as
    /// +10 ppm, and the residual must be the injected jitter, not the ramp.
    #[test]
    fn a_synthetic_10ppm_master_is_measured_at_10ppm() {
        let src = Ipv4Addr::new(10, 0, 0, 2);
        let mut analyzer = Analyzer::new(
            Some(SMPTE_DEFAULT_DOMAIN),
            LocalClock {
                name: "test".to_string(),
                unix_anchor: None,
            },
        );
        // 8 Sync/s for 30 s, master time advancing 1.00001 ns per local ns.
        for i in 0..240u64 {
            let local_ns = i as f64 * 125_000_000.0;
            let master_ns = 1_000_000_000_000.0 + local_ns * 1.000_01;
            let seconds = (master_ns / 1e9) as u64;
            let nanos = (master_ns - seconds as f64 * 1e9) as u32;
            analyzer.observe(local_ns, src, &sync_message(i as u16, seconds, nanos));
        }
        let analysis = analyzer.finish();
        let track = analysis.track.expect("a master was tracked");
        assert_eq!(track.samples, 240);
        let fit = track.raw.expect("enough samples to fit");
        assert!(
            (fit.ppm - 10.0).abs() < 0.01,
            "expected +10 ppm, measured {}",
            fit.ppm
        );
        // Residuals are only the nanosecond rounding of the synthetic
        // timestamps, so well under a microsecond.
        let residuals = fit.residuals.expect("residuals exist");
        assert!(residuals.max.abs() < 1_000.0, "residual {}", residuals.max);
    }

    #[test]
    fn a_two_step_master_pairs_follow_ups_with_their_sync_arrival() {
        let src = Ipv4Addr::new(10, 0, 0, 9);
        let mut analyzer = Analyzer::new(
            None,
            LocalClock {
                name: "test".to_string(),
                unix_anchor: None,
            },
        );
        for i in 0..10u64 {
            let local_ns = i as f64 * 125_000_000.0;
            let mut sync = sync_message(i as u16, 100 + i, 0);
            sync[6] = 0x02; // twoStep
            analyzer.observe(local_ns, src, &sync);
            // Follow_Up arrives late and carries the real origin.
            let mut follow = sync_message(i as u16, 100 + i, 500);
            follow[0] = 0x08;
            follow[6] = 0x02;
            analyzer.observe(local_ns + 3_000_000.0, src, &follow);
        }
        let analysis = analyzer.finish();
        let track = analysis.track.expect("tracked");
        assert_eq!(track.samples, 10);
        assert_eq!(track.unmatched_syncs, 0);
        let source = &analysis.sources[0];
        assert!(source.two_step);
        assert_eq!(source.count_of(MessageType::FollowUp), 10);
    }

    #[test]
    fn messages_outside_the_domain_filter_are_rejected() {
        let src = Ipv4Addr::new(10, 0, 0, 2);
        let mut analyzer = Analyzer::new(
            Some(0),
            LocalClock {
                name: "test".to_string(),
                unix_anchor: None,
            },
        );
        analyzer.observe(0.0, src, &sync_message(1, 1, 0));
        analyzer.observe(1.0, src, &announce_message(1));
        let analysis = analyzer.finish();
        assert_eq!(analysis.messages_seen, 2);
        assert_eq!(analysis.messages_parsed, 0);
        assert_eq!(analysis.messages_rejected, 2);
        assert!(analysis.sources.is_empty());
    }

    #[test]
    fn sequence_gaps_and_correction_fields_are_counted() {
        let src = Ipv4Addr::new(10, 0, 0, 2);
        let mut analyzer = Analyzer::new(
            None,
            LocalClock {
                name: "test".to_string(),
                unix_anchor: None,
            },
        );
        for (i, seq) in [1u16, 2, 4, 5].iter().enumerate() {
            let mut m = sync_message(*seq, 10 + i as u64, 0);
            if i == 3 {
                m[8..16].copy_from_slice(&(700i64 * 65_536).to_be_bytes());
            }
            analyzer.observe(i as f64 * 125_000_000.0, src, &m);
        }
        let analysis = analyzer.finish();
        let source = &analysis.sources[0];
        assert_eq!(source.sequence_gaps, 1);
        assert_eq!(source.corrections_nonzero, 1);
        assert_eq!(source.correction_max_abs_ns, 700.0);
    }

    #[test]
    fn an_empty_run_reports_no_sources_rather_than_zeros() {
        let analysis = Analyzer::new(
            None,
            LocalClock {
                name: "test".to_string(),
                unix_anchor: None,
            },
        )
        .finish();
        assert!(analysis.sources.is_empty());
        assert!(analysis.track.is_none());
        assert_eq!(analysis.span_secs, 0.0);
        assert!(analysis.render_text().contains("No PTP sources heard"));
    }
}
