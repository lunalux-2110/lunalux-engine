//! The f32-vs-f64 delta between `shaders/unpack_ycbcr422_10.wgsl` and
//! `st2110_core::convert`, measured on the CPU so it is pinned down even
//! where no GPU exists.
//!
//! `shader_cpu_parity` is the real validation — it runs the actual shader
//! on the actual GPU — but it can only run where there is an adapter, and
//! CI's Linux runner has none. This test covers the half of the question
//! that is pure arithmetic: **given that the shader must compute in f32,
//! where can its answer differ from the f64 reference, and by how much?**
//! It mirrors the shader's expression exactly in Rust f32 and holds that
//! mirror to the same contract the GPU is held to: never more than 1 LSB,
//! and only where the exact value sits on a rounding tie.
//!
//! It is not a substitute for running the shader. An f32 mirror cannot
//! catch a bit-packing mistake, a wrong workgroup bound, or a driver that
//! compiles the WGSL differently — only `shader_cpu_parity` on real
//! hardware does that, and its skip message says so loudly.
//!
//! ## What was measured
//!
//! A one-off exhaustive sweep of the whole 10-bit code space (M3-01, this
//! mirror in release mode) found:
//!
//! ```text
//!   R: 3 of 2^20 (y, cr) pairs differ, by 1 LSB
//!   B: 4 of 2^20 (y, cb) pairs differ, by 1 LSB
//!   G: 6404 of 2^30 (y, cb, cr) triples differ, by 1 LSB   (~6e-6)
//! ```
//!
//! The tests below re-run the two exhaustive channels every time and
//! sample the third, because 2^30 triples is a release-mode minute, not a
//! `cargo test` one.

mod support;

use st2110_core::convert;
use support::{assert_is_rounding_tie, component_name, tie_distance, Mismatch};

/// The shader's arithmetic, transcribed into Rust f32.
///
/// Every line here corresponds to one in `unpack_ycbcr422_10.wgsl`; if that
/// shader's `ycbcr_to_rgb`/`to_unorm` change, this changes with it, and the
/// GPU test is what proves the two are still the same expression.
fn shader_mirror(y: u16, cb: u16, cr: u16) -> [u8; 3] {
    const LUMA_BLACK: f32 = 64.0;
    const LUMA_RANGE: f32 = 876.0;
    const CHROMA_ZERO: f32 = 512.0;
    const CHROMA_RANGE: f32 = 896.0;
    const KR_CR: f32 = 1.5748;
    const KG_CB: f32 = -0.1873;
    const KG_CR: f32 = -0.4681;
    const KB_CB: f32 = 1.8556;

    let yf = (y as f32 - LUMA_BLACK) / LUMA_RANGE;
    let cbf = (cb as f32 - CHROMA_ZERO) / CHROMA_RANGE;
    let crf = (cr as f32 - CHROMA_ZERO) / CHROMA_RANGE;

    let r = yf + KR_CR * crf;
    let g = yf + KG_CB * cbf + KG_CR * crf;
    let b = yf + KB_CB * cbf;

    // `to_unorm`: floor(v + 0.5), not `round`, so ties go away from zero
    // like `f64::round` rather than to even.
    [r, g, b].map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8)
}

/// Whether the two paths disagree on one component of one code triple,
/// having asserted that any disagreement is the documented artifact
/// (exactly 1 LSB, at a rounding tie) rather than a real error.
fn differs(component: usize, y: u16, cb: u16, cr: u16) -> bool {
    let reference = convert::ycbcr_to_rgb8(y, cb, cr);
    let expected = [reference.r, reference.g, reference.b][component];
    let mirror = shader_mirror(y, cb, cr)[component];
    if mirror == expected {
        return false;
    }
    assert_is_rounding_tie(
        Mismatch {
            got: mirror,
            want: expected,
            component,
            y,
            cb,
            cr,
        },
        "f32 mirror vs convert.rs",
        &format!(
            "y={y} cb={cb} cr={cr}, component {}",
            component_name(component)
        ),
    );
    true
}

/// Whether any component disagrees.
fn any_component_differs(y: u16, cb: u16, cr: u16) -> bool {
    (0..3).any(|component| differs(component, y, cb, cr))
}

/// R disagreements over R's whole domain — the exhaustive figure this
/// file's docs quote. Asserted exactly, not as a bound: Rust f32 arithmetic
/// is IEEE-deterministic, so a change in this number means the shader's
/// expression changed, which is exactly the drift the census exists to
/// catch.
const EXPECTED_RED_TIES: u64 = 3;

/// The same for B.
const EXPECTED_BLUE_TIES: u64 = 4;

#[test]
fn the_red_channel_differs_only_at_rounding_ties_over_its_whole_code_space() {
    // R is a function of (y, cr) alone, so holding cb at neutral makes this
    // sweep exhaustive rather than merely large.
    let mut differed = 0u64;
    for y in 0..1024u16 {
        for cr in 0..1024u16 {
            if differs(0, y, 512, cr) {
                differed += 1;
            }
        }
    }
    eprintln!(
        "R: {differed} of {} (y, cr) pairs differ by 1 LSB",
        1u64 << 20
    );
    assert_eq!(differed, EXPECTED_RED_TIES);
}

#[test]
fn the_blue_channel_differs_only_at_rounding_ties_over_its_whole_code_space() {
    // B is a function of (y, cb) alone.
    let mut differed = 0u64;
    for y in 0..1024u16 {
        for cb in 0..1024u16 {
            if differs(2, y, cb, 512) {
                differed += 1;
            }
        }
    }
    eprintln!(
        "B: {differed} of {} (y, cb) pairs differ by 1 LSB",
        1u64 << 20
    );
    assert_eq!(differed, EXPECTED_BLUE_TIES);
}

#[test]
fn the_green_channel_differs_only_at_rounding_ties_across_a_large_sample() {
    // G is the one channel that depends on all three codes, so its space is
    // 2^30 — a release-mode minute, not a `cargo test` one. A fixed
    // xorshift walk covers it evenly and reproducibly; the exhaustive
    // figure is in this file's docs. What matters is not the exact count
    // (which depends on the sample) but that every disagreement found is a
    // tie, which `differs` asserts, and that they stay vanishingly rare.
    let mut state: u64 = 0x243F_6A88_85A3_08D3;
    let mut differed = 0u64;
    let samples = 500_000u64;
    for _ in 0..samples {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let y = (state & 0x3FF) as u16;
        let cb = ((state >> 10) & 0x3FF) as u16;
        let cr = ((state >> 20) & 0x3FF) as u16;
        if differs(1, y, cb, cr) {
            differed += 1;
        }
    }
    eprintln!("G: {differed} of {samples} sampled triples differ by 1 LSB");
    assert!(
        differed * 1000 < samples,
        "G disagreements should be rare ties, not a systematic error: {differed} of {samples}"
    );
}

#[test]
fn the_golden_vectors_are_nowhere_near_a_rounding_tie() {
    // Why the golden vectors and real picture content are held to *exact*
    // equality in `shader_cpu_parity`: the codes broadcast sources actually
    // emit sit far from the ties that f32 cannot resolve.
    const GOLDEN: &[(&str, u16, u16, u16)] = &[
        ("black", 64, 512, 512),
        ("white", 940, 512, 512),
        ("red", 250, 409, 960),
        ("green", 691, 167, 105),
        ("blue", 127, 960, 471),
        ("yellow", 877, 64, 553),
        ("cyan", 754, 615, 64),
        ("magenta", 313, 857, 919),
    ];
    for (name, y, cb, cr) in GOLDEN {
        assert!(
            !any_component_differs(*y, *cb, *cr),
            "{name} should match exactly"
        );
    }
}

#[test]
fn an_exact_tie_is_recognised_as_one() {
    // y=210 with neutral chroma is an exact tie: 255 * (210-64)/876 is
    // exactly 42.5, so the two paths' answers there are decided by errors
    // far below either one's precision. This is the case the 64x36 frame in
    // `shader_cpu_parity` happens to contain, and the reason that test
    // allows ties at all.
    assert_eq!(tie_distance(0, 210, 512, 512), 0.0);
    assert_eq!(tie_distance(2, 210, 512, 512), 0.0);
    let reference = convert::ycbcr_to_rgb8(210, 512, 512);
    assert_eq!(
        reference.r, 43,
        "the f64 reference resolves the tie away from zero"
    );

    // And a code well clear of any tie is reported as such.
    assert!(
        tie_distance(0, 940, 512, 512).is_infinite(),
        "clamped white"
    );
    assert!(tie_distance(0, 500, 512, 512) > 1e-3);
}
