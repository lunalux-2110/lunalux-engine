//! IEEE 1588-2008 (PTPv2) wire format: parsing, and the one message a
//! follower ever builds.
//!
//! This module moved here from `lunalux-timelab`'s `ptp` module (M7-01),
//! where it was written for passive reconnaissance and cross-checked field
//! by field against `tcpdump`'s PTP decode on the same bytes. It keeps that
//! provenance and its golden-vector fixture; what PTP-01 added is the
//! writing half — [`build_delay_req`] — and the [`DelayResp`] body, because
//! a follower has to take part in the delay exchange rather than only watch
//! one.
//!
//! Parsing never panics and never trusts a length: malformed network data
//! is expected input and comes back as `None` (conventions.md).

use std::fmt;
use std::net::Ipv4Addr;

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

/// A Delay_Req is a header plus a ten-byte (zeroed) originTimestamp.
pub const DELAY_REQ_LEN: usize = HEADER_LEN + 10;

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
    /// The low nibble of octet 0, as the header encodes it.
    pub fn from_nibble(n: u8) -> MessageType {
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
    pub fn has_leading_timestamp(self) -> bool {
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

    /// The EUI-64 padding applied to a six-byte MAC — how a port derives
    /// its own identity when it has no configured one.
    pub fn from_mac(mac: [u8; 6]) -> ClockId {
        ClockId([mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]])
    }
}

/// The full 80-bit `portIdentity`: which clock, and which of its ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortIdentity {
    pub clock: ClockId,
    pub port: u16,
}

impl fmt::Display for PortIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.clock, self.port)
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
    /// anything. The bench grandmaster clears it; see [`crate::Timescale`].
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
    /// Flattened to nanoseconds. `i128` because 48-bit seconds overflow
    /// `u64` nanoseconds in the year 2554, and because every arithmetic
    /// use of a PTP instant here is a *difference* against a local clock
    /// on a different epoch — which is signed and can be enormous when the
    /// grandmaster runs an arbitrary timescale.
    pub fn to_ns(self) -> i128 {
        self.seconds as i128 * 1_000_000_000 + self.nanos as i128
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

    /// Who sent it.
    pub fn source(&self) -> PortIdentity {
        PortIdentity {
            clock: self.source_clock,
            port: self.source_port,
        }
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
    Some(read_timestamp(&msg[HEADER_LEN..HEADER_LEN + 10]))
}

/// A ten-byte on-the-wire `Timestamp`: six octets of seconds, four of
/// nanoseconds, both big-endian.
fn read_timestamp(b: &[u8]) -> PtpTimestamp {
    let seconds = ((b[0] as u64) << 40)
        | ((b[1] as u64) << 32)
        | ((b[2] as u64) << 24)
        | ((b[3] as u64) << 16)
        | ((b[4] as u64) << 8)
        | (b[5] as u64);
    PtpTimestamp {
        seconds,
        nanos: u32::from_be_bytes([b[6], b[7], b[8], b[9]]),
    }
}

/// The Delay_Resp body: the master's receive instant for our Delay_Req
/// (`t4`), and the identity of the port it believes it is answering.
///
/// That second field is not a formality: it is how a follower knows a
/// response is its own. The bench grandmaster echoes it correctly for a
/// 1588-2008-encoded Delay_Req and fills it in with a *different* device's
/// identity for `ptp4l`'s 1588-2019-style one — see
/// [`crate::follower::DelayRespMatch`], which is why the parser surfaces
/// the field rather than assuming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayResp {
    pub receive_timestamp: PtpTimestamp,
    pub requesting: PortIdentity,
}

impl DelayResp {
    /// Parses the body that follows the common header. `None` if short.
    pub fn parse(msg: &[u8]) -> Option<DelayResp> {
        // 34 header + 10 receiveTimestamp + 10 requestingPortIdentity.
        if msg.len() < HEADER_LEN + 20 {
            return None;
        }
        let b = &msg[HEADER_LEN..];
        let mut clock = [0u8; 8];
        clock.copy_from_slice(&b[10..18]);
        Some(DelayResp {
            receive_timestamp: read_timestamp(&b[0..10]),
            requesting: PortIdentity {
                clock: ClockId(clock),
                port: u16::from_be_bytes([b[18], b[19]]),
            },
        })
    }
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
}

/// Builds the one message a follower ever transmits: a Delay_Req.
///
/// One-step form with a zeroed `originTimestamp` — the request's transmit
/// instant is `t3`, which we keep locally and never put on the wire (the
/// standard allows either; a follower that is not itself timestamping into
/// the packet sends zeros). `logMessageInterval` is 0x7F, the
/// "unspecified" encoding the standard reserves for Delay_Req.
///
/// The `unicast` flag stays clear: this goes to the primary multicast
/// group, which is what the bench grandmaster answers.
pub fn build_delay_req(domain: u8, us: PortIdentity, sequence_id: u16) -> [u8; DELAY_REQ_LEN] {
    let mut m = [0u8; DELAY_REQ_LEN];
    // messageType = Delay_Req (0x1); majorSdoId (the high nibble) is 0.
    m[0] = 0x01;
    // versionPTP = 2. The minor version nibble stays 0: we speak 1588-2008,
    // and announcing 2.1 buys nothing here.
    m[1] = 0x02;
    m[2..4].copy_from_slice(&(DELAY_REQ_LEN as u16).to_be_bytes());
    m[4] = domain;
    // flagField: all clear. Not twoStep, not unicast.
    m[6] = 0x00;
    m[7] = 0x00;
    // correctionField (8..16) and reserved (16..20) stay zero.
    m[20..28].copy_from_slice(&us.clock.0);
    m[28..30].copy_from_slice(&us.port.to_be_bytes());
    m[30..32].copy_from_slice(&sequence_id.to_be_bytes());
    // controlField: 0x01 is Delay_Req in the v1-compatible enumeration.
    m[32] = 0x01;
    m[33] = 0x7F;
    // originTimestamp (34..44) stays zero.
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Delay_Req we build must parse back as one, with our identity and
    /// sequence intact — the round trip the follower's matching depends on.
    #[test]
    fn a_delay_req_round_trips_through_the_parser() {
        let us = PortIdentity {
            clock: ClockId::from_mac([0xa0, 0x36, 0x9f, 0x63, 0x36, 0x30]),
            port: 1,
        };
        let msg = build_delay_req(127, us, 4242);
        let h = Header::parse(&msg).expect("our own Delay_Req must parse");
        assert_eq!(h.message_type, MessageType::DelayReq);
        assert_eq!(h.version, 2);
        assert_eq!(h.domain, 127);
        assert_eq!(h.source(), us);
        assert_eq!(h.sequence_id, 4242);
        assert_eq!(h.message_length as usize, DELAY_REQ_LEN);
        assert_eq!(h.correction_ns, 0.0);
        assert!(h.flags.names().is_empty(), "a Delay_Req sets no flags");
        assert_eq!(log_interval_secs(h.log_message_interval), None);
    }

    /// EUI-64 padding is the identity a port derives from its MAC, and it
    /// must survive the round trip back to a MAC string.
    #[test]
    fn a_clock_id_derived_from_a_mac_reads_back_as_that_mac() {
        let id = ClockId::from_mac([0xa0, 0x36, 0x9f, 0x63, 0x36, 0x30]);
        assert_eq!(id.to_string(), "a0:36:9f:ff:fe:63:36:30");
        assert_eq!(id.mac().as_deref(), Some("a0:36:9f:63:36:30"));
    }

    /// The exact Delay_Resp shape the bench grandmaster sends: a real t4,
    /// but a `requestingPortIdentity` belonging to somebody else. The
    /// parser must surface both faithfully so the follower can see the
    /// mismatch rather than silently inherit it.
    #[test]
    fn a_delay_resp_body_parses_its_t4_and_the_port_it_claims_to_answer() {
        let mut m = vec![0u8; HEADER_LEN + 20];
        m[0] = 0x09; // Delay_Resp
        m[1] = 0x02;
        m[4] = 127;
        // receiveTimestamp = 24034 s, 250_264_000 ns. Six octets of
        // seconds, big-endian, so the value lands in the last two.
        m[HEADER_LEN + 4] = (24034u32 >> 8) as u8;
        m[HEADER_LEN + 5] = (24034u32 & 0xff) as u8;
        m[HEADER_LEN + 6..HEADER_LEN + 10].copy_from_slice(&250_264_000u32.to_be_bytes());
        // requestingPortIdentity = 7c:2e:0d:ff:fe:1b:be:15 port 1.
        m[HEADER_LEN + 10..HEADER_LEN + 18]
            .copy_from_slice(&[0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xbe, 0x15]);
        m[HEADER_LEN + 19] = 1;

        let h = Header::parse(&m).expect("header");
        assert_eq!(h.message_type, MessageType::DelayResp);
        let body = DelayResp::parse(&m).expect("body");
        assert_eq!(body.receive_timestamp.seconds, 24034);
        assert_eq!(body.receive_timestamp.nanos, 250_264_000);
        assert_eq!(body.receive_timestamp.to_ns(), 24_034_250_264_000i128);
        assert_eq!(body.requesting.clock.to_string(), "7c:2e:0d:ff:fe:1b:be:15");
        assert_eq!(body.requesting.port, 1);
    }

    /// Short and non-v2 input is a value, not a panic.
    #[test]
    fn truncated_and_foreign_messages_parse_to_none() {
        assert!(Header::parse(&[]).is_none());
        assert!(Header::parse(&[0u8; HEADER_LEN - 1]).is_none());
        let mut v1 = [0u8; HEADER_LEN];
        v1[1] = 0x01;
        assert!(Header::parse(&v1).is_none(), "PTPv1 is not ours to read");
        assert!(DelayResp::parse(&[0u8; HEADER_LEN + 19]).is_none());
        assert!(Announce::parse(&[0u8; 63]).is_none());
    }
}
