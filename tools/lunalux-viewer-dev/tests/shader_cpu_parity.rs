//! The CPU↔GPU validation M3-01 exists to produce: `unpack_ycbcr422_10.wgsl`
//! run headlessly over real bytes, read back, and compared byte for byte
//! against `st2110_core::convert` — the CPU reference that is the shader's
//! contract.
//!
//! Three bodies of pixels, in increasing order of how much they prove:
//!
//! 1. **Golden vectors** — the eight colour-bar primaries plus the
//!    super-black/super-white cases, checked against *textbook RGB*, not
//!    just against each other. Agreement between two wrong implementations
//!    would pass a mutual comparison; it cannot pass this.
//! 2. **One oracle-fixture frame** — 1920x1080 of bytes that came off a
//!    Blackmagic 2110 IP Converter, reassembled by the real session code,
//!    every one of 2,073,600 pixels compared.
//! 3. **Odd geometry** — a 64x36 synthetic frame (non-16:9, tiny) and a
//!    6x3 one, because resolution independence is a manifesto point and
//!    the tail-invocation and row-padding paths only exist for geometries
//!    that do not divide evenly.
//!
//! ## Exactness, and the one place it does not hold
//!
//! `convert.rs` computes in f64; WGSL has only f32. Both round the same way
//! and use the same constants, so they agree everywhere except where the
//! *exact* value of `component * 255` lands within f32's resolution of a
//! rounding tie (`n + 0.5`) — there the f64 path resolves the tie correctly
//! and the f32 path can fall on the other side of it, for a difference of
//! exactly 1 LSB. That is not a tolerance this test grants on faith:
//! [`assert_matches_within_rounding_ties`] recomputes the pixel's value as
//! an *exact rational* in integer arithmetic and fails unless the
//! disagreement really is at such a tie. Golden vectors and real picture
//! content are held to exact equality, because real content does not sit on
//! those codes.
//!
//! Where no wgpu adapter exists — CI's headless Linux runner — every test
//! here skips with a loud message rather than failing. A skip that looks
//! like a pass is how a GPU path rots unnoticed, so the message names what
//! was not run.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::{Engine, ReceiverConfig, VideoFrame};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_viewer_dev::gpu::{GpuContext, GpuError};
use lunalux_viewer_dev::pcap;
use lunalux_viewer_dev::replay::{Pacing, PcapReplaySource};
use lunalux_viewer_dev::unpack::Unpacker;
use st2110_core::pgroup::PixelGroup;
use support::{
    assert_is_rounding_tie, cpu_reference_rgba, fixture, origin_of, pack_frame, Mismatch,
};

const FIXTURE_PCAP: &str = "bmd_1080p60_colorbars.pcap";
const FIXTURE_SDP: &str = "bmd_1080p60_colorbars.sdp";

/// A GPU, or a loud skip. `None` means this machine has no adapter, which
/// is a legitimate environment (headless CI) rather than a failure.
fn gpu(what: &str) -> Option<GpuContext> {
    match GpuContext::headless() {
        Ok(context) => {
            eprintln!("{what}: running on {}", context.describe());
            Some(context)
        }
        Err(GpuError::NoAdapter { backends }) => {
            eprintln!(
                "SKIPPING {what}: no wgpu adapter on this machine (enabled backends: \
                 {backends}). The GPU unpack shader was NOT validated in this run — it is \
                 only proven by a run on a machine with a real GPU."
            );
            None
        }
        Err(e) => panic!("the GPU refused to start up: {e}"),
    }
}

/// Run the shader over `frame` and return its RGBA8 output.
fn gpu_rgba(context: &GpuContext, frame: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut unpacker = Unpacker::new(&context.device, width, height).expect("valid geometry");
    unpacker
        .run(&context.device, &context.queue, frame)
        .expect("the frame matches the geometry");
    unpacker.read_rgba(&context.device, &context.queue)
}

/// Byte-for-byte equality. Used where the contract is exact: the golden
/// vectors and real picture content.
fn assert_identical(gpu: &[u8], cpu: &[u8], frame: &[u8], width: u32, what: &str) {
    assert_eq!(gpu.len(), cpu.len(), "{what}: readback length");
    for (i, (g, c)) in gpu.iter().zip(cpu).enumerate() {
        if g != c {
            panic!(
                "{what}: GPU and CPU disagree ({g} vs {c}) at {}",
                origin_of(i, frame, width).describe()
            );
        }
    }
}

/// Equality up to the f32/f64 rounding-tie difference described in this
/// file's docs — and only there. A disagreement is accepted only if it is
/// exactly 1 LSB *and* the pixel's exact value really does sit within
/// `support::F32_TIE_REACH` of a half-integer; anything else is a shader
/// bug.
fn assert_matches_within_rounding_ties(
    gpu: &[u8],
    cpu: &[u8],
    frame: &[u8],
    width: u32,
    what: &str,
) {
    assert_eq!(gpu.len(), cpu.len(), "{what}: readback length");
    let mut ties = 0usize;
    let mut worst = 0.0f64;
    for (i, (g, c)) in gpu.iter().zip(cpu).enumerate() {
        if g == c {
            continue;
        }
        let origin = origin_of(i, frame, width);
        worst = worst.max(assert_is_rounding_tie(
            Mismatch {
                got: *g,
                want: *c,
                component: origin.component,
                y: origin.luma,
                cb: origin.pgroup.cb,
                cr: origin.pgroup.cr,
            },
            what,
            &origin.describe(),
        ));
        ties += 1;
    }
    if ties > 0 {
        eprintln!(
            "{what}: {ties} of {} colour components differ by 1 LSB, every one of them \
             within {worst:e} of a rounding tie (see this file's docs).",
            gpu.len() / 4 * 3
        );
    }
}

// ---- 1. Golden vectors ----

/// The same vectors `st2110_core::convert`'s own golden test uses: 10-bit
/// narrow-range BT.709 codes forward-encoded from known RGB, independently
/// of any inverse-direction code in this project. Naming the expected RGB
/// here (rather than only comparing GPU against CPU) is what makes this an
/// absolute check instead of a mutual one.
const GOLDEN: &[(&str, u16, u16, u16, [u8; 3])] = &[
    ("black", 64, 512, 512, [0, 0, 0]),
    ("white", 940, 512, 512, [255, 255, 255]),
    ("red", 250, 409, 960, [255, 0, 0]),
    ("green", 691, 167, 105, [0, 255, 0]),
    ("blue", 127, 960, 471, [0, 0, 255]),
    ("yellow", 877, 64, 553, [255, 255, 0]),
    ("cyan", 754, 615, 64, [0, 255, 255]),
    ("magenta", 313, 857, 919, [255, 0, 255]),
    // Out-of-legal-range codes real sources may emit; both paths clamp.
    ("super-white", 1023, 512, 512, [255, 255, 255]),
    ("super-black", 0, 512, 512, [0, 0, 0]),
];

#[test]
fn the_shader_converts_the_golden_vectors_to_the_textbook_colours() {
    let Some(context) = gpu("golden vectors") else {
        return;
    };

    // One pixel group per vector, laid out as a single row; each group's
    // two luma samples share its chroma pair, so both pixels of a group
    // must come out the same colour.
    let width = (GOLDEN.len() * 2) as u32;
    let pgroups: Vec<PixelGroup> = GOLDEN
        .iter()
        .map(|(_, y, cb, cr, _)| PixelGroup {
            cb: *cb,
            y0: *y,
            cr: *cr,
            y1: *y,
        })
        .collect();
    let frame = pack_frame(&pgroups, width, 1);

    let gpu_out = gpu_rgba(&context, &frame, width, 1);
    let cpu_out = cpu_reference_rgba(&frame, width, 1);
    assert_identical(&gpu_out, &cpu_out, &frame, width, "golden vectors");

    for (i, (name, _, _, _, expected)) in GOLDEN.iter().enumerate() {
        for pixel in [i * 2, i * 2 + 1] {
            let got = &gpu_out[pixel * 4..pixel * 4 + 4];
            assert_eq!(
                &got[..3],
                expected,
                "{name}: the GPU produced {got:?}, textbook value is {expected:?}"
            );
            assert_eq!(got[3], 0xFF, "{name}: alpha must be opaque");
        }
    }
}

#[test]
fn the_shader_agrees_with_the_cpu_across_a_wide_sweep_of_codes() {
    let Some(context) = gpu("code sweep") else {
        return;
    };

    // A deterministic sweep over the 10-bit code space: every 8th luma
    // code against a rotating set of chroma pairs, which reaches every
    // region of the gamut including the clamped corners. 128x64 pixels =
    // 4096 pixel groups.
    let (width, height) = (128u32, 64u32);
    let per_row = (width / 2) as usize;
    let pgroups: Vec<PixelGroup> = (0..per_row * height as usize)
        .map(|i| {
            let i = i as u16;
            PixelGroup {
                cb: (i.wrapping_mul(37)) % 1024,
                y0: (i.wrapping_mul(8)) % 1024,
                cr: (i.wrapping_mul(131)) % 1024,
                y1: (i.wrapping_mul(8).wrapping_add(521)) % 1024,
            }
        })
        .collect();
    let frame = pack_frame(&pgroups, width, height);

    let gpu_out = gpu_rgba(&context, &frame, width, height);
    let cpu_out = cpu_reference_rgba(&frame, width, height);
    assert_matches_within_rounding_ties(&gpu_out, &cpu_out, &frame, width, "code sweep");
}

// ---- 2. The oracle fixture frame ----

/// Standard 100% eight-bar colour bars, left to right — the pattern the
/// hardware generator fed the capture, and the same list
/// `lunalux-stream`'s `oracle_replay` test checks the CPU path against.
const EXPECTED_BARS: [[u8; 3]; 8] = [
    [255, 255, 255], // white
    [255, 255, 0],   // yellow
    [0, 255, 255],   // cyan
    [0, 255, 0],     // green
    [255, 0, 255],   // magenta
    [255, 0, 0],     // red
    [0, 0, 255],     // blue
    [0, 0, 0],       // black
];

#[test]
fn the_shader_agrees_with_the_cpu_on_a_real_blackmagic_frame() {
    let Some(context) = gpu("oracle fixture frame") else {
        return;
    };
    let Some(frame) = first_fixture_frame() else {
        return;
    };

    let (width, height) = (frame.width, frame.height);
    let gpu_out = gpu_rgba(&context, &frame.data, width, height);
    let cpu_out = cpu_reference_rgba(&frame.data, width, height);
    assert_identical(&gpu_out, &cpu_out, &frame.data, width, "oracle frame");

    // An all-black frame would agree with the CPU trivially, so check the
    // GPU actually produced the picture: the eight colour bars, sampled at
    // their centres in the middle row. Same ground truth `lunalux-stream`'s
    // oracle replay test asserts on the CPU side — textbook 100% bars, not
    // a previous run of this code.
    let middle = height as usize / 2;
    let bar_width = width as usize / EXPECTED_BARS.len();
    for (bar, expected) in EXPECTED_BARS.iter().enumerate() {
        let x = bar * bar_width + bar_width / 2;
        let at = (middle * width as usize + x) * 4;
        assert_eq!(
            &gpu_out[at..at + 3],
            expected.as_slice(),
            "the GPU's middle row, bar {bar} centre pixel"
        );
    }
}

/// Replay the oracle fixture through a real session and return its first
/// complete frame. `None` (having said why) when the fixture is absent.
fn first_fixture_frame() -> Option<VideoFrame> {
    let capture = fixture(FIXTURE_PCAP)?;
    let sdp_text = String::from_utf8(fixture(FIXTURE_SDP)?).expect("the fixture SDP is text");
    let parsed = lunalux_sdp::parse(&sdp_text).expect("the fixture SDP parses");
    let config =
        ReceiverConfig::from_stream_description(&parsed.description).expect("it is receivable");

    let packets = pcap::read_udp_stream(&capture, *config.bind.ip(), config.bind.port())
        .expect("the fixture is a readable classic pcap");
    assert!(
        !packets.is_empty(),
        "no {} packets in the fixture capture",
        config.bind
    );

    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock));
    let source = PcapReplaySource::new(
        Arc::new(packets),
        clock,
        Pacing::AsFastAsPossible,
        false,
        lunalux_net::FlowId(0),
    );
    let receiver = engine
        .add_receiver_with_source(config, source, lunalux_net::FlowId(0))
        .expect("the session starts");

    let deadline = Instant::now() + Duration::from_secs(30);
    let frame = loop {
        match receiver.frames().recv_timeout(Duration::from_millis(50)) {
            Some(frame) if frame.is_complete() => break Some(frame),
            // frame-model.md policy 6: joining mid-stream costs the frame
            // that was already in flight. Skip it and take the next.
            Some(_) => continue,
            None => {
                assert!(
                    receiver.frames().is_connected(),
                    "the replay ended without delivering a complete frame"
                );
                assert!(Instant::now() < deadline, "the replay stalled");
            }
        }
    };
    engine.shutdown();
    frame
}

// ---- 3. Odd geometry ----

#[test]
fn odd_geometries_come_out_right_too() {
    let Some(context) = gpu("odd geometry") else {
        return;
    };

    // 64x36 is the brief's odd-geometry case: not 16:9, tiny, and
    // 32 pixel groups per row against an 8-wide workgroup, so the last
    // workgroup row has invocations with no pixel group to do. 6x3 goes
    // further: 3 pixel groups per row is 15 bytes, so neither the row
    // stride nor the frame length is a multiple of 4, and the readback
    // rows need padding to the 256-byte copy alignment.
    for (width, height) in [(64u32, 36u32), (6, 3), (2, 1)] {
        let per_row = (width / 2) as usize;
        let pgroups: Vec<PixelGroup> = (0..per_row * height as usize)
            .map(|i| {
                let i = i as u16;
                PixelGroup {
                    cb: 64 + (i.wrapping_mul(29)) % 897,
                    y0: 64 + (i.wrapping_mul(13)) % 877,
                    cr: 64 + (i.wrapping_mul(53)) % 897,
                    y1: 64 + (i.wrapping_mul(97)) % 877,
                }
            })
            .collect();
        let frame = pack_frame(&pgroups, width, height);

        let gpu_out = gpu_rgba(&context, &frame, width, height);
        let cpu_out = cpu_reference_rgba(&frame, width, height);
        assert_matches_within_rounding_ties(
            &gpu_out,
            &cpu_out,
            &frame,
            width,
            &format!("{width}x{height}"),
        );
    }
}

#[test]
fn geometry_a_2110_stream_cannot_have_is_refused_before_any_gpu_work() {
    let Some(context) = gpu("geometry validation") else {
        return;
    };
    // 4:2:2 carries two pixels per pixel group, so an odd width has no
    // wire representation at all — `scanline::row_bytes` refuses it, and
    // so must this.
    assert!(Unpacker::new(&context.device, 1921, 1080).is_err());
    assert!(Unpacker::new(&context.device, 0, 1080).is_err());
    assert!(Unpacker::new(&context.device, 1920, 0).is_err());

    // And a frame whose length does not match the geometry is refused
    // rather than read past the end of.
    let mut unpacker = Unpacker::new(&context.device, 64, 36).expect("valid geometry");
    assert_eq!(unpacker.frame_bytes(), 32 * 5 * 36);
    assert!(unpacker
        .run(&context.device, &context.queue, &[0u8; 10])
        .is_err());
}
