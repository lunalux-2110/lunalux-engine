// MV-12: a difference tile — the old "invert one, add the other" trick,
// done on the wire's own 10-bit samples.
//
// Two frames of ST 2110-20 4:2:2 10-bit pgroups in, one out: each sample
// of the output is mid-scale plus `gain` times (a − b). Where the two
// frames are the same the output is flat mid-grey; where they differ, the
// difference shows lighter or darker (luma) or tinted (chroma). The output
// is pgroups again, so the tile is unpacked, blitted and composed into the
// wall's re-sends exactly like a tile a stream is routed to.
//
// Done on the 10-bit samples rather than on the two tiles' RGBA8 textures:
// an 8-bit round trip would round a 1-code difference away before the gain
// could show it, and a 1-code difference is what the gain is for.
//
// Beside the picture, when asked, the luma squared error of each row goes
// into `sse` so the render thread can read a PSNR back (the codec
// acceptance's convention: luma, peak 1023).

struct Params {
    // Pixel groups in a whole frame: `pgroups_per_row * height`.
    pgroups: u32,
    pgroups_per_row: u32,
    // 1, 4 or 16.
    gain: u32,
    // `sse` entries per row: one per `SSE_CHUNK` pixel groups, so no entry
    // can overflow a u32 (2048 luma samples x 1023^2 < 2^32).
    chunks_per_row: u32,
}

const SSE_CHUNK: u32 = 1024u;

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> a: array<u32>;
@group(0) @binding(2) var<storage, read> b: array<u32>;
@group(0) @binding(3) var<storage, read_write> out: array<u32>;
@group(0) @binding(4) var<storage, read_write> sse: array<atomic<u32>>;

// Legal range, 10-bit (the unpack shader's numbers): the difference is
// clamped into it, so the output is a legal ST 2110-20 picture.
const LUMA_BLACK: i32 = 64;
const LUMA_WHITE: i32 = 940;
const CHROMA_LOW: i32 = 64;
const CHROMA_HIGH: i32 = 960;
// Mid-grey: half-way up the luma range, and zero chroma.
const LUMA_MID: i32 = 502;
const CHROMA_ZERO: i32 = 512;

fn byte_a(offset: u32) -> u32 {
    return (a[offset >> 2u] >> ((offset & 3u) * 8u)) & 0xFFu;
}

fn byte_b(offset: u32) -> u32 {
    return (b[offset >> 2u] >> ((offset & 3u) * 8u)) & 0xFFu;
}

// cb, y0, cr, y1 of pixel group `p`: st2110-core::pgroup::unpack_one.
fn pgroup_a(p: u32) -> vec4<i32> {
    let base = p * 5u;
    let b0 = byte_a(base);
    let b1 = byte_a(base + 1u);
    let b2 = byte_a(base + 2u);
    let b3 = byte_a(base + 3u);
    let b4 = byte_a(base + 4u);
    return unpack_bytes(b0, b1, b2, b3, b4);
}

fn pgroup_b(p: u32) -> vec4<i32> {
    let base = p * 5u;
    let b0 = byte_b(base);
    let b1 = byte_b(base + 1u);
    let b2 = byte_b(base + 2u);
    let b3 = byte_b(base + 3u);
    let b4 = byte_b(base + 4u);
    return unpack_bytes(b0, b1, b2, b3, b4);
}

fn unpack_bytes(b0: u32, b1: u32, b2: u32, b3: u32, b4: u32) -> vec4<i32> {
    let cb = (b0 << 2u) | (b1 >> 6u);
    let y0 = ((b1 & 0x3Fu) << 4u) | (b2 >> 4u);
    let cr = ((b2 & 0x0Fu) << 6u) | (b3 >> 2u);
    let y1 = ((b3 & 0x03u) << 8u) | b4;
    return vec4<i32>(i32(cb), i32(y0), i32(cr), i32(y1));
}

// One pixel group of the output, as its five bytes' 40 bits: the high 8 in
// `.x`, the low 32 in `.y`.
fn difference_of(p: u32) -> vec2<u32> {
    let ga = pgroup_a(p);
    let gb = pgroup_b(p);
    let d = ga - gb;
    let g = i32(params.gain);
    let cb = u32(clamp(CHROMA_ZERO + g * d.x, CHROMA_LOW, CHROMA_HIGH));
    let y0 = u32(clamp(LUMA_MID + g * d.y, LUMA_BLACK, LUMA_WHITE));
    let cr = u32(clamp(CHROMA_ZERO + g * d.z, CHROMA_LOW, CHROMA_HIGH));
    let y1 = u32(clamp(LUMA_MID + g * d.w, LUMA_BLACK, LUMA_WHITE));

    // The squared luma error, ungained: what a PSNR is of.
    let e = u32(d.y * d.y + d.w * d.w);
    if e != 0u {
        let row = p / params.pgroups_per_row;
        let chunk = (p % params.pgroups_per_row) / SSE_CHUNK;
        atomicAdd(&sse[row * params.chunks_per_row + chunk], e);
    }

    // cb(10) y0(10) cr(10) y1(10), MSB first.
    let high = cb >> 2u;
    let low = ((cb & 0x3u) << 30u) | (y0 << 20u) | (cr << 10u) | y1;
    return vec2<u32>(high, low);
}

// The byte at position `i` (0..5) of a pixel group's five, MSB first.
fn byte_at(group: vec2<u32>, i: u32) -> u32 {
    if i == 0u {
        return group.x & 0xFFu;
    }
    return (group.y >> ((4u - i) * 8u)) & 0xFFu;
}

// One invocation per four pixel groups — twenty bytes, five whole words —
// so no two invocations ever write the same word. The frame has no row
// padding, so pixel group `p` starts at byte `5p` wherever its row is.
@compute @workgroup_size(64)
fn difference(@builtin(global_invocation_id) gid: vec3<u32>) {
    let first = gid.x * 4u;
    if first >= params.pgroups {
        return;
    }
    var groups: array<vec2<u32>, 4>;
    for (var i = 0u; i < 4u; i = i + 1u) {
        if first + i < params.pgroups {
            groups[i] = difference_of(first + i);
        } else {
            groups[i] = vec2<u32>(0u, 0u);
        }
    }
    let words = arrayLength(&out);
    for (var w = 0u; w < 5u; w = w + 1u) {
        var word = 0u;
        for (var k = 0u; k < 4u; k = k + 1u) {
            let byte = w * 4u + k;
            word = word | (byte_at(groups[byte / 5u], byte % 5u) << (k * 8u));
        }
        let at = gid.x * 5u + w;
        if at < words {
            out[at] = word;
        }
    }
}

// ---------------------------------------------------------------------
// LAT-01's frame strip, read on the GPU: how two tiles whose RTP clocks do
// not agree are still matched frame for frame.
//
// `pattern latency` writes its frame counter as 26 equal cells across the
// frame just above the bottom tenth: a white guard at each end, 24 bits
// between, most significant first (tools/lunalux-pattern/src/latency.rs).
// This reads the centre of each cell on the strip's middle row, with the
// pattern's own threshold, and writes the counter with bit 31 set — or 0,
// when a guard is not white and so this is not that pattern.

struct StripParams {
    width: u32,
    height: u32,
    pgroups_per_row: u32,
    _pad: u32,
}

// Bindings of their own, so no binding number means two things in this
// module: the two entry points are two pipelines.
@group(0) @binding(5) var<uniform> strip_params: StripParams;
@group(0) @binding(6) var<storage, read> frame: array<u32>;
@group(0) @binding(7) var<storage, read_write> counter: array<u32>;

const STRIP_CELLS: u32 = 26u;
const STRIP_BITS: u32 = 24u;
const FOUND: u32 = 0x80000000u;

fn frame_byte(offset: u32) -> u32 {
    return (frame[offset >> 2u] >> ((offset & 3u) * 8u)) & 0xFFu;
}

fn luma_at(x: u32, row: u32) -> u32 {
    let base = (row * strip_params.pgroups_per_row + x / 2u) * 5u;
    if (x & 1u) == 0u {
        return ((frame_byte(base + 1u) & 0x3Fu) << 4u) | (frame_byte(base + 2u) >> 4u);
    }
    return ((frame_byte(base + 3u) & 0x03u) << 8u) | frame_byte(base + 4u);
}

@compute @workgroup_size(1)
fn strip() {
    let height = strip_params.height;
    let strip_h = max(height / 45u, 4u);
    let bottom = height * 90u / 100u;
    let cell = strip_params.width / STRIP_CELLS;
    if bottom < strip_h || cell == 0u {
        counter[0] = 0u;
        return;
    }
    let row = bottom - strip_h + strip_h / 2u;
    let mid = (64u + 940u) / 2u;
    if luma_at(cell / 2u, row) < mid || luma_at((STRIP_CELLS - 1u) * cell + cell / 2u, row) < mid {
        counter[0] = 0u;
        return;
    }
    var value = 0u;
    for (var bit = 0u; bit < STRIP_BITS; bit = bit + 1u) {
        let on = luma_at((1u + bit) * cell + cell / 2u, row) >= mid;
        value = (value << 1u) | select(0u, 1u, on);
    }
    counter[0] = value | FOUND;
}

// ---------------------------------------------------------------------
// MV-32: a frame's thumbnail — the mean luma of each cell of a 32x18 grid
// — for matching two streams' frames by their picture when neither a
// strip nor an RTP timestamp says which are the same: two senders fed by
// one source never stamp a frame alike, because each sender's grid starts
// at its own first frame. Each cell is sampled 16x16, so a 4K frame costs
// what a 1080p one does.

const THUMB_COLUMNS: u32 = 32u;
const THUMB_ROWS: u32 = 18u;
const THUMB_SAMPLES: u32 = 16u;

@group(0) @binding(8) var<storage, read_write> thumb: array<u32>;

@compute @workgroup_size(64)
fn thumbnail(@builtin(global_invocation_id) gid: vec3<u32>) {
    let cell = gid.x;
    if cell >= THUMB_COLUMNS * THUMB_ROWS {
        return;
    }
    let width = strip_params.width;
    let height = strip_params.height;
    let cx = cell % THUMB_COLUMNS;
    let cy = cell / THUMB_COLUMNS;
    let x0 = cx * width / THUMB_COLUMNS;
    let x1 = (cx + 1u) * width / THUMB_COLUMNS;
    let y0 = cy * height / THUMB_ROWS;
    let y1 = (cy + 1u) * height / THUMB_ROWS;
    let sx = max((x1 - x0) / THUMB_SAMPLES, 1u);
    let sy = max((y1 - y0) / THUMB_SAMPLES, 1u);
    var sum = 0u;
    var count = 0u;
    for (var y = y0; y < y1; y = y + sy) {
        for (var x = x0; x < x1; x = x + sx) {
            sum = sum + luma_at(x, y);
            count = count + 1u;
        }
    }
    thumb[cell] = select(0u, sum / count, count > 0u);
}
