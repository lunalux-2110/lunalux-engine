//! A real ST 2110 stream on loopback, generated in-process: the viewer's
//! `--synthetic` source.
//!
//! Two jobs, and the second is the interesting one:
//!
//! 1. **Live mode with nothing plugged in.** This drives the whole live
//!    path — `RxSocket::bind`, the RX thread, the packet pool, reassembly —
//!    over unicast loopback, so "live works" can be demonstrated without a
//!    Blackmagic box, a multicast-capable interface, or any privileges.
//!    It is what M3-01's acceptance criterion asks for while M2-06's
//!    throughput work is still in flight.
//! 2. **Odd geometry, every time.** The default is 64x36: not 16:9, far
//!    below any broadcast raster, and 32 pixel groups per row against an
//!    8-wide workgroup so the shader's tail invocations are exercised.
//!    Resolution independence is a manifesto point, and the cheapest way to
//!    keep it honest is for the everyday development picture to be an odd
//!    size.
//!
//! It can also lie about its rate on purpose. `--drift-test <ppm>` runs
//! the generator's wall clock at an offset from the rate its SDP declares
//! and its RTP timestamps count — which is exactly what a free-running
//! IPMX sender looks like from a receiver whose crystal differs (ADR 0010
//! decision 1), only exaggerated so the consequences arrive in a minute
//! instead of in six. The timestamps stay nominal because that is what a
//! sender does: it counts its own clock and has no idea ours disagrees.
//!
//! The pixels are produced the same way a sender would: pgroups packed by
//! `st2110_core::pgroup`, split into SRD fragments by
//! `st2110_core::scanline::Packetizer`, wrapped in RTP headers by
//! `st2110_core::rtp`. Nothing here is a shortcut around the wire format —
//! if it were, it would not test anything.
//!
//! # What a `--synthetic` arm does and does not measure
//!
//! **The senders are in this process, on `lo0`, so an arm here measures
//! one machine doing every job at once.** M4-08 established that Darwin
//! charges a `lo0` capture tap to the thread handing the frame to
//! `bpf_tap` — the *sender* — so a loopback arm slows its own generators
//! in a way a network-fed receiver never is. Read stream counts and frame
//! rates from these arms as a lower bound on frame *supply*, never as the
//! receive or compose path's capacity; the network-fed number needs the
//! senders on another box.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use st2110_core::pgroup::{self, PixelGroup};
use st2110_core::rtp::{RtpHeader, MAX_CSRC};
use st2110_core::scanline::{self, Packetizer};
use st2110_core::VIDEO_RTP_CLOCK_HZ;

/// Payload budget per packet. Chosen to stay well inside a 1500-byte MTU
/// once RTP and UDP/IP headers are added, which is what every real 2110
/// sender this project has met does.
const PAYLOAD_BUDGET: usize = 1400;

/// RTP payload type. 96 is the first dynamic type and what the fixtures
/// use.
const PAYLOAD_TYPE: u8 = 96;

/// A recognisable SSRC, so a capture of this stream is obviously ours.
const SSRC: u32 = 0x4C55_4E41; // "LUNA"

/// Legal-range codes for the bars this generates, from
/// `st2110_core::convert`'s golden vectors — the same numbers the shader
/// validation checks against textbook RGB, so a wrong-looking picture here
/// is a real fault and not a question about the test pattern.
const BARS: [(&str, u16, u16, u16); 8] = [
    ("white", 940, 512, 512),
    ("yellow", 877, 64, 553),
    ("cyan", 754, 615, 64),
    ("green", 691, 167, 105),
    ("magenta", 313, 857, 919),
    ("red", 250, 409, 960),
    ("blue", 127, 960, 471),
    ("black", 64, 512, 512),
];

/// A running loopback sender. Dropping it stops the thread and joins it.
#[derive(Debug)]
pub struct SyntheticSender {
    port: u16,
    width: u32,
    height: u32,
    fps: u32,
    drift_ppm: f64,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SyntheticSender {
    /// Start sending `width` x `height` at `fps` to `127.0.0.1:port`.
    ///
    /// `drift_ppm` offsets the generator's *wall-clock* cadence from the
    /// rate it declares and timestamps: at `+500` it emits frames 500 ppm
    /// faster than its own SDP says, which a receiver should measure as
    /// +500 ppm of clock drift and zero media-rate error. Zero is an
    /// honest sender.
    ///
    /// Binds only its own ephemeral source socket; the *receiving* port is
    /// the caller's to choose (and to have found free), because the session
    /// this feeds binds it.
    pub fn spawn(port: u16, width: u32, height: u32, fps: u32, drift_ppm: f64) -> io::Result<Self> {
        // Reject geometry the wire cannot carry here, where the message can
        // name the flag that caused it, rather than inside a worker thread.
        scanline::frame_bytes(width, height).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{width}x{height} is not a 4:2:2 raster: {e}"),
            )
        })?;
        let fps = fps.max(1);
        let socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("viewer-dev synthetic".into())
                .spawn(move || send_loop(socket, port, width, height, fps, drift_ppm, &stop))?
        };
        Ok(Self {
            port,
            width,
            height,
            fps,
            drift_ppm,
            stop,
            thread: Some(thread),
        })
    }

    /// How far this generator's cadence is offset from what it declares.
    pub fn drift_ppm(&self) -> f64 {
        self.drift_ppm
    }

    /// An SDP describing what this sender is emitting, so the receiver side
    /// is configured through the real `StreamDescription` path rather than
    /// by passing the same numbers along in a struct.
    pub fn sdp(&self) -> String {
        let (width, height, fps, port) = (self.width, self.height, self.fps, self.port);
        format!(
            "v=0\r\n\
             o=- 1 1 IN IP4 127.0.0.1\r\n\
             s=viewer-dev synthetic {width}x{height}\r\n\
             t=0 0\r\n\
             m=video {port} RTP/AVP {PAYLOAD_TYPE}\r\n\
             c=IN IP4 127.0.0.1\r\n\
             a=rtpmap:{PAYLOAD_TYPE} raw/90000\r\n\
             a=fmtp:{PAYLOAD_TYPE} sampling=YCbCr-4:2:2; depth=10; width={width}; \
             height={height}; exactframerate={fps}; colorimetry=BT709; TP=2110TPN\r\n"
        )
    }
}

impl Drop for SyntheticSender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Eight vertical colour bars with a white block sweeping left to right, so
/// the picture proves both colour (are the bars in the right order and the
/// right colours?) and motion (is the cadence right, and is the newest
/// frame being shown?).
///
/// Writes into `frame`, which must already be the right length; nothing
/// here allocates per frame.
fn draw(frame: &mut [u8], width: u32, height: u32, tick: u64, groups: &mut Vec<PixelGroup>) {
    let per_row = (width / 2) as usize;
    let row_bytes = per_row * pgroup::PGROUP_BYTES;
    let bar_groups = (per_row / BARS.len()).max(1);

    // A block one bar wide, stepping one bar per frame, wrapping around.
    let block_start = (tick as usize % BARS.len()) * bar_groups;
    let block_end = block_start + bar_groups;
    // Vertically it occupies the middle third, so the bars stay readable.
    let block_rows = (height / 3).max(1);
    let block_top = height / 3;

    groups.clear();
    groups.resize(per_row, PixelGroup::default());
    for row in 0..height {
        let in_block_rows = row >= block_top && row < block_top + block_rows;
        for (index, group) in groups.iter_mut().enumerate() {
            let (_, y, cb, cr) = BARS[(index / bar_groups).min(BARS.len() - 1)];
            let (y, cb, cr) = if in_block_rows && index >= block_start && index < block_end {
                // The moving block is 100% white regardless of the bar it
                // is passing over.
                (940, 512, 512)
            } else {
                (y, cb, cr)
            };
            *group = PixelGroup {
                cb,
                y0: y,
                cr,
                y1: y,
            };
        }
        let at = row as usize * row_bytes;
        pgroup::pack(groups, &mut frame[at..at + row_bytes]).expect("in-range codes");
    }
}

/// Packetize one frame and hand every datagram to `send`, advancing the
/// 32-bit extended sequence counter one packet at a time. Returns `false`
/// when `send` reports the destination has gone away.
///
/// **The counter is 32 bits and both of its halves go on the wire.** RFC
/// 4175 splits one sequence space across two fields — the RTP header's
/// 16-bit sequence number carries the low half, the 2110-20 payload
/// header's Extended Sequence Number the high half — and a receiver
/// rebuilds the 32-bit number from the pair. Writing a constant into the
/// high half makes the reconstructed number saw back to zero every 65,536
/// packets, which a receiver correctly reads as the sequence space having
/// restarted: it resynchronises, closes whatever frame was open as
/// damaged, and charges no loss because a restart's gap is unknowable.
/// At 1080p60 that is a damaged frame roughly every 18 frames with the
/// loss counters reading a perfect zero (S-03).
#[allow(clippy::too_many_arguments)]
fn emit_frame(
    frame: &[u8],
    width: u32,
    height: u32,
    timestamp: u32,
    ext_seq: &mut u32,
    packet: &mut [u8],
    payload: &mut [u8],
    send: &mut impl FnMut(&[u8]) -> bool,
) -> bool {
    let mut packetizer =
        Packetizer::new(width, height, false, frame, payload.len()).expect("valid geometry");
    while let Some(built) = packetizer
        .next_into(*ext_seq, payload)
        .expect("the payload fits its budget")
    {
        let header = RtpHeader {
            marker: built.is_last,
            payload_type: PAYLOAD_TYPE,
            sequence_number: *ext_seq as u16,
            timestamp,
            ssrc: SSRC,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let len = st2110_core::rtp::build_into(packet, &header, None, &payload[..built.len])
            .expect("the RTP packet fits");
        if !send(&packet[..len]) {
            return false;
        }
        *ext_seq = ext_seq.wrapping_add(1);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn send_loop(
    socket: UdpSocket,
    port: u16,
    width: u32,
    height: u32,
    fps: u32,
    drift_ppm: f64,
    stop: &AtomicBool,
) {
    let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let frame_len = scanline::frame_bytes(width, height).expect("geometry was validated");
    let mut frame = vec![0u8; frame_len];
    let mut groups = Vec::new();
    let mut packet = [0u8; 1500];
    let mut payload = [0u8; PAYLOAD_BUDGET];

    // The declared rate and the actual cadence, deliberately allowed to
    // differ: `ticks_per_frame` is what a sender counts (nominal, always),
    // `period` is how fast its clock actually runs.
    let period = Duration::from_secs_f64(1.0 / (f64::from(fps) * (1.0 + drift_ppm / 1e6)));
    let ticks_per_frame = VIDEO_RTP_CLOCK_HZ / fps;
    let mut ext_seq: u32 = 0;
    let mut tick: u64 = 0;
    let started = Instant::now();

    while !stop.load(Ordering::Acquire) {
        draw(&mut frame, width, height, tick, &mut groups);

        let timestamp = (tick as u32).wrapping_mul(ticks_per_frame);
        // A loopback send can fail if the receiver has gone away; that is
        // the viewer shutting down, not something to shout about.
        if !emit_frame(
            &frame,
            width,
            height,
            timestamp,
            &mut ext_seq,
            &mut packet,
            &mut payload,
            &mut |bytes| socket.send_to(bytes, target).is_ok(),
        ) {
            return;
        }

        tick += 1;
        // Sleep to the next frame's *absolute* deadline rather than for one
        // period, so a slow frame does not make the stream drift slower and
        // slower.
        let deadline = started + period.mul_f64(tick as f64);
        if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(remaining);
        }
    }
}

/// Where [`free_port`] looks: below every kernel's ephemeral range (Linux
/// hands those out from 32768, macOS and Windows from 49152).
const FREE_PORTS: std::ops::Range<u16> = 22_000..32_000;

/// The next index into [`FREE_PORTS`] this process will try.
static NEXT_FREE_PORT: AtomicUsize = AtomicUsize::new(0);

/// A UDP port nothing else is using, for a receiver that will bind it
/// *after* its sender has been aimed at it.
///
/// **Not an ephemeral port.** The port has to be let go between the
/// asking and the binding, and a port from the ephemeral range is then
/// fair game for every socket on the machine that connects or binds to 0
/// — which every sender does. Under a parallel test gate that happened:
/// `live_patch_coded` failed "bind failed: Address already in use"
/// (TEST-02). A port below the ephemeral range is one the kernel never
/// hands out by itself, so only somebody naming it can take it.
///
/// Callers in one process walk the range together, so they never get the
/// same port twice; separate processes start at places spread by their
/// pid, so two at once do not walk the same ports. Each port is still
/// bound once before it is returned, so one somebody is already using is
/// skipped.
pub fn free_port() -> io::Result<u16> {
    let span = FREE_PORTS.len();
    let start = (std::process::id() as usize).wrapping_mul(64) % span;
    for _ in 0..span {
        let at = (start + NEXT_FREE_PORT.fetch_add(1, Ordering::Relaxed)) % span;
        let port = FREE_PORTS.start + at as u16;
        match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)) {
            Ok(_) => return Ok(port),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!(
            "every UDP port from {} to {} is in use",
            FREE_PORTS.start,
            FREE_PORTS.end - 1
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::convert;

    /// TEST-02: a free port is never one the kernel could hand another
    /// socket on its own, and one process never gets the same one twice
    /// while they are being handed out.
    #[test]
    fn free_ports_are_outside_the_ephemeral_range_and_never_repeat() {
        let ports: Vec<u16> = (0..64).map(|_| free_port().expect("a free port")).collect();
        for port in &ports {
            assert!(
                FREE_PORTS.contains(port),
                "{port} is outside {FREE_PORTS:?}"
            );
            assert!(*port < 32_768, "{port} is in Linux's ephemeral range");
        }
        let mut distinct = ports.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ports.len(), "a port was handed out twice");
    }

    #[test]
    fn the_pattern_is_eight_bars_of_the_documented_colours() {
        let (width, height) = (64u32, 36u32);
        let mut frame = vec![0u8; scanline::frame_bytes(width, height).unwrap()];
        let mut groups = Vec::new();
        draw(&mut frame, width, height, 0, &mut groups);

        // Read back the top row (above the moving block) and check each
        // bar's centre converts to the textbook colour.
        let per_row = (width / 2) as usize;
        let mut decoded = vec![PixelGroup::default(); per_row];
        pgroup::unpack(&frame[..per_row * pgroup::PGROUP_BYTES], &mut decoded).unwrap();

        let expected = [
            (255, 255, 255),
            (255, 255, 0),
            (0, 255, 255),
            (0, 255, 0),
            (255, 0, 255),
            (255, 0, 0),
            (0, 0, 255),
            (0, 0, 0),
        ];
        let bar_groups = per_row / BARS.len();
        for (bar, want) in expected.iter().enumerate() {
            let group = decoded[bar * bar_groups + bar_groups / 2];
            let rgb = convert::ycbcr_to_rgb8(group.y0, group.cb, group.cr);
            assert_eq!((rgb.r, rgb.g, rgb.b), *want, "bar {bar}");
        }
    }

    #[test]
    fn the_block_moves_between_frames_so_a_frozen_picture_is_visible_as_frozen() {
        let (width, height) = (64u32, 36u32);
        let len = scanline::frame_bytes(width, height).unwrap();
        let mut groups = Vec::new();
        let mut first = vec![0u8; len];
        let mut second = vec![0u8; len];
        draw(&mut first, width, height, 0, &mut groups);
        draw(&mut second, width, height, 1, &mut groups);
        assert_ne!(first, second);
        // ...and it comes back round, so the pattern is a loop, not a drift.
        let mut wrapped = vec![0u8; len];
        draw(&mut wrapped, width, height, BARS.len() as u64, &mut groups);
        assert_eq!(first, wrapped);
    }

    /// Drive `emit_frame` across the 16-bit RTP sequence wrap and read the
    /// stream back the way a receiver does.
    ///
    /// **This is S-03's regression test.** The generator used to write a
    /// constant `0` into the 2110-20 payload header's Extended Sequence
    /// Number while the RTP header's 16-bit sequence number wrapped
    /// underneath it, so the 32-bit number a receiver rebuilds from the
    /// pair (RFC 4175) sawed back to zero every 65,536 packets. A backward
    /// jump of 65,535 is far outside any reorder window, so the assembler
    /// read it as the sequence space restarting: one resync, the open
    /// frame closed damaged, and — because a restart's gap is unknowable
    /// and charging it would be fiction — **zero packets counted lost**.
    /// At 1080p60 that was a damaged frame every ~18 frames with every
    /// loss counter reading a perfect zero.
    ///
    /// Starting the counter just short of the wrap keeps this a handful of
    /// packets rather than the 65,536 it would take to get there honestly.
    #[test]
    fn the_extended_sequence_number_carries_the_wrap_so_a_receiver_never_resyncs() {
        use st2110_core::reassemble::{FrameAssembler, PacketMeta};
        use st2110_core::{rtp, srd};

        let (width, height) = (64u32, 36u32);
        let mut frame = vec![0u8; scanline::frame_bytes(width, height).unwrap()];
        let mut groups = Vec::new();
        let mut packet = [0u8; 1500];
        let mut payload = [0u8; PAYLOAD_BUDGET];

        // Six packets short of the wrap, so it lands inside the first
        // frame rather than tidily on its boundary — the case that
        // actually damaged a picture.
        let mut ext_seq: u32 = u32::from(u16::MAX) - 5;
        let first = ext_seq;

        let mut assembler = FrameAssembler::new();
        let mut reports = Vec::new();
        let mut seen = Vec::new();

        for tick in 0..4u64 {
            draw(&mut frame, width, height, tick, &mut groups);
            let timestamp = (tick as u32).wrapping_mul(1500);
            let sent = emit_frame(
                &frame,
                width,
                height,
                timestamp,
                &mut ext_seq,
                &mut packet,
                &mut payload,
                &mut |bytes| {
                    // Read the datagram back off the "wire": the receiver
                    // has only the two header fields to work from.
                    let rtp = rtp::parse(bytes).expect("a well-formed RTP packet");
                    let srd = srd::parse(rtp.payload).expect("a well-formed 2110-20 payload");
                    let meta = PacketMeta::new(
                        srd.ext_seq_num,
                        rtp.header.sequence_number,
                        rtp.header.timestamp,
                        rtp.header.marker,
                    );
                    seen.push(meta.ext_seq);
                    let step = assembler.push(meta);
                    reports.extend(step.finished_before);
                    reports.extend(step.finished_with);
                    true
                },
            );
            assert!(sent, "nothing here refuses a packet");
        }

        // The wrap really was crossed, or this test proves nothing. Asked
        // of the *generator's* counter, not the reconstructed one: it is
        // precisely the reconstructed one that used to stop at 65,535.
        assert!(
            ext_seq > u32::from(u16::MAX) && seen.len() > 6,
            "the run must cross the 16-bit wrap: {first} → {ext_seq}"
        );
        // Reconstructed on the receiving side, the sequence is one counter
        // going up by one — no restart, no gap, no fiction.
        for (index, pair) in seen.windows(2).enumerate() {
            assert_eq!(
                pair[1],
                pair[0] + 1,
                "packet {index} → {index} + 1 is not contiguous: {:?}",
                &seen[index.saturating_sub(2)..(index + 3).min(seen.len())]
            );
        }
        assert_eq!(
            assembler.resyncs(),
            0,
            "a wrap is not a sender restart, and must not read as one"
        );
        assert!(reports.len() >= 3, "frames closed: {}", reports.len());
        for report in &reports {
            assert!(
                report.is_complete(),
                "frame {} came out damaged: {report:?}",
                report.index
            );
            assert_eq!(report.missing_packets, 0, "frame {}", report.index);
        }
    }

    #[test]
    fn geometry_the_wire_cannot_carry_is_refused_before_a_thread_starts() {
        // Odd width: 4:2:2 has no way to carry half a pixel group.
        let err = SyntheticSender::spawn(9999, 65, 36, 30, 0.0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("65x36"), "{err}");
    }

    /// A drifting generator still *declares* its nominal rate: the whole
    /// point is that the description and the clock disagree, which is what
    /// a receiver has to measure rather than assume (ADR 0010).
    #[test]
    fn a_drifting_generator_still_declares_its_nominal_rate() {
        let sender = SyntheticSender::spawn(free_port().unwrap(), 64, 36, 30, 500.0).unwrap();
        assert_eq!(sender.drift_ppm(), 500.0);
        let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the generated SDP parses");
        let config = lunalux_stream::ReceiverConfig::from_stream_description(&parsed.description)
            .expect("and is receivable");
        assert_eq!(
            config.frame_rate,
            lunalux_sdp::model::Rational::new(30, 1),
            "the SDP says 30; the clock is what runs fast"
        );
    }

    #[test]
    fn the_generated_sdp_describes_what_is_actually_sent() {
        let sender = SyntheticSender::spawn(free_port().unwrap(), 64, 36, 30, 0.0).unwrap();
        let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the generated SDP parses");
        let config = lunalux_stream::ReceiverConfig::from_stream_description(&parsed.description)
            .expect("and describes a stream this engine can receive");
        assert_eq!((config.width, config.height), (64, 36));
    }
}
