//! RTCP Sender Reports: the RTP↔wallclock mapping a PTP-less receiver
//! needs (ADR 0010 decision 2).
//!
//! # Why a sender emits these at all
//!
//! An RTP timestamp is a media clock reading and nothing else. It says
//! which frame this is relative to the last one; it says nothing about
//! *when* that was on any clock a receiver shares. On a strict ST 2110
//! network that gap does not matter, because everyone is locked to the
//! same PTP grandmaster and the timestamp is a PTP reading by
//! construction. LunaLux senders are IPMX-style and free-running
//! (ADR 0006/0008), so the gap is real, and a Sender Report is how it is
//! closed: one packet saying *this* RTP timestamp and *this* reading of
//! the sender's own reference clock are the same instant.
//!
//! That pair is what M5's A/V sync will align a video and an audio essence
//! with when there is no shared network clock: two essences off one
//! LunaLux engine share a timebase, so their Sender Reports are
//! commensurable even though neither is locked to anything.
//!
//! # The honest caveat, stated where the code is
//!
//! RFC 3550 calls the field an NTP timestamp and means wallclock seconds
//! since 1900. What LunaLux puts there is its **timebase**, in NTP's
//! 32.32 fixed-point format — and with `ts-refclk:localmac` the epoch of
//! that timebase is, by declaration, arbitrary. So the *difference*
//! between two of our reports is a true interval, and the mapping between
//! our RTP clock and our reference clock is a true mapping; the absolute
//! value is not a date. That is exactly what a free-running sender can
//! honestly claim, and pretending otherwise would need a wallclock this
//! engine deliberately does not read (`lunalux-timebase` is the only crate
//! that may touch an OS clock, and it exposes a monotonic one).
//!
//! # Scope
//!
//! Building the compound packet a sender emits, and reading the Sender
//! Report out of one that arrives (M5-01b: the first reader of Sender
//! Reports in the project). Still no reception reports beyond skipping
//! over them, no RTCP bandwidth calculation, and no RTCP *transmission*
//! rules beyond the fixed interval the sender already had.
//!
//! A sender's compound packet is an SR followed by an SDES carrying one
//! CNAME, which is the minimum RFC 3550 §6.1 accepts from a well-behaved
//! sender. [`parse_sender_report`] is deliberately more generous than
//! that: it walks whatever compound packet arrives and returns the first
//! Sender Report in it, because the senders whose reports we most want to
//! read are not this one.

use lunalux_timebase::MediaTime;
use thiserror::Error;

/// RTCP version, in the top two bits of every packet's first byte.
const RTCP_VERSION: u8 = 2;

/// Packet type: Sender Report (RFC 3550 §6.4.1).
pub const PT_SENDER_REPORT: u8 = 200;

/// Packet type: Receiver Report (RFC 3550 §6.4.2). Never built here; a
/// legal head of a compound packet, so [`parse_sender_report`] has to
/// know the number.
pub const PT_RECEIVER_REPORT: u8 = 201;

/// Packet type: Source Description (RFC 3550 §6.5).
pub const PT_SOURCE_DESCRIPTION: u8 = 202;

/// SDES item type: CNAME, the canonical end-point identifier (§6.5.1).
const SDES_CNAME: u8 = 1;

/// Bytes in a Sender Report with no reception report blocks: 4 header +
/// 4 SSRC + 20 sender info.
pub const SENDER_REPORT_LEN: usize = 28;

/// The longest compound packet this module builds, which is also the
/// smallest buffer [`build_sender_report`] can be given for any CNAME it
/// will accept.
pub const MAX_COMPOUND_LEN: usize = SENDER_REPORT_LEN + 8 + MAX_CNAME_LEN + 4;

/// Longest CNAME this module will emit. RFC 3550 allows 255; a sender
/// identifier longer than this is a configuration mistake, not a name.
pub const MAX_CNAME_LEN: usize = 64;

/// What can go wrong building a report — all of it caller error, none of
/// it a reason to panic on a control-plane thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RtcpBuildError {
    #[error("buffer too small: need {needed} bytes, have {available}")]
    BufferTooSmall { needed: usize, available: usize },
    #[error("CNAME is {len} bytes, over the {MAX_CNAME_LEN}-byte limit")]
    CnameTooLong { len: usize },
    #[error("CNAME must be non-empty ASCII without NUL")]
    CnameNotAscii,
}

/// One sender's report of itself: the clock mapping plus what it has sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenderReport {
    /// The stream this describes.
    pub ssrc: u32,
    /// The sender's reference clock at the instant [`rtp_time`] names, in
    /// NTP 32.32 fixed-point format. See the module docs on what its
    /// epoch is and is not.
    ///
    /// [`rtp_time`]: SenderReport::rtp_time
    pub ntp_time: u64,
    /// The RTP timestamp of that same instant.
    pub rtp_time: u32,
    /// RTP data packets sent since the stream started.
    pub packet_count: u32,
    /// Payload octets sent since the stream started — payload only, per
    /// RFC 3550: no headers, no padding.
    pub octet_count: u32,
}

/// A [`MediaTime`] in NTP's 32.32 fixed-point seconds format.
///
/// The integer part is seconds since the timebase's epoch, not since 1900:
/// see the module docs. Negative media times (impossible from a real
/// backend, reachable from a mock one) read as zero rather than wrapping.
pub fn ntp_from_media_time(t: MediaTime) -> u64 {
    let ns = t.0.max(0) as u128;
    let seconds = ns / 1_000_000_000;
    let fraction = ((ns % 1_000_000_000) << 32) / 1_000_000_000;
    ((seconds as u64) << 32) | fraction as u64
}

/// The inverse, for tests and for whoever consumes these at M5.
pub fn media_time_from_ntp(ntp: u64) -> MediaTime {
    MediaTime(ns_from_ntp(ntp).min(i64::MAX as u128) as i64)
}

/// Seconds between the NTP epoch (1900-01-01) and the Unix epoch
/// (1970-01-01) — 70 years with 17 leap days.
pub const NTP_EPOCH_TO_UNIX_SECS: u64 = 2_208_988_800;

/// A wallclock reading (nanoseconds since the Unix epoch, as
/// [`TimeBase::wallclock_ns`](lunalux_timebase::TimeBase::wallclock_ns)
/// gives it) in NTP's 32.32 fixed-point seconds-since-1900 format.
///
/// This is the field RFC 3550 actually specifies, and a sender whose
/// timebase has a wallclock emits it (ADR 0014), which is what lets a
/// *third party* align our stream against someone else's. A sender
/// without one falls back to [`ntp_from_media_time`] and the honest
/// arbitrary epoch that goes with `ts-refclk:localmac`.
pub fn ntp_from_unix_ns(unix_ns: u64) -> u64 {
    let ns = unix_ns as u128 + NTP_EPOCH_TO_UNIX_SECS as u128 * 1_000_000_000;
    let seconds = ns / 1_000_000_000;
    let fraction = ((ns % 1_000_000_000) << 32) / 1_000_000_000;
    ((seconds as u64) << 32) | fraction as u64
}

/// Nanoseconds carried by an NTP 32.32 timestamp, counted from whatever
/// epoch that timestamp uses.
///
/// **Deliberately epoch-agnostic**, because the reader cannot tell which
/// epoch it is looking at: the same field carries seconds-since-1900 from
/// a wallclock sender and seconds-since-something-arbitrary from a
/// free-running one, and nothing in the packet distinguishes them. What
/// consumers do with that is A/V sync's problem — see [`crate::avsync`],
/// which is built so the epoch cancels.
pub fn ns_from_ntp(ntp: u64) -> u128 {
    let seconds = (ntp >> 32) as u128;
    let fraction = (ntp & 0xFFFF_FFFF) as u128;
    seconds * 1_000_000_000 + ((fraction * 1_000_000_000) >> 32)
}

/// Build the compound RTCP packet a sender emits — `SR` then `SDES/CNAME`
/// — into `buf`, returning the bytes written.
///
/// Compound rather than a bare SR because RFC 3550 §6.1 requires it: a
/// receiver that cannot bind our SSRC to a stable name cannot tell a
/// restarted sender from a new one. Allocation-free, like everything else
/// that touches a packet buffer.
pub fn build_sender_report(
    buf: &mut [u8],
    report: &SenderReport,
    cname: &str,
) -> Result<usize, RtcpBuildError> {
    let cname_bytes = cname.as_bytes();
    if cname_bytes.is_empty() || !cname.is_ascii() || cname_bytes.contains(&0) {
        return Err(RtcpBuildError::CnameNotAscii);
    }
    if cname_bytes.len() > MAX_CNAME_LEN {
        return Err(RtcpBuildError::CnameTooLong {
            len: cname_bytes.len(),
        });
    }

    // SDES chunk: SSRC, one CNAME item, a NUL item terminator, then NUL
    // padding to the next 32-bit boundary (RFC 3550 §6.5).
    let chunk_len = 4 + 2 + cname_bytes.len() + 1;
    let sdes_len = 4 + chunk_len.next_multiple_of(4);
    let needed = SENDER_REPORT_LEN + sdes_len;
    if buf.len() < needed {
        return Err(RtcpBuildError::BufferTooSmall {
            needed,
            available: buf.len(),
        });
    }
    // Padding bytes are written, not assumed: a pool buffer arrives with
    // whatever the last packet left in it.
    buf[..needed].fill(0);

    // --- Sender Report -------------------------------------------------
    // No reception report blocks (a sender that receives nothing has
    // nothing to report), so RC = 0 and the length field is 6 words.
    buf[0] = RTCP_VERSION << 6;
    buf[1] = PT_SENDER_REPORT;
    write_length(&mut buf[2..4], SENDER_REPORT_LEN);
    buf[4..8].copy_from_slice(&report.ssrc.to_be_bytes());
    buf[8..16].copy_from_slice(&report.ntp_time.to_be_bytes());
    buf[16..20].copy_from_slice(&report.rtp_time.to_be_bytes());
    buf[20..24].copy_from_slice(&report.packet_count.to_be_bytes());
    buf[24..28].copy_from_slice(&report.octet_count.to_be_bytes());

    // --- Source Description --------------------------------------------
    let sdes = &mut buf[SENDER_REPORT_LEN..needed];
    sdes[0] = (RTCP_VERSION << 6) | 1; // one chunk
    sdes[1] = PT_SOURCE_DESCRIPTION;
    write_length(&mut sdes[2..4], sdes_len);
    sdes[4..8].copy_from_slice(&report.ssrc.to_be_bytes());
    sdes[8] = SDES_CNAME;
    sdes[9] = cname_bytes.len() as u8;
    sdes[10..10 + cname_bytes.len()].copy_from_slice(cname_bytes);
    // The item list terminator and the padding after it are already zero.

    Ok(needed)
}

/// RTCP's length field: the packet's size in 32-bit words, minus one.
fn write_length(out: &mut [u8], packet_bytes: usize) {
    let words = (packet_bytes / 4).saturating_sub(1) as u16;
    out.copy_from_slice(&words.to_be_bytes());
}

/// Bytes in one reception report block (RFC 3550 §6.4.1): SSRC, loss
/// fraction and cumulative loss, extended highest sequence number, jitter,
/// LSR and DLSR.
pub const RECEPTION_REPORT_LEN: usize = 24;

/// Why a datagram that arrived on an RTCP port is not a Sender Report.
///
/// Every variant carries where the reader was and what it expected, because
/// conventions.md's rule is that malformed network data is *expected*
/// input: Probe shows these to a human, so "this is not RTCP" and "this is
/// RTCP whose third sub-packet claims to be longer than the datagram" must
/// not read the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RtcpParseError {
    #[error("{len} bytes is too short to be an RTCP packet (4-byte header minimum)")]
    TooShort { len: usize },
    #[error("RTCP version {version}, not {RTCP_VERSION}")]
    UnsupportedVersion { version: u8 },
    #[error(
        "a compound RTCP packet starts with SR or RR (RFC 3550 §6.1); this starts with payload \
         type {payload_type}"
    )]
    NotCompoundHead { payload_type: u8 },
    #[error(
        "sub-packet at byte {at} declares {declared} bytes but only {available} remain in the \
         datagram"
    )]
    LengthOverrun {
        at: usize,
        declared: usize,
        available: usize,
    },
    #[error(
        "the Sender Report at byte {at} declares {declared} bytes, short of the {needed} its own \
         header and {report_blocks} reception report blocks require"
    )]
    ShortSenderReport {
        at: usize,
        declared: usize,
        needed: usize,
        report_blocks: u8,
    },
    #[error("padded sub-packet at byte {at} claims {padding} pad bytes of {declared}")]
    BadPadding {
        at: usize,
        padding: usize,
        declared: usize,
    },
    #[error("a valid compound RTCP packet, but no Sender Report in it")]
    NoSenderReport,
}

/// Read the first Sender Report out of an RTCP datagram — the receive side
/// of this module, and the input A/V sync is built on ([`crate::avsync`]).
///
/// # Why "the first one in a compound packet" and not "the packet"
///
/// RFC 3550 §6.1 says RTCP packets travel in compounds: an SR or RR first,
/// then SDES, then whatever else the sender has to say. A reader that
/// insisted on a bare SR would fail on every well-behaved sender in
/// existence, including ours. So this walks the compound, validating each
/// sub-packet's declared length against what is actually there, and returns
/// the first Sender Report it finds.
///
/// It is deliberately more generous than [`build_sender_report`] is
/// specific. The reports worth reading come from other people's senders,
/// which put reception report blocks in them (ours never does — it receives
/// nothing), pad them, and follow them with packet types this project has
/// no opinion about. All of that is skipped by length, not by
/// interpretation.
///
/// # What is checked, and what is not
///
/// Checked: the version, that the compound begins the way §6.1 requires,
/// that every declared length fits inside the datagram and advances the
/// reader, that a padded sub-packet's pad count is possible, and that a
/// Sender Report is long enough for the reception report blocks it claims.
/// That last one matters more than it looks: the report blocks are counted
/// in a 5-bit field, so a corrupt byte can claim 31 blocks — 744 bytes —
/// inside a 28-byte packet, and a reader that trusted the count instead of
/// the length would read someone else's memory.
///
/// Not checked: anything about whether the *contents* make sense. A Sender
/// Report is a claim about a clock, and this returns the claim.
/// [`crate::avsync`] is where a claim is weighed against another one.
///
/// Allocation-free, and no panics on any input: every failure is a value.
pub fn parse_sender_report(datagram: &[u8]) -> Result<SenderReport, RtcpParseError> {
    if datagram.len() < 4 {
        return Err(RtcpParseError::TooShort {
            len: datagram.len(),
        });
    }
    let mut at = 0usize;
    let mut first = true;
    while at + 4 <= datagram.len() {
        let header = &datagram[at..at + 4];
        let version = header[0] >> 6;
        if version != RTCP_VERSION {
            return Err(RtcpParseError::UnsupportedVersion { version });
        }
        let padded = header[0] & 0b0010_0000 != 0;
        let count = header[0] & 0b0001_1111;
        let payload_type = header[1];
        if first && payload_type != PT_SENDER_REPORT && payload_type != PT_RECEIVER_REPORT {
            return Err(RtcpParseError::NotCompoundHead { payload_type });
        }
        first = false;

        // The length field is the sub-packet's size in 32-bit words minus
        // one, so the smallest value it can encode is the 4-byte header
        // itself. That floor is what makes this loop terminate: `declared`
        // is never zero, so the reader always advances.
        let declared = (u16::from_be_bytes([header[2], header[3]]) as usize + 1) * 4;
        let available = datagram.len() - at;
        if declared > available {
            return Err(RtcpParseError::LengthOverrun {
                at,
                declared,
                available,
            });
        }
        if padded {
            // §6.4.1: the last octet of a padded packet is the pad count,
            // itself included. It cannot be zero and cannot eat the header.
            let padding = datagram[at + declared - 1] as usize;
            if padding == 0 || padding > declared - 4 {
                return Err(RtcpParseError::BadPadding {
                    at,
                    padding,
                    declared,
                });
            }
        }

        if payload_type == PT_SENDER_REPORT {
            let needed = SENDER_REPORT_LEN + count as usize * RECEPTION_REPORT_LEN;
            if declared < needed {
                return Err(RtcpParseError::ShortSenderReport {
                    at,
                    declared,
                    needed,
                    report_blocks: count,
                });
            }
            let body = &datagram[at..at + SENDER_REPORT_LEN];
            return Ok(SenderReport {
                ssrc: be32(&body[4..8]),
                ntp_time: u64::from_be_bytes(
                    body[8..16].try_into().expect("eight bytes, checked above"),
                ),
                rtp_time: be32(&body[16..20]),
                packet_count: be32(&body[20..24]),
                octet_count: be32(&body[24..28]),
            });
        }
        at += declared;
    }
    Err(RtcpParseError::NoSenderReport)
}

/// A big-endian `u32` from exactly four bytes.
fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four bytes"))
}

/// The canonical name a LunaLux sender identifies itself by:
/// `lunalux-<ssrc>@<address>`.
///
/// RFC 3550 asks for `user@host` and wants it stable for the lifetime of
/// the participant and unique within the session. Neither half of the
/// literal form is available to us — the engine reads no wallclock, no
/// hostname and no user database — so this substitutes the two facts that
/// genuinely identify a LunaLux stream and are stable by construction.
pub fn cname_for(ssrc: u32, origin: std::net::Ipv4Addr) -> String {
    format!("lunalux-{ssrc:08x}@{origin}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn report() -> SenderReport {
        SenderReport {
            ssrc: 0x1234_5678,
            ntp_time: 0x0000_002A_8000_0000,
            rtp_time: 90_000,
            packet_count: 4320,
            octet_count: 5_184_000,
        }
    }

    /// The bytes, checked against RFC 3550 §6.4.1 field by field. This is
    /// a wire format: it is worth spelling out rather than describing.
    #[test]
    fn a_sender_report_has_the_layout_rfc_3550_specifies() {
        let mut buf = [0xAAu8; MAX_COMPOUND_LEN];
        let len = build_sender_report(&mut buf, &report(), "lunalux-test@10.0.0.1").unwrap();

        assert_eq!(buf[0], 0x80, "version 2, no padding, zero report blocks");
        assert_eq!(buf[1], 200, "PT=SR");
        assert_eq!(
            u16::from_be_bytes([buf[2], buf[3]]),
            6,
            "28 bytes = 7 words"
        );
        assert_eq!(&buf[4..8], &0x1234_5678u32.to_be_bytes());
        assert_eq!(&buf[8..16], &report().ntp_time.to_be_bytes());
        assert_eq!(&buf[16..20], &90_000u32.to_be_bytes());
        assert_eq!(&buf[20..24], &4320u32.to_be_bytes());
        assert_eq!(&buf[24..28], &5_184_000u32.to_be_bytes());

        // Every RTCP packet in a compound packet is a whole number of
        // 32-bit words, and the length fields have to add up to the whole.
        assert_eq!(len % 4, 0, "len {len}");
        let sdes = &buf[SENDER_REPORT_LEN..len];
        assert_eq!(sdes[0], 0x81, "version 2, one SDES chunk");
        assert_eq!(sdes[1], 202, "PT=SDES");
        assert_eq!(
            (u16::from_be_bytes([sdes[2], sdes[3]]) as usize + 1) * 4,
            sdes.len()
        );
        assert_eq!(&sdes[4..8], &0x1234_5678u32.to_be_bytes(), "same SSRC");
        assert_eq!(sdes[8], 1, "CNAME item");
        assert_eq!(sdes[9] as usize, "lunalux-test@10.0.0.1".len());
        assert_eq!(&sdes[10..10 + sdes[9] as usize], b"lunalux-test@10.0.0.1");
        assert_eq!(sdes[10 + sdes[9] as usize], 0, "item list terminator");
        assert!(
            sdes[10 + sdes[9] as usize..].iter().all(|b| *b == 0),
            "padding must be written, not inherited from the last packet"
        );
    }

    /// A pool buffer arrives dirty. Nothing of the previous packet may
    /// survive into this one.
    #[test]
    fn the_report_overwrites_whatever_was_in_the_buffer() {
        let mut dirty = [0xFFu8; MAX_COMPOUND_LEN];
        let len = build_sender_report(&mut dirty, &report(), "a@b").unwrap();
        assert!(dirty[..len].contains(&0), "nothing was cleared");
        assert_eq!(dirty[len..], [0xFF; MAX_COMPOUND_LEN][len..], "wrote past");
    }

    #[test]
    fn ntp_conversion_round_trips_to_the_nanosecond() {
        for ns in [0i64, 1, 999_999_999, 1_000_000_000, 42_123_456_789] {
            let round_tripped = media_time_from_ntp(ntp_from_media_time(MediaTime(ns)));
            assert!(
                (round_tripped.0 - ns).abs() <= 1,
                "{ns} came back as {round_tripped:?}"
            );
        }
        // Half a second is exactly the top bit of the fraction: the
        // scaling is a shift, not a division by 1e9 somewhere.
        assert_eq!(ntp_from_media_time(MediaTime(500_000_000)), 0x8000_0000);
        assert_eq!(ntp_from_media_time(MediaTime(1_000_000_000)), 1 << 32);
        assert_eq!(ntp_from_media_time(MediaTime(-5)), 0, "no wrapping");
    }

    #[test]
    fn bad_names_and_small_buffers_are_errors_not_panics() {
        let mut buf = [0u8; MAX_COMPOUND_LEN];
        assert_eq!(
            build_sender_report(&mut buf, &report(), ""),
            Err(RtcpBuildError::CnameNotAscii)
        );
        assert_eq!(
            build_sender_report(&mut buf, &report(), "näme@host"),
            Err(RtcpBuildError::CnameNotAscii)
        );
        let long = "x".repeat(MAX_CNAME_LEN + 1);
        assert_eq!(
            build_sender_report(&mut buf, &report(), &long),
            Err(RtcpBuildError::CnameTooLong {
                len: MAX_CNAME_LEN + 1
            })
        );
        let mut tiny = [0u8; 8];
        assert!(matches!(
            build_sender_report(&mut tiny, &report(), "a@b"),
            Err(RtcpBuildError::BufferTooSmall { .. })
        ));
        // The advertised maximum really is enough for the longest name.
        let longest = "x".repeat(MAX_CNAME_LEN);
        assert!(build_sender_report(&mut buf, &report(), &longest).is_ok());
    }

    #[test]
    fn a_cname_identifies_the_stream_and_the_host_it_leaves_from() {
        assert_eq!(
            cname_for(0x1234_5678, Ipv4Addr::new(10, 0, 0, 100)),
            "lunalux-12345678@10.0.0.100"
        );
        assert!(cname_for(u32::MAX, Ipv4Addr::LOCALHOST).len() <= MAX_CNAME_LEN);
    }
}
