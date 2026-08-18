//! Just enough classic-pcap reading to replay a fixture: capture
//! timestamps and the UDP payloads sent to one address.
//!
//! # This is the third copy, and that is the point at which it should stop
//!
//! `lunalux-probe` has a complete pcap reader, but it lives inside a binary
//! crate. `lunalux-stream`'s tests have a minimal one, with a comment
//! saying so and a promise recorded in the M2-02 SESSION-NOTES: *"If a
//! third caller ever wants it, the fixture-replay helper belongs in a
//! shared dev-only crate."* This module is that third caller. Extracting
//! the shared crate is new public surface beyond M3-01's brief, so it is
//! proposed in this task's SESSION-NOTES rather than done here — but the
//! promise has now come due and this comment exists so the next session
//! does not have to rediscover it.
//!
//! What is here is the subset a replay source needs: record timestamps
//! (which the viewer paces playback by) and IPv4/UDP payloads. Malformed
//! input is an error value, never a panic — a pcap handed to a viewer on
//! the command line is user input, unlike a fixture a test reads.

use std::net::Ipv4Addr;

use thiserror::Error;

const GLOBAL_HEADER_LEN: usize = 24;
const RECORD_HEADER_LEN: usize = 16;
const LINKTYPE_ETHERNET: u32 = 1;

const MAGIC_MICROS: u32 = 0xA1B2_C3D4;
const MAGIC_MICROS_SWAPPED: u32 = 0xD4C3_B2A1;
const MAGIC_NANOS: u32 = 0xA1B2_3C4D;
const MAGIC_NANOS_SWAPPED: u32 = 0x4D3C_B2A1;

/// Why a capture could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PcapError {
    #[error("file is {len} bytes, too short for a 24-byte pcap global header")]
    TooShort { len: usize },
    #[error(
        "unrecognized magic number 0x{magic:08X}: not a classic pcap file (pcapng is not supported)"
    )]
    UnknownMagic { magic: u32 },
    #[error("link type {link_type} is not Ethernet (1); only Ethernet captures can be replayed")]
    NotEthernet { link_type: u32 },
    #[error("truncated record at byte {at}")]
    TruncatedRecord { at: usize },
}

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
    let mut out = Vec::new();
    for record in records(data)? {
        let record = record?;
        let Some((ip, p, payload)) = udp_payload(record.frame) else {
            continue;
        };
        if ip == dst && p == port {
            out.push(CapturedPacket {
                timestamp_ns: record.timestamp_ns,
                payload: payload.to_vec(),
            });
        }
    }
    Ok(out)
}

/// One IPv4/UDP destination seen in a capture, and how many packets went
/// to it.
pub type Destination = ((Ipv4Addr, u16), usize);

/// Every distinct IPv4/UDP destination in the capture, busiest first — what
/// a viewer prints when the user did not say which stream they meant.
pub fn destinations(data: &[u8]) -> Result<Vec<Destination>, PcapError> {
    let mut seen: Vec<Destination> = Vec::new();
    for record in records(data)? {
        let record = record?;
        let Some((ip, port, _)) = udp_payload(record.frame) else {
            continue;
        };
        match seen.iter_mut().find(|(key, _)| *key == (ip, port)) {
            Some((_, count)) => *count += 1,
            None => seen.push(((ip, port), 1)),
        }
    }
    seen.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    Ok(seen)
}

struct Record<'a> {
    timestamp_ns: u64,
    frame: &'a [u8],
}

/// Iterate the capture's records, validating the global header first.
fn records(data: &[u8]) -> Result<RecordIter<'_>, PcapError> {
    if data.len() < GLOBAL_HEADER_LEN {
        return Err(PcapError::TooShort { len: data.len() });
    }
    let magic = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let (big_endian, nanos) = match magic {
        MAGIC_MICROS => (true, false),
        MAGIC_MICROS_SWAPPED => (false, false),
        MAGIC_NANOS => (true, true),
        MAGIC_NANOS_SWAPPED => (false, true),
        magic => return Err(PcapError::UnknownMagic { magic }),
    };
    let link_type = read_u32(&data[20..24], big_endian);
    if link_type != LINKTYPE_ETHERNET {
        return Err(PcapError::NotEthernet { link_type });
    }
    Ok(RecordIter {
        data,
        cursor: GLOBAL_HEADER_LEN,
        big_endian,
        nanos,
        done: false,
    })
}

struct RecordIter<'a> {
    data: &'a [u8],
    cursor: usize,
    big_endian: bool,
    nanos: bool,
    /// Fused after the first error, so a truncated tail is reported once.
    done: bool,
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Result<Record<'a>, PcapError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.cursor >= self.data.len() {
            return None;
        }
        if self.cursor + RECORD_HEADER_LEN > self.data.len() {
            self.done = true;
            return Some(Err(PcapError::TruncatedRecord { at: self.cursor }));
        }
        let header = &self.data[self.cursor..self.cursor + RECORD_HEADER_LEN];
        let seconds = read_u32(&header[0..4], self.big_endian) as u64;
        let fraction = read_u32(&header[4..8], self.big_endian) as u64;
        let incl_len = read_u32(&header[8..12], self.big_endian) as usize;
        let start = self.cursor + RECORD_HEADER_LEN;
        let Some(end) = start
            .checked_add(incl_len)
            .filter(|e| *e <= self.data.len())
        else {
            self.done = true;
            return Some(Err(PcapError::TruncatedRecord { at: start }));
        };
        self.cursor = end;
        let frac_ns = if self.nanos {
            fraction
        } else {
            fraction * 1_000
        };
        Some(Ok(Record {
            timestamp_ns: seconds * 1_000_000_000 + frac_ns,
            frame: &self.data[start..end],
        }))
    }
}

/// Destination address, destination port and payload of an Ethernet frame
/// carrying IPv4/UDP; `None` for anything else (VLAN tags, IPv6, ARP,
/// fragments, truncated frames).
fn udp_payload(frame: &[u8]) -> Option<(Ipv4Addr, u16, &[u8])> {
    // Ethernet II: 12 bytes of addresses, 2 of ethertype.
    let ethertype = u16::from_be_bytes([*frame.get(12)?, *frame.get(13)?]);
    if ethertype != 0x0800 {
        return None;
    }
    let ip = frame.get(14..)?;
    let version_ihl = *ip.first()?;
    if version_ihl >> 4 != 4 {
        return None;
    }
    let ihl = (version_ihl & 0x0F) as usize * 4;
    if ihl < 20 {
        return None;
    }
    if *ip.get(9)? != 17 {
        // Not UDP.
        return None;
    }
    // A fragmented datagram has no complete UDP header of its own; the
    // fixtures never contain one, and guessing at reassembly here would be
    // a worse answer than skipping it.
    let flags_fragment = u16::from_be_bytes([*ip.get(6)?, *ip.get(7)?]);
    if flags_fragment & 0x1FFF != 0 {
        return None;
    }
    let dst = Ipv4Addr::new(*ip.get(16)?, *ip.get(17)?, *ip.get(18)?, *ip.get(19)?);
    let udp = ip.get(ihl..)?;
    let dst_port = u16::from_be_bytes([*udp.get(2)?, *udp.get(3)?]);
    let udp_len = u16::from_be_bytes([*udp.get(4)?, *udp.get(5)?]) as usize;
    // Trust the UDP length header, but never past what was captured.
    let payload_len = udp_len.saturating_sub(8).min(udp.len().saturating_sub(8));
    Some((dst, dst_port, udp.get(8..8 + payload_len)?))
}

fn read_u32(bytes: &[u8], big_endian: bool) -> u32 {
    let raw = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if big_endian {
        u32::from_be_bytes(raw)
    } else {
        u32::from_le_bytes(raw)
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
        file.extend_from_slice(&MAGIC_MICROS_SWAPPED.to_be_bytes());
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
            "but it is still visible as a destination the user could pick"
        );
    }

    #[test]
    fn a_file_that_is_not_a_classic_pcap_is_an_error_not_a_panic() {
        assert_eq!(
            read_udp_stream(b"short", Ipv4Addr::LOCALHOST, 1).unwrap_err(),
            PcapError::TooShort { len: 5 }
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
            PcapError::TruncatedRecord { .. }
        ));
    }
}
