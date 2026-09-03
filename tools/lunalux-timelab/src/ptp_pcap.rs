//! Feeding a capture file to the PTP analyzer.
//!
//! The same [`Analyzer`](crate::ptp::Analyzer) serves live and recorded
//! traffic, so a committed fixture keeps producing the numbers a session
//! quoted from it (`goals/timing-research.md`: findings must be
//! re-verifiable). It is also how the analysis gets tested at all —
//! `fixtures/bmd_ptp_60s.pcap` is a golden vector no hardware is needed to
//! replay.
//!
//! One honest difference from a live run: pcap timestamps come from
//! Darwin's BPF, which stamps on the **wall clock** in microseconds and
//! offers no monotonic-domain alternative (`lunalux-net`'s `bpf` module
//! documents the same gap). A rate measured from a capture is therefore a
//! rate against NTP-disciplined time, not against the free-running counter
//! `lunalux-timebase` hands the engine. The report says which clock it
//! used; do not mix the two.

use lunalux_net::unwrap_ethernet;
use lunalux_pcap::PcapReader;

use crate::ptp::{Analysis, Analyzer, LocalClock, EVENT_PORT, GENERAL_PORT};

/// Ethernet, the only link type these captures use.
const DLT_EN10MB: u32 = 1;

/// Replays every PTP datagram in `bytes` through the analyzer.
///
/// `domain` filters as in a live run. Frames that are not IPv4/UDP, or not
/// on a PTP port, are skipped silently — a capture taken with a wider
/// filter is a normal thing to hand this.
pub fn analyze(bytes: &[u8], domain: Option<u8>) -> Result<Analysis, String> {
    let mut reader = PcapReader::new(bytes).map_err(|e| e.to_string())?;
    if reader.network != DLT_EN10MB {
        return Err(format!(
            "pcap link-layer type {} is not Ethernet (1)",
            reader.network
        ));
    }
    let nanos = reader.timestamp_is_nanos();

    // The first record's timestamp is the epoch every later one is
    // expressed against, so the analyzer never holds a Unix-epoch
    // nanosecond count in an `f64` — and it is also the anchor that lets it
    // still state an absolute offset. It has to be known before the first
    // observation, hence this look-ahead.
    let base = match reader.next() {
        Some(Ok(first)) => first.timestamp_ns(nanos),
        Some(Err(e)) => return Err(e.to_string()),
        None => 0,
    };

    let mut analyzer = Analyzer::new(
        domain,
        LocalClock {
            name: "pcap capture timestamps (Darwin BPF, wall clock)".to_string(),
            unix_anchor: Some((0.0, base as f64)),
        },
    );

    // Restart: the look-ahead consumed a record, and it may be a PTP one.
    let reader = PcapReader::new(bytes).map_err(|e| e.to_string())?;
    for record in reader {
        let record = record.map_err(|e| e.to_string())?;
        let local_ns = record.timestamp_ns(nanos) as f64 - base as f64;
        let Ok(udp) = unwrap_ethernet(record.data) else {
            continue;
        };
        if udp.dst_port != EVENT_PORT && udp.dst_port != GENERAL_PORT {
            continue;
        }
        analyzer.observe(local_ns, udp.src_ip, udp.payload);
    }
    Ok(analyzer.finish())
}

/// Reads a capture from disk and analyzes it.
pub fn analyze_file(path: &std::path::Path, domain: Option<u8>) -> Result<Analysis, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    analyze(&bytes, domain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::{MessageType, SMPTE_DEFAULT_DOMAIN};
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        // tools/lunalux-timelab -> workspace root -> fixtures/
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    /// The committed 60 s Blackmagic capture, replayed. These numbers are
    /// the fixture's own sidecar (`fixtures/bmd_ptp_60s.md`) restated as an
    /// assertion: 732 packets, Sync at 8/s and Announce at 4/s, domain 127,
    /// clockClass 248.
    #[test]
    fn the_committed_blackmagic_capture_replays_to_its_sidecar() {
        let analysis = analyze_file(&fixture("bmd_ptp_60s.pcap"), None).expect("fixture parses");
        assert_eq!(analysis.messages_seen, 732);
        assert_eq!(analysis.messages_rejected, 0);
        assert_eq!(analysis.domains_seen, vec![SMPTE_DEFAULT_DOMAIN]);
        assert_eq!(analysis.sources.len(), 1, "only the converter speaks PTP");

        let source = &analysis.sources[0];
        assert_eq!(source.clock.to_string(), "7c:2e:0d:ff:fe:1b:a4:74");
        assert_eq!(source.addresses, vec![Ipv4Addr::new(10, 0, 0, 2)]);
        assert!(!source.two_step, "the converter is a one-step master");
        assert_eq!(
            source.corrections_nonzero, 0,
            "nothing in this path is a transparent clock"
        );
        let announce = source.latest_announce.expect("Announce was seen");
        assert_eq!(announce.clock_class, 248);
        assert_eq!(announce.priority1, 127);
        assert_eq!(announce.priority2, 128);
        assert_eq!(announce.steps_removed, 0);
        assert_eq!(announce.time_source, 0xA0);

        // Rates: 8/s Sync and 4/s Announce over ~60 s.
        let sync_rate = source.rate_per_s(MessageType::Sync);
        let announce_rate = source.rate_per_s(MessageType::Announce);
        assert!((sync_rate - 8.0).abs() < 0.2, "sync rate {sync_rate}");
        assert!(
            (announce_rate - 4.0).abs() < 0.2,
            "announce rate {announce_rate}"
        );

        // And the whole point: a frequency offset comes out of it, with a
        // residual far smaller than the ramp it was fitted through.
        let track = analysis.track.expect("a master was tracked");
        let fit = track.raw.expect("enough samples");
        assert!(fit.span_secs > 55.0, "span {}", fit.span_secs);
        assert!(
            fit.ppm.abs() < 200.0,
            "a converter's oscillator should be within 200 ppm of ours, measured {}",
            fit.ppm
        );
        assert!(track.absolute_offset_ns.is_some());
    }

    #[test]
    fn a_non_pcap_file_is_an_error_not_a_panic() {
        assert!(analyze(b"not a pcap at all", None).is_err());
        assert!(analyze(&[], None).is_err());
    }

    #[test]
    fn a_domain_filter_excludes_everything_on_another_domain() {
        let analysis = analyze_file(&fixture("bmd_ptp_60s.pcap"), Some(0)).expect("fixture parses");
        assert_eq!(analysis.messages_seen, 732);
        assert_eq!(analysis.messages_parsed, 0);
        assert!(analysis.sources.is_empty());
    }

    /// A capture that is not a PTP capture still parses: the video fixture
    /// happens to carry the two PTP messages that fell inside its window
    /// (one Sync, one Announce — the converter announces continuously).
    /// One Sync is not a rate, so no clock track comes out of it, and that
    /// is the behaviour worth pinning: too little data reports itself as
    /// too little data rather than as a fitted number.
    #[test]
    fn a_capture_with_only_incidental_ptp_reports_no_rate() {
        let analysis =
            analyze_file(&fixture("bmd_1080p60_colorbars.pcap"), None).expect("fixture parses");
        assert_eq!(analysis.messages_seen, 2);
        assert_eq!(analysis.sources.len(), 1);
        assert_eq!(analysis.sources[0].count_of(MessageType::Sync), 1);
        assert!(analysis.track.is_none());
    }
}
