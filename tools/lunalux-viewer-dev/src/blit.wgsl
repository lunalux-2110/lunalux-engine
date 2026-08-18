// Display plumbing for the dev viewer: draw the unpacked RGBA8 texture over
// the window.
//
// Deliberately *not* in the workspace `shaders/` directory. That is the
// shared library ADR 0004 promised — pixel math every consumer reuses and
// that is validated against a CPU reference. A fullscreen blit is neither:
// it is this one tool's way of getting a texture onto its own swapchain,
// and the app that replaces this viewer will have its own.
//
// Nothing here touches colour. The unpacked texture already holds the
// gamma-space 8-bit values `st2110-core::convert` defines, and the surface
// is configured as a non-sRGB format, so a texel sampled at 1:1 reaches the
// screen unchanged. Scaling interpolates, which is a resampling choice, not
// a colour one.

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

// One oversized triangle covering the viewport — the standard alternative
// to a two-triangle quad, with no vertex buffer and no seam down the
// diagonal.
@vertex
fn vs(@builtin(vertex_index) index: u32) -> VertexOut {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VertexOut;
    out.uv = uv;
    // uv (0,0)..(2,2) -> clip (-1,1)..(3,-3): y flips because texture rows
    // run downwards and clip space runs upwards.
    out.position = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    return out;
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@fragment
fn fs(in: VertexOut) -> @location(0) vec4<f32> {
    return textureSample(frame, frame_sampler, in.uv);
}
