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

// One byte of the source frame at `offset`.
fn load_byte(offset: u32) -> u32 {
    let word = src[offset >> 2u];
    return (word >> ((offset & 3u) * 8u)) & 0xFFu;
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
    let b0 = load_byte(base);
    let b1 = load_byte(base + 1u);
    let b2 = load_byte(base + 2u);
    let b3 = load_byte(base + 3u);
    let b4 = load_byte(base + 4u);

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
// 8x8 to match the unpack shader's shape; nothing here is tuned.
@compute @workgroup_size(8, 8)
fn compose(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= tile.dst_w || gid.y >= tile.dst_h {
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
    let at = vec2<i32>(i32(tile.dst_x + gid.x), i32(tile.dst_y + gid.y));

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
// claim worth being able to point at one function for.
@compute @workgroup_size(8, 8)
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
// MV-04: the wall's words, burnt into the planes.
// ---------------------------------------------------------------------
//
// A multiviewer without UMD text is unfinished — the label is most of what
// makes a wall useful to an operator — and the window's egui overlay
// cannot supply it: egui draws RGBA8 in *window* coordinates, and this
// path's whole claim is 10-bit YCbCr end to end at the wall's own raster.
// So the text is rasterised here instead, in the same pass, into the same
// planes, one dispatch per run of text.
//
// # How a string reaches the GPU
//
// The font (`st2110_core::font`) stays on the host, and what is uploaded
// is the *already looked-up* glyph rows for this run's characters: entry
// `c * 7 + r` of the storage buffer is row `r` of character `c`, five bits
// wide. So the shader carries no font table, a label of any text costs the
// same, and — because a label's bytes are rewritten only when its text
// changes — a run of frames showing the same wall uploads nothing at all.
//
// The buffer bound at binding(1) is the tile source for `compose` and the
// glyph rows for this entry point. Reusing the binding rather than adding
// one is what lets all three entry points share a pipeline layout, which
// is what lets them share a single compute pass (`clear_source` is the
// same trick).
//
// # The `Tile` block, read as a label
//
//   dst_x, dst_y, dst_w, dst_h  the plate's rectangle in the wall raster,
//                               clamped to it by the host
//   src_w                       characters in the run
//   src_h                       scale: wall pixels per logical glyph pixel
//   src_pgroups                 luma code for lit pixels (the text)
//
// Everything about *where* a label sits and what it looks like is decided
// on the host (`crate::labels`), because those are product choices and
// belong somewhere a person can find them and change them.

const GLYPH_COLS: u32 = 5u;
const GLYPH_ROWS: u32 = 7u;
// One column of gap between characters, one row above and below the text.
const CHAR_PITCH: u32 = 6u;
const PLATE_MARGIN: u32 = 1u;

// The plate the text sits on. Legal black, like the wall's own background
// — a label is meant to be read against the picture, and a plate blacker
// than black is the same illegal level the clear pass exists to avoid.
const PLATE_LUMA: u32 = LUMA_BLACK;

// One invocation per pixel of the plate.
@compute @workgroup_size(8, 8)
fn label(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= tile.dst_w || gid.y >= tile.dst_h {
        return;
    }

    let scale = max(tile.src_h, 1u);
    // Plate-relative logical coordinates. Signed, because the margin puts
    // the text's origin inside the plate and the first margin-worth of
    // pixels are therefore before it.
    let content_x = i32(gid.x / scale) - i32(PLATE_MARGIN);
    let content_y = i32(gid.y / scale) - i32(PLATE_MARGIN);

    var lit = false;
    if content_x >= 0 && content_y >= 0 && u32(content_y) < GLYPH_ROWS {
        let char_index = u32(content_x) / CHAR_PITCH;
        let col_in_char = u32(content_x) % CHAR_PITCH;
        // `col_in_char == GLYPH_COLS` is the gap between two characters.
        if char_index < tile.src_w && col_in_char < GLYPH_COLS {
            // `src` is this run's glyph rows, not a tile's bytes; see above.
            let bits = src[char_index * GLYPH_ROWS + u32(content_y)];
            lit = (bits & (1u << (GLYPH_COLS - 1u - col_in_char))) != 0u;
        }
    }

    let luma = select(PLATE_LUMA, tile.src_pgroups, lit);
    let at = vec2<i32>(i32(tile.dst_x + gid.x), i32(tile.dst_y + gid.y));
    textureStore(plane_y, at, vec4<f32>(code_to_unorm(luma), 0.0, 0.0, 1.0));
    // Neutral chroma: the text is grey-scale, and writing the plate's
    // chroma too is what stops a label inheriting the colour of whatever
    // picture it was drawn over.
    textureStore(plane_cb, at, vec4<f32>(code_to_unorm(CHROMA_ZERO), 0.0, 0.0, 1.0));
    textureStore(plane_cr, at, vec4<f32>(code_to_unorm(CHROMA_ZERO), 0.0, 0.0, 1.0));
}
