//! `probe stats <file.pcap>`: per-stream packet/frame counts, ext-seq gap
//! (loss) detection, inter-packet capture-time timing, and bitrate. Text by
//! default; `--json` emits the stable machine-readable form CI diffs
//! against golden output.

use crate::analyze::{self, Analysis, PacketRecord, StreamKey};
use std::fmt::Write as _;

/// One detected loss: `missing` sequence numbers were never seen,
/// immediately after `after_ext_seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqGap {
    pub after_ext_seq: u32,
    pub missing: u32,
}

/// Inter-packet capture-time deltas, all in nanoseconds (rounded to
/// integers so JSON output is exactly reproducible across runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub min_ns: u64,
    pub mean_ns: u64,
    pub max_ns: u64,
    pub p99_ns: u64,
}

#[derive(Debug, Clone)]
pub struct StreamStats {
    pub key: StreamKey,
    pub payload_type: u8,
    pub packets: u32,
    pub frames: u32,
    pub marker_packets: u32,
    pub bytes: u64,
    pub duration_ns: u64,
    pub bitrate_bps: u64,
    pub gaps: Vec<SeqGap>,
    pub timing: Option<Timing>,
}

pub fn compute(key: StreamKey, packets: &[PacketRecord]) -> StreamStats {
    let cadence = analyze::frame_cadence(packets);
    let bytes: u64 = packets.iter().map(|p| p.wire_len as u64).sum();
    let duration_ns = match (packets.first(), packets.last()) {
        (Some(first), Some(last)) => last.capture_ts_ns.saturating_sub(first.capture_ts_ns),
        _ => 0,
    };
    let bitrate_bps = if duration_ns > 0 {
        ((bytes as f64 * 8.0 * 1_000_000_000.0) / duration_ns as f64).round() as u64
    } else {
        0
    };

    StreamStats {
        key,
        payload_type: packets.first().map(|p| p.rtp.payload_type).unwrap_or(0),
        packets: packets.len() as u32,
        frames: cadence.frame_count,
        marker_packets: cadence.marker_packets,
        bytes,
        duration_ns,
        bitrate_bps,
        gaps: detect_gaps(packets),
        timing: compute_timing(packets),
    }
}

/// Walks packets in capture-arrival order and flags every forward jump in
/// the combined 32-bit ext-seq counter (see [`analyze::ext_seq`]) as a
/// loss. Backward jumps (reordering/duplication) are not counted as loss —
/// under-reporting an ambiguous case is safer than a false positive.
/// Packets whose payload doesn't parse as 2110-20 SRD are skipped (their
/// ext-seq is unknown).
fn detect_gaps(packets: &[PacketRecord]) -> Vec<SeqGap> {
    let mut gaps = Vec::new();
    let mut prev: Option<u32> = None;
    for p in packets {
        let Some(seq) = analyze::ext_seq(p) else {
            continue;
        };
        if let Some(prev_seq) = prev {
            let expected = prev_seq.wrapping_add(1);
            let delta = seq as i64 - expected as i64;
            if delta > 0 {
                gaps.push(SeqGap {
                    after_ext_seq: prev_seq,
                    missing: delta as u32,
                });
            }
        }
        prev = Some(seq);
    }
    gaps
}

fn compute_timing(packets: &[PacketRecord]) -> Option<Timing> {
    if packets.len() < 2 {
        return None;
    }
    let mut deltas: Vec<u64> = packets
        .windows(2)
        .map(|w| w[1].capture_ts_ns.saturating_sub(w[0].capture_ts_ns))
        .collect();
    let min_ns = *deltas.iter().min().unwrap();
    let max_ns = *deltas.iter().max().unwrap();
    let mean_ns = (deltas.iter().sum::<u64>() as f64 / deltas.len() as f64).round() as u64;
    deltas.sort_unstable();
    let idx = (((deltas.len() - 1) as f64) * 0.99).round() as usize;
    let p99_ns = deltas[idx];
    Some(Timing {
        min_ns,
        mean_ns,
        max_ns,
        p99_ns,
    })
}

pub fn all_stream_stats(analysis: &Analysis) -> Vec<StreamStats> {
    analysis
        .streams
        .iter()
        .map(|(key, packets)| compute(*key, packets))
        .collect()
}

pub fn render_text(analysis: &Analysis, streams: &[StreamStats]) -> String {
    let mut out = String::new();
    for s in streams {
        let _ = writeln!(
            out,
            "stream {}:{} ssrc=0x{:08x}",
            s.key.dst_ip, s.key.dst_port, s.key.ssrc
        );
        let _ = writeln!(out, "  payload_type: {}", s.payload_type);
        let _ = writeln!(out, "  packets: {}", s.packets);
        let _ = writeln!(
            out,
            "  frames: {} (marker packets: {})",
            s.frames, s.marker_packets
        );
        let _ = writeln!(out, "  bytes: {}", s.bytes);
        let _ = writeln!(out, "  duration_ns: {}", s.duration_ns);
        let _ = writeln!(out, "  bitrate_bps: {}", s.bitrate_bps);
        if s.gaps.is_empty() {
            let _ = writeln!(out, "  loss: none");
        } else {
            let total_missing: u32 = s.gaps.iter().map(|g| g.missing).sum();
            let _ = writeln!(
                out,
                "  loss: {} gap(s), {} packet(s) missing",
                s.gaps.len(),
                total_missing
            );
            for g in &s.gaps {
                let _ = writeln!(
                    out,
                    "    after ext_seq={} missing={}",
                    g.after_ext_seq, g.missing
                );
            }
        }
        match s.timing {
            Some(t) => {
                let _ = writeln!(
                    out,
                    "  inter_packet_ns: min={} mean={} max={} p99={}",
                    t.min_ns, t.mean_ns, t.max_ns, t.p99_ns
                );
            }
            None => {
                let _ = writeln!(out, "  inter_packet_ns: n/a (fewer than 2 packets)");
            }
        }
    }
    let _ = writeln!(
        out,
        "skipped: pcap_records={} non_udp_ipv4={} non_rtp={}",
        analysis.skipped.pcap_records, analysis.skipped.non_udp_ipv4, analysis.skipped.non_rtp
    );
    out
}

pub fn render_json(analysis: &Analysis, streams: &[StreamStats]) -> String {
    let mut out = String::new();
    out.push_str("{\n  \"streams\": [\n");
    for (i, s) in streams.iter().enumerate() {
        out.push_str("    {\n");
        let _ = writeln!(out, "      \"dst_ip\": \"{}\",", s.key.dst_ip);
        let _ = writeln!(out, "      \"dst_port\": {},", s.key.dst_port);
        let _ = writeln!(out, "      \"ssrc\": {},", s.key.ssrc);
        let _ = writeln!(out, "      \"payload_type\": {},", s.payload_type);
        let _ = writeln!(out, "      \"packets\": {},", s.packets);
        let _ = writeln!(out, "      \"frames\": {},", s.frames);
        let _ = writeln!(out, "      \"marker_packets\": {},", s.marker_packets);
        let _ = writeln!(out, "      \"bytes\": {},", s.bytes);
        let _ = writeln!(out, "      \"duration_ns\": {},", s.duration_ns);
        let _ = writeln!(out, "      \"bitrate_bps\": {},", s.bitrate_bps);
        out.push_str("      \"loss\": {\n");
        let _ = writeln!(out, "        \"gap_count\": {},", s.gaps.len());
        out.push_str("        \"gaps\": [");
        if s.gaps.is_empty() {
            out.push_str("]\n");
        } else {
            out.push('\n');
            for (gi, g) in s.gaps.iter().enumerate() {
                let comma = if gi + 1 < s.gaps.len() { "," } else { "" };
                let _ = writeln!(
                    out,
                    "          {{ \"after_ext_seq\": {}, \"missing\": {} }}{}",
                    g.after_ext_seq, g.missing, comma
                );
            }
            out.push_str("        ]\n");
        }
        out.push_str("      },\n");
        match s.timing {
            Some(t) => {
                out.push_str("      \"inter_packet_ns\": {\n");
                let _ = writeln!(out, "        \"min\": {},", t.min_ns);
                let _ = writeln!(out, "        \"mean\": {},", t.mean_ns);
                let _ = writeln!(out, "        \"max\": {},", t.max_ns);
                let _ = writeln!(out, "        \"p99\": {}", t.p99_ns);
                out.push_str("      }\n");
            }
            None => {
                out.push_str("      \"inter_packet_ns\": null\n");
            }
        }
        let comma = if i + 1 < streams.len() { "," } else { "" };
        let _ = writeln!(out, "    }}{comma}");
    }
    out.push_str("  ],\n");
    out.push_str("  \"skipped\": {\n");
    let _ = writeln!(
        out,
        "    \"pcap_records\": {},",
        analysis.skipped.pcap_records
    );
    let _ = writeln!(
        out,
        "    \"non_udp_ipv4\": {},",
        analysis.skipped.non_udp_ipv4
    );
    let _ = writeln!(out, "    \"non_rtp\": {}", analysis.skipped.non_rtp);
    out.push_str("  }\n");
    out.push_str("}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_detection_flags_forward_jump_only() {
        // Build minimal PacketRecords via analyze isn't convenient here
        // (rtp_payload must be a real SRD payload for ext_seq to resolve);
        // covered end-to-end by the synthetic-fixture integration test.
        assert_eq!(detect_gaps(&[]), Vec::<SeqGap>::new());
    }
}
