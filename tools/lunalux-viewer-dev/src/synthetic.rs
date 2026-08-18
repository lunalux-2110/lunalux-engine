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

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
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
    let mut sequence: u16 = 0;
    let mut tick: u64 = 0;
    let started = Instant::now();

    while !stop.load(Ordering::Acquire) {
        draw(&mut frame, width, height, tick, &mut groups);

        let timestamp = (tick as u32).wrapping_mul(ticks_per_frame);
        let mut packetizer =
            Packetizer::new(width, height, false, &frame, PAYLOAD_BUDGET).expect("valid geometry");
        while let Some(built) = packetizer
            .next_into(0, &mut payload)
            .expect("the payload fits its budget")
        {
            let header = RtpHeader {
                marker: built.is_last,
                payload_type: PAYLOAD_TYPE,
                sequence_number: sequence,
                timestamp,
                ssrc: SSRC,
                csrc: [0; MAX_CSRC],
                csrc_count: 0,
                extension: None,
                padding_len: None,
            };
            let len =
                st2110_core::rtp::build_into(&mut packet, &header, None, &payload[..built.len])
                    .expect("the RTP packet fits");
            // A loopback send can fail if the receiver has gone away; that
            // is the viewer shutting down, not something to shout about.
            if socket.send_to(&packet[..len], target).is_err() {
                return;
            }
            sequence = sequence.wrapping_add(1);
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

/// A UDP port nothing else is using: bind an ephemeral socket, note its
/// port, let it go. A race in principle, unnoticeable in practice, and the
/// alternative (a fixed port) collides with the developer's other windows
/// for real.
pub fn free_port() -> io::Result<u16> {
    Ok(UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::convert;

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
