// YCbCr 4:2:2 10-bit pgroups (RFC 4175 §4.3 / ST 2110-20 wire bytes) ->
// RGBA8 storage texture, BT.709 narrow range.
//
// This is the shared unpack shader `frame-model.md` promises: "the one
// shared WGSL shader library owns pgroup-unpack -> RGBA for display. Every
// consumer (debug viewer, OBS, Viewer) uses it; nobody writes a second
// unpacker."
//
// Its correctness contract is `st2110-core/src/convert.rs` — the CPU
// reference — and `tools/lunalux-viewer-dev/tests/shader_cpu_parity.rs`
// runs both paths over the same bytes and compares them byte for byte.
// Every constant below is copied from that module; see its docs for where
// the numbers come from (ITU-R BT.709-6 §3.2, inverse form) and read the
// "Precision" note at the bottom of this file for the one place the two
// paths can disagree.
//
// Shape: one compute invocation per pixel group, i.e. per two horizontally
// adjacent pixels. A compute shader writing a storage texture (rather than
// a fragment pass) is what the M3-01 brief suggested and what the rest of
// the pipeline wants: the unpacked texture is an ordinary sampled texture
// afterwards, so display, scaling and any later processing stage all read
// the same thing, and a headless test can copy it straight back to the CPU
// without a swapchain in the picture.

struct Geometry {
    // Frame width in pixels. Always even: 4:2:2 carries two pixels per
    // pixel group, so `scanline::row_bytes` rejects an odd width and no
    // frame with one can reach this shader.
    width: u32,
    // Frame height in rows.
    height: u32,
    // Pixel groups per row, i.e. `width / 2`. Row stride in bytes is
    // `pgroups_per_row * 5` — kept implicit so this struct stays one
    // 16-byte uniform block with nothing to keep consistent.
    pgroups_per_row: u32,
    // Explicit tail padding to 16 bytes; unused.
    _pad: u32,
}

@group(0) @binding(0) var<uniform> geom: Geometry;

// The frame's wire bytes, as written by scan-line placement: `height` rows
// of `pgroups_per_row * 5` bytes, row-major, no padding between rows.
//
// WGSL has no byte-addressable storage buffer, so the bytes arrive packed
// four to a `u32` and `load_byte` picks them apart. That packing is
// little-endian on the CPU side (`u32::from_le_bytes`) and read back
// little-endian here, which is exact on every backend wgpu targets — Metal,
// Vulkan and DX12 are all little-endian. `shader_cpu_parity` would fail
// loudly on the first pixel if that ever stopped being true.
@group(0) @binding(1) var<storage, read> src: array<u32>;

// Unpacked output: one texel per pixel, 8 bits per component, gamma-space
// (i.e. the same bytes `convert.rs` produces and `lunalux-probe` writes
// into a PNG — not linear light).
@group(0) @binding(2) var dst: texture_storage_2d<rgba8unorm, write>;

// ---- Ranges (convert.rs: ITU-R BT.709 narrow/"legal" range, 10-bit) ----

// Legal-range black code for the 10-bit luma channel.
const LUMA_BLACK: f32 = 64.0;
// Span (LUMA_WHITE 940 - LUMA_BLACK 64) the luma channel normalizes against.
const LUMA_RANGE: f32 = 876.0;
// Neutral (zero-chroma) code, centered in the legal chroma range.
const CHROMA_ZERO: f32 = 512.0;
// Span (CHROMA_HIGH 960 - CHROMA_LOW 64) the chroma channels normalize
// against.
const CHROMA_RANGE: f32 = 896.0;

// ---- Matrix (convert.rs: BT.709 inverse form) ----

// Cr' contribution to R.
const KR_CR: f32 = 1.5748;
// Cb' contribution to G.
const KG_CB: f32 = -0.1873;
// Cr' contribution to G.
const KG_CR: f32 = -0.4681;
// Cb' contribution to B.
const KB_CB: f32 = 1.8556;

// One byte of the frame buffer at `offset`, from the u32-packed storage
// buffer.
fn load_byte(offset: u32) -> u32 {
    let word = src[offset >> 2u];
    return (word >> ((offset & 3u) * 8u)) & 0xFFu;
}

// convert.rs's `to_u8`, expressed as the [0,1] value a `rgba8unorm`
// storage texture stores back as exactly that integer code.
//
// Two deliberate details:
//   - `floor(v + 0.5)`, not WGSL's `round`, because `round` breaks ties to
//     even while `f64::round` (what convert.rs calls) breaks them away from
//     zero. After the clamp every value is non-negative, so away-from-zero
//     is half-up and `floor(v + 0.5)` is exactly it.
//   - dividing the integer code back down by 255 instead of handing
//     `textureStore` the raw [0,1] value: the f32 -> unorm8 conversion a
//     store performs rounds ties in an implementation-defined direction,
//     and n/255.0 sits far enough from any tie that it always encodes back
//     to code n. So this shader, not the hardware, decides every rounding.
fn to_unorm(v: f32) -> f32 {
    return floor(clamp(v, 0.0, 1.0) * 255.0 + 0.5) / 255.0;
}

// convert.rs's `ycbcr_to_rgb8`, on normalized components.
fn ycbcr_to_rgb(y: u32, cb: u32, cr: u32) -> vec3<f32> {
    let yf = (f32(y) - LUMA_BLACK) / LUMA_RANGE;
    let cbf = (f32(cb) - CHROMA_ZERO) / CHROMA_RANGE;
    let crf = (f32(cr) - CHROMA_ZERO) / CHROMA_RANGE;

    let r = yf + KR_CR * crf;
    let g = yf + KG_CB * cbf + KG_CR * crf;
    let b = yf + KB_CB * cbf;

    return vec3<f32>(to_unorm(r), to_unorm(g), to_unorm(b));
}

// 8x8 invocations = 16x8 pixels per workgroup. Nothing here is tuned; it is
// the shape that keeps the dispatch arithmetic obvious, and this shader is
// not where a 2110 receiver spends its time.
@compute @workgroup_size(8, 8)
fn unpack(@builtin(global_invocation_id) gid: vec3<u32>) {
    let pgroup = gid.x;
    let row = gid.y;
    // Geometry rarely divides evenly into workgroups; the tail invocations
    // have no pixel group to do.
    if pgroup >= geom.pgroups_per_row || row >= geom.height {
        return;
    }

    let base = row * geom.pgroups_per_row * 5u + pgroup * 5u;
    let b0 = load_byte(base);
    let b1 = load_byte(base + 1u);
    let b2 = load_byte(base + 2u);
    let b3 = load_byte(base + 3u);
    let b4 = load_byte(base + 4u);

    // st2110-core::pgroup::unpack_one: 40 bits of cb(10) y0(10) cr(10)
    // y1(10) concatenated MSB-first and sliced into 5 big-endian octets.
    let cb = (b0 << 2u) | (b1 >> 6u);
    let y0 = ((b1 & 0x3Fu) << 4u) | (b2 >> 4u);
    let cr = ((b2 & 0x0Fu) << 6u) | (b3 >> 2u);
    let y1 = ((b3 & 0x03u) << 8u) | b4;

    // convert.rs::pgroup_to_rgb8: co-sited chroma duplication — both pixels
    // of the group convert against the same (cb, cr), no interpolation.
    let x = i32(pgroup * 2u);
    let y = i32(row);
    textureStore(dst, vec2<i32>(x, y), vec4<f32>(ycbcr_to_rgb(y0, cb, cr), 1.0));
    textureStore(dst, vec2<i32>(x + 1, y), vec4<f32>(ycbcr_to_rgb(y1, cb, cr), 1.0));
}

// ---- Precision: where this shader and convert.rs can differ ----
//
// convert.rs computes in f64; WGSL has only f32. Both round the same way
// (half away from zero) and use the same constants, so they agree on every
// input except where the *exact* value of `component * 255` lands within
// f32's resolution of a rounding tie (n + 0.5). There the f64 path resolves
// the tie correctly and the f32 path can land on the other side of it,
// which costs exactly 1 LSB in that component.
//
// Measured exhaustively over the 10-bit code space (M3-01), with the
// census checked in as `tests/convert_precision.rs` so it cannot drift
// silently — the R and B figures are asserted exactly there:
//
//   R: 3 of 2^20 (y, cr) pairs differ, by 1 LSB
//   B: 4 of 2^20 (y, cb) pairs differ, by 1 LSB
//   G: 6404 of 2^30 (y, cb, cr) triples differ, by 1 LSB  (~6e-6)
//
// The closest non-tie approach to a half-integer anywhere in the space is
// 2.4e-7, well inside f32's ~1.5e-5 resolution at that scale and well
// outside f64's ~3e-14. So the gap is inherent to computing in f32, not an
// artifact of how this expression is written: no reordering of these
// operations removes it, and neither does the fused multiply-add a backend
// may contract them into. (Writing the whole thing in exact integer
// arithmetic would remove it, at the cost of emulating 64-bit integers in
// WGSL — not a trade this display path is worth making. Recorded in the
// M3-01 SESSION-NOTES in case a later consumer disagrees.)
//
// What that means in practice, measured on an Apple M2 (Metal): across the
// golden vectors, a 128x64 sweep of the code space, the full 1920x1080
// Blackmagic oracle frame and the odd-geometry frames, exactly one
// component in one 64x36 test frame differs — and the exact value there is
// a *perfect* tie (255 * (210-64)/876 = 42.5 with no remainder at all),
// where nothing computed in finite precision can be said to be wrong.
// Real picture content does not sit on those codes.
