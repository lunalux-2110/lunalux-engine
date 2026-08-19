//! Replaying a pcap fixture into a real receiver session, at the cadence
//! the capture was taken at.
//!
//! This is the `PacketSource` seam `lunalux-stream` opened for exactly this
//! (frame-model.md: "a test replays a pcap... it exists so the
//! deterministic replay tests drive the real session code rather than a
//! copy of it"). Nothing below `Engine::add_receiver_with_source` knows the
//! packets came from a file: the same RTP parsing, the same reassembly, the
//! same delivery queue, the same counters.
//!
//! Two things this adds over [`crate::fixed_step::ReplaySource`]:
//!
//! - **Pacing from the capture's own timestamps.** A 1080p60 capture
//!   replays at 60 fps because that is what its record timestamps say, not
//!   because anything here was told the frame rate. A viewer showing a
//!   fixture should look like the stream looked.
//! - **Looping, on a continuous timeline.** A five-frame fixture is a
//!   one-twelfth-of-a-second video; for looking at a picture in a window it
//!   has to repeat. Replaying the same bytes verbatim would replay the same
//!   RTP sequence numbers and timestamps too, which every consumer
//!   correctly reads as the stream jumping backwards twelve times a second:
//!   a `sequence_resyncs` tick per loop, and a frame-rate estimate computed
//!   from a timeline that keeps resetting. Those are artifacts of *our*
//!   looping, not of the capture — the same distinction frame-model.md
//!   draws for lifecycle counters — so [`Loop`] carries the two header
//!   fields forward across the seam — three, really, since ST 2110-20
//!   splits its sequence number across the RTP header and the payload —
//!   and leaves everything else untouched.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_stream::PacketSource;
use lunalux_timebase::TimeBase;

use st2110_core::{reassemble, rtp, srd};

use crate::capture::CapturedPacket;

/// Byte offsets within the fixed RTP header, per RFC 3550 §5.1.
const RTP_SEQUENCE_AT: usize = 2;
const RTP_TIMESTAMP_AT: usize = 4;

/// How fast to hand packets to the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// Follow the capture's record timestamps in real time — what a viewer
    /// wants, so a 60 fps capture looks like 60 fps.
    Captured,
    /// Hand over packets as fast as the session will take them — what a
    /// test wants, so a parity check is not a wall-clock wait.
    AsFastAsPossible,
}

/// How much to advance the RTP header fields on each pass through the
/// capture, so a looping replay looks like one continuous stream.
///
/// Computed once from the capture itself: the sequence numbers advance by
/// as many packets as the capture holds, and the timestamps by the
/// capture's own span plus one frame period, which is where the next frame
/// would have landed had the capture kept going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loop {
    /// Packets in one pass — how far the 32-bit sequence advances.
    sequence_per_pass: u32,
    ticks_per_pass: u32,
}

impl Loop {
    /// Work out the per-pass advance from the capture's own RTP headers.
    /// Packets that do not parse as RTP are ignored here — they are the
    /// session's problem to count, not this calculation's.
    fn measure(packets: &[CapturedPacket]) -> Self {
        let mut first: Option<u32> = None;
        let mut last: u32 = 0;
        // The smallest positive step between timestamps is the frame
        // period: every packet of a frame shares one timestamp, so the
        // steps that are not zero are frame boundaries.
        let mut period: Option<u32> = None;
        let mut previous: Option<u32> = None;
        for packet in packets {
            let Ok(parsed) = rtp::parse(&packet.payload) else {
                continue;
            };
            let timestamp = parsed.header.timestamp;
            first.get_or_insert(timestamp);
            last = timestamp;
            if let Some(previous) = previous {
                let step = timestamp.wrapping_sub(previous);
                if step > 0 {
                    period = Some(period.map_or(step, |p: u32| p.min(step)));
                }
            }
            previous = Some(timestamp);
        }
        let span = last.wrapping_sub(first.unwrap_or(0));
        Self {
            sequence_per_pass: packets.len() as u32,
            // A capture with a single frame in it has no observable period;
            // carrying the span alone still keeps the timeline monotonic.
            ticks_per_pass: span.wrapping_add(period.unwrap_or(0)),
        }
    }

    /// Rewrite one packet's sequence number and timestamp for pass `pass`.
    ///
    /// The sequence number is **32 bits**, not 16: ST 2110-20 splits it,
    /// with RFC 3550's 16-bit field in the RTP header and a high half in
    /// the RFC 4175 payload's Extended Sequence Number
    /// ([`srd::EXT_SEQ_NUM_LEN`]), and `st2110_core::reassemble` joins them
    /// back together to detect loss. Advancing only the low half is worse
    /// than advancing neither — the two halves disagree, and the receiver
    /// correctly reports 65,536 packets missing once per pass. (It did,
    /// during M3-01, which is why this doc comment exists.)
    ///
    /// A packet too short to hold both fields is left alone; the session
    /// counts it as a parse error, which is the truth about it.
    fn apply(self, pass: u64, packet: &mut [u8]) {
        let payload_at = match rtp::parse(packet) {
            Ok(parsed) => packet.len() - parsed.payload.len(),
            Err(_) => return,
        };
        if packet.len() < payload_at + srd::EXT_SEQ_NUM_LEN {
            return;
        }
        let passes = pass as u32;

        let low = u16::from_be_bytes([packet[RTP_SEQUENCE_AT], packet[RTP_SEQUENCE_AT + 1]]);
        let high = u16::from_be_bytes([packet[payload_at], packet[payload_at + 1]]);
        let sequence = reassemble::ext_seq(high, low)
            .wrapping_add(self.sequence_per_pass.wrapping_mul(passes));

        let timestamp = u32::from_be_bytes([
            packet[RTP_TIMESTAMP_AT],
            packet[RTP_TIMESTAMP_AT + 1],
            packet[RTP_TIMESTAMP_AT + 2],
            packet[RTP_TIMESTAMP_AT + 3],
        ])
        .wrapping_add(self.ticks_per_pass.wrapping_mul(passes));

        packet[RTP_SEQUENCE_AT..RTP_SEQUENCE_AT + 2]
            .copy_from_slice(&(sequence as u16).to_be_bytes());
        packet[payload_at..payload_at + srd::EXT_SEQ_NUM_LEN]
            .copy_from_slice(&((sequence >> 16) as u16).to_be_bytes());
        packet[RTP_TIMESTAMP_AT..RTP_TIMESTAMP_AT + 4].copy_from_slice(&timestamp.to_be_bytes());
    }
}

/// A pcap fixture as a session packet source.
pub struct PcapReplaySource {
    packets: Arc<Vec<CapturedPacket>>,
    pool: BufferPool,
    clock: Arc<dyn TimeBase>,
    pacing: Pacing,
    looping: bool,
    flow: FlowId,
    /// Index of the next packet to hand over.
    next: usize,
    /// Wall-clock instant that the current pass's first packet was released
    /// at, and the capture timestamp it corresponds to. Reset each loop so
    /// drift cannot accumulate across passes.
    epoch: Option<(Instant, u64)>,
    finished: bool,
    /// How to carry the RTP timeline across a loop seam. `None` when not
    /// looping: a single pass replays the capture's bytes untouched.
    seam: Option<Loop>,
    packets_sent: u64,
    bytes_sent: u64,
    loops: u64,
}

impl PcapReplaySource {
    /// A source that replays `packets` (in capture order), stamping each
    /// with `clock`.
    ///
    /// Panics if `packets` is empty — an empty replay is a caller mistake
    /// the CLI catches with a message naming the capture, and there is no
    /// sensible session to start on no packets.
    pub fn new(
        packets: Arc<Vec<CapturedPacket>>,
        clock: Arc<dyn TimeBase>,
        pacing: Pacing,
        looping: bool,
        flow: FlowId,
    ) -> Self {
        assert!(!packets.is_empty(), "a replay needs at least one packet");
        let packets_for_seam = Arc::clone(&packets);
        let buffer_bytes = packets
            .iter()
            .map(|p| p.payload.len())
            .max()
            .unwrap_or(1500)
            .max(1);
        Self {
            packets,
            // Deliberately modest: a source that can only hand out packets
            // as fast as buffers come back is how the real RX path behaves
            // under load, and a replay should not be gentler than reality.
            pool: BufferPool::new(256, buffer_bytes).expect("a valid packet pool"),
            clock,
            pacing,
            looping,
            flow,
            next: 0,
            epoch: None,
            finished: false,
            seam: looping.then(|| Loop::measure(&packets_for_seam)),
            packets_sent: 0,
            bytes_sent: 0,
            loops: 0,
        }
    }

    /// How many times the capture has played through.
    pub fn loops(&self) -> u64 {
        self.loops
    }

    /// Whether the next packet is due yet, and which one it is.
    ///
    /// The loop seam is where this earns its keep. A capture's last
    /// timestamp to its first is not a frame period — it is wherever the
    /// capture happened to be cut — so carrying that gap across the seam
    /// would stall the picture for an arbitrary time. Instead each pass
    /// starts its own epoch at the moment the previous pass ran out, which
    /// makes the seam a single frame-boundary hiccup rather than a
    /// variable-length freeze.
    fn due(&mut self) -> Option<usize> {
        if self.next >= self.packets.len() {
            return None;
        }
        if self.pacing == Pacing::AsFastAsPossible {
            return Some(self.next);
        }
        let (started_at, first_ts) = *self.epoch.get_or_insert_with(|| {
            (
                Instant::now(),
                self.packets[self.next.min(self.packets.len() - 1)].timestamp_ns,
            )
        });
        // Captures can carry a non-monotonic timestamp; treat a backwards
        // step as "due now" rather than as a huge delay.
        let offset_ns = self.packets[self.next]
            .timestamp_ns
            .saturating_sub(first_ts);
        if started_at.elapsed() >= Duration::from_nanos(offset_ns) {
            Some(self.next)
        } else {
            None
        }
    }

    /// How the RTP timeline is carried across the loop seam, if looping.
    pub fn seam(&self) -> Option<Loop> {
        self.seam
    }

    /// Advance past the packet just handed out, wrapping if looping.
    fn advance(&mut self) {
        self.next += 1;
        if self.next < self.packets.len() {
            return;
        }
        if self.looping {
            self.next = 0;
            self.epoch = None;
            self.loops += 1;
        } else {
            self.finished = true;
        }
    }

    /// The next packet, if one is due and a buffer is free.
    fn next_packet(&mut self) -> Option<RxPacket> {
        let index = self.due()?;
        // No free buffer: the session still holds them all. Same answer the
        // real receiver gives — nothing right now — and no allocation.
        let mut buf = self.pool.acquire()?;
        let payload = &self.packets[index].payload;
        buf.fill_mut()[..payload.len()].copy_from_slice(payload);
        buf.set_len(payload.len());
        // Second and later passes continue the RTP timeline rather than
        // replaying it; the first pass is the capture's bytes verbatim.
        if let (Some(seam), 1..) = (self.seam, self.loops) {
            seam.apply(self.loops, &mut buf);
        }
        self.packets_sent += 1;
        self.bytes_sent += payload.len() as u64;
        self.advance();
        Some(RxPacket {
            data: buf,
            rx_time: self.clock.now(),
            flow: self.flow,
        })
    }
}

impl PacketSource for PcapReplaySource {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if self.finished {
            return None;
        }
        self.next_packet()
    }

    fn is_running(&self) -> bool {
        !self.finished
    }

    fn stats_snapshot(&self) -> RxStatsSnapshot {
        // A file has no sockets, so every other RX counter is honestly
        // zero: nothing here can drop, truncate or fail to stamp a packet.
        RxStatsSnapshot {
            packets: self.packets_sent,
            bytes: self.bytes_sent,
            ..RxStatsSnapshot::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_timebase::SystemTimeBase;

    fn packets(count: usize, step_ns: u64) -> Arc<Vec<CapturedPacket>> {
        Arc::new(
            (0..count)
                .map(|i| CapturedPacket {
                    timestamp_ns: 1_000_000_000 + i as u64 * step_ns,
                    payload: vec![i as u8; 16],
                })
                .collect(),
        )
    }

    fn clock() -> Arc<dyn TimeBase> {
        Arc::new(SystemTimeBase::new())
    }

    #[test]
    fn an_unpaced_replay_hands_over_every_packet_once_and_then_stops() {
        let mut source = PcapReplaySource::new(
            packets(5, 1_000_000),
            clock(),
            Pacing::AsFastAsPossible,
            false,
            FlowId(0),
        );
        let mut seen = Vec::new();
        while let Some(packet) = source.try_recv() {
            seen.push(packet.data[0]);
        }
        assert_eq!(seen, vec![0, 1, 2, 3, 4]);
        assert!(!source.is_running(), "a non-looping replay ends");
        assert_eq!(source.stats_snapshot().packets, 5);
    }

    #[test]
    fn a_looping_replay_never_ends_and_counts_its_passes() {
        let mut source = PcapReplaySource::new(
            packets(3, 1_000_000),
            clock(),
            Pacing::AsFastAsPossible,
            true,
            FlowId(0),
        );
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(
                source
                    .try_recv()
                    .expect("a looping replay always has more")
                    .data[0],
            );
        }
        assert_eq!(seen, vec![0, 1, 2, 0, 1, 2, 0]);
        assert!(source.is_running());
        assert_eq!(source.loops(), 2);
    }

    #[test]
    fn captured_pacing_releases_the_first_packet_at_once_and_holds_the_next() {
        // 100 ms apart: far longer than this test takes to run, so the
        // second packet is provably not due yet.
        let mut source = PcapReplaySource::new(
            packets(2, 100_000_000),
            clock(),
            Pacing::Captured,
            false,
            FlowId(0),
        );
        assert!(source.try_recv().is_some(), "the first packet is due now");
        assert!(
            source.try_recv().is_none(),
            "the second is 100 ms into the capture and must wait"
        );
        assert!(source.is_running(), "waiting is not finishing");
    }

    /// An RTP packet carrying a known 32-bit sequence number (split across
    /// the header's low half and the payload's extended half, as ST 2110-20
    /// specifies) and timestamp, so the seam arithmetic can be read
    /// straight off the bytes.
    fn rtp_packet(sequence: u32, timestamp: u32) -> Vec<u8> {
        let mut packet = vec![0u8; 20];
        packet[0] = 0x80; // version 2, no padding/extension/CSRCs
        packet[1] = 96; // dynamic payload type
        packet[2..4].copy_from_slice(&(sequence as u16).to_be_bytes());
        packet[4..8].copy_from_slice(&timestamp.to_be_bytes());
        // Payload starts at 12: the extended sequence number's high half.
        packet[12..14].copy_from_slice(&((sequence >> 16) as u16).to_be_bytes());
        packet
    }

    /// Two frames of two packets each, 1500 ticks apart: a miniature
    /// capture with a measurable frame period.
    fn capture() -> Arc<Vec<CapturedPacket>> {
        Arc::new(
            [(0u32, 0u32), (1, 0), (2, 1500), (3, 1500)]
                .into_iter()
                .enumerate()
                .map(|(i, (sequence, timestamp))| CapturedPacket {
                    timestamp_ns: i as u64 * 1_000_000,
                    payload: rtp_packet(sequence, timestamp),
                })
                .collect(),
        )
    }

    /// The packet's full 32-bit sequence number and its timestamp.
    fn header_of(packet: &[u8]) -> (u32, u32) {
        let low = u16::from_be_bytes([packet[2], packet[3]]);
        let high = u16::from_be_bytes([packet[12], packet[13]]);
        (
            reassemble::ext_seq(high, low),
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        )
    }

    #[test]
    fn the_first_pass_replays_the_captures_bytes_exactly_as_they_were() {
        let mut source = PcapReplaySource::new(
            capture(),
            clock(),
            Pacing::AsFastAsPossible,
            true,
            FlowId(0),
        );
        let seen: Vec<(u32, u32)> = (0..4)
            .map(|_| header_of(&source.try_recv().expect("a packet").data))
            .collect();
        assert_eq!(seen, vec![(0, 0), (1, 0), (2, 1500), (3, 1500)]);
    }

    #[test]
    fn later_passes_continue_the_rtp_timeline_instead_of_repeating_it() {
        let mut source = PcapReplaySource::new(
            capture(),
            clock(),
            Pacing::AsFastAsPossible,
            true,
            FlowId(0),
        );
        // Span 1500 plus one 1500-tick frame period = 3000 ticks a pass;
        // four packets a pass.
        assert_eq!(
            source.seam(),
            Some(Loop {
                sequence_per_pass: 4,
                ticks_per_pass: 3000,
            })
        );

        for _ in 0..4 {
            source.try_recv().expect("first pass");
        }
        let second: Vec<(u32, u32)> = (0..4)
            .map(|_| header_of(&source.try_recv().expect("second pass").data))
            .collect();
        assert_eq!(
            second,
            vec![(4, 3000), (5, 3000), (6, 4500), (7, 4500)],
            "the second pass carries straight on from the first"
        );

        let third: Vec<(u32, u32)> = (0..4)
            .map(|_| header_of(&source.try_recv().expect("third pass").data))
            .collect();
        assert_eq!(third, vec![(8, 6000), (9, 6000), (10, 7500), (11, 7500)]);
    }

    #[test]
    fn a_replay_that_does_not_loop_never_rewrites_anything() {
        let mut source = PcapReplaySource::new(
            capture(),
            clock(),
            Pacing::AsFastAsPossible,
            false,
            FlowId(0),
        );
        assert_eq!(source.seam(), None);
        let seen: Vec<(u32, u32)> = std::iter::from_fn(|| source.try_recv())
            .map(|p| header_of(&p.data))
            .collect();
        assert_eq!(seen, vec![(0, 0), (1, 0), (2, 1500), (3, 1500)]);
    }

    #[test]
    fn a_capture_whose_timestamps_go_backwards_does_not_stall() {
        let backwards = vec![
            CapturedPacket {
                timestamp_ns: 5_000_000_000,
                payload: vec![0; 16],
            },
            CapturedPacket {
                timestamp_ns: 1_000_000_000,
                payload: vec![1; 16],
            },
        ];
        let mut source = PcapReplaySource::new(
            Arc::new(backwards),
            clock(),
            Pacing::Captured,
            false,
            FlowId(0),
        );
        assert!(source.try_recv().is_some());
        assert!(
            source.try_recv().is_some(),
            "a backwards timestamp is due immediately, not in the far future"
        );
    }
}
