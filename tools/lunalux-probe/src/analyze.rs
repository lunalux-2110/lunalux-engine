//! Shared pcap → stream analysis: reads every record, unwraps it down to
//! UDP, parses RTP, and groups packets by (dst IP:port, SSRC) — the stream
//! identity all three subcommands (`info`, `stats`, `dump`) build on.
//!
//! Per-packet 2110-20 SRD parsing is *not* done here (and not stored): each
//! packet's raw RTP payload is kept, and callers that need SRD data
//! (geometry inference, frame reassembly) parse it on demand via
//! [`st2110_core::srd::parse`]. This keeps a stream's packet list cheap to
//! build even for pcaps that turn out not to carry 2110-20 at all.

use crate::pcap::{PcapError, PcapReader};
use crate::unwrap::unwrap_ethernet;
use st2110_core::rtp::{self, RtpHeader};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use thiserror::Error;

/// Identifies one RTP stream: destination multicast/unicast group plus
/// SSRC, per the task brief's grouping rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StreamKey {
    pub dst_ip: Ipv4Addr,
    pub dst_port: u16,
    pub ssrc: u32,
}

/// One packet belonging to a stream: RTP header plus the raw RTP payload
/// (an as-yet-unparsed 2110-20 SRD payload, borrowed from the pcap file's
/// backing buffer) and capture metadata.
#[derive(Debug, Clone, Copy)]
pub struct PacketRecord<'a> {
    pub capture_ts_ns: u64,
    /// `orig_len` from the pcap record: the packet's actual on-wire length,
    /// used for bitrate (not `incl_len`, which may be snaplen-truncated).
    pub wire_len: u32,
    pub rtp: RtpHeader,
    pub rtp_payload: &'a [u8],
}

/// Packets that never made it into a stream, by reason.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SkipCounts {
    pub pcap_records: u32,
    /// Not Ethernet+IPv4+UDP (or too malformed to safely read as such).
    pub non_udp_ipv4: u32,
    /// UDP but not a parseable RTP header.
    pub non_rtp: u32,
}

#[derive(Debug)]
pub struct Analysis<'a> {
    pub streams: BTreeMap<StreamKey, Vec<PacketRecord<'a>>>,
    pub skipped: SkipCounts,
}

/// pcap `network` (data-link type) value for Ethernet — the only link type
/// [`crate::unwrap::unwrap_ethernet`] understands.
const LINKTYPE_ETHERNET: u32 = 1;

#[derive(Debug, Error)]
pub enum AnalyzeError {
    #[error("reading pcap: {0}")]
    Pcap(#[from] PcapError),
    #[error("unsupported pcap link-layer type {found} (only Ethernet, type {LINKTYPE_ETHERNET}, is supported)")]
    UnsupportedLinkType { found: u32 },
}

/// Reads and groups every packet in a classic pcap buffer. Never panics on
/// malformed packet content (unwrap/RTP failures are counted, not fatal);
/// a malformed *pcap container* (bad global header, truncated record) is
/// the only fatal condition, surfaced as [`AnalyzeError`].
pub fn analyze(data: &[u8]) -> Result<Analysis<'_>, AnalyzeError> {
    let reader = PcapReader::new(data)?;
    let network = reader.network;
    if network != LINKTYPE_ETHERNET {
        return Err(AnalyzeError::UnsupportedLinkType { found: network });
    }
    let nanos = reader.timestamp_is_nanos();

    let mut streams: BTreeMap<StreamKey, Vec<PacketRecord>> = BTreeMap::new();
    let mut skipped = SkipCounts::default();

    for rec in reader {
        let rec = rec?;
        skipped.pcap_records += 1;

        let udp = match unwrap_ethernet(rec.data) {
            Ok(udp) => udp,
            Err(_) => {
                skipped.non_udp_ipv4 += 1;
                continue;
            }
        };
        let parsed_rtp = match rtp::parse(udp.payload) {
            Ok(r) => r,
            Err(_) => {
                skipped.non_rtp += 1;
                continue;
            }
        };

        let key = StreamKey {
            dst_ip: udp.dst_ip,
            dst_port: udp.dst_port,
            ssrc: parsed_rtp.header.ssrc,
        };
        streams.entry(key).or_default().push(PacketRecord {
            capture_ts_ns: rec.timestamp_ns(nanos),
            wire_len: rec.orig_len,
            rtp: parsed_rtp.header,
            rtp_payload: parsed_rtp.payload,
        });
    }

    Ok(Analysis { streams, skipped })
}

/// Geometry inferred from a stream's SRD segments: the highest row number
/// seen (+1) and the widest `pixel_offset + segment pixel length` seen.
/// `None` if not a single packet's payload parsed as SRD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InferredGeometry {
    pub width: u32,
    pub height: u32,
}

pub fn infer_geometry(packets: &[PacketRecord]) -> Option<InferredGeometry> {
    let mut max_row: Option<u16> = None;
    let mut max_extent_px: u32 = 0;

    for p in packets {
        let Ok(srd) = st2110_core::srd::parse(p.rtp_payload) else {
            continue;
        };
        for seg in srd.segments() {
            max_row = Some(max_row.map_or(seg.row_number, |m| m.max(seg.row_number)));
            let px_len = (seg.data.len() / st2110_core::pgroup::PGROUP_BYTES * 2) as u32;
            let extent = seg.pixel_offset as u32 + px_len;
            max_extent_px = max_extent_px.max(extent);
        }
    }

    max_row.map(|row| InferredGeometry {
        width: max_extent_px,
        height: row as u32 + 1,
    })
}

/// Frame cadence derived from RTP marker bit + timestamp change, per the
/// task brief: `frame_count` is the number of distinct consecutive RTP
/// timestamps seen (a new frame starts whenever the timestamp changes from
/// the previous packet); `marker_packets` is how many packets had `M=1`
/// (RFC 4175: exactly one per complete frame, the frame's last packet) —
/// reported separately so a mismatch between the two flags a lossy or
/// non-conformant capture rather than being silently averaged away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameCadence {
    pub frame_count: u32,
    pub marker_packets: u32,
    /// Mean capture-time interval between the first packet of consecutive
    /// frames, in nanoseconds. `None` if fewer than 2 frames were seen.
    pub avg_frame_interval_ns: Option<u64>,
}

pub fn frame_cadence(packets: &[PacketRecord]) -> FrameCadence {
    let mut frame_count = 0u32;
    let mut marker_packets = 0u32;
    let mut last_ts: Option<u32> = None;
    let mut frame_start_ns: Vec<u64> = Vec::new();

    for p in packets {
        if p.rtp.marker {
            marker_packets += 1;
        }
        if last_ts != Some(p.rtp.timestamp) {
            frame_count += 1;
            frame_start_ns.push(p.capture_ts_ns);
            last_ts = Some(p.rtp.timestamp);
        }
    }

    let avg_frame_interval_ns = if frame_start_ns.len() >= 2 {
        let span = frame_start_ns.last().unwrap() - frame_start_ns[0];
        Some(span / (frame_start_ns.len() as u64 - 1))
    } else {
        None
    };

    FrameCadence {
        frame_count,
        marker_packets,
        avg_frame_interval_ns,
    }
}

/// Combines a packet's RTP sequence number with its 2110-20 payload's
/// Extended Sequence Number into the full 32-bit sequence counter RFC 4175
/// defines (high 16 bits from the payload header, low 16 from RTP) — the
/// value gap detection and reassembly ordering both key off. `None` if the
/// payload doesn't parse as a 2110-20 SRD payload.
pub fn ext_seq(packet: &PacketRecord) -> Option<u32> {
    st2110_core::srd::parse(packet.rtp_payload)
        .ok()
        .map(|srd| ((srd.ext_seq_num as u32) << 16) | packet.rtp.sequence_number as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_cadence_counts_timestamp_changes_and_markers() {
        let mk = |ts: u32, marker: bool, cap_ns: u64| PacketRecord {
            capture_ts_ns: cap_ns,
            wire_len: 100,
            rtp: RtpHeader {
                marker,
                payload_type: 96,
                sequence_number: 0,
                timestamp: ts,
                ssrc: 1,
                csrc: [0; st2110_core::rtp::MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            },
            rtp_payload: &[],
        };
        let packets = vec![
            mk(1000, false, 0),
            mk(1000, true, 1_000_000),
            mk(2000, false, 16_000_000),
            mk(2000, true, 17_000_000),
        ];
        let cadence = frame_cadence(&packets);
        assert_eq!(cadence.frame_count, 2);
        assert_eq!(cadence.marker_packets, 2);
        assert_eq!(cadence.avg_frame_interval_ns, Some(16_000_000));
    }
}
