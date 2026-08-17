//! Test scaffolding shared by this crate's integration tests: reading the
//! oracle pcap fixtures, and replaying them into a session through the same
//! handoff surface `lunalux_net::RxReceiver` offers.
//!
//! The pcap reader here is deliberately minimal and deliberately a *copy* of
//! nothing: `lunalux-probe` has a full one, but it lives inside a binary
//! crate, and reaching into a tool from a library's tests would couple them
//! the wrong way round. Sixty lines of classic-pcap parsing that only has to
//! read files this repo committed is the cheaper honesty. (If a third caller
//! ever wants it, the fixture-replay helper belongs in a shared dev-only
//! crate — noted in the M2-02 SESSION-NOTES.)

// Compiled into several test binaries, each using a different part of it.
#![allow(dead_code)]

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_stream::PacketSource;
use lunalux_timebase::{MediaTime, MockTimeBase, TimeBase};

/// Git LFS writes this pointer text when the real object has not been
/// fetched; a fixture in that state must make a test skip loudly, not fail.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs";

/// Read a fixture, or `None` (having printed why) if this checkout does not
/// have it. Callers early-return, which is a skip rather than a failure.
pub fn read_fixture(name: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    let Ok(data) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPING: fixture {name} not found under fixtures/ — this checkout \
             may be missing its Git LFS objects entirely."
        );
        return None;
    };
    if data.starts_with(LFS_POINTER_PREFIX) {
        eprintln!(
            "SKIPPING: fixture {name} is an unfetched Git LFS pointer, not the \
             real pcap — run `git lfs pull` and re-run tests."
        );
        return None;
    }
    Some(data)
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
    /// repository committed, so a bad file is a bug in the fixture, not input
    /// to be tolerated.
    pub fn read(pcap: &[u8], dst: Ipv4Addr, port: u16) -> Self {
        let mut payloads = Vec::new();
        for frame in PcapFrames::new(pcap) {
            if let Some((ip, p, payload)) = udp_payload(frame) {
                if ip == dst && p == port {
                    payloads.push(payload.to_vec());
                }
            }
        }
        assert!(
            !payloads.is_empty(),
            "no {dst}:{port} packets in the capture"
        );
        Self { payloads }
    }

    pub fn len(&self) -> usize {
        self.payloads.len()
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

/// Replays pre-read UDP payloads into a session.
///
/// Implements [`PacketSource`], so the session under test is the real
/// session: same thread, same parsing, same reassembly, same delivery. What
/// changes is only where the bytes and the timestamps come from — a
/// [`MockTimeBase`] the source advances by a fixed step per packet, so every
/// `rx_time`, and therefore every frame's `arrival`, is a deterministic
/// function of the capture rather than of how fast this machine runs.
pub struct ReplaySource {
    payloads: Arc<Vec<Vec<u8>>>,
    pool: BufferPool,
    clock: Arc<MockTimeBase>,
    step: Duration,
    next: usize,
    flow: FlowId,
    packets: u64,
    bytes: u64,
}

impl ReplaySource {
    /// A source that hands out `payloads` one at a time, advancing `clock` by
    /// `step` per packet.
    pub fn new(
        payloads: Arc<Vec<Vec<u8>>>,
        clock: Arc<MockTimeBase>,
        step: Duration,
        flow: FlowId,
    ) -> Self {
        let buffer_bytes = payloads.iter().map(Vec::len).max().unwrap_or(1500).max(1);
        Self {
            payloads,
            // Small on purpose: a session must survive a source that can only
            // hand out packets as fast as buffers come back, which is exactly
            // how the real RX path behaves under load.
            pool: BufferPool::new(64, buffer_bytes).expect("valid pool"),
            clock,
            step,
            next: 0,
            flow,
            packets: 0,
            bytes: 0,
        }
    }
}

impl PacketSource for ReplaySource {
    fn try_recv(&mut self) -> Option<RxPacket> {
        let payload = self.payloads.get(self.next)?;
        // No buffer free: the session is still holding one. Same answer the
        // real receiver gives — nothing right now — and no allocation.
        let mut buf = self.pool.acquire()?;
        buf.fill_mut()[..payload.len()].copy_from_slice(payload);
        buf.set_len(payload.len());
        self.clock.advance(self.step);
        self.next += 1;
        self.packets += 1;
        self.bytes += payload.len() as u64;
        Some(RxPacket {
            data: buf,
            rx_time: self.clock.now(),
            flow: self.flow,
        })
    }

    fn is_running(&self) -> bool {
        self.next < self.payloads.len()
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot {
            packets: self.packets,
            bytes: self.bytes,
            ..RxStatsSnapshot::default()
        }
    }
}

/// What a delivered frame was, kept instead of the frame itself so tests can
/// assert over every frame without pinning down the whole frame pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFacts {
    pub index: u64,
    pub rtp_time: u32,
    pub integrity: lunalux_stream::FrameIntegrity,
    pub arrival: MediaTime,
    pub width: u32,
    pub height: u32,
}

impl FrameFacts {
    pub fn of(frame: &lunalux_stream::VideoFrame) -> Self {
        Self {
            index: frame.index,
            rtp_time: frame.rtp_time,
            integrity: frame.integrity,
            arrival: frame.arrival,
            width: frame.width,
            height: frame.height,
        }
    }
}

/// Iterates the record payloads of a classic pcap file.
struct PcapFrames<'a> {
    data: &'a [u8],
    cursor: usize,
    big_endian: bool,
}

impl<'a> PcapFrames<'a> {
    fn new(data: &'a [u8]) -> Self {
        assert!(data.len() >= 24, "truncated pcap global header");
        let magic = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let big_endian = match magic {
            0xA1B2C3D4 | 0xA1B23C4D => true,
            0xD4C3B2A1 | 0x4D3CB2A1 => false,
            other => panic!("not a classic pcap file (magic 0x{other:08X})"),
        };
        let link_type = read_u32(&data[20..24], big_endian);
        assert_eq!(link_type, 1, "fixture is not an Ethernet capture");
        Self {
            data,
            cursor: 24,
            big_endian,
        }
    }
}

impl<'a> Iterator for PcapFrames<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.cursor + 16 > self.data.len() {
            return None;
        }
        let header = &self.data[self.cursor..self.cursor + 16];
        let incl_len = read_u32(&header[8..12], self.big_endian) as usize;
        let start = self.cursor + 16;
        let end = start + incl_len;
        assert!(end <= self.data.len(), "truncated pcap record at {start}");
        self.cursor = end;
        Some(&self.data[start..end])
    }
}

fn read_u32(bytes: &[u8], big_endian: bool) -> u32 {
    let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
    if big_endian {
        u32::from_be_bytes(arr)
    } else {
        u32::from_le_bytes(arr)
    }
}

/// Ethernet II → (optional VLAN) → IPv4 → UDP, returning destination address,
/// port and payload. `None` for anything that is not IPv4/UDP.
fn udp_payload(frame: &[u8]) -> Option<(Ipv4Addr, u16, &[u8])> {
    if frame.len() < 14 {
        return None;
    }
    let mut cursor = 12;
    let mut ethertype = u16::from_be_bytes([frame[cursor], frame[cursor + 1]]);
    cursor += 2;
    if ethertype == 0x8100 {
        if frame.len() < cursor + 4 {
            return None;
        }
        ethertype = u16::from_be_bytes([frame[cursor + 2], frame[cursor + 3]]);
        cursor += 4;
    }
    if ethertype != 0x0800 {
        return None;
    }
    let ip = &frame[cursor..];
    if ip.len() < 20 || ip[0] >> 4 != 4 {
        return None;
    }
    let ihl = (ip[0] & 0x0F) as usize * 4;
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ihl < 20 || total_len > ip.len() || total_len < ihl || ip[9] != 17 {
        return None;
    }
    let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
    let udp = &ip[ihl..total_len];
    if udp.len() < 8 {
        return None;
    }
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    if udp_len < 8 || udp_len > udp.len() {
        return None;
    }
    Some((dst, dst_port, &udp[8..udp_len]))
}
