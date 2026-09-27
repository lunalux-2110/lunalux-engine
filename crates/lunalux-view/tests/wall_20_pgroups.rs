//! MV-06's claim at the pixels: **what the -20 re-send puts on the wire is
//! the wall, and a tile that was not resampled comes back bit for bit.**
//!
//! The whole path a composed wall takes to become an ordinary ST 2110-20
//! frame, driven here end to end with no sockets and no NMOS in the way:
//!
//! ```text
//!   pgroups ─▶ compose (GPU, 4:4:4 planar into IOSurfaces)
//!           ─▶ readback ─▶ 4:4:4 → 4:2:2 ─▶ pack ─▶ pgroups
//! ```
//!
//! # Why the assertion is exactness rather than a tolerance
//!
//! There is no codec on this path, so there is no quality floor to spend:
//! the only lossy step is the chroma down-sample, and it is lossy *only*
//! where the 4:4:4 wall held chroma that 4:2:2 cannot. A tile composed 1:1
//! did not — the compositor's 4:2:2 → 4:4:4 is replication, so the odd
//! columns are copies of the even ones and dropping them drops nothing
//! (C-01, ADR 0026 decision 4). So the packed frame must equal the source
//! frame **byte for byte**, and any tolerance here would hide a
//! compositor, a converter or a packer that was almost right.
//!
//! Where the wall *is* resampled — a tile scaled into a smaller cell —
//! luma is still untouched and chroma is at the down-sample's floor. That
//! is the second test, and it asserts both halves: luma sample for sample,
//! chroma to the even column the wire keeps.
//!
//! Where no wgpu adapter exists — CI's headless Linux runner — these skip
//! loudly rather than fail, as `compose_wall` does and for the same
//! reason: a skip that reads like a pass is how a GPU path rots unnoticed.

#![cfg(target_os = "macos")]

use lunalux_stream::{PlanarFrame, PlanarFramePool};
use lunalux_view::compose::{TileSource, WallCompositor};
use lunalux_view::gpu::{self, GpuContext, GpuError};
use lunalux_view::unpack::Unpacker;

use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};
use st2110_core::planar::{
    self, PlanarChroma, PlanarGeometry, PlanarPlane, PlanarPlaneMut, PLANAR_BYTES_PER_SAMPLE,
};

/// Small, even, and not a multiple of the 8x8 workgroup in either
/// dimension, so the shader's tail invocations are exercised rather than
/// assumed away.
const WIDTH: u32 = 66;
const HEIGHT: u32 = 20;

/// Legal-range black and neutral chroma — what an uncovered part of the
/// wall must decode to, rather than the zeros the kernel gave us.
const LUMA_BLACK: u16 = 64;
const CHROMA_ZERO: u16 = 512;

fn gpu(what: &str) -> Option<GpuContext> {
    match GpuContext::headless() {
        Ok(context) => {
            eprintln!("{what}: running on {}", context.describe());
            Some(context)
        }
        Err(GpuError::NoAdapter { backends }) => {
            eprintln!(
                "SKIPPING {what}: no wgpu adapter on this machine (enabled backends: \
                 {backends}). The -20 re-send's pixel path was NOT validated in this run."
            );
            None
        }
        Err(e) => panic!("the GPU refused to start up: {e}"),
    }
}

/// A deterministic 4:2:2 frame whose every component is distinct enough
/// that a plane swap, a half-width chroma write or an off-by-one row all
/// show up as a mismatch rather than as a picture that looks plausible.
fn source_pgroups(width: u32, height: u32) -> Vec<PixelGroup> {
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
    groups
}

fn pack(groups: &[PixelGroup]) -> Vec<u8> {
    let mut out = vec![0u8; groups.len() * PGROUP_BYTES];
    pgroup::pack(groups, &mut out).expect("in-range components");
    out
}

/// The wall, composed and then taken all the way to pgroups exactly as
/// `tools/lunalux-multiview`'s worker takes it.
///
/// Deliberately the same three calls in the same order — readback, then
/// `down_chroma_444_to_422` on the chroma planes, then `pack_from_planar`
/// — so that this test fails if any of them changes underneath the tool.
fn wall_as_pgroups(frame: &PlanarFrame, width: u32, height: u32) -> Vec<u8> {
    let wide = PlanarGeometry::new(width, height, PlanarChroma::Yuv444).expect("a valid raster");
    let narrow = PlanarGeometry::new(width, height, PlanarChroma::Yuv422).expect("a valid raster");
    let big = wide.plane_bytes();
    let small = narrow.plane_bytes();
    let mut y = vec![0u8; big[0]];
    let mut cb = vec![0u8; small[1]];
    let mut cr = vec![0u8; small[2]];

    let read = frame.read_planes(|planes, strides| {
        let row_bytes = wide.plane_samples()[0] * PLANAR_BYTES_PER_SAMPLE;
        let y_stride = wide.plane_strides()[0];
        for row in 0..height as usize {
            y[row * y_stride..][..row_bytes]
                .copy_from_slice(&planes[0][row * strides[0]..][..row_bytes]);
        }
        for (plane, out) in [(1usize, &mut cb), (2usize, &mut cr)] {
            planar::down_chroma_444_to_422(
                &PlanarPlane {
                    data: planes[plane],
                    stride: strides[plane],
                },
                &mut PlanarPlaneMut {
                    data: out,
                    stride: narrow.plane_strides()[plane],
                },
                width,
                height,
            )
            .expect("the geometries agree");
        }
    });
    assert!(read, "the composed planes would not map for reading");

    let mut packed = vec![0u8; narrow.packed_bytes()];
    planar::pack_from_planar(
        &[
            PlanarPlane {
                data: &y,
                stride: wide.plane_strides()[0],
            },
            PlanarPlane {
                data: &cb,
                stride: narrow.plane_strides()[1],
            },
            PlanarPlane {
                data: &cr,
                stride: narrow.plane_strides()[2],
            },
        ],
        width,
        height,
        &mut packed,
    )
    .expect("the geometries agree");
    packed
}

/// A pool, a compositor and a frame, wired together the way the tool wires
/// them.
fn wall(context: &GpuContext) -> (PlanarFramePool, WallCompositor) {
    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    assert!(
        pool.is_surface(),
        "the compositor composes into IOSurfaces or not at all — without them this test proves \
         nothing about the path the tool takes"
    );
    let compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1)
        .expect("the wall compositor builds");
    (pool, compositor)
}

fn bind(context: &GpuContext, compositor: &mut WallCompositor, frame: &PlanarFrame) {
    let geometry = frame.geometry();
    // SAFETY: the handles come from `frame`, which outlives `compositor`.
    unsafe {
        compositor
            .bind_slot(
                &context.device,
                0,
                frame.surface_handles().expect("a surface frame"),
                geometry.plane_samples(),
                geometry.plane_rows(),
            )
            .expect("the planes import");
    }
}

fn compose(context: &GpuContext, compositor: &mut WallCompositor, tiles: &[TileSource<'_>]) {
    let mut encoder = context
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wall_20_pgroups"),
        });
    compositor
        .record(
            &context.device,
            &context.queue,
            &mut encoder,
            0,
            tiles,
            false,
        )
        .expect("the wall composes");
    context.queue.submit([encoder.finish()]);
    gpu::wait_for_gpu(&context.device);
}

#[test]
fn a_tile_composed_one_to_one_leaves_as_the_pgroups_it_arrived_as() {
    let Some(context) = gpu("the -20 re-send, 1:1") else {
        return;
    };

    let (pool, mut compositor) = wall(&context);
    let frame = pool.acquire().expect("one frame");
    bind(&context, &mut compositor, &frame);

    let groups = source_pgroups(WIDTH, HEIGHT);
    let packed = pack(&groups);
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &packed)
        .expect("the frame matches the geometry");

    compose(
        &context,
        &mut compositor,
        &[TileSource {
            stream: 0,
            source: unpacker.source_buffer(),
            src_width: WIDTH,
            src_height: HEIGHT,
            dst: (0, 0, WIDTH, HEIGHT),
        }],
    );

    let sent = wall_as_pgroups(&frame, WIDTH, HEIGHT);

    // The whole claim in one comparison: what a -20 receiver gets is what
    // a -20 sender sent into the wall. Every conversion on the way — the
    // shader's replication, the down-sample's even columns, two pgroup
    // conversions — cancels exactly, or this fails.
    assert_eq!(
        sent.len(),
        packed.len(),
        "the packed wall is not even the right size for its raster"
    );
    if sent != packed {
        // Named at the first disagreeing pixel group rather than as "the
        // vectors differ", because 6 600 bytes of hex tells nobody which
        // conversion went wrong.
        let at = sent
            .iter()
            .zip(&packed)
            .position(|(a, b)| a != b)
            .expect("the vectors differ somewhere");
        let group = at / PGROUP_BYTES;
        let (row, column) = (group / (WIDTH as usize / 2), group % (WIDTH as usize / 2));
        let decoded = pgroup::unpack_one(
            sent[group * PGROUP_BYTES..][..PGROUP_BYTES]
                .try_into()
                .expect("a whole pixel group"),
        );
        panic!(
            "pixel group ({column}, {row}) came back as {decoded:?} and was sent as {:?}. A 1:1 \
             tile must survive compose → readback → 4:4:4→4:2:2 → pack exactly: the up-sample is \
             replication and the down-sample takes the even column back, so nothing here is \
             allowed to be lossy.",
            groups[group]
        );
    }
}

#[test]
fn a_resampled_tile_keeps_its_luma_exactly_and_its_chroma_to_the_floor() {
    // The honest other half: a tile scaled into a cell **is** resampled,
    // and then the 4:4:4 wall holds chroma the wire cannot carry. What
    // must still be true is that the down-sample is the only thing that
    // loses anything — luma passes through the -20 path untouched at any
    // scale, and chroma is exactly the even column of what was composed.
    let Some(context) = gpu("the -20 re-send, resampled") else {
        return;
    };

    let (pool, mut compositor) = wall(&context);
    let frame = pool.acquire().expect("one frame");
    bind(&context, &mut compositor, &frame);

    let groups = source_pgroups(WIDTH, HEIGHT);
    let packed = pack(&groups);
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &packed)
        .expect("the frame matches the geometry");

    // Half width, half height, in the corner: every destination sample is
    // a bilinear blend of four source samples, which is the case the 1:1
    // test cannot reach.
    let (dst_w, dst_h) = (WIDTH / 2, HEIGHT / 2);
    compose(
        &context,
        &mut compositor,
        &[TileSource {
            stream: 0,
            source: unpacker.source_buffer(),
            src_width: WIDTH,
            src_height: HEIGHT,
            dst: (0, 0, dst_w, dst_h),
        }],
    );

    // What the compositor actually wrote, read through the surface's own
    // mapping — the ground truth the packed frame is checked against, so
    // this test measures the *conversion* rather than the resample.
    let mut composed = [
        vec![0u16; (WIDTH * HEIGHT) as usize],
        vec![0u16; (WIDTH * HEIGHT) as usize],
        vec![0u16; (WIDTH * HEIGHT) as usize],
    ];
    assert!(
        frame.read_planes(|planes, strides| {
            for (plane, out) in composed.iter_mut().enumerate() {
                for row in 0..HEIGHT as usize {
                    for x in 0..WIDTH as usize {
                        let at = row * strides[plane] + x * PLANAR_BYTES_PER_SAMPLE;
                        out[row * WIDTH as usize + x] =
                            u16::from_ne_bytes([planes[plane][at], planes[plane][at + 1]]);
                    }
                }
            }
        }),
        "the composed planes would not map for reading"
    );

    let sent = wall_as_pgroups(&frame, WIDTH, HEIGHT);
    let per_row = (WIDTH / 2) as usize;
    let mut black_pixels = 0usize;
    for row in 0..HEIGHT as usize {
        for column in 0..per_row {
            let at = (row * per_row + column) * PGROUP_BYTES;
            let group = pgroup::unpack_one(
                sent[at..at + PGROUP_BYTES]
                    .try_into()
                    .expect("a whole pixel group"),
            );
            let (left, right) = (column * 2, column * 2 + 1);
            let sample = |plane: usize, x: usize| composed[plane][row * WIDTH as usize + x] >> 6;

            // **Luma: exact, both samples, everywhere.** 4:2:2 subsamples
            // chroma and nothing else, so a luma sample that changed on
            // this path is a bug in the readback or the packer, never the
            // format.
            assert_eq!(
                group.y0,
                sample(0, left),
                "luma at ({left}, {row}) changed on a path that does not touch luma"
            );
            assert_eq!(
                group.y1,
                sample(0, right),
                "luma at ({right}, {row}) changed on a path that does not touch luma"
            );

            // **Chroma: the even column, exactly — which is the floor.**
            // The odd column is gone, and asserting that the kept one is
            // the *left* sample is what makes this ST 2110-20's left-sited
            // 4:2:2 rather than an average of the pair.
            assert_eq!(
                group.cb,
                sample(1, left),
                "Cb at ({left}, {row}) is not the left-sited sample the wire keeps"
            );
            assert_eq!(
                group.cr,
                sample(2, left),
                "Cr at ({left}, {row}) is not the left-sited sample the wire keeps"
            );

            if group.y0 == LUMA_BLACK && group.cb == CHROMA_ZERO && group.cr == CHROMA_ZERO {
                black_pixels += 1;
            }
        }
    }

    // The three quarters of the wall no tile covers are legal black on the
    // wire, not the zeros the kernel gave us — a converter clips those and
    // a scope flags them.
    assert!(
        black_pixels > (per_row * HEIGHT as usize) / 2,
        "only {black_pixels} of {} pixel groups are legal black, and three quarters of this wall \
         has no tile in it",
        per_row * HEIGHT as usize
    );
}
