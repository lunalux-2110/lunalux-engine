//! **The codec acceptance run**: the engine's compressed path, end to end,
//! through whichever plugin it is pointed at.
//!
//! ```text
//!   pattern ─▶ CodedSender ─▶ <codec> ─▶ -22 packets ─▶ lo0
//!                                                        │
//!   frames ◀─ CodedReceiver ◀─ <codec> ◀─ reassembly ◀───┘
//! ```
//!
//! This is what `scripts/codec-acceptance.sh` runs, and what
//! `lunalux-codec-pyrowave`'s own `scripts/acceptance.sh` reaches back for
//! once the engine has it. `coded_loopback.rs` is the same path pinned to
//! the null codec with pixel-identity assertions a real codec could never
//! meet; this file is the *portable* half — the assertions any conformant
//! codec must satisfy, plus the C-01 panel printed for a human.
//!
//! # How a codec is chosen
//!
//! `LUNALUX_CODEC_DIR` and `LUNALUX_CODEC` name a directory and a codec id.
//! With neither set the null codec is staged into a scratch directory and
//! used, so this harness runs in the ordinary gate rather than only when
//! someone remembers to point it at a plugin — a test that only ever runs
//! under a shell script is a test that rots.
//!
//! # What it asserts, and what it only reports
//!
//! Asserted: frames arrive, the geometry survives, the decoded picture is
//! within `LUNALUX_CODEC_MAX_WORST_ERROR` codes of what went in, the
//! counters are populated, and nothing the stream's health depends on went
//! wrong. **Timings are reported, never asserted** — a fanless machine
//! under load is a real condition and a wall-clock ceiling in a unit test
//! would fail for reasons that have nothing to do with the codec. The
//! codec's own acceptance script is where a timing ceiling belongs,
//! because it can say which machine it ran on.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecPlugin, CodecRegistry};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedReceiverConfig, CodedSenderConfig, Delivery, Engine, VideoFrame};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};
use st2110_core::pgroup::{self, PixelGroup, MAX_COMPONENT, PGROUP_BYTES, PGROUP_PIXELS};

/// 720p rather than 1080p: this is a correctness run on a loopback socket
/// in a debug build, and the brief's 45-second cap is a ceiling to stay
/// well under, not a budget to spend. C-01's timings were measured at
/// 1080p by a release-build harness and are not comparable to anything a
/// debug test prints — which is why nothing here asserts against them.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
/// 30 rather than 60: the *null* codec compresses nothing, so this
/// harness has to survive an identity codec putting a whole 2.3 MB raster
/// on the wire every frame — 60 Hz of that is 550 Mbps through loopback in
/// a debug build, and the pacer, not the codec, becomes what is measured.
/// A real codec is an order of magnitude under this and does not care.
const RATE: u32 = 30;

/// Frames to push through. Enough that the mean timings mean something and
/// every frame is many packets; short enough that the whole run is a
/// couple of seconds.
const FRAMES: u64 = 24;

const FRAME_WAIT: Duration = Duration::from_millis(500);
const SETTLE: Duration = Duration::from_millis(600);
/// How long the sender may go without taking the next frame before the run
/// is called hung.
const STALL: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------
// The pattern
// ---------------------------------------------------------------------

/// One deterministic wire-native 4:2:2 10-bit frame.
///
/// Built out of real pixel groups through `st2110_core::pgroup`, so what
/// the sender is handed is byte-for-byte what a 2110-20 receiver would
/// have put in that buffer — not a lookalike. The content is chosen to
/// make codec damage visible the way C-01's and G-01's patterns are: a
/// horizontal luma ramp across the full 10-bit range, saturated chroma
/// bars whose edges are the hardest thing for a wavelet codec to keep, and
/// a one-sample grid that shows ringing.
fn pattern_frame(width: u32, height: u32, phase: u64) -> Vec<u8> {
    let row_pgroups = width as usize / PGROUP_PIXELS;
    let mut groups = vec![PixelGroup::default(); row_pgroups];
    let mut out = vec![0u8; row_pgroups * PGROUP_BYTES * height as usize];

    for y in 0..height as usize {
        for (i, group) in groups.iter_mut().enumerate() {
            let x0 = i * PGROUP_PIXELS;
            let x1 = x0 + 1;

            // Luma: a ramp left to right, plus a one-sample grid every 64
            // pixels and 64 lines, which is where ringing shows first.
            let ramp = |x: usize| -> u16 {
                let v = (x as u32 * u32::from(MAX_COMPONENT)) / (width.max(2) - 1);
                v.min(u32::from(MAX_COMPONENT)) as u16
            };
            let grid = |x: usize, y: usize| -> bool {
                (x + phase as usize).is_multiple_of(64) || y.is_multiple_of(64)
            };
            let luma = |x: usize| -> u16 {
                if grid(x, y) {
                    MAX_COMPONENT
                } else {
                    ramp(x)
                }
            };

            // Chroma: eight saturated vertical bars. Hard edges on the
            // chroma planes are exactly what a 4:2:2 wire format carries
            // at half rate and what a codec is most likely to soften.
            let bar = (x0 * 8) / width.max(1) as usize;
            let (cb, cr) = match bar % 4 {
                0 => (512u16, 512u16),
                1 => (64, 940),
                2 => (940, 64),
                _ => (940, 940),
            };

            *group = PixelGroup {
                cb,
                y0: luma(x0),
                cr,
                y1: luma(x1),
            };
        }
        let row = y * row_pgroups * PGROUP_BYTES;
        pgroup::pack(&groups, &mut out[row..row + row_pgroups * PGROUP_BYTES])
            .expect("a row of pixel groups packs");
    }
    out
}

/// Every component of a wire-native frame, in order, as 10-bit codes.
fn components(data: &[u8], width: u32, height: u32) -> Vec<u16> {
    let row_pgroups = width as usize / PGROUP_PIXELS;
    let mut groups = vec![PixelGroup::default(); row_pgroups];
    let mut out = Vec::with_capacity(row_pgroups * 4 * height as usize);
    for y in 0..height as usize {
        let row = y * row_pgroups * PGROUP_BYTES;
        pgroup::unpack(&data[row..row + row_pgroups * PGROUP_BYTES], &mut groups)
            .expect("a row of pixel groups unpacks");
        for g in &groups {
            out.extend_from_slice(&[g.cb, g.y0, g.cr, g.y1]);
        }
    }
    out
}

/// Worst absolute component error and PSNR, in the 4:2:2 10-bit domain —
/// the same domain C-01 reported in, so the numbers are comparable.
fn quality(reference: &[u16], decoded: &[u16]) -> (u16, f64) {
    assert_eq!(reference.len(), decoded.len(), "same component count");
    let mut worst = 0u16;
    let mut sum_squared = 0f64;
    for (a, b) in reference.iter().zip(decoded) {
        let diff = a.abs_diff(*b);
        worst = worst.max(diff);
        sum_squared += f64::from(diff) * f64::from(diff);
    }
    let mse = sum_squared / reference.len() as f64;
    let psnr = if mse == 0.0 {
        f64::INFINITY
    } else {
        let peak = f64::from(MAX_COMPONENT);
        10.0 * (peak * peak / mse).log10()
    };
    (worst, psnr)
}

// ---------------------------------------------------------------------
// Choosing the codec
// ---------------------------------------------------------------------

/// The codec this run drives, and the id it is known by.
///
/// A real directory when the environment names one; the null codec staged
/// into a scratch directory otherwise. Either way it goes through
/// `CodecRegistry`, which is the real loader — a plugin that would not be
/// found in production is not found here either.
fn codec() -> (CodecPlugin, String, Option<support::CodecDir>) {
    match std::env::var_os("LUNALUX_CODEC_DIR") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            let id = std::env::var("LUNALUX_CODEC").unwrap_or_else(|_| "pyrowave".to_string());
            let registry = CodecRegistry::load_dir(&dir)
                .unwrap_or_else(|e| panic!("the codec directory {} : {e}", dir.display()));
            for note in registry.notes() {
                println!("  {note}");
            }
            let plugin = registry
                .find_by_id(&id)
                .or_else(|| registry.find_by_subtype(&id))
                .unwrap_or_else(|| {
                    panic!(
                        "no codec `{id}` in {}: loaded {:?}",
                        dir.display(),
                        registry
                            .plugins()
                            .iter()
                            .map(|p| p.info().codec_id.clone())
                            .collect::<Vec<_>>()
                    )
                })
                .clone();
            let subtype = plugin.info().media_subtype.clone();
            (plugin, subtype, None)
        }
        None => {
            let staged = support::CodecDir::with_null("null");
            let registry = CodecRegistry::load_dir(staged.path()).expect("the staged directory");
            let plugin = registry
                .find_by_id("null")
                .expect("the null codec loads")
                .clone();
            let subtype = plugin.info().media_subtype.clone();
            (plugin, subtype, Some(staged))
        }
    }
}

// ---------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------

fn sender_config(to: u16, subtype: &str) -> CodedSenderConfig {
    let mut config = CodedSenderConfig::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, to),
        subtype,
        // Wire-native 4:2:2 10-bit — what this engine's buffers are, and
        // what ruling 1 says the frames must be labelled as.
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        WIDTH,
        HEIGHT,
        Rational::new(RATE, 1),
    )
    .expect("a compressed sender configuration");
    config.name = "codec-acceptance".to_string();
    // 1200 bytes, C-01's boundary: the one that produced 51 oversized
    // blocks a frame, so block continuation is exercised rather than
    // merely available.
    config.payload_budget = 1200;
    config.packet_buffer_bytes = 1500;

    // Sized from the raster, not from the defaults.
    //
    // The defaults (2048 buffers, 4096 queued) are set for a *compressed*
    // stream, and the null codec is not one: it emits the whole raster, so
    // one frame is thousands of datagrams and the pool runs dry mid-frame.
    // A dry pool counts as `packets_dropped_no_buffer`, which this run
    // asserts on — and it would be asserting on the fixture's sizing
    // rather than on the codec. An upper bound on datagrams per frame is
    // every byte of the raster arriving in the smallest useful payload,
    // which is what this computes, with headroom for several frames in
    // flight.
    let worst_datagrams_per_frame = config
        .frame_bytes()
        .div_ceil(config.payload_budget - 8)
        .max(1);
    config.packet_pool_buffers = (worst_datagrams_per_frame * 4).max(4096);
    config.packet_queue_capacity = (worst_datagrams_per_frame * 4).max(4096);
    config
}

/// Run the pair and collect everything that came out.
#[allow(clippy::type_complexity)]
fn run(
    plugin: &CodecPlugin,
    subtype: &str,
) -> (
    Vec<VideoFrame>,
    lunalux_stream::CodedSenderStatsSnapshot,
    lunalux_stream::CodedSessionStatsSnapshot,
) {
    let rx_port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);

    let sender = engine
        .add_coded_sender(sender_config(rx_port, subtype), plugin)
        .expect("a compressed sender starts");

    // Configured from the sender's own generated SDP, so a mistake in what
    // the sender says about itself is a mistake in what the receiver does.
    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the sender's SDP parses");
    assert!(
        parsed.warnings.is_empty(),
        "a compressed sender's own SDP must parse warning-free: {:?}",
        parsed.warnings
    );
    let mut receiver_config = CodedReceiverConfig::from_stream_description(&parsed.description)
        .expect("the description is receivable");
    // Same reasoning as the sender's pools: the defaults suit a compressed
    // stream, and the null codec is not one. A 2.3 MB raster arriving every
    // frame with a debug-build decode behind it backs the pool up, and the
    // dropped frames would be the fixture's sizing showing up in a column
    // that is supposed to describe the codec.
    receiver_config.frame_pool_frames = 16;
    receiver_config.frame_queue_capacity = 16;
    receiver_config.packet_pool_buffers = 8192;
    receiver_config.packet_queue_capacity = 8192;
    let receiver = engine
        .add_coded_receiver(receiver_config, plugin)
        .expect("a compressed receiver starts");

    let rx_stats = receiver.stats_handle();
    let done = Arc::new(AtomicBool::new(false));
    let consumer_done = Arc::clone(&done);
    let queue = receiver.into_frames();
    let consumer = thread::Builder::new()
        .name("codec-acceptance-consumer".to_string())
        .spawn(move || {
            let mut collected: Vec<VideoFrame> = Vec::new();
            loop {
                match queue.recv_timeout(FRAME_WAIT) {
                    Some(frame) => collected.push(frame),
                    None if consumer_done.load(Ordering::Acquire) => break,
                    None => {}
                }
            }
            while let Some(frame) = queue.recv_timeout(FRAME_WAIT) {
                collected.push(frame);
            }
            collected
        })
        .expect("the consumer thread starts");

    let mut submitted = 0u64;
    // A hang guard, and only that (TEST-05): the sender must take the
    // *next* frame within `STALL`, not all of them within a total. The
    // total was a speed limit in disguise — this file asserts no timings —
    // and what it limited was the debug build's host unpack, a mean 207 ms
    // a frame on the dev Mac alone (worst 584; the panel prints it): nine
    // to twelve seconds against twenty, so a machine running at half speed
    // stopped at 17 or 18 of 24, which is every failure on record. A sender
    // that stops taking frames still fails here, after `STALL`.
    let mut last_taken = Instant::now();
    while submitted < FRAMES && last_taken.elapsed() < STALL {
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        let picture = pattern_frame(WIDTH, HEIGHT, submitted);
        buf[..picture.len()].copy_from_slice(&picture);
        while sender.queued() >= 2 {
            thread::sleep(Duration::from_micros(200));
        }
        match sender.submit(buf) {
            Delivery::Queued => {
                submitted += 1;
                last_taken = Instant::now();
            }
            Delivery::EvictedOldest => panic!("frame {submitted} cost an older one"),
            Delivery::NoConsumer => break,
        }
    }
    assert_eq!(
        submitted, FRAMES,
        "the producer kept up (the sender took no frame for {STALL:?})"
    );

    thread::sleep(SETTLE);
    done.store(true, Ordering::Release);
    let received = consumer.join().expect("the consumer thread finishes");
    let tx = sender.stats();
    let rx = rx_stats.snapshot();
    engine.shutdown();
    (received, tx, rx)
}

/// Hand the codec exactly one frame of the shape the sender hands, and say
/// what happened.
///
/// A `CodedSender` counts an encode failure and carries on — right for a
/// running stream, useless for an acceptance run, because the codec's own
/// explanation never reaches anyone and the run fails as "no frames
/// arrived". So one frame goes through the host directly first.
///
/// **The frame is planar** (ruling 8), built with the same public
/// converter the sender uses. Before C-05 this handed over one packed
/// pgroup plane and PyroWave refused it by name, which is the transcript
/// C-04's SESSION-NOTES carries; the refusal machinery is unchanged and
/// still refuses a chroma a plugin did not advertise — this case simply
/// cannot arise any more, because the engine no longer produces it.
fn probe_one_frame(plugin: &CodecPlugin) {
    use lunalux_codec_host::{CodecConfig, CodecFrame, Plane};
    use lunalux_stream::frame_chroma;
    use st2110_core::format::PixelFormat;
    use st2110_core::planar::{self, PlanarChroma, PlanarGeometry, PlanarPlaneMut};

    let config = CodecConfig {
        width: WIDTH,
        height: HEIGHT,
        // ADR 0026 decision 4: the codec produces 4:4:4.
        chroma: lunalux_codec_host::Chroma::Yuv444,
        depth: lunalux_codec_host::Depth::Ten,
        bpp_x1000: 4000,
        frame_rate_num: RATE,
        frame_rate_den: 1,
        packet_boundary: 1192,
    };

    let mut encoder = match plugin.encoder(config) {
        Ok(encoder) => encoder,
        Err(e) => {
            println!("\n=== the first frame ===");
            println!("  the codec refused this configuration:");
            println!("  {e}");
            return;
        }
    };

    let geometry =
        PlanarGeometry::new(WIDTH, HEIGHT, PlanarChroma::Yuv422).expect("a valid raster");
    let picture = pattern_frame(WIDTH, HEIGHT, 0);
    let strides = geometry.plane_strides();
    let bytes = geometry.plane_bytes();
    let mut y = vec![0u8; bytes[0]];
    let mut cb = vec![0u8; bytes[1]];
    let mut cr = vec![0u8; bytes[2]];
    {
        let mut out = [
            PlanarPlaneMut {
                data: &mut y,
                stride: strides[0],
            },
            PlanarPlaneMut {
                data: &mut cb,
                stride: strides[1],
            },
            PlanarPlaneMut {
                data: &mut cr,
                stride: strides[2],
            },
        ];
        planar::unpack_to_planar(&picture, WIDTH, HEIGHT, &mut out).expect("unpacks");
    }

    let planes = [
        Plane {
            data: &y,
            stride: strides[0],
        },
        Plane {
            data: &cb,
            stride: strides[1],
        },
        Plane {
            data: &cr,
            stride: strides[2],
        },
    ];
    let frame = CodecFrame {
        width: WIDTH,
        height: HEIGHT,
        chroma: frame_chroma(PixelFormat::YCbCr422_10),
        depth: lunalux_codec_host::Depth::Ten,
        storage: lunalux_codec_host::FrameStorage::HostPlanes(&planes),
    };

    println!("\n=== the first frame ===");
    println!(
        "  {} bytes packed -> {} bytes as 3 planar planes, {} full-range 16-bit",
        picture.len(),
        geometry.total_bytes(),
        frame_chroma(PixelFormat::YCbCr422_10),
    );
    match encoder.begin(&frame) {
        Ok(count) => println!("  accepted: {count} packets"),
        Err(e) => {
            println!("  REFUSED, and the codec's own words are:");
            println!("  {e}");
        }
    }
}

// ---------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------

#[test]
fn the_compressed_path_carries_a_pattern_through_the_named_codec() {
    let (plugin, subtype, _staged) = codec();
    let info = plugin.info().clone();

    println!("\n=== codec ===");
    println!("  {info}");
    println!("  accepts frames in: {:?}", info.chroma);
    println!("  at depths:         {:?}", info.depths);
    println!(
        "  frame kinds:       {}{}",
        if info.accepts_host_planes() {
            "host-planes "
        } else {
            ""
        },
        if info.accepts_surface() {
            "platform-surface"
        } else {
            ""
        }
    );
    println!("  loaded from:       {}", info.path.display());

    // Before a session is built: can this codec take a frame of the shape
    // this engine actually has?
    //
    // A `CodedSender` counts an encode failure and carries on — which is
    // right for a running stream and useless for an acceptance run, because
    // the codec's own explanation never reaches anyone. So one frame goes
    // through the host directly first, and if it is refused, the refusal is
    // reported in the plugin's words rather than as "no frames arrived".
    probe_one_frame(&plugin);

    let (frames, tx, rx) = run(&plugin, &subtype);

    // ---- the panel, C-01's columns -------------------------------
    println!("\n=== the panel ===");
    println!("  frames sent            {}", tx.frames_sent);
    println!("  frames delivered       {}", rx.frames_delivered);
    println!("  bits/frame             {}", tx.bits_per_frame());
    println!("  packets/frame          {}", tx.packets_per_frame());
    println!(
        "  coded units            {} ({} split, worst {} bytes)",
        tx.coded_units, tx.units_split, tx.worst_unit_bytes
    );
    println!(
        "  staged into            {}",
        if tx.stage_is_surface {
            "platform surfaces (no upload inside the codec)"
        } else {
            "host planes"
        }
    );
    // Ruling 8's cost, reported beside the codec's work and never inside
    // it. This is the engine's pixel format being paid for; it is what
    // goes to zero when a producer hands over planar pixels already.
    println!(
        "  unpack ms (host)       mean {:.3}  worst {:.3}",
        tx.unpack.mean_ms(),
        tx.unpack.worst_ms()
    );
    println!(
        "  encode ms              mean {:.3}  worst {:.3}",
        tx.encode.mean_ms(),
        tx.encode.worst_ms()
    );
    println!(
        "  decode ms              mean {:.3}  worst {:.3}",
        rx.decode.mean_ms(),
        rx.decode.worst_ms()
    );
    println!(
        "  pack ms (host)         mean {:.3}  worst {:.3}",
        rx.pack.mean_ms(),
        rx.pack.worst_ms()
    );
    println!(
        "  packets lost           {}  (units lost {}, refused {})",
        rx.packets_lost, rx.units_lost, rx.units_refused
    );
    // Delivered is normally below sent, and that is the delivery contract
    // rather than a fault: frame-model.md is newest-wins, so a consumer
    // slower than the media clock loses the frames it did not reach. It is
    // printed because a reader comparing the two columns deserves to see
    // *why* they differ rather than guessing at a leak.
    println!(
        "  frames not delivered   {} no buffer, {} consumer too slow, {} damaged",
        rx.frames_dropped_no_buffer, rx.frames_dropped_consumer, rx.frames_damaged
    );

    // ---- what a conformant codec must do -------------------------
    assert!(
        !frames.is_empty(),
        "no frames arrived at all through `{}`",
        info.codec_id
    );
    assert!(
        tx.frames_sent > 0,
        "`{}` encoded nothing: {} frames refused by the encoder",
        info.codec_id,
        tx.frames_dropped_encode
    );
    assert_eq!(tx.frames_dropped_encode, 0, "the encoder refused a frame");
    assert_eq!(rx.frames_dropped_decode, 0, "the decoder refused a frame");
    assert!(
        !tx.has_unexplained_drops(),
        "the sender dropped something a stream's health depends on: {tx:?}"
    );

    for frame in &frames {
        assert_eq!(frame.width, WIDTH, "the raster survived");
        assert_eq!(frame.height, HEIGHT, "the raster survived");
    }

    // The counters are not decoration: a path that reports nothing is a
    // path nobody can diagnose, and C-01's panel is the whole point.
    assert!(tx.bits_per_frame() > 0, "no coded bits were counted");
    assert!(tx.packets_per_frame() > 0, "no packets were counted");
    assert!(tx.coded_units > 0, "no coded units were counted");

    // ---- quality, in the 4:2:2 domain ----------------------------
    //
    // Against the *pattern for that frame*, which is why the frames are
    // phase-tagged: comparing a decoded frame with the wrong reference
    // would report the pattern's own motion as codec error.
    let max_worst: u16 = std::env::var("LUNALUX_CODEC_MAX_WORST_ERROR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);

    let mut reported = 0;
    for (index, frame) in frames.iter().enumerate() {
        // The receiver delivers frames in order from the first submitted;
        // phase follows the submission index.
        let reference = pattern_frame(WIDTH, HEIGHT, index as u64);
        let (worst, psnr) = quality(
            &components(&reference, WIDTH, HEIGHT),
            &components(&frame.data, WIDTH, HEIGHT),
        );
        if reported < 3 {
            println!(
                "  frame {index:<3} worst error {worst:>4} / {MAX_COMPONENT}   PSNR {psnr:.1} dB"
            );
            reported += 1;
        }
        assert!(
            worst <= max_worst,
            "frame {index}: worst component error {worst} of {MAX_COMPONENT} exceeds the \
             {max_worst} this run allows (PSNR {psnr:.1} dB). Set \
             LUNALUX_CODEC_MAX_WORST_ERROR if this codec's floor is different."
        );
    }

    println!("\ncodec acceptance: PASS ({})\n", info.codec_id);
}

/// **LX-09: the same pattern, through the same codec, taken as GPU planes.**
///
/// [`ConsumerFrames::Gpu`](lunalux_stream::ConsumerFrames::Gpu) hands a
/// consumer the decoder's own planar samples in GPU-resident planes —
/// dma-bufs on Linux, IOSurfaces on Darwin — instead of packed pgroups.
/// Counters cannot say whether the pixels in those planes are the right
/// ones; this reads them back through the diagnostic door and holds them to
/// the packed path's quality floor, in the same 4:2:2 domain.
///
/// Runs against a real plugin only (`LUNALUX_CODEC_DIR`): the null codec is
/// an identity over whatever bytes it was handed, and a 4:2:2 frame copied
/// into 4:4:4 planes is a size mismatch, not a picture.
#[test]
fn the_gpu_consumer_path_decodes_the_same_picture() {
    use lunalux_stream::{ConsumerFrames, GpuVideoFrame};
    use st2110_core::planar::sample_to_code;

    let (plugin, subtype, staged) = codec();
    if staged.is_some() || !plugin.info().accepts_surface() {
        println!(
            "gpu consumer: skipped — needs a real plugin that takes GPU-resident frames \
             (LUNALUX_CODEC_DIR); {} does not",
            plugin.info().codec_id
        );
        return;
    }

    let rx_port = free_port();
    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let sender = engine
        .add_coded_sender(sender_config(rx_port, &subtype), &plugin)
        .expect("a compressed sender starts");
    let parsed = lunalux_sdp::parse(&sender.sdp()).expect("the sender's SDP parses");
    let mut config = CodedReceiverConfig::from_stream_description(&parsed.description)
        .expect("the description is receivable");
    config.consumer = ConsumerFrames::Gpu;
    config.frame_pool_frames = 6;
    config.frame_queue_capacity = 4;
    config.packet_pool_buffers = 8192;
    config.packet_queue_capacity = 8192;
    let receiver = engine
        .add_coded_receiver(config, &plugin)
        .expect("a GPU-consumer receiver starts on a machine whose plugin takes GPU frames");
    let stats = receiver.stats_handle();

    // Read back and released one at a time: the pool is small on purpose,
    // and holding every frame would be the consumer starving the decoder.
    let mut decoded: Vec<(u64, Vec<u16>)> = Vec::new();
    let mut take = |frame: GpuVideoFrame| {
        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
        let geometry = frame.planes.geometry();
        let samples = geometry.plane_samples();
        let mut components = Vec::new();
        let read = frame.planes.read_planes(|planes, strides| {
            let sample = |plane: usize, x: usize, y: usize| -> u16 {
                let at = y * strides[plane] + x * 2;
                sample_to_code(u16::from_le_bytes([
                    planes[plane][at],
                    planes[plane][at + 1],
                ]))
            };
            // Chroma at luma's even columns: 4:2:2's siting, and what the
            // packed path's downsample keeps.
            let chroma_x = |x: usize| x * samples[1] / WIDTH as usize;
            for y in 0..HEIGHT as usize {
                for x in (0..WIDTH as usize).step_by(2) {
                    components.extend_from_slice(&[
                        sample(1, chroma_x(x), y),
                        sample(0, x, y),
                        sample(2, chroma_x(x), y),
                        sample(0, x + 1, y),
                    ]);
                }
            }
        });
        assert!(read, "the planes read back");
        decoded.push((frame.index, components));
    };

    let frames = receiver
        .gpu_frames()
        .expect("a GPU consumer has GPU frames");
    let mut submitted = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    while submitted < FRAMES && Instant::now() < deadline {
        while let Some(frame) = frames.try_recv() {
            take(frame);
        }
        let Some(mut buf) = sender.acquire() else {
            thread::sleep(Duration::from_micros(200));
            continue;
        };
        let picture = pattern_frame(WIDTH, HEIGHT, submitted);
        buf[..picture.len()].copy_from_slice(&picture);
        while sender.queued() >= 2 {
            thread::sleep(Duration::from_micros(200));
        }
        match sender.submit(buf) {
            Delivery::Queued => submitted += 1,
            Delivery::EvictedOldest => panic!("frame {submitted} cost an older one"),
            Delivery::NoConsumer => break,
        }
    }
    let settle = Instant::now() + SETTLE;
    while Instant::now() < settle {
        match frames.recv_timeout(Duration::from_millis(50)) {
            Some(frame) => take(frame),
            None => continue,
        }
    }
    let rx = stats.snapshot();
    engine.shutdown();

    println!("\n=== gpu consumer ===");
    println!("  frames delivered       {}", rx.frames_delivered);
    println!(
        "  decode ms              mean {:.3}  worst {:.3}",
        rx.decode.mean_ms(),
        rx.decode.worst_ms()
    );
    println!("  pack ms                {} recorded (none)", rx.pack.count);
    assert!(!decoded.is_empty(), "no GPU frames arrived");
    assert_eq!(rx.frames_dropped_decode, 0, "the decoder refused a frame");
    assert_eq!(rx.pack.count, 0, "a GPU consumer's frames are never packed");

    let max_worst: u16 = std::env::var("LUNALUX_CODEC_MAX_WORST_ERROR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    for (reported, (index, components_decoded)) in decoded.iter().enumerate() {
        let reference = pattern_frame(WIDTH, HEIGHT, *index);
        let (worst, psnr) = quality(&components(&reference, WIDTH, HEIGHT), components_decoded);
        if reported < 3 {
            println!(
                "  frame {index:<3} worst error {worst:>4} / {MAX_COMPONENT}   PSNR {psnr:.1} dB"
            );
        }
        // Frame N showing frame N-1's picture is the failure this caught
        // first (LX-09): a plugin whose decode returned before its GPU
        // write landed, read back through a LIFO pool that hands the same
        // planes to every frame. It scores ~23 dB here, not a pass.
        assert!(
            worst <= max_worst,
            "GPU frame {index}: worst component error {worst} exceeds {max_worst} (PSNR {psnr:.1} dB)"
        );
    }
    println!("\ngpu consumer: PASS ({})\n", plugin.info().codec_id);
}
