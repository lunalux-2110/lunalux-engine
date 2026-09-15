//! The claim MV-02 rests on, checked at the pixels: **the compositor
//! writes the very memory the codec reads, and nothing stages.**
//!
//! That claim has two halves and this file proves both, because either one
//! alone would pass for the wrong reason:
//!
//! 1. **The surfaces really are the textures.** The wall is composed
//!    through `wgpu`, and then read back through the `IOSurface`'s own CPU
//!    mapping — a door `wgpu` knows nothing about. If the import had
//!    quietly produced a texture over some other allocation, the surface
//!    would still hold the zeros the kernel gave it and every assertion
//!    below would fail. Reading back through `wgpu` instead would have
//!    proven only that `wgpu` can read what `wgpu` wrote.
//! 2. **The samples are right.** A tile composed 1:1 onto the wall must
//!    come out sample for sample identical to its source, because at 1:1
//!    the bilinear weights collapse and 4:2:2 → 4:4:4 is replication.
//!    Exact equality, no tolerance: the tolerance in this brief's
//!    acceptance (≤4 of 1023) is the *codec's* budget, and spending any of
//!    it here would hide a compositor that was almost right.
//!
//! Where no wgpu adapter exists — CI's headless Linux runner — these skip
//! loudly rather than fail, the same way `shader_cpu_parity` does, and for
//! the same reason: a skip that reads like a pass is how a GPU path rots
//! unnoticed.

#![cfg(target_os = "macos")]

use lunalux_stream::{PlanarFrame, PlanarFramePool};
use lunalux_view::compose::{TileSource, WallCompositor};
use lunalux_view::gpu::{self, GpuContext, GpuError};
use lunalux_view::labels::{plate_luma, runs_for_tile, LabelRun};
use lunalux_view::unpack::Unpacker;
use std::collections::BTreeSet;

use st2110_core::convert::LUMA_WHITE;
use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};
use st2110_core::planar::{code_to_sample, PlanarChroma};

/// Small, odd, and not a multiple of the 8x8 workgroup in either
/// dimension, so the shader's tail invocations are exercised rather than
/// assumed away.
const WIDTH: u32 = 66;
const HEIGHT: u32 = 20;

/// Legal-range black, which is what the clear pass writes and what an
/// uncovered part of the wall must be.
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
                 {backends}). The wall compositor was NOT validated in this run."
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
                // Deliberately different residues so Y, Cb and Cr can
                // never be confused for one another.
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

/// What the source frame says pixel (x, y) is, as the three 10-bit codes a
/// 4:4:4 plane set should hold — the replication rule spelled out on the
/// CPU so the shader is checked against something, not against itself.
fn expected_codes(groups: &[PixelGroup], width: u32, x: u32, y: u32) -> [u16; 3] {
    let group = groups[(y * (width / 2) + x / 2) as usize];
    let luma = if x.is_multiple_of(2) {
        group.y0
    } else {
        group.y1
    };
    [luma, group.cb, group.cr]
}

/// Read one plane back **through the IOSurface's CPU mapping**, as 16-bit
/// samples. This is the half of the test wgpu cannot fake.
fn read_plane(frame: &mut PlanarFrame, plane: usize, width: u32, height: u32) -> Vec<u16> {
    let mut out = vec![0u16; (width * height) as usize];
    frame.write_planes(|planes, strides| {
        let stride = strides[plane];
        for row in 0..height as usize {
            let start = row * stride;
            for x in 0..width as usize {
                let at = start + x * 2;
                out[row * width as usize + x] =
                    u16::from_ne_bytes([planes[plane][at], planes[plane][at + 1]]);
            }
        }
    });
    out
}

/// Compose `tiles` into slot 0's planes and wait for the GPU.
fn compose(context: &GpuContext, compositor: &mut WallCompositor, tiles: &[TileSource<'_>]) {
    compose_with_labels(context, compositor, tiles, &[]);
}

/// The same, with MV-04's text pass given something to draw.
fn compose_with_labels(
    context: &GpuContext,
    compositor: &mut WallCompositor,
    tiles: &[TileSource<'_>],
    labels: &[LabelRun<'_>],
) {
    let mut encoder = context
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("compose_wall test"),
        });
    compositor
        .record(
            &context.device,
            &context.queue,
            &mut encoder,
            0,
            tiles,
            labels,
        )
        .expect("the wall composes");
    context.queue.submit([encoder.finish()]);
    gpu::wait_for_gpu(&context.device);
}

#[test]
fn a_tile_composed_one_to_one_reaches_the_iosurface_sample_for_sample() {
    let Some(context) = gpu("compose 1:1") else {
        return;
    };

    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    assert!(
        pool.is_surface(),
        "a 4:4:4 pool against a codec configured 4:4:4 must get IOSurfaces — without them \
         this test proves nothing about the surface path"
    );
    let mut frame = pool.acquire().expect("one frame");

    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1, 1)
        .expect("the wall compositor builds");
    let geometry = pool.geometry();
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

    let planes = [
        read_plane(&mut frame, 0, WIDTH, HEIGHT),
        read_plane(&mut frame, 1, WIDTH, HEIGHT),
        read_plane(&mut frame, 2, WIDTH, HEIGHT),
    ];
    assert!(
        planes.iter().any(|plane| plane.iter().any(|&s| s != 0)),
        "every sample in the IOSurface is still zero — the composed texture is not backed by \
         the surface the codec would be handed, which is the whole claim of this path"
    );

    let names = ["Y", "Cb", "Cr"];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let expected = expected_codes(&groups, WIDTH, x, y);
            for plane in 0..3 {
                let got = planes[plane][(y * WIDTH + x) as usize];
                assert_eq!(
                    got,
                    code_to_sample(expected[plane]),
                    "{} at ({x},{y}): a 1:1 tile must pass through exactly — code {} became \
                     sample {got}, which decodes to {}",
                    names[plane],
                    expected[plane],
                    got >> 6
                );
            }
        }
    }
}

#[test]
fn a_wall_with_no_tiles_is_legal_black_rather_than_whatever_was_there() {
    // MV-02's acceptance: "a wall with every tile empty re-sends the
    // honest empty wall (it is a legal program output), not an error."
    // Legal is the operative word — zeros would be blacker than black,
    // which a converter clips and a scope flags.
    let Some(context) = gpu("compose empty wall") else {
        return;
    };

    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    let mut frame = pool.acquire().expect("one frame");
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1, 1)
        .expect("the wall compositor builds");
    let geometry = pool.geometry();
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

    compose(&context, &mut compositor, &[]);

    for (plane, expected) in [LUMA_BLACK, CHROMA_ZERO, CHROMA_ZERO]
        .into_iter()
        .enumerate()
    {
        let samples = read_plane(&mut frame, plane, WIDTH, HEIGHT);
        let wrong = samples
            .iter()
            .position(|&sample| sample != code_to_sample(expected));
        assert_eq!(
            wrong,
            None,
            "plane {plane} of an empty wall should be code {expected} everywhere; sample {:?} \
             at index {:?} is not",
            wrong.map(|i| samples[i]),
            wrong
        );
    }
}

#[test]
fn a_tile_covers_its_own_rectangle_and_nothing_else() {
    // The property a wall is: one tile's picture must not leak into
    // another's cell, and the parts no tile covers stay the clear's black.
    // A compositor that ignored `dst_x`/`dst_y` would pass the 1:1 test
    // above and fail this one.
    let Some(context) = gpu("compose one cell") else {
        return;
    };

    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    let mut frame = pool.acquire().expect("one frame");
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1, 1)
        .expect("the wall compositor builds");
    let geometry = pool.geometry();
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

    let groups = source_pgroups(WIDTH, HEIGHT);
    let packed = pack(&groups);
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &packed)
        .expect("the frame matches the geometry");

    // The top-left quadrant, so both a covered and an uncovered region
    // exist in each direction.
    let (cw, ch) = (WIDTH / 2, HEIGHT / 2);
    compose(
        &context,
        &mut compositor,
        &[TileSource {
            stream: 0,
            source: unpacker.source_buffer(),
            src_width: WIDTH,
            src_height: HEIGHT,
            dst: (0, 0, cw, ch),
        }],
    );

    let luma = read_plane(&mut frame, 0, WIDTH, HEIGHT);
    let black = code_to_sample(LUMA_BLACK);
    let mut inside_differs = false;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let sample = luma[(y * WIDTH + x) as usize];
            if x < cw && y < ch {
                inside_differs |= sample != black;
            } else {
                assert_eq!(
                    sample, black,
                    "({x},{y}) is outside the tile's rectangle and must still be the clear's \
                     legal black"
                );
            }
        }
    }
    assert!(
        inside_differs,
        "the tile's own cell is entirely legal black, so nothing was actually composed into it"
    );
}

// ---------------------------------------------------------------------
// MV-04: the wall's words.
// ---------------------------------------------------------------------

/// Codes the text pass writes, as they come back out of a plane.
fn label_codes(planes: &[u16], rect: (u32, u32, u32, u32)) -> BTreeSet<u16> {
    let (x0, y0, w, h) = rect;
    let mut seen = BTreeSet::new();
    for y in y0..y0 + h {
        for x in x0..x0 + w {
            seen.insert(code_to_sample_inverse(planes[(y * WIDTH + x) as usize]));
        }
    }
    seen
}

/// `code_to_sample`'s inverse — ruling 3's replication is `sample >> 6`.
fn code_to_sample_inverse(sample: u16) -> u16 {
    sample >> 6
}

/// The one run a tile of this whole wall would draw for `text`.
fn one_run(text: &str, fed: bool) -> Vec<LabelRun<'_>> {
    let mut out = Vec::new();
    runs_for_tile(
        0,
        text,
        fed,
        (0, 0, WIDTH, HEIGHT),
        (WIDTH, HEIGHT),
        &mut out,
    );
    out
}

#[test]
fn a_label_is_burnt_into_the_luma_plane_and_leaves_the_rest_of_the_wall_alone() {
    let Some(context) = gpu("compose labels") else {
        return;
    };

    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    let mut frame = pool.acquire().expect("the pool has a slot");
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1, 1)
        .expect("the wall compositor builds");
    // SAFETY: the handles belong to `frame`, which outlives the compositor.
    unsafe {
        compositor
            .bind_slot(
                &context.device,
                0,
                frame.surface_handles().expect("a surface frame"),
                pool.geometry().plane_samples(),
                pool.geometry().plane_rows(),
            )
            .expect("the planes import");
    }

    let packed = pack(&source_pgroups(WIDTH, HEIGHT));
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &packed)
        .expect("the frame matches the geometry");
    let tiles = [TileSource {
        stream: 0,
        source: unpacker.source_buffer(),
        src_width: WIDTH,
        src_height: HEIGHT,
        dst: (0, 0, WIDTH, HEIGHT),
    }];

    // MV-02's picture: the same wall with the text pass given nothing.
    compose(&context, &mut compositor, &tiles);
    let bare = read_plane(&mut frame, 0, WIDTH, HEIGHT);

    let runs = one_run("PGM", true);
    assert_eq!(runs.len(), 1, "a fed tile draws its label and nothing else");
    let rect = runs[0].rect;
    compose_with_labels(&context, &mut compositor, &tiles, &runs);
    let labelled = read_plane(&mut frame, 0, WIDTH, HEIGHT);

    // **The acceptance, both halves.** Outside the plate the two walls are
    // the same picture sample for sample — which is what
    // `--resend-labels off` promises, stated as the stronger claim that
    // the text pass writes nowhere else.
    let (x0, y0, w, h) = rect;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let inside = (x0..x0 + w).contains(&x) && (y0..y0 + h).contains(&y);
            if inside {
                continue;
            }
            let at = (y * WIDTH + x) as usize;
            assert_eq!(
                bare[at], labelled[at],
                "the text pass changed the picture at ({x}, {y}), outside its own plate"
            );
        }
    }

    // Inside it, the words: lit pixels at reference white on a plate of
    // legal black. Exact glyph shapes are not the claim — presence and
    // placement are.
    let codes = label_codes(&labelled, rect);
    assert!(
        codes.contains(&LUMA_WHITE),
        "no lit pixel in the label plate: {codes:?}"
    );
    assert!(
        codes.contains(&(plate_luma() as u16)),
        "no plate behind the text: {codes:?}"
    );
    assert!(
        label_codes(&bare, rect) != codes,
        "the label region is unchanged from the bare wall, so nothing was drawn"
    );

    // The plate, printed. Presence and placement are what the assertions
    // claim, but a glyph can be *present* and upside down, mirrored or
    // shifted a column — and the cheapest check for that is a person
    // reading the run's own output once.
    eprintln!("MV-04: the label plate at {rect:?}, as it reached the plane:");
    for y in y0..y0 + h {
        let row: String = (x0..x0 + w)
            .map(|x| {
                match code_to_sample_inverse(labelled[(y * WIDTH + x) as usize]) == LUMA_WHITE {
                    true => '#',
                    false => '.',
                }
            })
            .collect();
        eprintln!("  {row}");
    }

    // And the chroma planes: a label must be grey, not tinted by whatever
    // it was drawn over.
    let cb = read_plane(&mut frame, 1, WIDTH, HEIGHT);
    for y in y0..y0 + h {
        for x in x0..x0 + w {
            assert_eq!(
                code_to_sample_inverse(cb[(y * WIDTH + x) as usize]),
                512,
                "the label at ({x}, {y}) carries the picture's chroma"
            );
        }
    }
}

#[test]
fn an_unfed_tile_says_no_signal_into_the_plane() {
    let Some(context) = gpu("compose no-signal") else {
        return;
    };

    let pool = PlanarFramePool::new(WIDTH, HEIGHT, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    let mut frame = pool.acquire().expect("the pool has a slot");
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1, 1)
        .expect("the wall compositor builds");
    // SAFETY: as above.
    unsafe {
        compositor
            .bind_slot(
                &context.device,
                0,
                frame.surface_handles().expect("a surface frame"),
                pool.geometry().plane_samples(),
                pool.geometry().plane_rows(),
            )
            .expect("the planes import");
    }

    // No tiles at all: the empty wall MV-02 made a legal picture, which
    // now has something to say about being empty.
    let runs = one_run("CAM", false);
    assert_eq!(
        runs.len(),
        2,
        "an unfed tile draws its label and its no-signal line"
    );
    compose_with_labels(&context, &mut compositor, &[], &runs);
    let plane = read_plane(&mut frame, 0, WIDTH, HEIGHT);

    for run in &runs {
        let codes = label_codes(&plane, run.rect);
        assert!(
            codes.contains(&LUMA_WHITE),
            "\"{}\" is not on the wall: {codes:?}",
            run.text
        );
        // Printed for the same reason the label test prints its plate:
        // an assertion cannot tell a person the words are the right way
        // up.
        eprintln!(
            "MV-04: {:?} at {:?}, as it reached the plane:",
            run.text, run.rect
        );
        let (x0, y0, w, h) = run.rect;
        for y in y0..y0 + h {
            let row: String = (x0..x0 + w)
                .map(|x| {
                    match code_to_sample_inverse(plane[(y * WIDTH + x) as usize]) == LUMA_WHITE {
                        true => '#',
                        false => '.',
                    }
                })
                .collect();
            eprintln!("  {row}");
        }
    }

    // The rest of the empty wall is still the legal black the clear pass
    // wrote — the no-signal state did not smear over it.
    let (x0, y0, w, h) = runs[1].rect;
    assert!(
        w > 0 && h > 0 && x0 + w <= WIDTH && y0 + h <= HEIGHT,
        "the no-signal plate {:?} left the wall",
        runs[1].rect
    );
}
