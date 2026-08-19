//! Link-layer unwrap: captured frame → IPv4 → UDP payload.
//!
//! The IP stack normally does this for us. The BPF receive path (ADR 0012)
//! taps *above* the stack, so this crate has to do it itself — and Probe
//! has to do the same thing to a pcap file, which is why the logic lives
//! here, once, rather than in two places that drift. M3-03's `lunalux-pcap`
//! is the third caller; see the M2-09 SESSION-NOTES on where this module
//! should finally live.
//!
//! Nothing here is an error in the [`crate::NetError`] sense. A capture
//! carries ARP, IGMP, PTP, IPv6 and other people's multicast alongside the
//! flow we want, and a link-layer receive path meets malformed frames as a
//! matter of course: both come back as a [`SkipReason`] for the caller to
//! count (packet-model.md rule 3), never as a failure.

use std::net::Ipv4Addr;

const ETHERNET_HEADER_LEN: usize = 14;
const VLAN_TAG_LEN: usize = 4;
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_VLAN: u16 = 0x8100;
const IP_PROTO_UDP: u8 = 17;
const UDP_HEADER_LEN: usize = 8;

/// The `DLT_NULL` pseudo-header: 4 bytes of address family in *host* byte
/// order (which is why readers have to accept both endiannesses).
const NULL_HEADER_LEN: usize = 4;

/// `AF_INET`, the only address family a `DLT_NULL` frame may carry here.
/// Spelled out rather than taken from `libc` so this module stays free of
/// platform bindings — it parses bytes, and a pcap written on one host is
/// read on another.
pub(crate) const AF_INET: u32 = 2;

/// What the frames on a capture source are wrapped in.
///
/// Only the two link types this project meets are modelled: real Ethernet
/// (every NIC, and every pcap this repo has) and Darwin's loopback
/// encapsulation, which the loopback tests run over. Anything else is
/// reported rather than guessed at — a receive path that silently
/// mis-parses frames is exactly the silent-loss failure this project
/// treats as the cardinal sin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkType {
    /// `DLT_EN10MB` (1): Ethernet II, optionally one 802.1Q tag.
    Ethernet,
    /// `DLT_NULL` (0): 4-byte host-order address family, then the IP
    /// header. What `lo0` produces on Darwin.
    Null,
}

impl LinkType {
    /// Decode a BPF/pcap link-type number, or `None` if this crate cannot
    /// parse frames of that kind.
    pub fn from_dlt(dlt: u32) -> Option<Self> {
        match dlt {
            0 => Some(LinkType::Null),
            1 => Some(LinkType::Ethernet),
            _ => None,
        }
    }
}

/// Why a captured frame wasn't turned into a [`UdpPacket`]. Not an error —
/// counted by the caller and otherwise ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Shorter than a minimal link-layer header.
    FrameTooShort,
    /// EtherType (after skipping an optional VLAN tag) wasn't IPv4.
    NotIpv4 { ethertype: u16 },
    /// The VLAN tag's own 4 bytes were cut short.
    VlanTagTruncated,
    /// A `DLT_NULL` frame whose address family was not `AF_INET`.
    NotInetFamily { family: u32 },
    /// The frame claimed IPv4 but the version nibble said otherwise.
    NotIpv4Version { version: u8 },
    /// IPv4 header (including options) didn't fit in the frame.
    IpHeaderTruncated,
    /// IPv4 IHL claimed a header shorter than the mandatory 20 bytes.
    IpHeaderTooShort { ihl_bytes: usize },
    /// IPv4 total length claimed more bytes than the frame actually has.
    IpTotalLenExceedsFrame { total_len: u16, available: usize },
    /// An IPv4 fragment. Reassembly is the IP stack's job and this parser
    /// is used where there is no IP stack; ST 2110 does not fragment, so a
    /// fragment here is somebody else's traffic or a broken sender.
    IpFragmented,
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
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub src_port: u16,
    pub dst_port: u16,
    /// The UDP checksum field as it arrived. Zero means the sender did not
    /// compute one, which RFC 768 permits over IPv4 and which the
    /// Blackmagic sender in `fixtures/` does — see
    /// [`UdpPacket::checksum_ok`].
    pub checksum: u16,
    pub payload: &'a [u8],
}

impl UdpPacket<'_> {
    /// Whether this datagram's UDP checksum verifies.
    ///
    /// `true` when the sender left the checksum field zero: RFC 768 makes
    /// the UDP-over-IPv4 checksum optional and "0" means "not computed",
    /// so there is nothing to disagree with. Every 2110 capture in
    /// `fixtures/` is of that kind.
    ///
    /// Why this is ours to check at all: on the BPF receive path nothing
    /// has validated the datagram before us — `ip_input`/`udp_input`,
    /// which normally would, are the layers ADR 0012 routes around.
    pub fn checksum_ok(&self) -> bool {
        if self.checksum == 0 {
            return true;
        }
        // The IPv4 pseudo-header, then the UDP header as it was on the
        // wire (checksum field included), then the payload. A correct
        // datagram sums to 0xFFFF in ones' complement.
        let udp_len = (UDP_HEADER_LEN + self.payload.len()) as u16;
        let header = [
            u16::from_be_bytes([self.src_ip.octets()[0], self.src_ip.octets()[1]]),
            u16::from_be_bytes([self.src_ip.octets()[2], self.src_ip.octets()[3]]),
            u16::from_be_bytes([self.dst_ip.octets()[0], self.dst_ip.octets()[1]]),
            u16::from_be_bytes([self.dst_ip.octets()[2], self.dst_ip.octets()[3]]),
            IP_PROTO_UDP as u16,
            udp_len,
            self.src_port,
            self.dst_port,
            udp_len,
            self.checksum,
        ];
        let mut sum: u64 = header.iter().map(|&word| word as u64).sum();
        sum += ones_complement_sum(self.payload);
        fold(sum) == 0xFFFF
    }
}

/// Ones' complement sum of `bytes` as big-endian 16-bit words, with a
/// final odd byte padded on the right — the shape both the UDP and IPv4
/// checksums are defined in.
///
/// Eight bytes at a time: at 1080p60 this runs over ~316 MB/s of payload,
/// so a byte-at-a-time loop would be a measurable slice of the RX thread's
/// budget while this is a small fraction of one core. The `u64`
/// accumulator cannot overflow — 2^61 words would be needed.
fn ones_complement_sum(bytes: &[u8]) -> u64 {
    let mut sum: u64 = 0;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in chunks.by_ref() {
        let word = u64::from_be_bytes(chunk.try_into().expect("chunks_exact(8)"));
        sum += (word >> 48) & 0xFFFF;
        sum += (word >> 32) & 0xFFFF;
        sum += (word >> 16) & 0xFFFF;
        sum += word & 0xFFFF;
    }
    let tail = chunks.remainder();
    let mut pairs = tail.chunks_exact(2);
    for pair in pairs.by_ref() {
        sum += u16::from_be_bytes([pair[0], pair[1]]) as u64;
    }
    if let [last] = pairs.remainder() {
        sum += u16::from_be_bytes([*last, 0]) as u64;
    }
    sum
}

/// Fold a wide ones' complement accumulator down to 16 bits.
fn fold(mut sum: u64) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum as u16
}

/// Unwrap one captured frame of `link` down to its UDP payload.
pub fn unwrap_frame(link: LinkType, frame: &[u8]) -> Result<UdpPacket<'_>, SkipReason> {
    match link {
        LinkType::Ethernet => unwrap_ethernet(frame),
        LinkType::Null => unwrap_null(frame),
    }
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

/// Unwraps one `DLT_NULL` frame: 4 bytes of address family in host byte
/// order, then the IPv4 header.
///
/// Both endiannesses of the family word are accepted, which is what every
/// reader of this encapsulation does: the field is written in the
/// *capturing* host's byte order and carries no marker saying which.
fn unwrap_null(frame: &[u8]) -> Result<UdpPacket<'_>, SkipReason> {
    if frame.len() < NULL_HEADER_LEN {
        return Err(SkipReason::FrameTooShort);
    }
    let word = [frame[0], frame[1], frame[2], frame[3]];
    let family = u32::from_ne_bytes(word);
    let swapped = u32::from_ne_bytes(word).swap_bytes();
    if family != AF_INET && swapped != AF_INET {
        return Err(SkipReason::NotInetFamily { family });
    }
    unwrap_ipv4(&frame[NULL_HEADER_LEN..])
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
    // MF set or a non-zero fragment offset: not a whole datagram, and
    // there is no reassembly here by design.
    let flags_and_offset = u16::from_be_bytes([ip[6], ip[7]]);
    if flags_and_offset & 0x3FFF != 0 {
        return Err(SkipReason::IpFragmented);
    }
    let protocol = ip[9];
    let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
    let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);

    if protocol != IP_PROTO_UDP {
        return Err(SkipReason::NotUdp { protocol });
    }

    // IPv4 total_len (not the frame/trailer length, which may include
    // padding) bounds the real payload; options already skipped via ihl_bytes.
    let ip_payload = &ip[ihl_bytes..total_len as usize];
    unwrap_udp(ip_payload, src_ip, dst_ip)
}

fn unwrap_udp(udp: &[u8], src_ip: Ipv4Addr, dst_ip: Ipv4Addr) -> Result<UdpPacket<'_>, SkipReason> {
    if udp.len() < UDP_HEADER_LEN {
        return Err(SkipReason::UdpHeaderTruncated);
    }
    let src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]);
    let checksum = u16::from_be_bytes([udp[6], udp[7]]);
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
        checksum,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A fragment is skipped rather than mis-read as a whole datagram:
    /// there is no reassembly on the BPF path by design.
    #[test]
    fn skips_ipv4_fragments() {
        let mut frame = build_frame(None, &[1, 2, 3, 4]);
        frame[14 + 6] = 0x20; // fragment offset 0x2000/8
        assert_eq!(
            unwrap_ethernet(&frame).unwrap_err(),
            SkipReason::IpFragmented
        );

        let mut frame = build_frame(None, &[1, 2, 3, 4]);
        frame[14 + 6] = 0x20; // MF flag, offset 0 — a first fragment
        frame[14 + 7] = 0x00;
        assert_eq!(
            unwrap_ethernet(&frame).unwrap_err(),
            SkipReason::IpFragmented
        );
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

    /// `lo0`'s encapsulation, in both byte orders — the frames the
    /// loopback BPF tests actually see.
    #[test]
    fn golden_null_encapsulated_udp() {
        let eth = build_frame(None, &[7, 7, 7]);
        let ip = &eth[ETHERNET_HEADER_LEN..];

        let mut host_order = AF_INET.to_ne_bytes().to_vec();
        host_order.extend_from_slice(ip);
        let pkt = unwrap_frame(LinkType::Null, &host_order).unwrap();
        assert_eq!(pkt.payload, &[7, 7, 7]);
        assert_eq!(pkt.dst_port, 20000);

        let mut other_order = AF_INET.swap_bytes().to_ne_bytes().to_vec();
        other_order.extend_from_slice(ip);
        assert_eq!(
            unwrap_frame(LinkType::Null, &other_order).unwrap().payload,
            &[7, 7, 7]
        );
    }

    #[test]
    fn skips_null_frames_that_are_not_ipv4() {
        let mut frame = 30u32.to_ne_bytes().to_vec(); // AF_INET6 on Darwin
        frame.extend_from_slice(&[0x60; 40]);
        assert_eq!(
            unwrap_frame(LinkType::Null, &frame).unwrap_err(),
            SkipReason::NotInetFamily { family: 30 }
        );
    }

    #[test]
    fn dlt_numbers_map_to_the_two_link_types_we_parse() {
        assert_eq!(LinkType::from_dlt(0), Some(LinkType::Null));
        assert_eq!(LinkType::from_dlt(1), Some(LinkType::Ethernet));
        assert_eq!(LinkType::from_dlt(113), None, "DLT_LINUX_SLL is not parsed");
    }

    /// A checksum of zero means "not computed" (RFC 768) — every 2110
    /// sender in `fixtures/` does this — and must not be read as a
    /// mismatch.
    #[test]
    fn a_zero_checksum_is_accepted_as_not_computed() {
        let frame = build_frame(None, &[1, 2, 3, 4]);
        let pkt = unwrap_ethernet(&frame).unwrap();
        assert_eq!(pkt.checksum, 0);
        assert!(pkt.checksum_ok());
    }

    /// Compute a real checksum, check it verifies, then break one byte.
    /// Both an odd and an even payload length, because the tail handling
    /// is where a checksum implementation goes wrong.
    #[test]
    fn a_computed_checksum_verifies_and_a_corrupted_one_does_not() {
        for len in [1usize, 2, 7, 8, 9, 1200] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
            let mut probe = UdpPacket {
                src_ip: Ipv4Addr::new(10, 0, 0, 5),
                dst_ip: Ipv4Addr::new(239, 10, 10, 1),
                src_port: 5000,
                dst_port: 20000,
                checksum: 0,
                payload: &payload,
            };
            // The sender's arithmetic: sum with the checksum field zero,
            // then store the ones' complement of the fold.
            let udp_len = (UDP_HEADER_LEN + len) as u16;
            let mut sum: u64 = [
                0x0a00u64,
                0x0005,
                0xef0a,
                0x0a01,
                IP_PROTO_UDP as u64,
                udp_len as u64,
                5000,
                20000,
                udp_len as u64,
            ]
            .iter()
            .sum();
            sum += ones_complement_sum(&payload);
            let computed = !fold(sum);
            probe.checksum = if computed == 0 { 0xFFFF } else { computed };
            assert!(probe.checksum_ok(), "len {len}: {:04x}", probe.checksum);

            let mut corrupted = payload.clone();
            corrupted[len - 1] ^= 0x01;
            let bad = UdpPacket {
                payload: &corrupted,
                ..probe
            };
            assert!(!bad.checksum_ok(), "len {len}: corruption went unnoticed");
        }
    }
}
