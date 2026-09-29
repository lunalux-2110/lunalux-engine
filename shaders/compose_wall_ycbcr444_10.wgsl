// The multiviewer's wall, composed straight into three 10-bit planes
// (MV-02).
//
// In: one tile's wire-native 4:2:2 10-bit pgroups, the same storage buffer
// `unpack_ycbcr422_10.wgsl` reads for the window.
// Out: three R16Unorm storage textures — Y, Cb, Cr at full raster, 4:4:4,
// full-range 16 bits per `codec-plugin.md` ruling 3.
//
// # Why this shader exists rather than a converter after one
//
// `codec-plugin.md`'s surface rule (C-05's review) is that platform
// surfaces engage exactly when the frame's chroma equals the codec's, and
// ADR 0026 decision 4 configures the codec 4:4:4. So the compositor is
// asked for 4:4:4 and emits it — a GPU compositor emits whatever format it
// is asked for — and the whole path from received pgroups to encoded
// packets has **no conversion stage and no staging copy anywhere in it**.
// The architect's ruling on C-05's interpretation 2 says this in as many
// words: "MV-02's compositor renders its output in 4:4:4 planar directly,
// so codec chroma == frame chroma, surfaces engage, and no conversion
// happens anywhere."
//
// # Why not compose from the RGBA8 textures the window already has
//
// Because that is two colour conversions and an 8-bit bottleneck in a path
// whose whole claim is that it has neither. The window's tiles are
// YCbCr -> RGBA8 for display (`unpack_ycbcr422_10.wgsl`); composing from
// them would mean RGBA8 -> YCbCr on the way out, so a 10-bit stream in
// would leave as 10-bit samples carrying 8 bits of information, having
// been through the BT.709 matrix and its inverse. Reading the same source
// buffer this shader does costs more arithmetic and keeps every bit: ADR
// 0026 decision 4's "10-bit is carried end to end" is only true if nothing
// in the middle rounds it away.
//
// # Chroma, and where the exactness claim applies
//
// 4:2:2 -> 4:4:4 is by **replication**, not interpolation: both pixels of
// a pixel group take the group's own (cb, cr). That is what makes the
// conversion exactly invertible (ADR 0026 decision 4, measured at infinite
// PSNR by C-01) — a 4:4:4 -> 4:2:2 downconvert takes the left sample back
// and gets the original. It is also what `convert.rs` and the display
// shader already do, so a tile shown at 1:1 and the same tile re-sent
// carry the same chroma.
//
// The exactness is a property of the *format* conversion. Scaling a tile
// into a smaller cell is a resample and is bilinear, as MV-01's window is;
// at 1:1 with integer alignment the bilinear weights collapse to 1 and 0
// and the picture passes through untouched, which is the case a
// one-tile wall and this shader's own test exercise.

struct Tile {
    // Destination rectangle in the wall raster, in pixels. Already
    // letterboxed by the host, so the aspect ratio is the source's and
    // anything outside is somebody else's business (the clear pass wrote
    // black there).
    dst_x: u32,
    dst_y: u32,
    dst_w: u32,
    dst_h: u32,
    // The source stream's raster.
    src_w: u32,
    src_h: u32,
    // Pixel groups per source row, i.e. `src_w / 2`. Row stride in bytes
    // is `src_pgroups * 5`.
    src_pgroups: u32,
    // Explicit tail padding to a 32-byte uniform block; unused.
    _pad: u32,
}

@group(0) @binding(0) var<uniform> tile: Tile;

// The tile's wire bytes, packed four to a `u32` — the same buffer and the
// same little-endian packing `unpack_ycbcr422_10.wgsl` reads, for the same
// reason (WGSL has no byte-addressable storage buffer).
@group(0) @binding(1) var<storage, read> src: array<u32>;

// The wall's three planes. 4:4:4, so all three are the full raster.
@group(0) @binding(2) var plane_y: texture_storage_2d<r16unorm, write>;
@group(0) @binding(3) var plane_cb: texture_storage_2d<r16unorm, write>;
@group(0) @binding(4) var plane_cr: texture_storage_2d<r16unorm, write>;

// ---- Legal-range black, for the parts of the wall no tile covers ----
//
// Not zero. A 10-bit ST 2110-20 picture is narrow range, where black is
// code 64 and zero chroma is code 512; writing zeros would send a wall
// whose empty tiles are blacker than black — illegal levels that a
// downstream converter clips and a scope flags. An empty wall is a legal
// program output (MV-02's acceptance says so), and this is what makes it
// legal rather than merely dark.
const LUMA_BLACK: u32 = 64u;
const CHROMA_ZERO: u32 = 512u;

// The five bytes of the pixel group at byte `offset`, from the two words
// they span — two loads where reading them a byte at a time was five
// (MV-19). `lo` holds bytes 0..3, `hi` byte 4.
fn load_pgroup(offset: u32) -> vec2<u32> {
    let word = offset >> 2u;
    let w0 = src[word];
    let w1 = src[word + 1u];
    let shift = (offset & 3u) * 8u;
    // A shift by 32 is not a shift in WGSL, so the aligned case is its own.
    let lo = select((w0 >> shift) | (w1 << (32u - shift)), w0, shift == 0u);
    return vec2<u32>(lo, (w1 >> shift) & 0xFFu);
}

// `st2110_core::planar::code_to_sample` — ruling 3's bit replication, as
// the [0,1] value an `r16unorm` store writes back as exactly that 16-bit
// sample.
//
// Divided by 65535 rather than handed a raw normalized value for the
// reason `unpack_ycbcr422_10.wgsl`'s `to_unorm` gives: n/65535.0 sits far
// from any unorm16 rounding tie, so this shader decides the encoding and
// the hardware cannot round it somewhere else. The mapping is exact for
// every one of the 1024 codes — 1023 -> 65535, not 65472 — which is what
// makes `sample >> 6` on the far side give the code back.
fn code_to_unorm(code: u32) -> f32 {
    let sample = (code << 6u) | (code >> 4u);
    return f32(sample) / 65535.0;
}

// The source's (y, cb, cr) codes at integer pixel (x, y), clamped to the
// raster.
//
// This is the 4:2:2 -> 4:4:4 replication: `x >> 1` picks the pixel group,
// `x & 1` picks which luma sample within it, and both pixels of the group
// get the group's own chroma.
fn sample_444(px: i32, py: i32) -> vec3<f32> {
    let x = u32(clamp(px, 0, i32(tile.src_w) - 1));
    let y = u32(clamp(py, 0, i32(tile.src_h) - 1));

    let base = y * tile.src_pgroups * 5u + (x >> 1u) * 5u;
    let bytes = load_pgroup(base);
    let b0 = bytes.x & 0xFFu;
    let b1 = (bytes.x >> 8u) & 0xFFu;
    let b2 = (bytes.x >> 16u) & 0xFFu;
    let b3 = bytes.x >> 24u;
    let b4 = bytes.y;

    // st2110-core::pgroup::unpack_one: 40 bits of cb(10) y0(10) cr(10)
    // y1(10), MSB-first across five octets.
    let cb = (b0 << 2u) | (b1 >> 6u);
    let y0 = ((b1 & 0x3Fu) << 4u) | (b2 >> 4u);
    let cr = ((b2 & 0x0Fu) << 6u) | (b3 >> 2u);
    let y1 = ((b3 & 0x03u) << 8u) | b4;

    let luma = select(y0, y1, (x & 1u) == 1u);
    return vec3<f32>(f32(luma), f32(cb), f32(cr));
}

// Bilinear over the replicated 4:4:4 source. Codes stay codes: the
// weighting is in code space, which is where a resample belongs — a
// resample in the unorm domain would be the same numbers scaled, and a
// resample after the matrix would be a different picture.
fn sample_bilinear(sx: f32, sy: f32) -> vec3<f32> {
    let x0 = floor(sx);
    let y0 = floor(sy);
    let fx = sx - x0;
    let fy = sy - y0;
    let ix = i32(x0);
    let iy = i32(y0);

    let c00 = sample_444(ix, iy);
    let c10 = sample_444(ix + 1, iy);
    let c01 = sample_444(ix, iy + 1);
    let c11 = sample_444(ix + 1, iy + 1);

    let top = mix(c00, c10, fx);
    let bottom = mix(c01, c11, fx);
    return mix(top, bottom, fy);
}

// One invocation per destination pixel of this tile's rectangle.
//
// # 64 by 1 (MV-19)
//
// The planes are `IOSurface`s, and an `IOSurface` texture is linear: rows
// of samples, one after another. An 8x8 workgroup wrote each row in
// 16-byte pieces from four different rows at once, and on lab-brat's M1
// just *storing* a 4K wall's three planes that way cost 1.8 ms a frame.
// A row of 64 invocations writes 128 contiguous bytes of each plane — whole
// cache lines — and reads its pixel groups in order.
@compute @workgroup_size(64, 1)
fn compose(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= tile.dst_w || gid.y >= tile.dst_h {
        return;
    }
    let at = vec2<i32>(i32(tile.dst_x + gid.x), i32(tile.dst_y + gid.y));

    // A tile shown at its own raster (a 1080p stream in a 1080p cell) is
    // the bilinear case with every weight 0 or 1: the sample itself, read
    // once rather than four times.
    if tile.src_w == tile.dst_w && tile.src_h == tile.dst_h {
        let codes = sample_444(i32(gid.x), i32(gid.y));
        textureStore(plane_y, at, vec4<f32>(code_to_unorm(u32(codes.x)), 0.0, 0.0, 1.0));
        textureStore(plane_cb, at, vec4<f32>(code_to_unorm(u32(codes.y)), 0.0, 0.0, 1.0));
        textureStore(plane_cr, at, vec4<f32>(code_to_unorm(u32(codes.z)), 0.0, 0.0, 1.0));
        return;
    }

    // Standard bilinear mapping: pixel centres, not edges. `+0.5` into
    // destination centre, scale, `-0.5` back to source sample coordinates
    // — which is the mapping that makes a 1:1 tile land exactly on source
    // samples with zero fractional weight, and therefore pass the picture
    // through unchanged.
    let scale_x = f32(tile.src_w) / f32(tile.dst_w);
    let scale_y = f32(tile.src_h) / f32(tile.dst_h);
    let sx = (f32(gid.x) + 0.5) * scale_x - 0.5;
    let sy = (f32(gid.y) + 0.5) * scale_y - 0.5;

    let codes = sample_bilinear(sx, sy);

    // `round` rather than truncate: a resampled code lands between two
    // integers and the nearest one is the answer. Ties go anywhere, and
    // at 1/1023 of full scale nothing downstream can tell which way.
    textureStore(plane_y, at, vec4<f32>(code_to_unorm(u32(round(codes.x))), 0.0, 0.0, 1.0));
    textureStore(plane_cb, at, vec4<f32>(code_to_unorm(u32(round(codes.y))), 0.0, 0.0, 1.0));
    textureStore(plane_cr, at, vec4<f32>(code_to_unorm(u32(round(codes.z))), 0.0, 0.0, 1.0));
}

// The wall before any tile is drawn into it: legal black everywhere.
//
// A separate entry point rather than a flag on `compose`, because it is a
// different shape of work — one invocation per *wall* pixel rather than
// per tile pixel — and because "an empty wall is a legal picture" is a
// claim worth being able to point at one function for. 64x1 for the
// reason `compose` gives.
@compute @workgroup_size(64, 1)
fn clear(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= tile.dst_w || gid.y >= tile.dst_h {
        return;
    }
    let at = vec2<i32>(i32(gid.x), i32(gid.y));
    textureStore(plane_y, at, vec4<f32>(code_to_unorm(LUMA_BLACK), 0.0, 0.0, 1.0));
    textureStore(plane_cb, at, vec4<f32>(code_to_unorm(CHROMA_ZERO), 0.0, 0.0, 1.0));
    textureStore(plane_cr, at, vec4<f32>(code_to_unorm(CHROMA_ZERO), 0.0, 0.0, 1.0));
}

// ---------------------------------------------------------------------
// MV-09: the wall's words — the same UMDs the window draws.
// ---------------------------------------------------------------------
//
// MV-04 rasterised its own 5x7 bitmap text here, and the owner saw an SDI
// monitor that did not match the window: a different font, and only the
// tile's name. Now the words are painted by the window's own painter
// (`crate::labels`, egui's shapes and font), at the wall's raster, into an
// RGBA8 texture, and this entry point burns every opaque pixel of it into
// the planes. The picture under a transparent pixel is untouched.
//
// # Only where there are words (MV-19)
//
// MV-09 ran this over the whole raster every frame, after copying the
// whole texture into a buffer — at 4K, 33 MB copied and 8.3 M
// invocations a frame to burn a few UMD plates. Now the texture is read
// where it is, and the host hands over the list of 8x8 blocks the words
// touch (worked out from the painted triangles, once per change of
// words); one workgroup burns one block. `src_pgroups == 1` means "every
// block of the raster", for a caller that painted the texture itself and
// has no list.
//
// # The `Tile` block, read as the words
//
//   dst_w, dst_h   the wall raster (the whole of it)
//   src_w          blocks per row of the raster
//   src_h          how many blocks to burn
//   src_pgroups    1: burn every block; 0: burn the blocks in `blocks`
//
// # From egui's RGBA to legal 10-bit Y′CbCr
//
// egui paints gamma-coded R′G′B′ — the same coding video carries — so the
// BT.709 matrix applies to it directly, no transfer function either way.
// Narrow range: Y′ 64..940, C 64..960 around 512. A UMD is a black plate
// with grey-scale text on it, so what reaches the planes is legal black,
// grey and near-white with neutral chroma, and a coloured painter would
// still be legal.
//
// # Opaque or not
//
// The plates are opaque and square, and the text sits on them, so every
// pixel of a UMD is fully opaque; only the plate's anti-aliased outer edge
// is partly so. Half is the line: at or above it the painted colour is
// the pixel, below it the picture is — a hard edge, which is what a UMD
// plate on a broadcast multiviewer is.

// What egui painted, at the wall's raster.
@group(0) @binding(5) var words: texture_2d<f32>;
// The blocks to burn, `x | y << 16` in blocks.
@group(0) @binding(6) var<storage, read> blocks: array<u32>;

// Rec. 709 luma weights.
const KR: f32 = 0.2126;
const KB: f32 = 0.0722;
// Must match `WORDS_BLOCK` in `compose.rs`, and the workgroup below.
const BLOCK: u32 = 8u;

@compute @workgroup_size(8, 8)
fn burn(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
    @builtin(local_invocation_id) local: vec3<u32>,
) {
    let index = group.y * groups.x + group.x;
    if index >= tile.src_h {
        return;
    }
    var bx = index % tile.src_w;
    var by = index / tile.src_w;
    if tile.src_pgroups == 0u {
        let packed = blocks[index];
        bx = packed & 0xFFFFu;
        by = packed >> 16u;
    }
    let x = bx * BLOCK + local.x;
    let y = by * BLOCK + local.y;
    if x >= tile.dst_w || y >= tile.dst_h {
        return;
    }
    let at = vec2<i32>(i32(x), i32(y));
    // Rgba8Unorm: each channel is its byte over 255, as MV-09's buffer
    // read made it by hand.
    let texel = textureLoad(words, at, 0);
    if u32(round(texel.a * 255.0)) < 128u {
        return;
    }
    // egui's colours are premultiplied; undo it, so a nearly-opaque edge
    // pixel is not drawn darker than its plate.
    let alpha = texel.a;
    let r = min(texel.r / alpha, 1.0);
    let g = min(texel.g / alpha, 1.0);
    let b = min(texel.b / alpha, 1.0);

    let luma = KR * r + (1.0 - KR - KB) * g + KB * b;
    let cb = (b - luma) / (2.0 * (1.0 - KB));
    let cr = (r - luma) / (2.0 * (1.0 - KR));

    let y_code = u32(round(64.0 + 876.0 * luma));
    let cb_code = u32(round(512.0 + 896.0 * cb));
    let cr_code = u32(round(512.0 + 896.0 * cr));

    textureStore(plane_y, at, vec4<f32>(code_to_unorm(y_code), 0.0, 0.0, 1.0));
    textureStore(plane_cb, at, vec4<f32>(code_to_unorm(cb_code), 0.0, 0.0, 1.0));
    textureStore(plane_cr, at, vec4<f32>(code_to_unorm(cr_code), 0.0, 0.0, 1.0));
}
