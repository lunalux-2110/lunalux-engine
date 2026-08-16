//! Packet unwrap: Ethernet II → (optional 802.1Q VLAN) → IPv4 → UDP.
//!
//! Per the task brief, non-UDP/non-IPv4 traffic (and anything too short or
//! structurally inconsistent to safely read) is not an error — captures
//! routinely contain ARP, IGMP, PTP, unrelated multicast, etc. alongside the
//! 2110 streams we care about. [`unwrap_ethernet`] reports these as a
//! [`SkipReason`] for the caller to count, never as a hard error.

const ETHERNET_HEADER_LEN: usize = 14;
const VLAN_TAG_LEN: usize = 4;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_VLAN: u16 = 0x8100;
const IP_PROTO_UDP: u8 = 17;
const UDP_HEADER_LEN: usize = 8;

/// Why a captured frame wasn't turned into a [`UdpPacket`]. Not an error —
/// counted by the caller and otherwise ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Shorter than a minimal Ethernet header.
    FrameTooShort,
    /// EtherType (after skipping an optional VLAN tag) wasn't IPv4.
    NotIpv4 { ethertype: u16 },
    /// The VLAN tag's own 4 bytes were cut short.
    VlanTagTruncated,
    /// The frame claimed IPv4 but the version nibble said otherwise.
    NotIpv4Version { version: u8 },
    /// IPv4 header (including options) didn't fit in the frame.
    IpHeaderTruncated,
    /// IPv4 IHL claimed a header shorter than the mandatory 20 bytes.
    IpHeaderTooShort { ihl_bytes: usize },
    /// IPv4 total length claimed more bytes than the frame actually has.
    IpTotalLenExceedsFrame { total_len: u16, available: usize },
    /// IP protocol field wasn't UDP (17).
    NotUdp { protocol: u8 },
    /// UDP header (8 bytes) didn't fit within the IPv4 payload.
    UdpHeaderTruncated,
    /// UDP length field claimed more than the remaining IPv4 payload.
    UdpLengthExceedsPayload { udp_len: u16, available: usize },
}

/// A parsed UDP/IPv4 packet, payload borrowed from the original frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpPacket<'a> {
    pub src_ip: std::net::Ipv4Addr,
    pub dst_ip: std::net::Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    pub payload: &'a [u8],
}

/// Unwraps one captured Ethernet II frame down to its UDP payload, skipping
/// (not erroring on) an optional single 802.1Q VLAN tag along the way.
pub fn unwrap_ethernet(frame: &[u8]) -> Result<UdpPacket<'_>, SkipReason> {
    if frame.len() < ETHERNET_HEADER_LEN {
        return Err(SkipReason::FrameTooShort);
    }
    let mut cursor = 12; // dst mac(6) + src mac(6)
    let mut ethertype = u16::from_be_bytes([frame[cursor], frame[cursor + 1]]);
    cursor += 2;

    if ethertype == ETHERTYPE_VLAN {
        if frame.len() < cursor + VLAN_TAG_LEN {
            return Err(SkipReason::VlanTagTruncated);
        }
        // Skip the 2-byte TCI; the real EtherType follows it.
        ethertype = u16::from_be_bytes([frame[cursor + 2], frame[cursor + 3]]);
        cursor += VLAN_TAG_LEN;
    }

    if ethertype != ETHERTYPE_IPV4 {
        return Err(SkipReason::NotIpv4 { ethertype });
    }

    unwrap_ipv4(&frame[cursor..])
}

fn unwrap_ipv4(ip: &[u8]) -> Result<UdpPacket<'_>, SkipReason> {
    if ip.is_empty() {
        return Err(SkipReason::IpHeaderTruncated);
    }
    let version = ip[0] >> 4;
    if version != 4 {
        return Err(SkipReason::NotIpv4Version { version });
    }
    let ihl_bytes = (ip[0] & 0x0F) as usize * 4;
    if ihl_bytes < 20 {
        return Err(SkipReason::IpHeaderTooShort { ihl_bytes });
    }
    if ip.len() < ihl_bytes {
        return Err(SkipReason::IpHeaderTruncated);
    }
    let total_len = u16::from_be_bytes([ip[2], ip[3]]);
    if total_len as usize > ip.len() {
        return Err(SkipReason::IpTotalLenExceedsFrame {
            total_len,
            available: ip.len(),
        });
    }
    let protocol = ip[9];
    let src_ip = std::net::Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
    let dst_ip = std::net::Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);

    if protocol != IP_PROTO_UDP {
        return Err(SkipReason::NotUdp { protocol });
    }

    // IPv4 total_len (not the frame/trailer length, which may include
    // padding) bounds the real payload; options already skipped via ihl_bytes.
    let ip_payload = &ip[ihl_bytes..total_len as usize];
    unwrap_udp(ip_payload, src_ip, dst_ip)
}

fn unwrap_udp(
    udp: &[u8],
    src_ip: std::net::Ipv4Addr,
    dst_ip: std::net::Ipv4Addr,
) -> Result<UdpPacket<'_>, SkipReason> {
    if udp.len() < UDP_HEADER_LEN {
        return Err(SkipReason::UdpHeaderTruncated);
    }
    let src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]);
    if (udp_len as usize) < UDP_HEADER_LEN || udp_len as usize > udp.len() {
        return Err(SkipReason::UdpLengthExceedsPayload {
            udp_len,
            available: udp.len(),
        });
    }
    let payload = &udp[UDP_HEADER_LEN..udp_len as usize];
    Ok(UdpPacket {
        src_ip,
        dst_ip,
        src_port,
        dst_port,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// Builds a minimal Ethernet+IPv4+UDP frame carrying `payload`, with an
    /// optional 802.1Q tag.
    fn build_frame(vlan: Option<u16>, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&[0xAA; 6]); // dst mac
        f.extend_from_slice(&[0xBB; 6]); // src mac
        if let Some(vid) = vlan {
            f.extend_from_slice(&ETHERTYPE_VLAN.to_be_bytes());
            f.extend_from_slice(&vid.to_be_bytes()); // TCI (PCP/DEI/VID packed; test doesn't care)
        }
        f.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());

        let udp_len = UDP_HEADER_LEN + payload.len();
        let total_len = 20 + udp_len;
        f.push(0x45); // version 4, IHL 5
        f.push(0x00); // DSCP/ECN
        f.extend_from_slice(&(total_len as u16).to_be_bytes());
        f.extend_from_slice(&[0x00, 0x00]); // identification
        f.extend_from_slice(&[0x00, 0x00]); // flags/fragment offset
        f.push(64); // TTL
        f.push(IP_PROTO_UDP);
        f.extend_from_slice(&[0x00, 0x00]); // checksum (unchecked here)
        f.extend_from_slice(&[239, 1, 1, 1]); // src ip
        f.extend_from_slice(&[239, 2, 2, 2]); // dst ip

        f.extend_from_slice(&5000u16.to_be_bytes()); // src port
        f.extend_from_slice(&20000u16.to_be_bytes()); // dst port
        f.extend_from_slice(&(udp_len as u16).to_be_bytes());
        f.extend_from_slice(&[0x00, 0x00]); // udp checksum
        f.extend_from_slice(payload);
        f
    }

    #[test]
    fn golden_plain_udp() {
        let frame = build_frame(None, &[0xDE, 0xAD, 0xBE, 0xEF]);
        let pkt = unwrap_ethernet(&frame).unwrap();
        assert_eq!(pkt.src_ip, Ipv4Addr::new(239, 1, 1, 1));
        assert_eq!(pkt.dst_ip, Ipv4Addr::new(239, 2, 2, 2));
        assert_eq!(pkt.src_port, 5000);
        assert_eq!(pkt.dst_port, 20000);
        assert_eq!(pkt.payload, &[0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn golden_vlan_tagged_udp() {
        let frame = build_frame(Some(0x0064), &[1, 2, 3]);
        let pkt = unwrap_ethernet(&frame).unwrap();
        assert_eq!(pkt.payload, &[1, 2, 3]);
    }

    #[test]
    fn skips_non_ipv4_ethertype() {
        let mut frame = build_frame(None, &[1]);
        frame[12] = 0x86;
        frame[13] = 0xDD; // IPv6 ethertype
        let err = unwrap_ethernet(&frame).unwrap_err();
        assert_eq!(err, SkipReason::NotIpv4 { ethertype: 0x86DD });
    }

    #[test]
    fn skips_non_udp_protocol() {
        let mut frame = build_frame(None, &[1, 2]);
        frame[14 + 9] = 6; // TCP
        let err = unwrap_ethernet(&frame).unwrap_err();
        assert_eq!(err, SkipReason::NotUdp { protocol: 6 });
    }

    #[test]
    fn skips_frame_too_short() {
        let frame = [0u8; 10];
        let err = unwrap_ethernet(&frame).unwrap_err();
        assert_eq!(err, SkipReason::FrameTooShort);
    }

    #[test]
    fn skips_truncated_ip_header() {
        let mut frame = build_frame(None, &[1, 2, 3, 4]);
        frame.truncate(14 + 10); // chop mid IPv4 header
        let err = unwrap_ethernet(&frame).unwrap_err();
        assert_eq!(err, SkipReason::IpHeaderTruncated);
    }

    #[test]
    fn skips_truncated_udp_header() {
        // IP total_len declares only 4 bytes of "UDP" payload (less than
        // the mandatory 8-byte UDP header), consistent with the frame's
        // actual length — so this fails at the UDP layer, not the IP
        // length sanity check.
        let mut f = Vec::new();
        f.extend_from_slice(&[0xAA; 6]);
        f.extend_from_slice(&[0xBB; 6]);
        f.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let total_len: u16 = 20 + 4;
        f.push(0x45);
        f.push(0x00);
        f.extend_from_slice(&total_len.to_be_bytes());
        f.extend_from_slice(&[0x00, 0x00]);
        f.extend_from_slice(&[0x00, 0x00]);
        f.push(64);
        f.push(IP_PROTO_UDP);
        f.extend_from_slice(&[0x00, 0x00]);
        f.extend_from_slice(&[239, 1, 1, 1]);
        f.extend_from_slice(&[239, 2, 2, 2]);
        f.extend_from_slice(&[1, 2, 3, 4]); // only 4 bytes, short of UDP_HEADER_LEN

        let err = unwrap_ethernet(&f).unwrap_err();
        assert_eq!(err, SkipReason::UdpHeaderTruncated);
    }
}
