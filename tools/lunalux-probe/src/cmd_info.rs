//! `probe info <file.pcap>`: identifies streams and reports their basic
//! parameters — packet count, payload type, byte rate, and geometry/cadence
//! inferred from SRD headers.

use crate::analyze::{self, Analysis};
use std::fmt::Write as _;

pub fn render_text(analysis: &Analysis) -> String {
    let mut out = String::new();
    if analysis.streams.is_empty() {
        out.push_str("no RTP streams found\n");
    }
    for (key, packets) in &analysis.streams {
        let _ = writeln!(
            out,
            "stream {}:{} ssrc=0x{:08x}",
            key.dst_ip, key.dst_port, key.ssrc
        );
        let payload_type = packets.first().map(|p| p.rtp.payload_type).unwrap_or(0);
        let _ = writeln!(out, "  packets: {}", packets.len());
        let _ = writeln!(out, "  payload_type: {payload_type}");

        let bytes: u64 = packets.iter().map(|p| p.wire_len as u64).sum();
        let duration_ns = match (packets.first(), packets.last()) {
            (Some(a), Some(b)) => b.capture_ts_ns.saturating_sub(a.capture_ts_ns),
            _ => 0,
        };
        if duration_ns > 0 {
            let bps = (bytes as f64 * 8.0 * 1_000_000_000.0 / duration_ns as f64).round() as u64;
            let _ = writeln!(out, "  byte_rate: {} B/s ({} bps)", bps / 8, bps);
        } else {
            let _ = writeln!(
                out,
                "  byte_rate: n/a (single packet or zero-duration capture)"
            );
        }

        match analyze::infer_geometry(packets) {
            Some(g) => {
                let _ = writeln!(
                    out,
                    "  geometry: {}x{} (inferred from SRDs)",
                    g.width, g.height
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    "  geometry: unknown (no packet parsed as a 2110-20 SRD payload)"
                );
            }
        }

        let cadence = analyze::frame_cadence(packets);
        match cadence.avg_frame_interval_ns {
            Some(interval_ns) if interval_ns > 0 => {
                let fps = 1_000_000_000.0 / interval_ns as f64;
                let _ = writeln!(
                    out,
                    "  frame_cadence: {} frames ({} marker packets), ~{:.2} ms/frame (~{:.2} fps)",
                    cadence.frame_count,
                    cadence.marker_packets,
                    interval_ns as f64 / 1_000_000.0,
                    fps
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "  frame_cadence: {} frames ({} marker packets), interval n/a",
                    cadence.frame_count, cadence.marker_packets
                );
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

/// The stable machine-readable form of `probe info`, schema-matched to
/// [`render_text`]'s fields (M1-05 flagged text-scraping as debt for
/// anything that needs `info`'s numbers; this is what pays it off — see
/// `tests/oracle_fixtures.rs`).
pub fn render_json(analysis: &Analysis) -> String {
    let mut out = String::new();
    out.push_str("{\n  \"streams\": [\n");
    let n = analysis.streams.len();
    for (i, (key, packets)) in analysis.streams.iter().enumerate() {
        out.push_str("    {\n");
        let _ = writeln!(out, "      \"dst_ip\": \"{}\",", key.dst_ip);
        let _ = writeln!(out, "      \"dst_port\": {},", key.dst_port);
        let _ = writeln!(out, "      \"ssrc\": {},", key.ssrc);
        let payload_type = packets.first().map(|p| p.rtp.payload_type).unwrap_or(0);
        let _ = writeln!(out, "      \"payload_type\": {payload_type},");
        let _ = writeln!(out, "      \"packets\": {},", packets.len());

        let bytes: u64 = packets.iter().map(|p| p.wire_len as u64).sum();
        let duration_ns = match (packets.first(), packets.last()) {
            (Some(a), Some(b)) => b.capture_ts_ns.saturating_sub(a.capture_ts_ns),
            _ => 0,
        };
        let _ = writeln!(out, "      \"bytes\": {bytes},");
        let _ = writeln!(out, "      \"duration_ns\": {duration_ns},");
        if duration_ns > 0 {
            let bps = (bytes as f64 * 8.0 * 1_000_000_000.0 / duration_ns as f64).round() as u64;
            let _ = writeln!(out, "      \"byte_rate_bps\": {bps},");
        } else {
            out.push_str("      \"byte_rate_bps\": null,\n");
        }

        match analyze::infer_geometry(packets) {
            Some(g) => {
                let _ = writeln!(
                    out,
                    "      \"geometry\": {{ \"width\": {}, \"height\": {} }},",
                    g.width, g.height
                );
            }
            None => out.push_str("      \"geometry\": null,\n"),
        }

        let cadence = analyze::frame_cadence(packets);
        out.push_str("      \"frame_cadence\": {\n");
        let _ = writeln!(out, "        \"frame_count\": {},", cadence.frame_count);
        let _ = writeln!(
            out,
            "        \"marker_packets\": {},",
            cadence.marker_packets
        );
        match cadence.avg_frame_interval_ns {
            Some(interval_ns) if interval_ns > 0 => {
                let fps = 1_000_000_000.0 / interval_ns as f64;
                let _ = writeln!(out, "        \"avg_frame_interval_ns\": {interval_ns},");
                let _ = writeln!(out, "        \"fps\": {fps}");
            }
            _ => {
                out.push_str("        \"avg_frame_interval_ns\": null,\n");
                out.push_str("        \"fps\": null\n");
            }
        }
        out.push_str("      }\n");
        out.push_str("    }");
        out.push_str(if i + 1 < n { ",\n" } else { "\n" });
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
