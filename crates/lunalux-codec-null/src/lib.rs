//! The null codec: an identity "codec" that compresses nothing.
//!
//! It exists so that the codec plugin host can be finished, proved and
//! merged **before any real codec exists** — and it stays afterwards as
//! the ABI's permanent conformance fixture. That second job is the more
//! important one: a host tested only against the one plugin somebody wrote
//! alongside it proves that the two agree, not that either is right. A
//! second, independent implementation of the same contract is the only
//! thing that can tell those apart, and this is it.
//!
//! It is a real `.dylib`, exporting the real symbol, loaded through the
//! real loader with a real `dlopen`. Nothing about the path this takes
//! through the host is a test double.
//!
//! # What it does
//!
//! Encoding copies the frame's bytes and cuts them into packets of
//! [`PACKET_BYTES`]; decoding writes those bytes back where they came
//! from. So a frame that goes out and comes back with no loss is
//! **bit-identical**, which makes it the one codec an end-to-end test can
//! assert exact equality against.
//!
//! ## Two deliberate properties, each testing something real
//!
//! 1. **[`PACKET_BYTES`] is 1500 — deliberately larger than the payload a
//!    1200-byte RTP packet can carry.** C-01 measured PyroWave emitting
//!    1592-byte coded blocks against a 1200-byte request, and ADR 0026
//!    made block continuation mandatory because of it. A fixture whose
//!    packets always fitted would exercise none of that, so this one's
//!    never do.
//! 2. **Missing bytes decode to [`FILL`], every time.** The ABI requires a
//!    decoder to fill what no packet covered *deterministically* — the
//!    same input always giving the same output, never a torn frame and
//!    never whatever the buffer held before. The null codec's version of
//!    "the deterministic fill" is one constant byte, which is the simplest
//!    thing that is checkable: a test can assert the exact bytes a lost
//!    packet produces.
//!
//! # The one test seam
//!
//! [`ABI_VERSION_ENV`] makes `describe` report a different ABI version, so
//! the host's "a version I do not speak is skipped and named" behaviour
//! can be tested against a real library instead of a hypothetical one.
//! It is read once per `describe` call and does nothing else; a plugin
//! that was not a test fixture would not have it.

use std::cell::RefCell;
use std::ffi::{c_char, c_void};

// ---------------------------------------------------------------------
// The ABI, as a plugin author writes it.
//
// Mirrored here from `lunalux_codec.h` rather than imported from the host:
// a plugin must not depend on the host, which is the entire point of
// ADR 0015's boundary. `lunalux-codec-host` has its own mirror, and
// `tests/header_sync.rs` over there proves both agree with the header.
// ---------------------------------------------------------------------

const ABI_VERSION: u32 = 1;
const MAX_PLANES: usize = 4;
const MAX_SURFACES: usize = 3;

const CAP_ENCODE: u32 = 1 << 0;
const CAP_DECODE: u32 = 1 << 1;
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
const CAP_SURFACE: u32 = 1 << 2;
const CAP_HOST_PLANES: u32 = 1 << 3;

const CHROMA_444: u32 = 1 << 0;
const CHROMA_420: u32 = 1 << 1;
const CHROMA_422: u32 = 1 << 2;

const DEPTH_8: u32 = 1 << 0;
const DEPTH_10: u32 = 1 << 1;
const DEPTH_12: u32 = 1 << 2;

const ERR_NULL_ARG: i32 = -1;
const ERR_SHORT_BUFFER: i32 = -4;
const ERR_SEQUENCE: i32 = -6;
const ERR_BACKEND: i32 = -9;

const FRAME_HOST_PLANES: u32 = 0;
/// The ABI's second frame kind. It is a value of the plugin contract on
/// every platform, but IOSurface is Darwin's, so every arm that handles it
/// is gated — and the constant is gated with them rather than left to name
/// a case this build cannot reach.
#[cfg(target_os = "macos")]
const FRAME_IOSURFACE: u32 = 1;

/// Ruling 10's Linux kind: each `surfaces[i]` points at a [`DmabufPlane`].
#[cfg(target_os = "linux")]
const FRAME_DMABUF: u32 = 2;

/// `DRM_FORMAT_MOD_LINEAR`: rows of `pitch` bytes, the one layout a CPU can
/// read through a mapping without knowing a GPU's tiling.
#[cfg(target_os = "linux")]
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// What this fixture takes. **`CAP_SURFACE` on Darwin and Linux**: the
/// surface it reads is an `IOSurface` on Darwin, and on Linux a dma-buf
/// (ruling 10), which it maps with `mmap` rather than importing into a GPU
/// device it does not have (LX-13). That only works for a LINEAR plane,
/// which is what `lunalux-surface` allocates and what LX-13 measured an
/// NVIDIA dma-buf mapping correctly as; any other modifier is refused by
/// name. Before LX-13 the bit was Darwin's alone, and the wall's re-send
/// tests could not run on Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CAPABILITIES: u32 = CAP_ENCODE | CAP_DECODE | CAP_SURFACE | CAP_HOST_PLANES;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const CAPABILITIES: u32 = CAP_ENCODE | CAP_DECODE | CAP_HOST_PLANES;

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

/// `lunalux_codec_dmabuf_plane` (ruling 10): reached through
/// `surfaces[i]`'s `void *`, so it carries its own size.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DmabufPlane {
    pub struct_size: u32,
    /// Borrowed: never closed here.
    pub fd: i32,
    pub offset: u64,
    /// Bytes per row.
    pub pitch: u64,
    pub modifier: u64,
    /// A borrowed `sync_file`, or -1 when the producer's writes are done.
    pub acquire_fence_fd: i32,
    pub reserved: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub chroma: u32,
    pub depth: u32,
    pub bpp_x1000: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub packet_boundary: u32,
}

#[repr(C)]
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

    pub encoder_last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    pub decoder_last_error: Option<unsafe extern "C" fn(*mut c_void) -> *const c_char>,
    pub create_error: Option<unsafe extern "C" fn() -> *const c_char>,
}

// SAFETY: a bag of function pointers and pointers to string literals in
// this library's own read-only data. Nothing is ever mutated through it.
unsafe impl Sync for CodecV1 {}

// ---------------------------------------------------------------------
// Behaviour
// ---------------------------------------------------------------------

/// Bytes of frame data in one null-codec packet.
///
/// 1500 on purpose: bigger than the ~1192 bytes a 1200-byte RTP packet has
/// room for once the -22 payload header is in front of it, so every packet
/// this codec emits exercises block continuation. See the module docs.
pub const PACKET_BYTES: usize = 1500;

/// What a byte no packet covered decodes to.
///
/// 0x80 — mid-scale, and a value that is obviously not real picture data
/// when it shows up in a test failure.
pub const FILL: u8 = 0x80;

/// Bytes of null-codec packet header: a 32-bit offset and a 32-bit
/// length, little-endian.
///
/// A packet has to say where its bytes belong, because the ABI's whole
/// decode contract is that packets may arrive in any order and may not
/// arrive at all. A codec with no such header could not tolerate loss at
/// all, which would make this a fixture for the wrong thing.
pub const PACKET_HEADER_BYTES: usize = 8;

/// Environment variable that overrides the ABI version `describe`
/// reports. A test seam; see the module docs.
pub const ABI_VERSION_ENV: &str = "LUNALUX_NULL_CODEC_ABI_VERSION";

/// Environment variable that narrows the chroma mask `describe` reports to
/// 4:4:4 alone.
///
/// The second test seam, and it exists for **ruling 1's refusal**. The
/// host must decline, by name, a frame whose chroma a plugin did not
/// advertise — and this codec honestly advertises all three, so without a
/// seam there is no way to stand up the one case that matters. A fixture
/// that cannot produce the failure it is meant to prove is not a fixture.
pub const CHROMA_MASK_ENV: &str = "LUNALUX_NULL_CODEC_CHROMA_444_ONLY";

/// Environment variable that makes this codec refuse any frame that is not
/// planar — three host planes, or three per-plane surfaces.
///
/// The third test seam, and it exists for **ruling 8**: RFC 4175 pgroups
/// never cross this boundary, so a frame arriving as one packed plane is a
/// contract violation. An identity codec cannot notice — it copies whatever
/// bytes it is given and would round-trip a packed frame perfectly — which
/// is precisely why the seam is needed: without it, nothing in the gate
/// would fail if the coded sender went back to handing packed frames over.
///
/// Off by default, because a plugin refusing a frame it can in fact handle
/// is not the behaviour to ship; on in the loopback test that asserts the
/// engine's own sender never produces one.
pub const REQUIRE_PLANAR_ENV: &str = "LUNALUX_NULL_CODEC_REQUIRE_PLANAR";

/// Environment variable naming a number of milliseconds every decode
/// `finish` sleeps before it returns.
///
/// The fourth test seam, and it exists for **LX-10**: a receiver whose
/// decoder falls behind must lose whole frames, counted, and never the
/// packets queued behind a decoder that is waiting on a GPU. This codec
/// decodes in microseconds, so without the seam no test could stand up a
/// decoder slower than the stream it is fed. Unset (the default) sleeps
/// not at all.
pub const DECODE_DELAY_ENV: &str = "LUNALUX_NULL_CODEC_DECODE_DELAY_MS";

/// Environment variable naming a number of milliseconds every
/// `encode_begin` sleeps before it returns.
///
/// The fifth test seam, the encoder's twin of [`DECODE_DELAY_ENV`], and it
/// exists for **MV-25**: a frame that reaches a compressed sender with
/// less lead than its encode takes must go out whole in the next slot
/// rather than late in this one. This codec encodes in microseconds, so
/// without the seam no test could stand up an encode as slow as a GPU's.
/// Unset (the default) sleeps not at all.
pub const ENCODE_DELAY_ENV: &str = "LUNALUX_NULL_CODEC_ENCODE_DELAY_MS";

/// Environment variable naming a number of milliseconds the **first**
/// decode `finish` of each instance sleeps before it returns.
///
/// The sixth test seam, and it exists for **LX-15**: a Vulkan decoder's
/// first frame costs 110–200 ms (pipelines built, GPU frames imported)
/// where every later one costs a few, and frames pass the hand-off while
/// it does. The engine warms each decoder before its socket opens, and
/// this is how a test stands up a decoder that needs warming. Unset (the
/// default) sleeps not at all.
pub const FIRST_DECODE_DELAY_ENV: &str = "LUNALUX_NULL_CODEC_FIRST_DECODE_DELAY_MS";

/// Environment variable naming a number of milliseconds every `destroy`
/// of an instance sleeps before it returns.
///
/// The seventh test seam, and it exists for **MV-26**: destroying a Vulkan
/// decoder takes the process's GPU lock and stalls every other decoder
/// still working (LX-15: 23 slow decodes at a wall's close). A wall
/// therefore stops every tile before it destroys any decoder, and this is
/// how a test makes a destroy slow enough to see whether a neighbour was
/// still receiving through it. Unset (the default) sleeps not at all.
pub const DESTROY_DELAY_ENV: &str = "LUNALUX_NULL_CODEC_DESTROY_DELAY_MS";

thread_local! {
    /// The reason the last create failed, for `last_error(NULL)`.
    static GLOBAL_ERROR: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn set_global_error(text: &str) {
    GLOBAL_ERROR.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.clear();
        slot.extend_from_slice(text.as_bytes());
        slot.push(0);
    });
}

/// State common to both instance kinds: somewhere to put an error string
/// that stays valid until the next call.
struct Instance {
    /// The most bytes a frame of this configuration could be, which is
    /// what the buffer is allocated at. See [`Instance::new`].
    capacity: usize,
    /// Bytes in the frame actually being carried, learned from the frame
    /// the host hands over.
    frame_bytes: usize,
    /// The whole frame, encoder-side after `encode_begin`, decoder-side
    /// as packets arrive.
    buffer: Vec<u8>,
    /// Packets the last `encode_begin` produced.
    packets: usize,
    /// True when the decoder's buffer needs clearing to [`FILL`] before
    /// the next packet lands in it.
    needs_clear: bool,
    /// True until the first decode `finish` has returned. See
    /// [`FIRST_DECODE_DELAY_ENV`].
    cold: bool,
    /// NUL-terminated, so `last_error` can hand out a pointer into it.
    error: Vec<u8>,
}

impl Instance {
    /// Allocate for the largest frame this configuration's geometry could
    /// produce.
    ///
    /// **An identity codec sizes its frame from the frame it is handed,
    /// not from its configuration**, and that is a deliberate choice worth
    /// stating because it exposes a real gap in the v1 ABI: `chroma` is
    /// one bit, 4:4:4 or 4:2:0, which is what PyroWave's bitstream
    /// carries — but this engine's wire format is **4:2:2**, and there is
    /// no way in v1 to label a frame as that. A codec that computed frame
    /// bytes from `config.chroma` would refuse every wire-native frame
    /// this engine has. This one does not have to care, and does not: it
    /// copies whatever the planes cover.
    ///
    /// The configuration still bounds it. Six bytes a pixel is 4:4:4 at
    /// twelve bits, the largest thing v1 can describe, so a frame larger
    /// than that is refused rather than grown into — the ceiling is
    /// chosen, not discovered.
    fn new(config: &Config) -> Option<Self> {
        let pixels = (config.width as usize).checked_mul(config.height as usize)?;
        let capacity = pixels.checked_mul(6)?;
        if capacity == 0 {
            return None;
        }
        Some(Self {
            capacity,
            frame_bytes: 0,
            buffer: vec![FILL; capacity],
            packets: 0,
            needs_clear: true,
            cold: true,
            error: b"no error\0".to_vec(),
        })
    }

    fn fail(&mut self, text: &str, code: i32) -> i32 {
        self.error.clear();
        self.error.extend_from_slice(text.as_bytes());
        self.error.push(0);
        code
    }

    fn ok(&mut self) {
        self.error.clear();
        self.error.extend_from_slice(b"no error\0");
    }
}

/// Bytes a frame's planes cover: `stride × height` each, concatenated.
///
/// # Safety
///
/// `frame` must be a valid `Frame` whose plane pointers address at least
/// that many bytes.
unsafe fn plane_bytes(frame: &Frame) -> usize {
    let mut total = 0usize;
    for i in 0..(frame.plane_count as usize).min(MAX_PLANES) {
        total = total.saturating_add(frame.strides[i].saturating_mul(frame.height as usize));
    }
    total
}

/// Whether a frame is planar: three host planes, or three surfaces.
///
/// See [`REQUIRE_PLANAR_ENV`]. Ruling 8's shape, checked by the fixture so
/// that a regression in the host is a failing test rather than a silently
/// successful round trip.
fn is_planar(frame: &Frame) -> bool {
    match frame.kind {
        FRAME_HOST_PLANES => frame.plane_count == 3,
        #[cfg(target_os = "macos")]
        FRAME_IOSURFACE => frame.surfaces.iter().all(|s| !s.is_null()),
        #[cfg(target_os = "linux")]
        FRAME_DMABUF => frame.surfaces.iter().all(|s| !s.is_null()),
        _ => false,
    }
}

fn planar_required() -> bool {
    std::env::var_os(REQUIRE_PLANAR_ENV).is_some()
}

/// See [`DECODE_DELAY_ENV`].
fn decode_delay() -> Option<std::time::Duration> {
    delay_from(DECODE_DELAY_ENV)
}

/// See [`FIRST_DECODE_DELAY_ENV`].
fn first_decode_delay() -> Option<std::time::Duration> {
    delay_from(FIRST_DECODE_DELAY_ENV)
}

/// See [`DESTROY_DELAY_ENV`].
fn destroy_delay() -> Option<std::time::Duration> {
    delay_from(DESTROY_DELAY_ENV)
}

/// See [`ENCODE_DELAY_ENV`].
fn encode_delay() -> Option<std::time::Duration> {
    delay_from(ENCODE_DELAY_ENV)
}

fn delay_from(name: &str) -> Option<std::time::Duration> {
    let ms: u64 = std::env::var(name).ok()?.trim().parse().ok()?;
    Some(std::time::Duration::from_millis(ms))
}

/// Bytes a frame covers, in whichever storage it is.
///
/// # Safety
///
/// `frame` must be valid per the ABI.
unsafe fn frame_bytes_of(frame: &Frame) -> Option<usize> {
    let bytes = match frame.kind {
        FRAME_HOST_PLANES => {
            if frame.plane_count == 0 || frame.plane_count as usize > MAX_PLANES {
                return None;
            }
            // SAFETY: the caller's contract.
            unsafe { plane_bytes(frame) }
        }
        #[cfg(target_os = "macos")]
        FRAME_IOSURFACE => {
            // **Every** surface, not just the first. Ruling 5 made
            // platform surfaces per-plane, and since ruling 8 the coded
            // path actually hands over three: reading `surfaces[0]` alone
            // would size a frame from its Y plane and silently drop
            // chroma. That is what this fixture exists to catch in a
            // plugin, so it had better not do it itself.
            let mut total = 0usize;
            for handle in frame.surfaces {
                let Some(ptr) = std::ptr::NonNull::new(handle) else {
                    continue;
                };
                // SAFETY: the ABI says this is a live IOSurfaceRef
                // borrowed for the call; `from_raw` retains and the
                // handle releases when it drops.
                let surface = unsafe { lunalux_surface::Surface::from_raw(ptr) };
                total = total.saturating_add(surface.len());
            }
            total
        }
        #[cfg(target_os = "linux")]
        FRAME_DMABUF => dmabuf::planes(frame)
            .map(|(_, row, rows)| row.saturating_mul(rows))
            .sum(),
        _ => return None,
    };
    (bytes > 0).then_some(bytes)
}

/// Copies a frame's pixels out, into `out`, from whichever storage it is
/// in. Returns false if the frame is unusable.
///
/// # Safety
///
/// `frame` must be valid per the ABI.
unsafe fn read_frame(frame: &Frame, out: &mut [u8]) -> bool {
    match frame.kind {
        FRAME_HOST_PLANES => {
            if frame.plane_count == 0 || frame.plane_count as usize > MAX_PLANES {
                return false;
            }
            let mut written = 0usize;
            for i in 0..frame.plane_count as usize {
                let bytes = frame.strides[i].saturating_mul(frame.height as usize);
                if frame.planes[i].is_null() || written + bytes > out.len() {
                    return false;
                }
                // SAFETY: the caller's contract — a valid plane pointer
                // over `stride × height` bytes.
                let plane = unsafe { std::slice::from_raw_parts(frame.planes[i], bytes) };
                out[written..written + bytes].copy_from_slice(plane);
                written += bytes;
            }
            true
        }
        #[cfg(target_os = "macos")]
        FRAME_IOSURFACE => {
            // Plane after plane, in order, exactly as the host-planes arm
            // above concatenates them — so a frame that arrives as three
            // surfaces and leaves as three host planes is the same bytes.
            let mut written = 0usize;
            for handle in frame.surfaces {
                let Some(ptr) = std::ptr::NonNull::new(handle) else {
                    continue;
                };
                // SAFETY: the ABI says this is a live IOSurfaceRef
                // borrowed for the call; `from_raw` retains, and the
                // `Surface` releases when it drops.
                let surface = unsafe { lunalux_surface::Surface::from_raw(ptr) };
                let Ok(map) = surface.map() else {
                    return false;
                };
                if written + map.len() > out.len() {
                    return false;
                }
                out[written..written + map.len()].copy_from_slice(&map);
                written += map.len();
            }
            written == out.len()
        }
        #[cfg(target_os = "linux")]
        FRAME_DMABUF => {
            // Plane after plane, tightly packed rows — exactly the bytes the
            // host-planes arm concatenates for the same frame.
            let mut written = 0usize;
            for (plane, row, rows) in dmabuf::planes(frame) {
                let bytes = row.saturating_mul(rows);
                if written + bytes > out.len() {
                    return false;
                }
                // SAFETY: the ABI's contract — a live plane borrowed for
                // the call, covering `rows` rows of `pitch` from `offset`.
                if unsafe { dmabuf::copy_out(plane, row, rows, &mut out[written..written + bytes]) }
                    .is_err()
                {
                    return false;
                }
                written += bytes;
            }
            written == out.len()
        }
        _ => false,
    }
}

/// Writes decoded pixels into a host frame.
///
/// # Safety
///
/// `frame` must be valid per the ABI and writable.
unsafe fn write_frame(frame: &mut Frame, src: &[u8]) -> bool {
    match frame.kind {
        FRAME_HOST_PLANES => {
            if frame.plane_count == 0 || frame.plane_count as usize > MAX_PLANES {
                return false;
            }
            let mut read = 0usize;
            for i in 0..frame.plane_count as usize {
                let bytes = frame.strides[i].saturating_mul(frame.height as usize);
                if frame.planes[i].is_null() || read + bytes > src.len() {
                    return false;
                }
                // SAFETY: the caller's contract — a valid, writable plane
                // over `stride × height` bytes.
                let plane = unsafe { std::slice::from_raw_parts_mut(frame.planes[i], bytes) };
                plane.copy_from_slice(&src[read..read + bytes]);
                read += bytes;
            }
            true
        }
        #[cfg(target_os = "macos")]
        FRAME_IOSURFACE => {
            // The inverse of `read_frame`'s arm, plane for plane.
            let mut read = 0usize;
            for handle in frame.surfaces {
                let Some(ptr) = std::ptr::NonNull::new(handle) else {
                    continue;
                };
                // SAFETY: as in `read_frame`.
                let mut surface = unsafe { lunalux_surface::Surface::from_raw(ptr) };
                let Ok(mut map) = surface.map_mut() else {
                    return false;
                };
                if read + map.len() > src.len() {
                    return false;
                }
                let len = map.len();
                map.copy_from_slice(&src[read..read + len]);
                read += len;
            }
            read == src.len()
        }
        #[cfg(target_os = "linux")]
        FRAME_DMABUF => {
            // The inverse of `read_frame`'s arm, plane for plane.
            let mut read = 0usize;
            for (plane, row, rows) in dmabuf::planes(frame) {
                let bytes = row.saturating_mul(rows);
                if read + bytes > src.len() {
                    return false;
                }
                // SAFETY: as in `read_frame`, and the plane is writable.
                if unsafe { dmabuf::copy_in(plane, row, rows, &src[read..read + bytes]) }.is_err() {
                    return false;
                }
                read += bytes;
            }
            read == src.len()
        }
        _ => false,
    }
}

/// Reading and writing a dma-buf plane with the CPU (LX-13).
///
/// The fixture has no GPU device to import a plane into, and does not need
/// one: a LINEAR dma-buf is `pitch`-byte rows, and the kernel maps it for
/// the CPU. `DMA_BUF_IOCTL_SYNC` brackets each access, as the dma-buf
/// documentation requires of a CPU reader or writer, so the exporter's
/// caches are made coherent around it.
#[cfg(target_os = "linux")]
mod dmabuf {
    use super::{DmabufPlane, Frame, CHROMA_420, CHROMA_422, DEPTH_8, DRM_FORMAT_MOD_LINEAR};
    use std::ffi::c_void;

    /// `_IOW('b', 0, struct dma_buf_sync)`.
    const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
    const DMA_BUF_SYNC_READ: u64 = 1;
    const DMA_BUF_SYNC_WRITE: u64 = 2;
    const DMA_BUF_SYNC_START: u64 = 0;
    const DMA_BUF_SYNC_END: u64 = 4;

    /// Each plane of a planar frame with its tight row bytes and rows.
    ///
    /// A dma-buf plane carries only a pitch, so the geometry comes from the
    /// frame: plane 0 is luma at full size, planes 1 and 2 are chroma,
    /// halved across for 4:2:2 and 4:2:0 and down for 4:2:0; a sample is
    /// one byte at 8 bits and two above.
    pub(super) fn planes(frame: &Frame) -> impl Iterator<Item = (&DmabufPlane, usize, usize)> + '_ {
        let sample = if frame.depth == DEPTH_8 { 1 } else { 2 };
        let (width, height) = (frame.width as usize, frame.height as usize);
        frame
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, handle)| !handle.is_null())
            .map(move |(i, handle)| {
                let (w, h) = match (i, frame.chroma) {
                    (0, _) => (width, height),
                    (_, CHROMA_422) => (width.div_ceil(2), height),
                    (_, CHROMA_420) => (width.div_ceil(2), height.div_ceil(2)),
                    _ => (width, height),
                };
                // SAFETY: the ABI says a dma-buf frame's non-null
                // `surfaces[i]` points at a live `DmabufPlane`.
                let plane = unsafe { &*(*handle as *const DmabufPlane) };
                (plane, w * sample, h)
            })
    }

    /// A plane mapped for the call, synced on the way in and out.
    struct Mapped {
        ptr: *mut c_void,
        len: usize,
        fd: i32,
        sync: u64,
    }

    impl Mapped {
        /// # Safety
        ///
        /// `plane` must describe a live dma-buf covering `rows` rows of
        /// `pitch` bytes from `offset`.
        unsafe fn new(plane: &DmabufPlane, rows: usize, write: bool) -> Result<Self, ()> {
            if (plane.struct_size as usize) < std::mem::size_of::<DmabufPlane>()
                || plane.modifier != DRM_FORMAT_MOD_LINEAR
                || plane.fd < 0
            {
                return Err(());
            }
            if plane.acquire_fence_fd >= 0 {
                // A `sync_file` is readable once its fence has signalled.
                let mut poll = libc::pollfd {
                    fd: plane.acquire_fence_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                if unsafe { libc::poll(&mut poll, 1, 1000) } != 1 {
                    return Err(());
                }
            }
            let len = (plane.offset as usize)
                .checked_add((plane.pitch as usize).checked_mul(rows).ok_or(())?)
                .ok_or(())?;
            let prot = if write {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                libc::PROT_READ
            };
            // SAFETY: mapping a descriptor the caller vouches for, from 0 so
            // the offset need not be page-aligned.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    prot,
                    libc::MAP_SHARED,
                    plane.fd,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(());
            }
            let sync = if write {
                DMA_BUF_SYNC_WRITE
            } else {
                DMA_BUF_SYNC_READ
            };
            let mapped = Self {
                ptr,
                len,
                fd: plane.fd,
                sync,
            };
            mapped.sync(DMA_BUF_SYNC_START)?;
            Ok(mapped)
        }

        fn sync(&self, when: u64) -> Result<(), ()> {
            let flags: u64 = when | self.sync;
            // SAFETY: `struct dma_buf_sync` is one u64.
            let rc = unsafe { libc::ioctl(self.fd, DMA_BUF_IOCTL_SYNC, &flags) };
            if rc == 0 {
                Ok(())
            } else {
                Err(())
            }
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            let _ = self.sync(DMA_BUF_SYNC_END);
            // SAFETY: the mapping `new` made.
            unsafe { libc::munmap(self.ptr, self.len) };
        }
    }

    /// Copy `rows` rows of `row` bytes out of the plane, tightly packed.
    ///
    /// # Safety
    ///
    /// As [`Mapped::new`].
    pub(super) unsafe fn copy_out(
        plane: &DmabufPlane,
        row: usize,
        rows: usize,
        out: &mut [u8],
    ) -> Result<(), ()> {
        if row > plane.pitch as usize || out.len() < row * rows {
            return Err(());
        }
        // SAFETY: the caller's contract.
        let mapped = unsafe { Mapped::new(plane, rows, false) }?;
        // SAFETY: `len` bytes were mapped readable.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.ptr as *const u8, mapped.len) };
        for y in 0..rows {
            let from = plane.offset as usize + y * plane.pitch as usize;
            out[y * row..(y + 1) * row].copy_from_slice(&bytes[from..from + row]);
        }
        Ok(())
    }

    /// Copy tightly packed rows into the plane.
    ///
    /// # Safety
    ///
    /// As [`Mapped::new`], and the plane is writable.
    pub(super) unsafe fn copy_in(
        plane: &DmabufPlane,
        row: usize,
        rows: usize,
        src: &[u8],
    ) -> Result<(), ()> {
        if row > plane.pitch as usize || src.len() < row * rows {
            return Err(());
        }
        // SAFETY: the caller's contract.
        let mapped = unsafe { Mapped::new(plane, rows, true) }?;
        // SAFETY: `len` bytes were mapped writable.
        let bytes = unsafe { std::slice::from_raw_parts_mut(mapped.ptr as *mut u8, mapped.len) };
        for y in 0..rows {
            let to = plane.offset as usize + y * plane.pitch as usize;
            bytes[to..to + row].copy_from_slice(&src[y * row..(y + 1) * row]);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------

/// # Safety
///
/// `config` must be a valid pointer to a `Config`, or null.
unsafe extern "C" fn create(config: *const Config) -> *mut c_void {
    let Some(config) = (unsafe { config.as_ref() }) else {
        set_global_error("null config");
        return std::ptr::null_mut();
    };
    match Instance::new(config) {
        Some(instance) => Box::into_raw(Box::new(instance)).cast(),
        None => {
            set_global_error("a frame of no bytes, or a geometry that overflows");
            std::ptr::null_mut()
        }
    }
}

/// # Safety
///
/// `instance` must be null, or a pointer from [`create`] not yet
/// destroyed.
unsafe extern "C" fn destroy(instance: *mut c_void) {
    if instance.is_null() {
        // The ABI requires destroy to tolerate null as a no-op.
        return;
    }
    if let Some(delay) = destroy_delay() {
        std::thread::sleep(delay);
    }
    // SAFETY: the caller's contract — our own `Box`, handed back once.
    drop(unsafe { Box::from_raw(instance.cast::<Instance>()) });
}

/// # Safety
///
/// `instance` must be a live instance; `frame` a valid frame.
unsafe extern "C" fn encode_begin(instance: *mut c_void, frame: *const Frame) -> i32 {
    let Some(state) = (unsafe { instance.cast::<Instance>().as_mut() }) else {
        return ERR_NULL_ARG;
    };
    let Some(frame) = (unsafe { frame.as_ref() }) else {
        return state.fail("null frame", ERR_NULL_ARG);
    };
    if planar_required() && !is_planar(frame) {
        let text = format!(
            "frame is not planar: kind {} with {} host planes. Ruling 8 says pgroups never \
             cross this boundary",
            frame.kind, frame.plane_count
        );
        return state.fail(&text, ERR_NULL_ARG);
    }
    // SAFETY: a valid frame per the caller's contract.
    let bytes = match unsafe { frame_bytes_of(frame) } {
        Some(bytes) => bytes,
        None => return state.fail("a frame with no readable bytes", ERR_NULL_ARG),
    };
    if bytes > state.capacity {
        let text = format!(
            "frame is {bytes} bytes; this configuration's ceiling is {}",
            state.capacity
        );
        return state.fail(&text, ERR_NULL_ARG);
    }
    state.frame_bytes = bytes;
    // SAFETY: a valid frame; the slice is exactly `bytes` long.
    if !unsafe { read_frame(frame, &mut state.buffer[..bytes]) } {
        return state.fail(
            "could not read the frame this codec was handed",
            ERR_NULL_ARG,
        );
    }
    state.packets = bytes.div_ceil(PACKET_BYTES);
    if let Some(delay) = encode_delay() {
        std::thread::sleep(delay);
    }
    state.ok();
    state.packets as i32
}

/// # Safety
///
/// `instance` must be a live instance; `buf` must address `cap` bytes.
unsafe extern "C" fn encode_take(
    instance: *mut c_void,
    index: u32,
    buf: *mut u8,
    cap: usize,
) -> i32 {
    let Some(state) = (unsafe { instance.cast::<Instance>().as_mut() }) else {
        return ERR_NULL_ARG;
    };
    if buf.is_null() {
        return state.fail("null packet buffer", ERR_NULL_ARG);
    }
    if state.packets == 0 {
        return state.fail("encode_take before encode_begin", ERR_SEQUENCE);
    }
    if index as usize >= state.packets {
        let text = format!("packet {index} of {}", state.packets);
        return state.fail(&text, ERR_SEQUENCE);
    }

    let offset = index as usize * PACKET_BYTES;
    let len = PACKET_BYTES.min(state.frame_bytes - offset);
    let needed = PACKET_HEADER_BYTES + len;
    if cap < needed {
        // The host may retry the same index with a bigger buffer, which
        // is exactly what the ABI says ERR_SHORT_BUFFER means.
        let text = format!("packet {index} is {needed} bytes and the buffer holds {cap}");
        return state.fail(&text, ERR_SHORT_BUFFER);
    }

    // SAFETY: `buf` addresses `cap` bytes and `needed <= cap`.
    let out = unsafe { std::slice::from_raw_parts_mut(buf, needed) };
    out[0..4].copy_from_slice(&(offset as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    out[PACKET_HEADER_BYTES..].copy_from_slice(&state.buffer[offset..offset + len]);
    state.ok();
    needed as i32
}

/// # Safety
///
/// `instance` must be a live instance; `buf` must address `len` bytes.
unsafe extern "C" fn decode_packet(instance: *mut c_void, buf: *const u8, len: usize) -> i32 {
    let Some(state) = (unsafe { instance.cast::<Instance>().as_mut() }) else {
        return ERR_NULL_ARG;
    };
    if buf.is_null() {
        return state.fail("null packet", ERR_NULL_ARG);
    }
    if len < PACKET_HEADER_BYTES {
        let text =
            format!("a packet of {len} bytes cannot carry an {PACKET_HEADER_BYTES}-byte header");
        return state.fail(&text, ERR_NULL_ARG);
    }
    // SAFETY: the caller's contract — `buf` addresses `len` bytes.
    let packet = unsafe { std::slice::from_raw_parts(buf, len) };
    let offset = u32::from_le_bytes([packet[0], packet[1], packet[2], packet[3]]) as usize;
    let declared = u32::from_le_bytes([packet[4], packet[5], packet[6], packet[7]]) as usize;
    let body = &packet[PACKET_HEADER_BYTES..];
    if declared != body.len() {
        let text = format!(
            "packet declares {declared} bytes and carries {}",
            body.len()
        );
        return state.fail(&text, ERR_NULL_ARG);
    }
    if offset + declared > state.capacity {
        let text = format!(
            "packet covers bytes {offset}..{} of a frame whose ceiling is {}",
            offset + declared,
            state.capacity
        );
        return state.fail(&text, ERR_NULL_ARG);
    }

    // The deterministic fill: everything starts as FILL, and only what
    // actually arrived overwrites it. A byte no packet covered is FILL, on
    // every run, whatever the buffer held before.
    if state.needs_clear {
        state.buffer.fill(FILL);
        state.needs_clear = false;
    }
    state.buffer[offset..offset + declared].copy_from_slice(body);
    state.ok();
    0
}

/// # Safety
///
/// `instance` must be a live instance; `frame_out` a valid writable frame.
unsafe extern "C" fn decode_finish(instance: *mut c_void, frame_out: *mut Frame) -> i32 {
    let Some(state) = (unsafe { instance.cast::<Instance>().as_mut() }) else {
        return ERR_NULL_ARG;
    };
    let Some(frame) = (unsafe { frame_out.as_mut() }) else {
        return state.fail("null output frame", ERR_NULL_ARG);
    };
    if planar_required() && !is_planar(frame) {
        let text = format!(
            "output frame is not planar: kind {} with {} host planes. Ruling 8 says pgroups \
             never cross this boundary",
            frame.kind, frame.plane_count
        );
        return state.fail(&text, ERR_NULL_ARG);
    }
    if state.needs_clear {
        // Not one packet arrived. The contract still holds: a whole frame
        // of the deterministic fill, not a stall and not the last frame
        // showing through.
        state.buffer.fill(FILL);
    }
    // SAFETY: a valid frame per the caller's contract.
    let bytes = match unsafe { frame_bytes_of(frame) } {
        Some(bytes) => bytes,
        None => return state.fail("an output frame with no writable bytes", ERR_NULL_ARG),
    };
    if bytes > state.capacity {
        let text = format!(
            "output frame is {bytes} bytes; this configuration's ceiling is {}",
            state.capacity
        );
        return state.fail(&text, ERR_NULL_ARG);
    }
    state.frame_bytes = bytes;
    // SAFETY: a valid writable frame; the slice is exactly `bytes` long.
    if !unsafe { write_frame(frame, &state.buffer[..bytes]) } {
        return state.fail(
            "could not write the frame this codec was handed",
            ERR_BACKEND,
        );
    }
    state.needs_clear = true;
    if std::mem::take(&mut state.cold) {
        if let Some(delay) = first_decode_delay() {
            std::thread::sleep(delay);
        }
    }
    if let Some(delay) = decode_delay() {
        std::thread::sleep(delay);
    }
    state.ok();
    0
}

/// # Safety
///
/// `instance` must be null or a live instance.
///
/// Ruling 6 splits this into two typed calls on the C side. Both kinds of
/// instance are the same `Instance` here — an identity codec's encoder and
/// decoder differ only in which direction bytes move — so both function
/// pointers address this one body, which is honest rather than lazy: the
/// typing exists so a *caller* cannot pass the wrong instance kind, and
/// this codec has only one.
unsafe extern "C" fn last_error(instance: *mut c_void) -> *const c_char {
    if instance.is_null() {
        // Not the create failure path any more (that is `create_error`),
        // but a null instance still has to answer with a string rather
        // than a null pointer: the ABI says `last_error` never returns
        // NULL, and a host that got one here would be reading address
        // zero while trying to report someone else's bug.
        return c"not a live instance handle".as_ptr();
    }
    // SAFETY: the caller's contract — a live instance.
    let state = unsafe { &*instance.cast::<Instance>() };
    state.error.as_ptr().cast()
}

/// Why the last `create` returned NULL (ruling 6).
///
/// # Safety
///
/// Takes nothing; returns a pointer valid until the next create.
unsafe extern "C" fn create_error() -> *const c_char {
    GLOBAL_ERROR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_empty() {
            slot.extend_from_slice(b"no error\0");
        }
        slot.as_ptr().cast()
    })
}

const CODEC_ID: &[u8] = b"null\0";
const MEDIA_SUBTYPE: &[u8] = b"lunalux-null\0";
const DISPLAY_NAME: &[u8] = b"LunaLux null codec (identity)\0";
const PLUGIN_VERSION: &[u8] = b"1.0.0\0";

/// The struct `describe` hands back, in this library's static data exactly
/// as the ABI requires.
static DESCRIPTION: CodecV1 = CodecV1 {
    abi_version: ABI_VERSION,
    capabilities: CAPABILITIES,
    // An identity codec genuinely does not care what the bytes mean, so
    // declaring everything is honest rather than generous — and since
    // ruling 1 that includes **4:2:2**, which is what this engine's frames
    // actually are. Without the 422 bit the host's ruled per-frame refusal
    // would decline every wire-native frame, and the conformance suite
    // would be testing the refusal rather than the path.
    chroma_mask: CHROMA_444 | CHROMA_420 | CHROMA_422,
    depth_mask: DEPTH_8 | DEPTH_10 | DEPTH_12,
    codec_id: CODEC_ID.as_ptr().cast(),
    media_subtype: MEDIA_SUBTYPE.as_ptr().cast(),
    display_name: DISPLAY_NAME.as_ptr().cast(),
    plugin_version: PLUGIN_VERSION.as_ptr().cast(),

    encoder_create: Some(create),
    encoder_destroy: Some(destroy),
    encode_begin: Some(encode_begin),
    encode_take: Some(encode_take),

    decoder_create: Some(create),
    decoder_destroy: Some(destroy),
    decode_packet: Some(decode_packet),
    decode_finish: Some(decode_finish),

    encoder_last_error: Some(last_error),
    decoder_last_error: Some(last_error),
    create_error: Some(create_error),
};

/// The same description with a version this host does not speak, for the
/// test seam. See [`ABI_VERSION_ENV`].
static WRONG_VERSION: CodecV1 = CodecV1 {
    abi_version: 0xDEAD,
    ..copy_of_description()
};

/// The same description claiming 4:4:4 and nothing else, for the refusal
/// seam. See [`CHROMA_MASK_ENV`].
static CHROMA_444_ONLY: CodecV1 = CodecV1 {
    chroma_mask: CHROMA_444,
    ..copy_of_description()
};

/// `Clone` is not const, and `CodecV1` holds raw pointers, so the second
/// static is built by a const fn rather than by `..DESCRIPTION`.
const fn copy_of_description() -> CodecV1 {
    CodecV1 {
        abi_version: ABI_VERSION,
        capabilities: CAPABILITIES,
        chroma_mask: CHROMA_444 | CHROMA_420 | CHROMA_422,
        depth_mask: DEPTH_8 | DEPTH_10 | DEPTH_12,
        codec_id: CODEC_ID.as_ptr().cast(),
        media_subtype: MEDIA_SUBTYPE.as_ptr().cast(),
        display_name: DISPLAY_NAME.as_ptr().cast(),
        plugin_version: PLUGIN_VERSION.as_ptr().cast(),
        encoder_create: Some(create),
        encoder_destroy: Some(destroy),
        encode_begin: Some(encode_begin),
        encode_take: Some(encode_take),
        decoder_create: Some(create),
        decoder_destroy: Some(destroy),
        decode_packet: Some(decode_packet),
        decode_finish: Some(decode_finish),
        encoder_last_error: Some(last_error),
        decoder_last_error: Some(last_error),
        create_error: Some(create_error),
    }
}

/// The one exported symbol, per `lunalux_codec.h`.
///
/// # Safety
///
/// Takes nothing and returns a pointer to static data that lives as long
/// as this library is loaded, which is the whole of the ABI's contract for
/// it.
#[no_mangle]
pub unsafe extern "C" fn lunalux_codec_describe_v1() -> *const CodecV1 {
    if std::env::var_os(ABI_VERSION_ENV).is_some() {
        return &WRONG_VERSION;
    }
    if std::env::var_os(CHROMA_MASK_ENV).is_some() {
        return &CHROMA_444_ONLY;
    }
    &DESCRIPTION
}
