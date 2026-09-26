//! The C ABI, mirrored in Rust.
//!
//! `include/lunalux_codec.h` is the definition; this is the mirror, and
//! `tests/header_sync.rs` keeps them honest by compiling the real header
//! with a real C compiler and comparing every size, alignment and offset
//! against what Rust computes here. A comment saying "keep these in sync"
//! is not a mechanism; that test is.
//!
//! Nothing in this module is safe to call on its own — every function
//! pointer here came out of a dynamic library the host has no control
//! over. [`crate::plugin`] is the layer that turns these into something
//! with Rust's rules back on.

use std::ffi::{c_char, c_void};

/// ABI version this host speaks.
pub const ABI_VERSION: u32 = 1;

/// The one symbol a plugin exports.
pub const DESCRIBE_SYMBOL: &[u8] = b"lunalux_codec_describe_v1\0";

/// Planes a frame may carry in host memory (`LUNALUX_CODEC_MAX_PLANES`).
pub const MAX_PLANES: usize = 4;

/// Platform surfaces a frame may carry (`LUNALUX_CODEC_MAX_SURFACES`).
///
/// Three, not [`MAX_PLANES`]: ruling 5 says `void *surfaces[3]`, because a
/// planar codec takes planar surfaces. The asymmetry with `planes` is the
/// ruling's and is kept rather than tidied.
pub const MAX_SURFACES: usize = 3;

// Capability flags.
pub const CAP_ENCODE: u32 = 1 << 0;
pub const CAP_DECODE: u32 = 1 << 1;
pub const CAP_SURFACE: u32 = 1 << 2;
pub const CAP_HOST_PLANES: u32 = 1 << 3;

// Chroma: a mask in `describe`, a single value in a config and on a frame.
//
// Ruling 1: `CHROMA_422` is a third mask bit — additive, which is what rule
// 4 protects. On a *config* the value is what the codec is configured to
// produce; on a *frame* it is what the bytes are. They are not the same
// question, and conflating them is the wrong-pixels failure the ruling
// exists to prevent.
pub const CHROMA_444: u32 = 1 << 0;
pub const CHROMA_420: u32 = 1 << 1;
pub const CHROMA_422: u32 = 1 << 2;

// Depth: likewise.
pub const DEPTH_8: u32 = 1 << 0;
pub const DEPTH_10: u32 = 1 << 1;
pub const DEPTH_12: u32 = 1 << 2;

// Results a plugin returns (ruling 6 — the convention C-03 built).
//
// Zero is success; every error is negative; calls that count or measure
// return a non-negative number in the same slot.
pub const OK: i32 = 0;
pub const ERR_NULL_ARG: i32 = -1;
pub const ERR_BAD_HANDLE: i32 = -2;
pub const ERR_UNSUPPORTED: i32 = -3;
pub const ERR_SHORT_BUFFER: i32 = -4;
pub const ERR_RANGE: i32 = -5;
pub const ERR_SEQUENCE: i32 = -6;
pub const ERR_CORRUPT_PACKET: i32 = -7;
pub const ERR_NO_MEMORY: i32 = -8;
pub const ERR_BACKEND: i32 = -9;

// Frame storage kinds.
pub const FRAME_HOST_PLANES: u32 = 0;
pub const FRAME_IOSURFACE: u32 = 1;
/// Ruling 10: the Linux GPU-resident kind. Each `surfaces[i]` points at one
/// [`DmabufPlane`].
pub const FRAME_DMABUF: u32 = 2;

/// `lunalux_codec_dmabuf_plane` (ruling 10, ratified 2026-09-22).
///
/// Reached through `surfaces[i]`'s `void *`, which is why it carries its
/// own size: no compiler checks the two sides agree about a struct nobody
/// names in a signature.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmabufPlane {
    pub struct_size: u32,
    /// Borrowed: the plugin never closes it.
    pub fd: i32,
    pub offset: u64,
    /// Bytes per row, never samples.
    pub pitch: u64,
    /// DRM format modifier; the same on every plane of one frame.
    pub modifier: u64,
    /// A borrowed `sync_file`, or -1 when the producer's writes are done.
    pub acquire_fence_fd: i32,
    /// Must be 0.
    pub reserved: i32,
}

impl Default for DmabufPlane {
    fn default() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            fd: -1,
            offset: 0,
            pitch: 0,
            modifier: 0,
            acquire_fence_fd: -1,
            reserved: 0,
        }
    }
}

/// `lunalux_codec_frame`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    pub chroma: u32,
    pub depth: u32,
    pub plane_count: u32,
    pub planes: [*mut u8; MAX_PLANES],
    pub strides: [usize; MAX_PLANES],
    pub surfaces: [*mut c_void; MAX_SURFACES],
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            kind: FRAME_HOST_PLANES,
            width: 0,
            height: 0,
            chroma: CHROMA_444,
            depth: DEPTH_10,
            plane_count: 0,
            planes: [std::ptr::null_mut(); MAX_PLANES],
            strides: [0; MAX_PLANES],
            surfaces: [std::ptr::null_mut(); MAX_SURFACES],
        }
    }
}

/// `lunalux_codec_config`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub chroma: u32,
    pub depth: u32,
    pub bpp_x1000: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    /// Bytes the encoder should aim to fit one coded packet into — the
    /// session's payload boundary, which is a property of the path and not
    /// of the codec (ruling 4). A request, not a guarantee.
    pub packet_boundary: u32,
}

/// `lunalux_codec_v1` — what the one exported symbol returns.
///
/// Every function pointer is `Option<...>` because a plugin is entitled to
/// leave the half it does not implement null, and because a null one
/// arriving where the capability flags promised a function is a load-time
/// refusal rather than a call through address zero.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CodecV1 {
    pub abi_version: u32,
    pub capabilities: u32,
    pub chroma_mask: u32,
    pub depth_mask: u32,
    pub codec_id: *const c_char,
    pub media_subtype: *const c_char,
    pub display_name: *const c_char,
    pub plugin_version: *const c_char,

    pub encoder_create: Option<unsafe extern "C" fn(*const Config) -> *mut c_void>,
    pub encoder_destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub encode_begin: Option<unsafe extern "C" fn(*mut c_void, *const Frame) -> i32>,
    pub encode_take: Option<unsafe extern "C" fn(*mut c_void, u32, *mut u8, usize) -> i32>,

    pub decoder_create: Option<unsafe extern "C" fn(*const Config) -> *mut c_void>,
    pub decoder_destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub decode_packet: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize) -> i32>,
    pub decode_finish: Option<unsafe extern "C" fn(*mut c_void, *mut Frame) -> i32>,

    /// Ruling 6: two typed calls, because C has no common type over two
    /// opaque instance kinds. Rust mirrors both as `*mut c_void` — the
    /// typing is the C side's discipline, and a mirror that invented two
    /// Rust types would only be able to check that it agreed with itself.
    pub encoder_last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    pub decoder_last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    /// Why a create returned NULL — the one failure with no instance to
    /// hang an error off (ruling 6).
    pub create_error: Option<unsafe extern "C" fn() -> *const c_char>,
}

/// The signature of `lunalux_codec_describe_v1`.
pub type DescribeFn = unsafe extern "C" fn() -> *const CodecV1;

/// Turns a plugin's error code into the reason it stands for.
///
/// A code this host does not know is reported as itself rather than
/// flattened into "internal error": a plugin from a future version saying
/// something specific deserves to have that something reach a log.
pub fn error_name(code: i32) -> &'static str {
    match code {
        ERR_NULL_ARG => "a null argument",
        ERR_BAD_HANDLE => "not a live instance handle",
        ERR_UNSUPPORTED => "something this codec did not declare it could do",
        ERR_SHORT_BUFFER => "the buffer offered was too small",
        ERR_RANGE => "an index past the count the plugin reported",
        ERR_SEQUENCE => "called out of order",
        ERR_CORRUPT_PACKET => "a packet that did not parse",
        ERR_NO_MEMORY => "out of memory",
        ERR_BACKEND => "the codec backend refused",
        _ => "an error code this host does not know",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_chroma_and_depth_flags_do_not_collide() {
        assert_eq!(
            CAP_ENCODE | CAP_DECODE | CAP_SURFACE | CAP_HOST_PLANES,
            0b1111
        );
        assert_eq!(CHROMA_444 | CHROMA_420 | CHROMA_422, 0b111);
        assert_eq!(DEPTH_8 | DEPTH_10 | DEPTH_12, 0b111);
    }

    #[test]
    fn chroma_422_is_a_third_bit_and_does_not_disturb_the_other_two() {
        // Ruling 1 is additive: a plugin built against the two-value
        // header still reads its own bits correctly out of a mask that
        // now carries three.
        assert_eq!(CHROMA_444, 1);
        assert_eq!(CHROMA_420, 2);
        assert_eq!(CHROMA_422, 4);
    }

    #[test]
    fn an_unknown_error_code_is_reported_as_unknown_not_as_internal() {
        assert_eq!(
            error_name(ERR_SHORT_BUFFER),
            "the buffer offered was too small"
        );
        assert_eq!(error_name(-99), "an error code this host does not know");
    }

    #[test]
    fn the_describe_symbol_is_a_valid_c_string() {
        assert_eq!(DESCRIBE_SYMBOL.last(), Some(&0));
        assert_eq!(
            std::ffi::CStr::from_bytes_with_nul(DESCRIBE_SYMBOL)
                .unwrap()
                .to_str()
                .unwrap(),
            "lunalux_codec_describe_v1"
        );
    }
}
