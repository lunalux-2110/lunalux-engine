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

/// Planes a frame may carry (`LUNALUX_CODEC_MAX_PLANES`).
pub const MAX_PLANES: usize = 4;

// Capability flags.
pub const CAP_ENCODE: u32 = 1 << 0;
pub const CAP_DECODE: u32 = 1 << 1;
pub const CAP_SURFACE: u32 = 1 << 2;
pub const CAP_HOST_PLANES: u32 = 1 << 3;

// Chroma: a mask in `describe`, a single value in a config.
pub const CHROMA_444: u32 = 1 << 0;
pub const CHROMA_420: u32 = 1 << 1;

// Depth: likewise.
pub const DEPTH_8: u32 = 1 << 0;
pub const DEPTH_10: u32 = 1 << 1;
pub const DEPTH_12: u32 = 1 << 2;

// Errors a plugin returns.
pub const ERR_ARGUMENT: i32 = -1;
pub const ERR_UNSUPPORTED: i32 = -2;
pub const ERR_BUFFER: i32 = -3;
pub const ERR_STATE: i32 = -4;
pub const ERR_INTERNAL: i32 = -5;

// Frame storage kinds.
pub const FRAME_HOST_PLANES: u32 = 0;
pub const FRAME_IOSURFACE: u32 = 1;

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
    pub surface: *mut c_void,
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
            surface: std::ptr::null_mut(),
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
    pub reserved: u32,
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

    pub last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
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
        ERR_ARGUMENT => "a null or nonsensical argument",
        ERR_UNSUPPORTED => "a configuration this codec cannot do",
        ERR_BUFFER => "the buffer offered was too small",
        ERR_STATE => "called out of order",
        ERR_INTERNAL => "the codec itself failed",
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
        assert_eq!(CHROMA_444 | CHROMA_420, 0b11);
        assert_eq!(DEPTH_8 | DEPTH_10 | DEPTH_12, 0b111);
    }

    #[test]
    fn an_unknown_error_code_is_reported_as_unknown_not_as_internal() {
        assert_eq!(error_name(ERR_BUFFER), "the buffer offered was too small");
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
