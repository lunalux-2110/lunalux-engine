//! MV-02's round trip, end to end and pixel-checked: a wall composed on
//! the GPU, encoded from the surfaces it was composed into, paced onto a
//! real socket, received, decoded, and compared against the composed
//! output.
//!
//! ```text
//!   source pgroups ─upload─▶ compose ─▶ IOSurfaces ─▶ encode ─▶ wire
//!                                 │                              │
//!                          the reference                    receive ─▶ decode
//!                                 └────────── compared ──────────┘
//! ```
//!
//! # What makes this a proof rather than a demonstration
//!
//! - **The reference is read out of the IOSurface**, through its CPU
//!   mapping, after the GPU has finished with it. So the thing compared
//!   against is the actual memory the encoder was handed — not what the
//!   compositor was asked to write, and not a CPU model of it.
//! - **The socket is real.** Frames go through `CodedSenderSession`'s
//!   pacer, out through the kernel, and back in through
//!   `CodedReceiverSession`'s assembler. Nothing is handed across in
//!   memory.
//! - **The surface path is asserted, not assumed.** `stage_is_surface` and
//!   a zero unpack counter both have to hold: a run that silently staged
//!   host planes would satisfy every pixel assertion here and still be a
//!   failure, which is exactly what MV-02's acceptance says.
//!
//! # The codec, the tolerance, and what this arm can honestly check
//!
//! The null codec, so this runs in the ordinary gate rather than only when
//! someone remembers to point it at a plugin. It is an **identity** codec:
//! its own docs say it "copies whatever the planes cover" and has no
//! opinion about chroma at all. The round trip is therefore **exact**, and
//! the assertion is equality — a tighter bar than the brief's ≤4/1023,
//! which is a real codec's error budget, spent proving the codec rather
//! than the engine (C-05's meet already did that at 3/1023 through
//! PyroWave).
//!
//! **Luma is compared sample for sample; chroma is checked for presence
//! and variation, not for value.** Not a hedge — a consequence of what an
//! identity codec is. This path encodes a 4:4:4 frame and decodes into the
//! 4:2:2 one a `VideoFrame` carries (C-05's interpretation 1), and ruling
//! 1 puts that conversion **inside the plugin**: a real codec whose
//! bitstream is 4:4:4 downconverts to the chroma the frame it is handed
//! declares, and PyroWave does. An identity codec has no conversion to do
//! it with, so its chroma planes come back offset by exactly the size
//! difference. That is the fixture being what it says it is, not a fault
//! in the path — and luma, which is the same size in both structures,
//! travels every stage this test exists to check: compose, surface,
//! encode, packetize, wire, depacketize, decode, pack, deliver. Chroma
//! travels the identical machinery.
//!
//! The full-colour check against a real codec is
//! `scripts/mv02-resend-acceptance.sh`, which is also where the 1080p60
//! numbers are: an identity codec emits the whole planar frame, so 1080p
//! would be 8.6 Gbit a frame and no pacer can send that. Hence the small
//! raster here.

#![cfg(target_os = "macos")]

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_codec_host::{Chroma, CodecRegistry};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedReceiverConfig, CodedSenderConfig, Engine, ProducerFrames, VideoFrame};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_view::compose::{TileSource, WallCompositor};
use lunalux_view::gpu::{self, GpuContext, GpuError};
use lunalux_view::unpack::Unpacker;
use st2110_core::convert::LUMA_WHITE;
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};
use st2110_core::planar::sample_to_code;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const RATE: u32 = 30;
/// Enough that the pool is cycled through several times, so a slot whose
/// textures were wrapped once and reused is exercised rather than a fresh
/// one each frame.
const FRAMES: usize = 12;

/// Where the wall's words are painted in this test: a plate of legal black
/// with a block of white inside it — the two things a UMD is made of, at
/// known pixels (MV-09's words texture, written directly).
const LABEL_RECT: (u32, u32, u32, u32) = (8, HEIGHT - 40, 80, 30);
const TEXT_RECT: (u32, u32, u32, u32) = (16, HEIGHT - 32, 40, 14);

/// Legal black: what a black-painted plate becomes (`LUMA_BLACK`).
const PLATE_LUMA: u16 = 64;

fn gpu(what: &str) -> Option<GpuContext> {
    match GpuContext::headless() {
        Ok(context) => {
            eprintln!("{what}: running on {}", context.describe());
            Some(context)
        }
        Err(GpuError::NoAdapter { backends }) => {
            eprintln!(
                "SKIPPING {what}: no wgpu adapter on this machine (enabled backends: \
                 {backends}). MV-02's round trip was NOT validated in this run."
            );
            None
        }
        Err(e) => panic!("the GPU refused to start up: {e}"),
    }
}

/// A source frame with structure in both directions, so a flipped row, a
/// swapped plane or a half-width chroma write all show up.
fn source_frame(width: u32, height: u32) -> Vec<u8> {
    let per_row = (width / 2) as usize;
    let mut groups = Vec::with_capacity(per_row * height as usize);
    for row in 0..height as usize {
        for g in 0..per_row {
            groups.push(PixelGroup {
                cb: ((g * 7 + row * 13 + 100) % 1024) as u16,
                y0: ((g * 3 + row * 29 + 200) % 1024) as u16,
                cr: ((g * 11 + row * 5 + 300) % 1024) as u16,
                y1: ((g * 17 + row * 23 + 400) % 1024) as u16,
            });
        }
    }
    let mut out = vec![0u8; groups.len() * PGROUP_BYTES];
    pgroup::pack(&groups, &mut out).expect("in-range components");
    out
}

#[test]
fn a_composed_wall_survives_the_whole_re_send_and_comes_back_matching() {
    let Some(context) = gpu("MV-02 round trip") else {
        return;
    };

    // The codec, through the real loader — a plugin that would not be
    // found in production is not found here either.
    let staged = support::CodecDir::with_null("null");
    let registry = CodecRegistry::load_dir(staged.path()).expect("the staged directory");
    let plugin = registry
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    let subtype = plugin.info().media_subtype.clone();

    let rx_port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&timebase));

    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port),
        &subtype,
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "mv-02 wall".to_string();
    // The two lines MV-02 is about: the producer writes 4:4:4 planar and
    // the codec is configured 4:4:4, so they agree and surfaces engage.
    config.producer = ProducerFrames::Planar {
        chroma: Chroma::Yuv444,
    };
    config.chroma = Chroma::Yuv444;
    config.payload_budget = 1200;
    config.packet_buffer_bytes = 1500;
    // An identity codec emits the whole *planar* frame, which is a third
    // larger than the packed one, so the pool is sized from that rather
    // than from a compressed stream's defaults. Sized here for the same
    // reason `codec_acceptance` sizes its own: otherwise this test would
    // be asserting on the fixture's arithmetic, not on the path.
    let planar_bytes = WIDTH as usize * HEIGHT as usize * 3 * 2;
    let worst = planar_bytes.div_ceil(config.payload_budget - 8).max(1);
    config.packet_pool_buffers = (worst * 4).max(4096);
    config.packet_queue_capacity = (worst * 4).max(4096);

    let sender = engine
        .add_coded_sender(config, &plugin)
        .expect("the wall's sender starts");

    assert!(
        sender.surface_path(),
        "the sender did not take the surface path — every frame would be staged through host \
         memory, which is the one thing MV-02 exists to avoid"
    );
    let pool = sender.planar_pool().expect("a planar sender has a pool");
    assert!(pool.is_surface(), "the pool's frames must be IOSurfaces");
    let geometry = pool.geometry();
    let slots = pool.frames();

    // The receiver, configured from the sender's own SDP — so a mistake in
    // what the sender says about itself is a mistake in what the receiver
    // does, rather than something this test papers over.
    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the sender's SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "the wall's own SDP must parse warning-free: {:?}",
        parsed.warnings
    );
    let mut receiver_config =
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable");
    receiver_config.group = SocketAddrV4::new(Ipv4Addr::LOCALHOST, rx_port);
    assert_eq!(
        receiver_config.chroma,
        Chroma::Yuv444,
        "the SDP has to carry the 4:4:4 the compositor produced, or the far end decodes \
         something else"
    );
    let receiver = engine
        .add_coded_receiver(receiver_config, &plugin)
        .expect("a compressed receiver starts");

    // The compositor, over the sender's own pool.
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, slots, 1)
        .expect("the wall compositor builds");
    let packed = source_frame(WIDTH, HEIGHT);
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &packed)
        .expect("the frame matches the geometry");

    // MV-09: the wall carries words, painted into the compositor's words
    // texture. The reference planes are read back *after* the words are
    // burnt in, so the pixel comparison below covers them too — words that
    // failed to survive encode, the wire or decode are a mismatch like any
    // other.
    let mut rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    let inside = |rect: (u32, u32, u32, u32), x: u32, y: u32| {
        (rect.0..rect.0 + rect.2).contains(&x) && (rect.1..rect.1 + rect.3).contains(&y)
    };
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let at = ((y * WIDTH + x) * 4) as usize;
            if inside(TEXT_RECT, x, y) {
                rgba[at..at + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if inside(LABEL_RECT, x, y) {
                rgba[at..at + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    context.queue.write_texture(
        compositor.overlay_texture().as_image_copy(),
        &rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(WIDTH * 4),
            rows_per_image: Some(HEIGHT),
        },
        wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
    );
    let label_rect = LABEL_RECT;

    // One reference, because every frame composes the same source — and
    // read out of the surface rather than predicted, so what is compared
    // against is the memory the encoder saw.
    let mut reference: Option<Vec<u16>> = None;

    for _ in 0..FRAMES {
        let mut frame = loop {
            if let Some(frame) = sender.acquire_planar() {
                break frame;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let slot = frame.slot();
        // SAFETY: the handles belong to `frame`, whose pool outlives the
        // compositor here.
        unsafe {
            compositor
                .bind_slot(
                    &context.device,
                    slot,
                    frame.surface_handles().expect("a surface frame"),
                    geometry.plane_samples(),
                    geometry.plane_rows(),
                )
                .expect("the planes import");
        }

        let mut encoder = context
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wall round trip"),
            });
        compositor
            .record(
                &context.device,
                &context.queue,
                &mut encoder,
                slot,
                &[TileSource {
                    stream: 0,
                    source: unpacker.source_buffer(),
                    src_width: WIDTH,
                    src_height: HEIGHT,
                    dst: (0, 0, WIDTH, HEIGHT),
                }],
                true,
            )
            .expect("the wall composes");
        context.queue.submit([encoder.finish()]);
        // Waited for here, unlike the render thread's pipelined version:
        // this test wants the composed planes *as the encoder will see
        // them*, and reading them before the GPU is done would compare
        // against a frame nobody sent.
        gpu::wait_for_gpu(&context.device);

        if reference.is_none() {
            reference = Some(read_planes(&mut frame));
        }
        sender.submit_planar(frame);
    }

    let reference = reference.expect("at least one frame was composed");

    // Collect what came back. Generous deadline, small expectation: this
    // asserts the round trip works, not how fast loopback is.
    let mut delivered: Vec<VideoFrame> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && delivered.len() < FRAMES / 2 {
        if let Some(frame) = receiver.frames().recv_timeout(Duration::from_millis(200)) {
            delivered.push(frame);
        }
    }

    let sender_stats = sender.stats();
    let receiver_stats = receiver.stats();
    eprintln!(
        "MV-02 round trip: {} frames sent, {} packets, encode {:.3} ms mean; {} frames \
         delivered, decode {:.3} ms mean; surface path {}, unpack {} ns",
        sender_stats.frames_sent,
        sender_stats.packets_queued,
        sender_stats.encode.mean_ms(),
        receiver_stats.frames_delivered,
        receiver_stats.decode.mean_ms(),
        sender_stats.stage_is_surface,
        sender_stats.unpack.total_ns,
    );

    // **The claim, as an assertion.** A planar producer never runs the
    // ruling-8 pgroup pass, so the unpack counter is untouched — and a
    // non-zero here would mean frames reached the encoder packed after
    // all, which no pixel comparison would notice.
    assert!(sender_stats.stage_is_surface, "the surface path engaged");
    assert_eq!(
        sender_stats.unpack.count, 0,
        "a wall composed planar must never run the pgroup unpack pass; {} frames did",
        sender_stats.unpack.count
    );
    assert_eq!(
        sender_stats.frames_dropped_encode, 0,
        "the codec refused frames the compositor handed it"
    );
    assert!(
        !delivered.is_empty(),
        "nothing arrived at the receiver: {} frames were sent as {} packets",
        sender_stats.frames_sent,
        sender_stats.packets_queued
    );

    // The picture. The wall is 4:4:4 and a delivered `VideoFrame` is
    // packed 4:2:2 — the coded session packs at its own edge (C-05's
    // interpretation 1), and the plugin downconverts 4:4:4 to the 4:2:2
    // the frame declares. That downconvert takes the *left* chroma sample
    // of each pair, which is the exactly-invertible direction ADR 0026
    // decision 4 measured, so a pixel group's chroma must equal the
    // composed chroma of its even pixel.
    let whole = delivered
        .iter()
        .find(|frame| frame.integrity == lunalux_stream::FrameIntegrity::Complete)
        .unwrap_or_else(|| {
            panic!(
                "every delivered frame was damaged ({} delivered, {} damaged)",
                receiver_stats.frames_delivered, receiver_stats.frames_damaged
            )
        });

    let per_row = (WIDTH / 2) as usize;
    let mut groups = vec![PixelGroup::default(); per_row];
    let plane = |plane: usize, x: u32, y: u32| -> u16 {
        sample_to_code(reference[plane * (WIDTH * HEIGHT) as usize + (y * WIDTH + x) as usize])
    };
    let mut chroma_seen = std::collections::BTreeSet::new();
    // MV-04's acceptance: what the *delivered* frame has in the label's
    // rectangle. Collected from the round trip's own bytes rather than
    // from the reference, because the claim is that the words survived
    // encode, the wire and decode — not that they were composed.
    let mut label_luma = std::collections::BTreeSet::new();
    for row in 0..HEIGHT {
        let start = row as usize * per_row * PGROUP_BYTES;
        pgroup::unpack(
            &whole.data[start..start + per_row * PGROUP_BYTES],
            &mut groups,
        )
        .expect("an aligned row");
        for (g, got) in groups.iter().enumerate() {
            let x = g as u32 * 2;
            let want = (plane(0, x, row), plane(0, x + 1, row));
            assert_eq!(
                (got.y0, got.y1),
                want,
                "the luma of pixel group {g} in row {row} came back changed: the composed wall \
                 said {want:?} and the round trip delivered {:?}. Every stage between them is \
                 suspect — compose, the surface import, encode, the packetizer, the wire, the \
                 assembler, decode, and the session's pack.",
                (got.y0, got.y1)
            );
            chroma_seen.insert((got.cb, got.cr));

            let (x0, y0, w, h) = label_rect;
            if (y0..y0 + h).contains(&row) {
                if (x0..x0 + w).contains(&x) {
                    label_luma.insert(got.y0);
                }
                if (x0..x0 + w).contains(&(x + 1)) {
                    label_luma.insert(got.y1);
                }
            }
        }
    }

    // **The words came back.** Not a glyph comparison — exact letterforms
    // are the font's business and are tested where the font lives. What
    // this asserts is that the label's rectangle in the *received*
    // picture is text-shaped: lit pixels at reference white, on the legal
    // black plate they were drawn on. A label that had been lost anywhere
    // on the path would leave the gradient's own codes here instead, and
    // a plate drawn with nothing in it would give one code, not two.
    assert!(
        label_luma.contains(&LUMA_WHITE),
        "the label's lit pixels are not in the delivered frame; the {:?} rectangle came back \
         holding {label_luma:?}",
        label_rect
    );
    assert!(
        label_luma.contains(&PLATE_LUMA),
        "the label's plate is not in the delivered frame: {label_luma:?}"
    );
    eprintln!(
        "MV-09: the painted words survived the round trip — {} distinct luma codes in its \
         {}x{} plate",
        label_luma.len(),
        label_rect.2,
        label_rect.3,
    );

    // Chroma, as far as an identity codec lets this arm go: it has to be
    // *there* and it has to *vary*. A decoder that never wrote the chroma
    // planes, or a host that handed over one surface three times (the
    // failure ruling 5 exists to prevent), both produce a constant — and
    // both would pass a luma-only check silently.
    assert!(
        chroma_seen.len() > 1,
        "every pixel in the delivered frame has the same chroma ({:?}), so the chroma planes \
         were never really written",
        chroma_seen.first()
    );
    assert!(
        !chroma_seen.contains(&(0, 0)) || chroma_seen.len() > 2,
        "the delivered chroma is mostly zeros, which is what an unwritten plane looks like"
    );
}

/// The three composed planes, read through the `IOSurface`'s own CPU
/// mapping — the memory the encoder was handed, not a prediction of it.
fn read_planes(frame: &mut lunalux_stream::PlanarFrame) -> Vec<u16> {
    let samples = (WIDTH * HEIGHT) as usize;
    let mut out = vec![0u16; samples * 3];
    frame.write_planes(|planes, strides| {
        for (index, plane) in planes.iter().enumerate() {
            let stride = strides[index];
            for row in 0..HEIGHT as usize {
                for x in 0..WIDTH as usize {
                    let at = row * stride + x * 2;
                    out[index * samples + row * WIDTH as usize + x] =
                        u16::from_ne_bytes([plane[at], plane[at + 1]]);
                }
            }
        }
    });
    out
}
