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
//! Building the compound packet, and nothing else — no reception reports,
//! no RTCP bandwidth calculation, no receiver-side parsing (that arrives
//! at M5, where it is first needed). A sender's compound packet is an SR
//! followed by an SDES carrying one CNAME, which is the minimum RFC 3550
//! §6.1 accepts from a well-behaved sender.

use lunalux_timebase::MediaTime;
use thiserror::Error;

/// RTCP version, in the top two bits of every packet's first byte.
const RTCP_VERSION: u8 = 2;

/// Packet type: Sender Report (RFC 3550 §6.4.1).
pub const PT_SENDER_REPORT: u8 = 200;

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
    let seconds = (ntp >> 32) as u128;
    let fraction = (ntp & 0xFFFF_FFFF) as u128;
    let ns = seconds * 1_000_000_000 + ((fraction * 1_000_000_000) >> 32);
    MediaTime(ns.min(i64::MAX as u128) as i64)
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
