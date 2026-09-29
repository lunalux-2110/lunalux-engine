//! LX-11: the raw (-20) wall on Linux, packed on the GPU — **and still the
//! wall, bit for bit.**
//!
//! On a Mac the -20 re-send maps the composed `IOSurface`s and packs pixel
//! groups on a worker thread (`wall_20_pgroups`). A Linux plane is a
//! dma-buf the CPU cannot map, so there the render thread's `Resend` packs
//! the wall into 4:2:2 pgroups on the GPU, behind the compose, and hands a
//! sink that asked for them ([`WallSink::pgroups`]) only those bytes:
//!
//! ```text
//!   pgroups ─▶ compose (GPU, 4:4:4 into dma-bufs) ─▶ pack (GPU) ─▶ read back ─▶ PackedWall
//! ```
//!
//! Driven here through the real `Resend` — the in-flight queue, the map
//! and the hand-over — so a packed wall that arrives is one the tool's
//! worker would put on the wire. The claims are `wall_20_pgroups`'s, for
//! the same reasons:
//!
//! - a tile composed 1:1 leaves as **exactly** the pgroups it arrived as;
//! - a resampled tile's GPU pack is **exactly** the CPU's readback,
//!   down-sample and pack of the same planes — the two paths must not
//!   disagree about which chroma column the wire keeps.

#![cfg(target_os = "linux")]

use std::sync::mpsc;

use lunalux_stream::{PlanarFrame, PlanarFramePool};
use lunalux_view::compose::TileSource;
use lunalux_view::gpu::{self, GpuContext, GpuError};
use lunalux_view::resend::{PackedWall, Resend, WallSink};
use lunalux_view::unpack::Unpacker;

use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};
use st2110_core::planar::{self, PlanarChroma, PlanarGeometry, PlanarPlane, PlanarPlaneMut};

/// Small, even, and neither a multiple of the compose's 64-wide
/// workgroup nor of the pack's word — `wall_20_pgroups`' raster.
const WIDTH: u32 = 66;
const HEIGHT: u32 = 20;

fn gpu(what: &str) -> Option<GpuContext> {
    match GpuContext::headless() {
        Ok(context) => {
            eprintln!("{what}: running on {}", context.describe());
            Some(context)
        }
        Err(GpuError::NoAdapter { backends }) => {
            eprintln!(
                "SKIPPING {what}: no wgpu adapter on this machine (enabled backends: \
                 {backends}). The Linux -20 re-send's GPU pack was NOT validated in this run."
            );
            None
        }
        Err(e) => panic!("the GPU refused to start up: {e}"),
    }
}

/// `wall_20_pgroups`' deterministic frame: every component distinct enough
/// that a plane swap or an off-by-one shows.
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

/// What reached the sink: the packed bytes, and the planes they came from
/// packed the CPU's way.
struct Received {
    gpu: Vec<u8>,
    cpu: Vec<u8>,
}

/// A sink that asks for pgroups, as the tool's -20 sink does on Linux.
struct PackedSink {
    pool: PlanarFramePool,
    walls: mpsc::Sender<Received>,
}

impl WallSink for PackedSink {
    fn raster(&self) -> (u32, u32) {
        (WIDTH, HEIGHT)
    }
    fn slots(&self) -> usize {
        self.pool.frames()
    }
    fn labels(&self) -> bool {
        false
    }
    fn plane_geometry(&self) -> ([usize; 3], [u32; 3]) {
        let geometry = self.pool.geometry();
        (geometry.plane_samples(), geometry.plane_rows())
    }
    fn acquire(&self) -> Option<PlanarFrame> {
        self.pool.acquire()
    }
    fn submit(&self, _frame: PlanarFrame) {
        panic!("a sink that asked for pgroups was handed planes");
    }
    fn pgroups(&self) -> bool {
        true
    }
    fn submit_pgroups(&self, wall: PackedWall) {
        let gpu = wall.with_pgroups(<[u8]>::to_vec);
        let frame = wall.into_frame();
        let cpu = cpu_pgroups(&frame);
        let _ = self.walls.send(Received { gpu, cpu });
    }
    fn wants_frames(&self) -> bool {
        true
    }
}

/// The Mac worker's three steps — readback, `down_chroma_444_to_422`,
/// `pack_from_planar` — over the same planes, through the dma-buf's
/// diagnostic readback.
fn cpu_pgroups(frame: &PlanarFrame) -> Vec<u8> {
    let narrow = PlanarGeometry::new(WIDTH, HEIGHT, PlanarChroma::Yuv422).expect("a raster");
    let small = narrow.plane_bytes();
    let (mut y, mut cb, mut cr) = (Vec::new(), vec![0u8; small[1]], vec![0u8; small[2]]);
    let mut y_stride = 0;
    assert!(frame.read_planes(|planes, strides| {
        y = planes[0].to_vec();
        y_stride = strides[0];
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
                WIDTH,
                HEIGHT,
            )
            .expect("the geometries agree");
        }
    }));
    let mut packed = vec![0u8; narrow.packed_bytes()];
    planar::pack_from_planar(
        &[
            PlanarPlane {
                data: &y,
                stride: y_stride,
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
        WIDTH,
        HEIGHT,
        &mut packed,
    )
    .expect("the geometries agree");
    packed
}

/// Compose `dst` of one tile through a real `Resend` until a packed wall
/// comes out the other side.
fn packed_wall(context: &GpuContext, dst: (u32, u32, u32, u32)) -> (Vec<PixelGroup>, Received) {
    let pool = PlanarFramePool::gpu_resident(WIDTH, HEIGHT, PlanarChroma::Yuv444, 2)
        .expect("dma-buf planes for the wall");
    let (walls, received) = mpsc::channel();
    let sink = PackedSink { pool, walls };
    let mut resend = Resend::new(&context.device, Box::new(sink), 1).expect("a resend");

    let groups = source_pgroups(WIDTH, HEIGHT);
    let mut unpacker = Unpacker::new(&context.device, WIDTH, HEIGHT).expect("valid geometry");
    unpacker
        .upload(&context.queue, &pack(&groups))
        .expect("the frame matches the geometry");
    let tiles = [TileSource {
        stream: 0,
        source: unpacker.source_buffer(),
        src_width: WIDTH,
        src_height: HEIGHT,
        dst,
    }];

    // A pass records and submits; the next delivers what the GPU finished,
    // mapping it first. A few passes is plenty; a hundred is a hang.
    for _ in 0..100 {
        resend.pass(&context.device, &context.queue, &tiles, false);
        gpu::wait_for_gpu(&context.device);
        if let Ok(wall) = received.try_recv() {
            let stats = resend.stats();
            assert_eq!(stats.failed, 0, "{}", stats.line());
            return (groups, wall);
        }
    }
    panic!("no packed wall reached the sink: {}", resend.stats().line());
}

#[test]
fn a_tile_composed_one_to_one_leaves_packed_on_the_gpu_as_it_arrived() {
    let Some(context) = gpu("the Linux -20 re-send, 1:1") else {
        return;
    };
    let (groups, wall) = packed_wall(&context, (0, 0, WIDTH, HEIGHT));
    let sent = pack(&groups);
    assert_eq!(wall.gpu.len(), sent.len(), "the packed wall's size");
    if wall.gpu != sent {
        let at = wall
            .gpu
            .iter()
            .zip(&sent)
            .position(|(a, b)| a != b)
            .expect("they differ somewhere");
        let group = at / PGROUP_BYTES;
        let decoded = pgroup::unpack_one(
            wall.gpu[group * PGROUP_BYTES..][..PGROUP_BYTES]
                .try_into()
                .expect("a whole group"),
        );
        panic!(
            "pixel group {group} came back as {decoded:?} and was sent as {:?}: compose → GPU \
             pack must be exact for a 1:1 tile",
            groups[group]
        );
    }
}

#[test]
fn a_resampled_wall_packs_on_the_gpu_exactly_as_the_cpu_would() {
    let Some(context) = gpu("the Linux -20 re-send, resampled") else {
        return;
    };
    // A tile scaled into a smaller, offset cell: resampled chroma, gaps
    // the clear owns, and a right edge that is not a whole group.
    let (_, wall) = packed_wall(&context, (6, 3, 40, 13));
    assert_eq!(wall.gpu.len(), wall.cpu.len(), "the packed wall's size");
    assert!(
        wall.gpu == wall.cpu,
        "the GPU pack and the CPU's readback → down-sample → pack disagree at byte {:?}",
        wall.gpu.iter().zip(&wall.cpu).position(|(a, b)| a != b)
    );
}
