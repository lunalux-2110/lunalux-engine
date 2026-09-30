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
use lunalux_view::labels::{paint_umd, Umd, UmdLines, UmdStyle};
use lunalux_view::unpack::Unpacker;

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
    compose_with_words(context, compositor, tiles, false);
}

/// The same, burning in whatever is painted in the words texture (MV-09).
fn compose_with_words(
    context: &GpuContext,
    compositor: &mut WallCompositor,
    tiles: &[TileSource<'_>],
    words: bool,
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
            words,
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

    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1)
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
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1)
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
    let mut compositor = WallCompositor::new(&context.device, WIDTH, HEIGHT, 1, 1)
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
// MV-09: the wall's words — painted by the window's painter, burnt in.
// ---------------------------------------------------------------------

/// `code_to_sample`'s inverse — ruling 3's replication is `sample >> 6`.
fn code_to_sample_inverse(sample: u16) -> u16 {
    sample >> 6
}

/// A compositor over one pool slot of `width` x `height`, and the frame
/// whose planes it writes.
fn one_slot_wall(
    context: &GpuContext,
    width: u32,
    height: u32,
) -> (PlanarFramePool, PlanarFrame, WallCompositor) {
    let pool = PlanarFramePool::new(width, height, PlanarChroma::Yuv444, true, 1)
        .expect("a planar pool allocates");
    let frame = pool.acquire().expect("the pool has a slot");
    let mut compositor = WallCompositor::new(&context.device, width, height, 1, 1)
        .expect("the wall compositor builds");
    // SAFETY: the handles belong to `frame`, which the caller keeps alive
    // alongside the compositor.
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
    (pool, frame, compositor)
}

/// Write RGBA8 pixels straight into the words texture.
fn write_words(
    context: &GpuContext,
    compositor: &WallCompositor,
    rgba: &[u8],
    width: u32,
    height: u32,
) {
    context.queue.write_texture(
        compositor.overlay_texture().as_image_copy(),
        rgba,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// **The rule, at the pixels**: an opaque painted pixel becomes its colour
/// as legal Y′CbCr; anything under half opaque leaves the picture as it
/// was, sample for sample.
#[test]
fn painted_words_are_burnt_in_where_they_are_opaque_and_nowhere_else() {
    let Some(context) = gpu("compose words") else {
        return;
    };
    let (_pool, mut frame, mut compositor) = one_slot_wall(&context, WIDTH, HEIGHT);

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

    compose(&context, &mut compositor, &tiles);
    let bare: Vec<Vec<u16>> = (0..3)
        .map(|plane| read_plane(&mut frame, plane, WIDTH, HEIGHT))
        .collect();

    // A white block, a black block beside it, and a faint pixel: the
    // plate, the text on it, and an anti-aliased edge outside it.
    let white = (4..12, 4..10);
    let black = (12..20, 4..10);
    let faint = (30u32, 12u32);
    let mut rgba = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let at = ((y * WIDTH + x) * 4) as usize;
            if white.0.contains(&x) && white.1.contains(&y) {
                rgba[at..at + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else if black.0.contains(&x) && black.1.contains(&y) {
                rgba[at..at + 4].copy_from_slice(&[0, 0, 0, 255]);
            } else if (x, y) == faint {
                rgba[at..at + 4].copy_from_slice(&[40, 40, 40, 40]);
            }
        }
    }
    write_words(&context, &compositor, &rgba, WIDTH, HEIGHT);
    compose_with_words(&context, &mut compositor, &tiles, true);
    let worded: Vec<Vec<u16>> = (0..3)
        .map(|plane| read_plane(&mut frame, plane, WIDTH, HEIGHT))
        .collect();

    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let at = (y * WIDTH + x) as usize;
            let codes: Vec<u16> = worded
                .iter()
                .map(|p| code_to_sample_inverse(p[at]))
                .collect();
            if white.0.contains(&x) && white.1.contains(&y) {
                assert_eq!(
                    codes,
                    [940, 512, 512],
                    "white at ({x}, {y}) is legal white, grey"
                );
            } else if black.0.contains(&x) && black.1.contains(&y) {
                assert_eq!(
                    codes,
                    [64, 512, 512],
                    "the plate at ({x}, {y}) is legal black"
                );
            } else {
                for plane in 0..3 {
                    assert_eq!(
                        bare[plane][at], worded[plane][at],
                        "plane {plane} changed at ({x}, {y}), where nothing opaque was painted"
                    );
                }
            }
        }
    }
}

/// **The painter the window uses, on the wire.** A routed tile's UMD, laid
/// out by `labels::paint_umd` exactly as the window lays its own out,
/// painted by egui into the words texture and composed: its plate lands
/// in the tile's bottom-left as legal black with near-white text on it.
#[test]
fn the_windows_umd_reaches_the_planes() {
    const W: u32 = 480;
    const H: u32 = 270;
    let Some(context) = gpu("compose a umd") else {
        return;
    };
    let (_pool, mut frame, mut compositor) = one_slot_wall(&context, W, H);

    // The window thread's half: lay the UMD out at the wall's raster.
    let ctx = egui::Context::default();
    ctx.begin_pass(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(W as f32, H as f32),
        )),
        ..Default::default()
    });
    let cell = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(W as f32, H as f32));
    paint_umd(
        &ctx.layer_painter(egui::LayerId::background()),
        cell,
        &Umd {
            slot: "Tile 1".into(),
            source: Some("the-brain · Pattern 1".into()),
            address: Some("239.21.10.1:5004 · 10.0.0.155".into()),
            heard: false,
        },
        UmdStyle::for_cell(H as f32, 0.0),
        UmdLines::ALL,
    );
    let egui::FullOutput {
        shapes,
        pixels_per_point,
        mut textures_delta,
        ..
    } = ctx.end_pass();
    let primitives = ctx.tessellate(shapes, pixels_per_point);

    // The render thread's half: paint it into the compositor's texture.
    let mut renderer = egui_wgpu::Renderer::new(
        &context.device,
        lunalux_view::compose::OVERLAY_FORMAT,
        egui_wgpu::RendererOptions::default(),
    );
    #[allow(clippy::iter_over_hash_type)]
    for (id, delta) in &textures_delta.set {
        for delta in delta {
            renderer.update_texture(&context.device, &context.queue, *id, delta);
        }
    }
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [W, H],
        pixels_per_point: 1.0,
    };
    let mut encoder = context
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("words"),
        });
    let jobs = renderer.update_buffers(
        &context.device,
        &context.queue,
        &mut encoder,
        &primitives,
        &screen,
    );
    {
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("words"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: compositor.overlay_view(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();
        renderer.render(&mut pass, &primitives, &screen);
    }
    context
        .queue
        .submit(jobs.into_iter().chain([encoder.finish()]));
    // epaint panics on a texture delta dropped unapplied (M3-05).
    textures_delta.clear();

    // No tiles: the empty wall, with the words over it.
    compose_with_words(&context, &mut compositor, &[], true);
    let luma: Vec<u16> = read_plane(&mut frame, 0, W, H)
        .iter()
        .map(|&s| code_to_sample_inverse(s))
        .collect();

    // Bright text exists, and only in the bottom-left quarter where the
    // UMD's plate is.
    let bright: Vec<(u32, u32)> = (0..H)
        .flat_map(|y| (0..W).map(move |x| (x, y)))
        .filter(|&(x, y)| luma[(y * W + x) as usize] > 600)
        .collect();
    assert!(
        bright.len() > 50,
        "the UMD's text is on the wall: {} bright pixels",
        bright.len()
    );
    assert!(
        bright.iter().all(|&(x, y)| x < W * 3 / 4 && y > H / 2),
        "the UMD sits bottom-left: {:?}",
        bright.iter().find(|&&(x, y)| !(x < W * 3 / 4 && y > H / 2))
    );
    assert!(
        luma.iter().all(|&code| (64..=940).contains(&code)),
        "every luma code is legal"
    );

    // The plate, printed — an assertion cannot say the words are the
    // right way up, and a person reading one run's output can.
    let (x0, x1) = (0, W.min(360));
    let rows: Vec<u32> = (0..H)
        .filter(|&y| (x0..x1).any(|x| luma[(y * W + x) as usize] > 600))
        .collect();
    if let (Some(&top), Some(&bottom)) = (rows.first(), rows.last()) {
        eprintln!("MV-09: the UMD as it reached the plane (rows {top}..={bottom}):");
        for y in top..=bottom {
            let line: String = (x0..x1)
                .step_by(2)
                .map(|x| {
                    if luma[(y * W + x) as usize] > 600 {
                        '#'
                    } else {
                        '.'
                    }
                })
                .collect();
            eprintln!("  {line}");
        }
    }
}
