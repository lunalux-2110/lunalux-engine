//! **Ruling 8, asserted end to end: pgroups never cross the codec
//! boundary.**
//!
//! C-04's meet failed because the engine handed PyroWave one packed plane
//! of RFC 4175 pixel groups and a planar codec cannot read those. Ruling 8
//! settled who converts — the host — and C-05 implements it. This test is
//! what keeps it implemented.
//!
//! The hazard it guards is specific and would otherwise be silent. The
//! null codec is an *identity* codec: it copies whatever bytes it is
//! handed, so a packed frame would round-trip through it perfectly and
//! every existing loopback assertion would still pass. Nothing in the gate
//! would notice the engine going back to packed frames — the next real
//! codec would notice, on a bench, weeks later. So the fixture is told to
//! refuse anything that is not planar
//! ([`lunalux_codec_null::REQUIRE_PLANAR_ENV`]), and a stream that arrives
//! intact under that rule is proof that what crossed the boundary was
//! three planes.
//!
//! Its own test binary because the seam is an environment variable and an
//! environment is process-wide: run beside the other loopback tests it
//! would impose the rule on all of them. One test, one process — the same
//! reason `abi_version.rs` is separate.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::CodecPlugin;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedReceiverConfig, CodedSenderConfig, Delivery, Engine, VideoFrame};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const RATE: u32 = 60;
const FRAMES: u64 = 6;

fn free_port() -> u16 {
    let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    port
}

/// Fill a frame so every byte proves which frame it is.
fn fill_frame(buf: &mut [u8], number: u64) {
    let mut tag = (number % 251) as u8 + 1;
    if tag == lunalux_codec_null::FILL {
        tag = tag.wrapping_add(1);
    }
    buf.fill(tag);
}

fn tag_of(number: u64) -> u8 {
    let tag = (number % 251) as u8 + 1;
    if tag == lunalux_codec_null::FILL {
        tag.wrapping_add(1)
    } else {
        tag
    }
}

/// Hand the fixture one packed plane and watch it decline.
///
/// This is the shape C-04's sender produced and ruling 8 forbids: the
/// whole frame as a single run of RFC 4175 pixel groups. With the seam
/// set, the fixture refuses it — which is what makes the loopback below
/// meaningful rather than vacuous.
fn packed_frames_are_refused_by_the_fixture(plugin: &CodecPlugin) {
    use lunalux_codec_host::{Chroma, CodecConfig, CodecFrame, Depth, Plane};

    let config = CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        chroma: Chroma::Yuv444,
        depth: Depth::Ten,
        bpp_x1000: 4000,
        frame_rate_num: RATE,
        frame_rate_den: 1,
        packet_boundary: 1192,
    };
    let mut encoder = plugin.encoder(config).expect("the fixture configures");

    // One packed plane: width/2 * 5 bytes a row, which is what a -20 frame
    // buffer holds and what C-04 handed over.
    let row = (WIDTH / 2) as usize * st2110_core::pgroup::PGROUP_BYTES;
    let packed = vec![0u8; row * HEIGHT as usize];
    let planes = [Plane {
        data: &packed,
        stride: row,
    }];
    let err = encoder
        .begin(&CodecFrame::packed(
            WIDTH,
            HEIGHT,
            Chroma::Yuv422,
            Depth::Ten,
            &planes,
        ))
        .expect_err("a packed frame is refused when the fixture requires planar");
    assert!(
        err.to_string().contains("not planar"),
        "the refusal says why: {err}"
    );
}

#[test]
fn the_codec_never_sees_a_packed_frame_and_the_stream_still_arrives() {
    // The fixture's third seam: refuse anything that is not three planes.
    std::env::set_var(lunalux_codec_null::REQUIRE_PLANAR_ENV, "1");

    let plugin = CodecPlugin::load(&support::null_codec_path()).expect("the null codec loads");

    // First: prove the seam bites. A test whose guard does not actually
    // fire is a test that passes for the wrong reason forever, and this
    // one's whole value is that it would fail if the sender regressed —
    // so the refusal is demonstrated here rather than assumed.
    packed_frames_are_refused_by_the_fixture(&plugin);

    let rx_port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port),
        "lunalux-null",
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "planar-boundary".to_string();
    config.payload_budget = 1200;
    config.packet_buffer_bytes = 1500;

    let sender = engine
        .add_coded_sender(config, &plugin)
        .expect("a compressed sender starts");

    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the sender's SDP parses");
    let mut receiver_config = CodedReceiverConfig::from_stream_description(&parsed.description)
        .expect("the description is receivable");
    receiver_config.group = SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port);
    receiver_config.frame_pool_frames = 8;
    let receiver = engine
        .add_coded_receiver(receiver_config, &plugin)
        .expect("a compressed receiver starts");

    let done = Arc::new(AtomicBool::new(false));
    let consumer_done = Arc::clone(&done);
    let queue = receiver.into_frames();
    let consumer = thread::Builder::new()
        .name("planar-boundary-consumer".to_string())
        .spawn(move || {
            let mut collected: Vec<VideoFrame> = Vec::new();
            loop {
                match queue.recv_timeout(Duration::from_millis(50)) {
                    Some(frame) => collected.push(frame),
                    None if consumer_done.load(Ordering::Acquire) => break,
                    None => {}
                }
            }
            while let Some(frame) = queue.recv_timeout(Duration::from_millis(100)) {
                collected.push(frame);
            }
            collected
        })
        .expect("the consumer thread starts");

    let mut submitted = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    while submitted < FRAMES && Instant::now() < deadline {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        fill_frame(&mut buf, submitted);
        while sender.queued() >= 2 {
            thread::sleep(Duration::from_micros(200));
        }
        match sender.submit(buf) {
            Delivery::Queued => submitted += 1,
            Delivery::EvictedOldest => panic!("frame {submitted} cost an older one"),
            Delivery::NoConsumer => break,
        }
    }
    assert_eq!(submitted, FRAMES, "the producer kept up");

    thread::sleep(Duration::from_millis(500));
    done.store(true, Ordering::Release);
    let frames = consumer.join().expect("the consumer thread finishes");
    let tx = sender.stats();
    engine.shutdown();

    // The assertion that carries the whole test: with the fixture refusing
    // every non-planar frame, frames still went out. Had the sender handed
    // over one packed plane, `encode_begin` would have been refused on
    // every frame and this would be zero.
    assert_eq!(
        tx.frames_dropped_encode, 0,
        "the codec refused a frame for not being planar — the sender is handing over \
         packed pgroups again, which ruling 8 forbids"
    );
    assert!(tx.frames_sent > 0, "no frame was encoded at all");

    // And the picture is still exactly right on the way back, so the
    // conversion into planar and out of it is lossless in both
    // directions — a frame that arrived intact through a codec that only
    // accepts planar frames could not have taken any other route.
    assert!(!frames.is_empty(), "no frames arrived");
    for frame in &frames {
        assert_eq!(frame.width, WIDTH);
        assert_eq!(frame.height, HEIGHT);
        let tag = frame.data[0];
        assert!(
            frame.data.iter().all(|b| *b == tag),
            "a delivered frame is not uniform, so a conversion lost or shifted bytes"
        );
        assert_ne!(
            tag,
            lunalux_codec_null::FILL,
            "the frame is the loss fill, not a picture"
        );
        assert!(
            (0..FRAMES).any(|n| tag_of(n) == tag),
            "the tag {tag} is not one this run submitted"
        );
    }

    std::env::remove_var(lunalux_codec_null::REQUIRE_PLANAR_ENV);
}
