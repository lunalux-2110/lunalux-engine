//! Turning a classic pcap buffer into the UDP payloads of one stream.
//!
//! Wires [`crate::reader`] (the container format) to
//! [`lunalux_net::unwrap_ethernet`] (the Ethernet/VLAN/IPv4/UDP unwrap) —
//! the "give me this stream's packets" question every caller in this repo
//! actually asks. Two shapes of answer, because the two calling contexts
//! want different failure behavior:
//!
//! - [`read_udp_stream`] / [`destinations`] return [`PcapError`]: a pcap
//!   handed to a tool on the command line is user input, and malformed
//!   input is never a panic.
//! - [`Capture`] panics: it reads only fixtures this repo committed, so a
//!   bad file is a bug in the fixture, not input to be tolerated.

use std::net::Ipv4Addr;

use lunalux_net::unwrap_ethernet;

use crate::reader::{PcapError, PcapReader};

/// pcap `network` (data-link type) value for Ethernet — the only value
/// [`lunalux_net::unwrap_ethernet`] understands.
const LINKTYPE_ETHERNET: u32 = 1;

/// One replayable packet: the UDP payload a socket would have handed us,
/// and when the capture says it arrived.
#[derive(Debug, Clone)]
pub struct CapturedPacket {
    /// Capture timestamp, nanoseconds since the Unix epoch. Only
    /// *differences* between these matter to a replay.
    pub timestamp_ns: u64,
    /// UDP payload — the RTP packet.
    pub payload: Vec<u8>,
}

/// One IPv4/UDP destination seen in a capture, and how many packets went
/// to it.
pub type Destination = ((Ipv4Addr, u16), usize);

fn checked_reader(data: &[u8]) -> Result<PcapReader<'_>, PcapError> {
    let reader = PcapReader::new(data)?;
    if reader.network != LINKTYPE_ETHERNET {
        return Err(PcapError::UnsupportedLinkType {
            found: reader.network,
        });
    }
    Ok(reader)
}

/// Every UDP payload in `data` addressed to `dst:port`, in capture order.
///
/// An empty result is not an error here: "this capture has no packets for
/// that address" is a diagnosis the caller should phrase, since it knows
/// which address it asked for and why.
pub fn read_udp_stream(
    data: &[u8],
    dst: Ipv4Addr,
    port: u16,
) -> Result<Vec<CapturedPacket>, PcapError> {
    let reader = checked_reader(data)?;
    let nanos = reader.timestamp_is_nanos();
    let mut out = Vec::new();
    for record in reader {
        let record = record?;
        let Ok(udp) = unwrap_ethernet(record.data) else {
            continue;
        };
        if udp.dst_ip == dst && udp.dst_port == port {
            out.push(CapturedPacket {
                timestamp_ns: record.timestamp_ns(nanos),
                payload: udp.payload.to_vec(),
            });
        }
    }
    Ok(out)
}

/// Every distinct IPv4/UDP destination in the capture, busiest first — what
/// a tool prints when the user did not say which stream they meant.
pub fn destinations(data: &[u8]) -> Result<Vec<Destination>, PcapError> {
    let reader = checked_reader(data)?;
    let mut seen: Vec<Destination> = Vec::new();
    for record in reader {
        let record = record?;
        let Ok(udp) = unwrap_ethernet(record.data) else {
            continue;
        };
        let key = (udp.dst_ip, udp.dst_port);
        match seen.iter_mut().find(|(k, _)| *k == key) {
            Some((_, count)) => *count += 1,
            None => seen.push((key, 1)),
        }
    }
    seen.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    Ok(seen)
}

/// The UDP payloads of one stream, in capture order: exactly the bytes a
/// receiving socket would have handed us.
pub struct Capture {
    pub payloads: Vec<Vec<u8>>,
}

impl Capture {
    /// Extract every UDP payload sent to `dst` from a classic pcap file.
    ///
    /// Panics on a malformed capture: this is test code reading files the
    /// repository committed, so a bad file is a bug in the fixture, not
    /// input to be tolerated.
    pub fn read(pcap: &[u8], dst: Ipv4Addr, port: u16) -> Self {
        let payloads = read_udp_stream(pcap, dst, port)
            .expect("fixture is a well-formed Ethernet-linktype classic pcap")
            .into_iter()
            .map(|p| p.payload)
            .collect::<Vec<_>>();
        assert!(
            !payloads.is_empty(),
            "no {dst}:{port} packets in the capture"
        );
        Self { payloads }
    }

    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Indices, in capture order, of the packets whose RTP marker bit is set
    /// — i.e. the last packet of each frame.
    pub fn marker_indices(&self) -> Vec<usize> {
        self.payloads
            .iter()
            .enumerate()
            .filter(|(_, p)| st2110_core::rtp::parse(p).is_ok_and(|rtp| rtp.header.marker))
            .map(|(i, _)| i)
            .collect()
    }

    /// A copy of this capture with the packets at `indices` deleted — loss
    /// injection, applied to real hardware bytes.
    pub fn without(&self, indices: &[usize]) -> Vec<Vec<u8>> {
        self.payloads
            .iter()
            .enumerate()
            .filter(|(i, _)| !indices.contains(i))
            .map(|(_, p)| p.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-record little-endian classic pcap carrying one Ethernet/IPv4/
    /// UDP datagram of `payload`, built by hand so these tests need no
    /// fixture on disk.
    fn synth(payload: &[u8], dst: Ipv4Addr, port: u16, ts_s: u32, ts_us: u32) -> Vec<u8> {
        let mut udp = Vec::new();
        udp.extend_from_slice(&1234u16.to_be_bytes());
        udp.extend_from_slice(&port.to_be_bytes());
        udp.extend_from_slice(&((payload.len() + 8) as u16).to_be_bytes());
        udp.extend_from_slice(&0u16.to_be_bytes());
        udp.extend_from_slice(payload);

        let mut ip = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17, 0, 0];
        ip.extend_from_slice(&[10, 0, 0, 1]);
        ip.extend_from_slice(&dst.octets());
        let total = (ip.len() + udp.len()) as u16;
        ip[2..4].copy_from_slice(&total.to_be_bytes());
        ip.extend_from_slice(&udp);

        let mut eth = vec![0u8; 12];
        eth.extend_from_slice(&0x0800u16.to_be_bytes());
        eth.extend_from_slice(&ip);

        let mut file = Vec::new();
        file.extend_from_slice(&0xD4C3B2A1u32.to_be_bytes()); // little-endian micros magic
        file.extend_from_slice(&2u16.to_le_bytes());
        file.extend_from_slice(&4u16.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&65535u32.to_le_bytes());
        file.extend_from_slice(&LINKTYPE_ETHERNET.to_le_bytes());
        file.extend_from_slice(&ts_s.to_le_bytes());
        file.extend_from_slice(&ts_us.to_le_bytes());
        file.extend_from_slice(&(eth.len() as u32).to_le_bytes());
        file.extend_from_slice(&(eth.len() as u32).to_le_bytes());
        file.extend_from_slice(&eth);
        file
    }

    #[test]
    fn a_udp_payload_comes_back_with_its_capture_timestamp() {
        let group = Ipv4Addr::new(239, 10, 10, 1);
        let file = synth(b"hello", group, 5004, 7, 250_000);
        let packets = read_udp_stream(&file, group, 5004).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].payload, b"hello");
        // Microsecond magic: the 250_000 fraction is µs, not ns.
        assert_eq!(packets[0].timestamp_ns, 7_000_000_000 + 250_000_000);
    }

    #[test]
    fn packets_for_another_address_are_not_this_stream() {
        let group = Ipv4Addr::new(239, 10, 10, 1);
        let file = synth(b"hello", group, 5004, 0, 0);
        assert!(read_udp_stream(&file, group, 5005).unwrap().is_empty());
        assert!(read_udp_stream(&file, Ipv4Addr::new(239, 10, 10, 2), 5004)
            .unwrap()
            .is_empty());
        assert_eq!(
            destinations(&file).unwrap(),
            vec![((group, 5004), 1)],
            "but it is still visible as a destination the caller could pick"
        );
    }

    #[test]
    fn a_file_that_is_not_a_classic_pcap_is_an_error_not_a_panic() {
        assert_eq!(
            read_udp_stream(b"short", Ipv4Addr::LOCALHOST, 1).unwrap_err(),
            PcapError::TooShortGlobalHeader { len: 5 }
        );
        // pcapng's Section Header Block magic.
        let mut pcapng = vec![0x0A, 0x0D, 0x0D, 0x0A];
        pcapng.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            read_udp_stream(&pcapng, Ipv4Addr::LOCALHOST, 1).unwrap_err(),
            PcapError::UnknownMagic { .. }
        ));
    }

    #[test]
    fn a_truncated_record_is_reported_rather_than_silently_dropped() {
        let group = Ipv4Addr::new(239, 10, 10, 1);
        let mut file = synth(b"hello", group, 5004, 0, 0);
        file.truncate(file.len() - 4);
        assert!(matches!(
            read_udp_stream(&file, group, 5004).unwrap_err(),
            PcapError::TruncatedRecordData { .. }
        ));
    }

    #[test]
    fn capture_read_extracts_payloads_marker_indices_and_supports_loss_injection() {
        let group = Ipv4Addr::new(239, 10, 10, 1);
        let mut file = synth(b"A", group, 5004, 0, 0);
        // Second record: same stream, RTP marker bit set (0x80 in byte 1 of
        // the RTP header, which starts the payload here).
        let mut marked = vec![0x80u8, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        marked.extend_from_slice(b"B");
        let mut udp = Vec::new();
        udp.extend_from_slice(&1234u16.to_be_bytes());
        udp.extend_from_slice(&5004u16.to_be_bytes());
        udp.extend_from_slice(&((marked.len() + 8) as u16).to_be_bytes());
        udp.extend_from_slice(&0u16.to_be_bytes());
        udp.extend_from_slice(&marked);
        let mut ip = vec![0x45, 0, 0, 0, 0, 0, 0, 0, 64, 17, 0, 0];
        ip.extend_from_slice(&[10, 0, 0, 1]);
        ip.extend_from_slice(&group.octets());
        let total = (ip.len() + udp.len()) as u16;
        ip[2..4].copy_from_slice(&total.to_be_bytes());
        ip.extend_from_slice(&udp);
        let mut eth = vec![0u8; 12];
        eth.extend_from_slice(&0x0800u16.to_be_bytes());
        eth.extend_from_slice(&ip);
        file.extend_from_slice(&0u32.to_le_bytes()); // ts_sec
        file.extend_from_slice(&0u32.to_le_bytes()); // ts_usec
        file.extend_from_slice(&(eth.len() as u32).to_le_bytes());
        file.extend_from_slice(&(eth.len() as u32).to_le_bytes());
        file.extend_from_slice(&eth);

        let capture = Capture::read(&file, group, 5004);
        assert_eq!(capture.len(), 2);
        assert_eq!(capture.marker_indices(), vec![1]);
        assert_eq!(capture.without(&[0]).len(), 1);
    }

    #[test]
    #[should_panic(expected = "no")]
    fn capture_read_panics_when_the_stream_is_empty() {
        let group = Ipv4Addr::new(239, 10, 10, 1);
        let file = synth(b"hello", group, 5004, 0, 0);
        Capture::read(&file, group, 5005);
    }
}
