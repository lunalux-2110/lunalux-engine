//! Shared scaffolding for the two tests that hold
//! `shaders/unpack_ycbcr422_10.wgsl` to `st2110_core::convert`.
//!
//! The piece worth reading is [`tie_distance`]: the rounding-tie question
//! answered in exact integer arithmetic, so neither test has to trust
//! floating point to decide whether floating point is to blame.

// Each test binary uses a different part of this module.
#![allow(dead_code)]

use std::path::PathBuf;

use st2110_core::convert::{self, Rgb8};
use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};

/// Git LFS writes this pointer text when the real object has not been
/// fetched; a fixture in that state must make a test skip loudly, not fail.
const LFS_POINTER_PREFIX: &[u8] = b"version https://git-lfs";

/// Read a fixture, or `None` (having printed why) if this checkout does not
/// have it. Callers early-return, which is a skip rather than a failure.
pub fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    let Ok(data) = std::fs::read(&path) else {
        eprintln!(
            "SKIPPING: fixture {name} not found under fixtures/ — this checkout may be \
             missing its Git LFS objects."
        );
        return None;
    };
    if data.starts_with(LFS_POINTER_PREFIX) {
        eprintln!(
            "SKIPPING: fixture {name} is an unfetched Git LFS pointer, not the real pcap — \
             run `git lfs pull` and re-run tests."
        );
        return None;
    }
    Some(data)
}

/// Pack pixel groups into a frame buffer laid out the way the wire (and
/// `FramePool`) lays one out: `height` rows of `width / 2` pixel groups.
pub fn pack_frame(pgroups: &[PixelGroup], width: u32, height: u32) -> Vec<u8> {
    let per_row = (width / 2) as usize;
    assert_eq!(pgroups.len(), per_row * height as usize);
    let mut out = vec![0u8; pgroups.len() * PGROUP_BYTES];
    pgroup::pack(pgroups, &mut out).expect("in-range components");
    out
}

/// The CPU reference's answer for a whole frame, in the GPU's output
/// layout: tightly packed RGBA8, opaque alpha.
pub fn cpu_reference_rgba(frame: &[u8], width: u32, height: u32) -> Vec<u8> {
    let per_row = (width / 2) as usize;
    let row_bytes = per_row * PGROUP_BYTES;
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    let mut groups = vec![PixelGroup::default(); per_row];
    let mut pixels = vec![Rgb8::default(); per_row * 2];
    for row in 0..height as usize {
        let bytes = &frame[row * row_bytes..(row + 1) * row_bytes];
        pgroup::unpack(bytes, &mut groups).expect("aligned row");
        convert::pgroups_to_rgb8(&groups, &mut pixels);
        for px in &pixels {
            out.extend_from_slice(&[px.r, px.g, px.b, 0xFF]);
        }
    }
    out
}

/// Which pixel a flat RGBA byte index came from, and the codes behind it.
pub struct Origin {
    pub x: usize,
    pub y: usize,
    /// 0=R, 1=G, 2=B, 3=A.
    pub component: usize,
    pub pgroup: PixelGroup,
    /// The luma sample this pixel used: `y0` for even x, `y1` for odd.
    pub luma: u16,
}

pub fn origin_of(index: usize, frame: &[u8], width: u32) -> Origin {
    let pixel = index / 4;
    let (x, y) = (pixel % width as usize, pixel / width as usize);
    let row_bytes = (width / 2) as usize * PGROUP_BYTES;
    let at = y * row_bytes + (x / 2) * PGROUP_BYTES;
    let bytes: [u8; PGROUP_BYTES] = frame[at..at + PGROUP_BYTES]
        .try_into()
        .expect("a whole pixel group");
    let pgroup = pgroup::unpack_one(bytes);
    Origin {
        x,
        y,
        component: index % 4,
        luma: if x % 2 == 0 { pgroup.y0 } else { pgroup.y1 },
        pgroup,
    }
}

impl Origin {
    pub fn describe(&self) -> String {
        format!(
            "pixel ({}, {}) component {}, from pixel group cb={} y0={} cr={} y1={}",
            self.x,
            self.y,
            component_name(self.component),
            self.pgroup.cb,
            self.pgroup.y0,
            self.pgroup.cr,
            self.pgroup.y1
        )
    }
}

pub fn component_name(component: usize) -> &'static str {
    ["R", "G", "B", "A"][component]
}

/// The widest a disagreement can be and still be explained by f32: about
/// two ULPs of an f32 near 255, the scale the rounding decision is made at.
/// Only ~2e-4 of the value space lies this close to a rounding tie, so
/// landing inside it is a real claim about *why* a value differs and not a
/// tolerance in disguise.
pub const F32_TIE_REACH: f64 = 1e-4;

/// Distance from `component`'s exact value (times 255) to the nearest
/// rounding tie, computed in exact integer arithmetic.
///
/// The value `convert.rs` approximates in f64 is a rational:
///
/// ```text
///   255 * v = 255*(y-64)/876 + 255*(K/10000)*(c-512)/896
/// ```
///
/// with `K` a matrix coefficient scaled by 10000 (1.5748 -> 15748, and so
/// on). Over the common denominator `lcm(876, 896*10000) = 1_962_240_000`
/// that is a whole number of `1/1_962_240_000`ths, so how far it sits from
/// `n + 0.5` is an integer comparison with no floating point anywhere in
/// it — which is the point: the question "was this a tie?" must not be
/// answered by the same arithmetic that is under suspicion.
///
/// Returns [`f64::INFINITY`] where there is no tie to be near: a clamped
/// component, or alpha (a constant the shader writes).
pub fn tie_distance(component: usize, y: u16, cb: u16, cr: u16) -> f64 {
    // 1_962_240_000 = 2^11 * 3 * 5^4 * 7 * 73 = lcm(876, 8_960_000).
    const DEN: i128 = 1_962_240_000;
    // DEN / 876, times the 255 the value is scaled by.
    const LUMA_SCALE: i128 = 255 * 2_240_000;
    // DEN / (896 * 10000), times the same 255, before the coefficient.
    const CHROMA_SCALE: i128 = 255 * 219;

    let luma = LUMA_SCALE * (y as i128 - 64);
    let cb = cb as i128 - 512;
    let cr = cr as i128 - 512;
    // Coefficients from convert.rs, scaled by 10000 to make them integers.
    let numerator = match component {
        0 => luma + CHROMA_SCALE * 15_748 * cr,
        1 => luma - CHROMA_SCALE * 1_873 * cb - CHROMA_SCALE * 4_681 * cr,
        2 => luma + CHROMA_SCALE * 18_556 * cb,
        _ => return f64::INFINITY,
    };
    // A clamped component rounds with no tie to resolve.
    if numerator <= 0 || numerator >= 255 * DEN {
        return f64::INFINITY;
    }
    // Nearest half-integer: the nearest *odd* m in `m / 2`.
    let twice = 2 * numerator;
    let m = (twice as f64 / DEN as f64).round() as i128;
    let best = [m - 1, m, m + 1]
        .into_iter()
        .filter(|m| m % 2 != 0)
        .map(|m| (twice - m * DEN).abs())
        .min()
        .expect("at least one of three consecutive integers is odd");
    best as f64 / (2.0 * DEN as f64)
}

/// One component where the f32 path and the f64 reference disagreed, with
/// the codes that produced it.
pub struct Mismatch {
    /// What the f32 path (shader, or its Rust mirror) produced.
    pub got: u8,
    /// What `convert.rs` produced.
    pub want: u8,
    /// 0=R, 1=G, 2=B.
    pub component: usize,
    pub y: u16,
    pub cb: u16,
    pub cr: u16,
}

/// Assert a disagreement is the documented f32 rounding-tie artifact and
/// nothing else: exactly 1 LSB, at a value the exact arithmetic puts within
/// [`F32_TIE_REACH`] of a tie. Returns how far from the tie it was.
pub fn assert_is_rounding_tie(m: Mismatch, what: &str, where_: &str) -> f64 {
    let (got, want) = (m.got, m.want);
    assert_eq!(
        got.abs_diff(want),
        1,
        "{what}: f32 and f64 differ by more than 1 LSB ({got} vs {want}) at {where_}"
    );
    let distance = tie_distance(m.component, m.y, m.cb, m.cr);
    assert!(
        distance < F32_TIE_REACH,
        "{what}: f32 and f64 differ ({got} vs {want}) at {where_} — but the exact value \
         there is {distance:e} from a rounding tie, far enough that f32 precision does \
         not explain it. That is a real bug, not a rounding artifact."
    );
    distance
}

// ---------------------------------------------------------------------
// MV-02: a codec directory for the round-trip test
// ---------------------------------------------------------------------

/// Where `cargo` put the null codec's dylib for this test run.
///
/// The same walk `lunalux-stream`'s own support module does, for the same
/// reason: the artifact's directory depends on the profile and on whether
/// the run is under `cargo test` or `cargo nextest`, so it is found rather
/// than assumed.
#[allow(dead_code)]
pub fn null_codec_path() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    let name = format!(
        "liblunalux_codec_null.{}",
        lunalux_codec_host::PLUGIN_EXTENSION
    );
    for _ in 0..3 {
        let candidate = dir.join(&name);
        if candidate.is_file() {
            return candidate;
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// A scratch directory holding a copy of the null codec, as a codec
/// directory `--codec-dir` would point at. Removed when it drops.
///
/// Staged rather than loaded in place so the test goes through
/// `CodecRegistry::load_dir` — the loader a real plugin takes — instead of
/// a shortcut only a fixture can use.
#[allow(dead_code)]
pub struct CodecDir {
    path: std::path::PathBuf,
}

static NEXT_CODEC_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[allow(dead_code)]
impl CodecDir {
    pub fn with_null(name: &str) -> Self {
        // A per-process counter, not the clock: macOS's clock has microsecond
        // resolution, so two tests starting together got one directory and
        // the first to finish deleted the other's codec (TEST-03).
        let path = std::env::temp_dir().join(format!(
            "lunalux-mv02-round-trip-{}-{}",
            std::process::id(),
            NEXT_CODEC_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("a scratch codec directory");
        std::fs::copy(
            null_codec_path(),
            path.join(format!("{name}.{}", lunalux_codec_host::PLUGIN_EXTENSION)),
        )
        .expect("the null codec copies");
        Self { path }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
