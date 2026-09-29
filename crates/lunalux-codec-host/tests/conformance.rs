//! The ABI's conformance suite, driven against the null codec.
//!
//! What a plugin has to do to be a plugin: describe itself truthfully,
//! make instances, encode a frame into a known number of packets, hand
//! those packets back one at a time, take them in any order with any of
//! them missing, and produce a frame at the end whose unfilled parts are
//! the same every time.
//!
//! These tests are the reason C-02 is mergeable before any real codec
//! exists, and they stay afterwards as what a *new* plugin is measured
//! against — C-03's `scripts/acceptance.sh` runs this path with
//! `pyrowave` substituted for `null`.

mod support;

use lunalux_codec_host::{
    Chroma, CodecConfig, CodecFrame, CodecFrameMut, CodecPlugin, CodecRegistry, Depth, Plane,
    PlaneMut,
};
use support::{null_codec_path, CodecDir};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
/// 4:4:4 8-bit: three bytes a pixel.
const STRIDE: usize = WIDTH as usize * 3;
const FRAME_BYTES: usize = STRIDE * HEIGHT as usize;

fn config() -> CodecConfig {
    CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        chroma: Chroma::Yuv444,
        depth: Depth::Eight,
        bpp_x1000: 4000,
        frame_rate_num: 60,
        frame_rate_den: 1,
        // The boundary a 1200-byte payload leaves for coded bytes. The
        // null codec ignores it — its packets are a fixed 1500 on purpose
        // — which is itself worth having in the fixture: ruling 4 makes
        // this a *request*, and a codec is allowed to exceed it.
        packet_boundary: 1192,
    }
}

/// The fixture must accept the frames this engine actually has.
///
/// Ruling 1: `chroma_mask` is the set a *frame* may be in, not the set a
/// codec can be configured to produce. This engine's buffers are
/// wire-native 4:2:2, so a conformance fixture without the 422 bit would
/// be refused every frame in this file — and the suite would be testing
/// the refusal rather than the path it is meant to cover.
#[test]
fn the_fixture_advertises_the_chroma_this_engines_frames_are_in() {
    let plugin = load_null();
    assert!(
        plugin.info().chroma.contains(&Chroma::Yuv422),
        "the null codec advertises 4:2:2: {:?}",
        plugin.info().chroma
    );
}

/// Picture bytes from a stated rule, so a failure is readable: byte `i` is
/// `(i * 31 + 7) mod 251`.
fn picture() -> Vec<u8> {
    (0..FRAME_BYTES)
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect()
}

fn load_null() -> CodecPlugin {
    CodecPlugin::load(&null_codec_path()).expect("the null codec loads")
}

/// Encodes `pixels` and returns every packet.
fn encode(plugin: &CodecPlugin, pixels: &[u8]) -> Vec<Vec<u8>> {
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let planes = [Plane {
        data: pixels,
        stride: STRIDE,
    }];
    let frame = CodecFrame::packed(WIDTH, HEIGHT, Chroma::Yuv444, Depth::Eight, &planes);
    let count = encoder.begin(&frame).expect("encodes");
    assert_eq!(
        encoder.packet_count(),
        Some(count),
        "the count the pacer was given is the count that stands"
    );

    let mut buf = vec![0u8; 16_384];
    (0..count)
        .map(|i| {
            let len = encoder.take(i, &mut buf).expect("takes");
            buf[..len].to_vec()
        })
        .collect()
}

/// Decodes `packets` into a fresh frame and returns its bytes.
fn decode(plugin: &CodecPlugin, packets: &[Vec<u8>]) -> Vec<u8> {
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    for packet in packets {
        decoder.packet(packet).expect("takes a packet");
    }
    let mut pixels = vec![0u8; FRAME_BYTES];
    let mut planes = [PlaneMut {
        data: &mut pixels,
        stride: STRIDE,
    }];
    let mut out = CodecFrameMut::packed(WIDTH, HEIGHT, Chroma::Yuv444, Depth::Eight, &mut planes);
    decoder.finish(&mut out).expect("finishes");
    pixels
}

#[test]
fn a_plugin_describes_itself_and_the_host_believes_exactly_what_it_said() {
    let plugin = load_null();
    let info = plugin.info();
    assert_eq!(info.codec_id, "null");
    assert_eq!(info.media_subtype, "lunalux-null");
    assert_eq!(info.display_name, "LunaLux null codec (identity)");
    assert_eq!(info.plugin_version, "1.0.0");
    assert!(info.can_encode() && info.can_decode());
    assert!(info.accepts_host_planes());
    // The ADR 0025 path, declared where the fixture can honour it: an
    // IOSurface on Darwin, and since LX-13 a LINEAR dma-buf on Linux, which
    // the fixture maps with `mmap` rather than importing into a GPU device.
    assert_eq!(
        info.accepts_surface(),
        cfg!(any(target_os = "macos", target_os = "linux")),
        "the surface path is declared exactly where it can be honoured"
    );
    assert!(info.supports(Chroma::Yuv444, Depth::Ten));
    assert_eq!(
        info.to_string(),
        "LunaLux null codec (identity) (null) 1.0.0 — video/lunalux-null"
    );
}

/// The identity round trip: nothing lost, so the bytes are the same bytes.
/// No other codec can be asserted this exactly, which is the fixture's
/// whole value.
#[test]
fn a_frame_that_loses_nothing_comes_back_bit_identical() {
    let plugin = load_null();
    let pixels = picture();
    let packets = encode(&plugin, &pixels);
    assert!(!packets.is_empty());
    assert_eq!(decode(&plugin, &packets), pixels);
}

/// ADR 0026 decision 2: the pacer learns the per-frame packet count at
/// frame start, before any packet is sent. For a compressed essence N
/// varies per frame, which is the only thing that differs from -20.
#[test]
fn the_packet_count_is_known_before_any_packet_is_taken() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    assert_eq!(encoder.packet_count(), None, "before the first frame");

    let pixels = picture();
    let planes = [Plane {
        data: &pixels,
        stride: STRIDE,
    }];
    let count = encoder
        .begin(&CodecFrame::packed(
            WIDTH,
            HEIGHT,
            Chroma::Yuv444,
            Depth::Eight,
            &planes,
        ))
        .expect("encodes");
    assert_eq!(
        count,
        FRAME_BYTES.div_ceil(lunalux_codec_null::PACKET_BYTES) as u32
    );
}

/// C-01's finding, as an ABI property: a codec's packets may exceed the
/// boundary anyone asked for, so the host must never assume one packet
/// fits one datagram.
#[test]
fn a_codec_packet_may_be_larger_than_an_ordinary_mtu_payload() {
    let plugin = load_null();
    let packets = encode(&plugin, &picture());
    assert!(
        packets.iter().any(|p| p.len() > 1192),
        "the fixture's packets exercise block continuation, as PyroWave's do"
    );
}

/// Loss tolerance is contractual. Packets are dropped, the decoder is
/// never told, and what comes back is the contracted fill exactly where
/// the missing packets were — and the real picture everywhere else.
#[test]
fn a_lost_packet_becomes_the_contracted_fill_and_nothing_else_moves() {
    let plugin = load_null();
    let pixels = picture();
    let mut packets = encode(&plugin, &pixels);
    assert!(packets.len() >= 3, "this test needs a middle to lose");

    let lost = 1;
    let gap_start = lost * lunalux_codec_null::PACKET_BYTES;
    let gap_end = (gap_start + lunalux_codec_null::PACKET_BYTES).min(FRAME_BYTES);
    packets.remove(lost);

    let decoded = decode(&plugin, &packets);
    assert_eq!(decoded.len(), pixels.len());
    assert_eq!(
        &decoded[..gap_start],
        &pixels[..gap_start],
        "before the gap"
    );
    assert!(
        decoded[gap_start..gap_end]
            .iter()
            .all(|&b| b == lunalux_codec_null::FILL),
        "the gap is the contracted fill, not a tear and not the old frame"
    );
    assert_eq!(&decoded[gap_end..], &pixels[gap_end..], "after the gap");
}

/// "Deterministic" means the same input always gives the same output —
/// asserted by running the same lossy decode twice on two instances and
/// demanding the same bytes.
#[test]
fn the_fill_is_deterministic_across_instances_and_runs() {
    let plugin = load_null();
    let pixels = picture();
    let mut packets = encode(&plugin, &pixels);
    packets.remove(0);
    packets.pop();

    let first = decode(&plugin, &packets);
    let second = decode(&plugin, &packets);
    assert_eq!(first, second);
}

/// Packets may arrive in any order; the host promises nothing about order
/// and the codec must not need it to.
#[test]
fn packets_offered_out_of_order_still_make_the_frame() {
    let plugin = load_null();
    let pixels = picture();
    let mut packets = encode(&plugin, &pixels);
    packets.reverse();
    assert_eq!(decode(&plugin, &packets), pixels);
}

/// One instance, many frames: state resets between them, so frame two is
/// frame two and not frame one with frame two written over part of it.
#[test]
fn one_instance_encodes_and_decodes_frame_after_frame() {
    let plugin = load_null();
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    let mut buf = vec![0u8; 16_384];

    for round in 0..3u8 {
        let pixels: Vec<u8> = picture().iter().map(|b| b.wrapping_add(round)).collect();
        let planes = [Plane {
            data: &pixels,
            stride: STRIDE,
        }];
        let count = encoder
            .begin(&CodecFrame::packed(
                WIDTH,
                HEIGHT,
                Chroma::Yuv444,
                Depth::Eight,
                &planes,
            ))
            .expect("encodes");
        for i in 0..count {
            let len = encoder.take(i, &mut buf).expect("takes");
            decoder.packet(&buf[..len]).expect("decodes");
        }

        let mut out_pixels = vec![0u8; FRAME_BYTES];
        let mut out_planes = [PlaneMut {
            data: &mut out_pixels,
            stride: STRIDE,
        }];
        let mut out =
            CodecFrameMut::packed(WIDTH, HEIGHT, Chroma::Yuv444, Depth::Eight, &mut out_planes);
        decoder.finish(&mut out).expect("finishes");
        assert_eq!(out_pixels, pixels, "round {round}");
    }
}

/// ADR 0025's path through the plugin boundary: the frame is an
/// `IOSurface`, the plugin declared it accepts one, and nothing copies the
/// pixels through host memory to get them there.
#[cfg(target_os = "macos")]
#[test]
fn a_frame_may_be_handed_over_as_a_gpu_surface() {
    use lunalux_codec_host::{FrameStorage, FrameStorageMut};
    use lunalux_surface::{Surface, SurfaceDesc};

    let plugin = load_null();
    assert!(plugin.info().accepts_surface());

    // A producer's surface, filled the way a GPU would have left it.
    let mut source = Surface::new(SurfaceDesc::linear(FRAME_BYTES)).expect("a surface");
    let pixels = picture();
    source.map_mut().expect("mappable").copy_from_slice(&pixels);

    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let surfaces = [&source];
    let frame = CodecFrame {
        width: WIDTH,
        height: HEIGHT,
        chroma: Chroma::Yuv444,
        depth: Depth::Eight,
        storage: FrameStorage::Surfaces(&surfaces),
    };
    let count = encoder.begin(&frame).expect("encodes from a surface");
    let mut buf = vec![0u8; 16_384];
    let packets: Vec<Vec<u8>> = (0..count)
        .map(|i| {
            let len = encoder.take(i, &mut buf).expect("takes");
            buf[..len].to_vec()
        })
        .collect();

    // And back out into a surface, which is what a GPU consumer wants.
    let mut sink = Surface::new(SurfaceDesc::linear(FRAME_BYTES)).expect("a surface");
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    for packet in &packets {
        decoder.packet(packet).expect("decodes");
    }
    // Scoped, because the frame borrows the surface array which borrows
    // the surface: reading the surface back needs both borrows over.
    {
        let mut sinks = [&mut sink];
        let mut out = CodecFrameMut {
            width: WIDTH,
            height: HEIGHT,
            chroma: Chroma::Yuv444,
            depth: Depth::Eight,
            storage: FrameStorageMut::Surfaces(&mut sinks),
        };
        decoder.finish(&mut out).expect("finishes into a surface");
    }

    assert_eq!(&sink.map().expect("mappable")[..], &pixels[..]);
}

/// Surfaces in, host planes out — and the reverse. The two storages are
/// not two pipelines: a GPU producer can feed a CPU consumer and nobody
/// has to know.
#[cfg(target_os = "macos")]
#[test]
fn the_two_frame_storages_interoperate_in_both_directions() {
    use lunalux_codec_host::FrameStorage;
    use lunalux_surface::{Surface, SurfaceDesc};

    let plugin = load_null();
    let pixels = picture();
    let mut source = Surface::new(SurfaceDesc::linear(FRAME_BYTES)).expect("a surface");
    source.map_mut().expect("mappable").copy_from_slice(&pixels);

    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let surfaces = [&source];
    let count = encoder
        .begin(&CodecFrame {
            width: WIDTH,
            height: HEIGHT,
            chroma: Chroma::Yuv444,
            depth: Depth::Eight,
            storage: FrameStorage::Surfaces(&surfaces),
        })
        .expect("encodes");
    let mut buf = vec![0u8; 16_384];
    let packets: Vec<Vec<u8>> = (0..count)
        .map(|i| {
            let len = encoder.take(i, &mut buf).expect("takes");
            buf[..len].to_vec()
        })
        .collect();

    // Decoded into ordinary host memory.
    assert_eq!(decode(&plugin, &packets), pixels);
}

/// Ruling 10's path through the plugin boundary, on Linux (LX-13): the
/// frame is three dma-bufs, the fixture maps them, and a decode writes three
/// more. Exact, as every null-codec round trip is — and the same bytes a
/// host-plane decode of the same packets gives, so the two storages
/// interoperate as they do on Darwin.
#[cfg(target_os = "linux")]
#[test]
fn a_frame_may_be_handed_over_as_dma_bufs() {
    use lunalux_codec_host::{FrameStorage, FrameStorageMut};
    use lunalux_surface::{DmaBufPlane, SurfaceDesc};

    let desc = SurfaceDesc {
        width: WIDTH as usize,
        height: HEIGHT as usize,
        bytes_per_element: 1,
        pixel_format: 0,
    };
    let Ok(y) = DmaBufPlane::new(desc) else {
        eprintln!("SKIP: this machine cannot allocate a dma-buf (no Vulkan device)");
        return;
    };
    let cb = DmaBufPlane::new(desc).expect("a second plane");
    let cr = DmaBufPlane::new(desc).expect("a third plane");
    let pixels = picture();
    let plane_bytes = desc.bytes();
    for (i, plane) in [&y, &cb, &cr].into_iter().enumerate() {
        plane
            .write(&pixels[i * plane_bytes..(i + 1) * plane_bytes])
            .expect("a producer fills the plane");
    }

    let plugin = load_null();
    assert!(plugin.info().accepts_surface());
    let mut encoder = plugin.encoder(config()).expect("an encoder");
    let planes = [&y, &cb, &cr];
    let count = encoder
        .begin(&CodecFrame {
            width: WIDTH,
            height: HEIGHT,
            chroma: Chroma::Yuv444,
            depth: Depth::Eight,
            storage: FrameStorage::DmaBufs(&planes),
        })
        .expect("encodes from dma-bufs");
    let mut buf = vec![0u8; 16_384];
    let packets: Vec<Vec<u8>> = (0..count)
        .map(|i| {
            let len = encoder.take(i, &mut buf).expect("takes");
            buf[..len].to_vec()
        })
        .collect();

    // Back out into dma-bufs, which is what a GPU consumer wants.
    let out = [
        DmaBufPlane::new(desc).expect("a sink plane"),
        DmaBufPlane::new(desc).expect("a sink plane"),
        DmaBufPlane::new(desc).expect("a sink plane"),
    ];
    let mut decoder = plugin.decoder(config()).expect("a decoder");
    for packet in &packets {
        decoder.packet(packet).expect("decodes");
    }
    let sinks = [&out[0], &out[1], &out[2]];
    decoder
        .finish(&mut CodecFrameMut {
            width: WIDTH,
            height: HEIGHT,
            chroma: Chroma::Yuv444,
            depth: Depth::Eight,
            storage: FrameStorageMut::DmaBufs(&sinks),
        })
        .expect("finishes into dma-bufs");
    for (i, plane) in out.iter().enumerate() {
        assert_eq!(
            plane.read().expect("reads back"),
            &pixels[i * plane_bytes..(i + 1) * plane_bytes],
            "plane {i} came back different"
        );
    }

    // And the same packets into ordinary host memory: the same bytes.
    assert_eq!(decode(&plugin, &packets), pixels);
}

/// The registry finds a plugin by the SDP subtype it answers to, which is
/// how a receiver gets from `a=rtpmap:96 pyrowave/90000` to a decoder.
#[test]
fn a_registry_resolves_a_codec_from_the_subtype_an_sdp_names() {
    let dir = CodecDir::with_null("some-codec");
    let registry = CodecRegistry::load_dir(dir.path()).expect("loads");
    let plugin = registry
        .find_by_subtype("lunalux-null")
        .expect("the subtype resolves");
    assert_eq!(plugin.info().codec_id, "null");
    assert_eq!(
        registry.find_by_id("null").map(|p| &p.info().codec_id),
        Some(&"null".to_string())
    );
    assert_eq!(registry.directory(), Some(dir.path()));
}
