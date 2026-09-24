//! The receiver half of the C ABI: open from an SDP string, take the newest
//! frame, close.
//!
//! This is the whole seam the O-01 spike proved, and deliberately no more
//! of it. Two existing design choices do most of the work:
//! `ReceiverConfig::from_stream_description` means a receiver's *entire*
//! configuration is an SDP string — which is exactly what an OBS properties
//! panel holds — and `FrameReceiver::try_recv_latest` is already
//! newest-wins, which is what a source wants when its tick and the stream
//! disagree.
//!
//! # The ownership contract, which is the one thing a caller can get wrong
//!
//! A delivered frame is a pooled buffer. The pool cannot recycle it while C
//! is reading it, and C cannot be handed a Rust type by value, so
//! [`lunalux_receiver_try_recv_latest`] parks the frame behind a
//! `Box::into_raw` **token** and gives C a `(data, len)` window into it.
//! [`lunalux_video_frame_release`] takes the token back and drops it,
//! returning the buffer to the pool. That is `malloc`/`free`'s contract and
//! it has `malloc`/`free`'s failure mode: a lost token is a pool buffer
//! that never comes back, and a session whose pool empties stops assembling
//! frames (counted as `frames_dropped_no_buffer`, never a silent stall).
//! Every acquired frame is released exactly once — that is the invariant a
//! consumer's review must check.
//!
//! # Nothing here takes the engine lock
//!
//! [`lunalux_receiver_try_recv_latest`] touches only the session's delivery
//! queue, which is its own `Mutex` inside `lunalux-stream` and is never
//! held across anything slow. An OBS video-thread tick therefore cannot
//! block behind the UI thread opening or closing a receiver — which
//! matters, because a plugin that blocks the video thread stalls OBS's
//! whole pipeline.

use std::ffi::{c_char, c_void, CStr, CString};
use std::str::FromStr;

use lunalux_net::InterfaceSelector;
use lunalux_stream::{Receiver, SessionId, VideoFrame};
use st2110_core::format::{Colorimetry, ScanMode};

use crate::engine::{into_token, lock, null_arg, LlEngine, SharedEngine};
use crate::error::{
    clear_error, set_error, LL_AGAIN, LL_ERR_CONFIG, LL_ERR_OPEN, LL_ERR_PANIC, LL_ERR_SDP, LL_OK,
};
use crate::guard;

/// An opaque receiver handle, as C sees it.
///
/// Not `repr(C)`, for the same reason as [`LlEngine`]: C holds the pointer
/// and nothing else.
pub struct LlReceiver {
    /// Kept so [`lunalux_receiver_free`] can stop this handle's session,
    /// and so the `Engine` outlives every handle cut from it.
    engine: SharedEngine,
    session: SessionId,
    receiver: Receiver,
    /// Read off the `ReceiverConfig` at open and kept here rather than
    /// asked of the engine later: `Receiver` has no `config()` accessor,
    /// and adding one to `lunalux-stream` to serve this one consumer is
    /// exactly the engine-surface growth the brief asks us not to do.
    info: LlStreamInfo,
}

/// What the stream says it is, read once from the SDP at open.
///
/// Session-constant, so the plugin reads it once rather than off every
/// frame. [`colorimetry`](Self::colorimetry) and
/// [`interlaced`](Self::interlaced) are here because a host must not guess
/// either: labelling BT.601 pixels as BT.709 is a silent colour error, and
/// treating two interlaced fields as a progressive frame is a silent
/// geometry one.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlStreamInfo {
    /// Picture width in pixels, as declared.
    pub width: u32,
    /// Picture height in pixels (the *frame* height, both fields, for an
    /// interlaced stream).
    pub height: u32,
    /// Declared frame rate, exact (`60000/1001`, never `60/1`). Carried for
    /// reporting only: the wire's timestamps are the authority.
    pub fps_num: u32,
    /// Denominator of the declared frame rate; `1001` for the fractional
    /// rates, never rounded away.
    pub fps_den: u32,
    /// Bytes in one whole wire-native frame.
    pub frame_bytes: usize,
    /// The colorimetry the SDP declared. A host must read this rather than
    /// assume BT.709, and say so or refuse when it cannot honour it.
    pub colorimetry: LlColorimetry,
    /// Non-zero if the stream is field-based (`interlace`, or `interlace` +
    /// `segmented`). A host that only understands progressive frames should
    /// decline such a stream with a message, not display it.
    pub interlaced: i32,
}

/// The SDP's declared colorimetry, as a value C can switch on.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlColorimetry {
    /// The SDP named none. Treat as unknown, not as a default.
    Unspecified = 0,
    /// ITU-R BT.601 — standard definition.
    Bt601 = 1,
    /// ITU-R BT.709 — the high-definition default, and what almost every
    /// 2110 device on a normal plant emits.
    Bt709 = 2,
    /// ITU-R BT.2020 — wide gamut, SDR transfer.
    Bt2020 = 3,
    /// ITU-R BT.2100 — wide gamut, HDR transfer (PQ or HLG).
    Bt2100 = 4,
}

impl From<Colorimetry> for LlColorimetry {
    fn from(value: Colorimetry) -> Self {
        match value {
            Colorimetry::Bt601 => LlColorimetry::Bt601,
            Colorimetry::Bt709 => LlColorimetry::Bt709,
            Colorimetry::Bt2020 => LlColorimetry::Bt2020,
            Colorimetry::Bt2100 => LlColorimetry::Bt2100,
            Colorimetry::Unspecified => LlColorimetry::Unspecified,
        }
    }
}

/// One delivered frame, and the token that owns it.
///
/// `data` is wire-native ST 2110-20 pixels — 4:2:2 10-bit RFC 4175 pixel
/// groups, `height * row_bytes` of them — and is valid until
/// [`lunalux_video_frame_release`].
#[repr(C)]
#[derive(Debug)]
pub struct LlVideoFrame {
    /// The frame's wire-native bytes. Valid until release; never null on
    /// an [`LL_OK`] return.
    pub data: *const u8,
    /// Bytes behind `data`, which is `height * row_bytes`.
    pub len: usize,
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Bytes per packed scan row, which is *not* `len / height` rounded any
    /// particular way — read it rather than deriving it.
    pub row_bytes: usize,
    /// The RTP timestamp (90 kHz) every packet of this frame carried.
    pub rtp_time: u32,
    /// When the frame started arriving, nanoseconds on the engine's
    /// timebase — the receive stamp of its first packet. Signed because
    /// `MediaTime` is: a free-running timebase's origin is arbitrary, and
    /// only differences between two of these mean anything.
    pub arrival_ns: i64,
    /// Non-zero if reassembly found holes. The frame is still delivered:
    /// frame-model.md's rule is that damage is flagged, never silently
    /// dropped and never silently passed off as whole.
    pub incomplete: i32,
    /// Packets provably missing, zero for a complete frame.
    pub missing_packets: u32,
    /// Frames the session assembled before this one. A jump is real loss,
    /// readable without consulting the counters.
    pub index: u64,
    /// Opaque; hand it back to [`lunalux_video_frame_release`] exactly once.
    pub token: *mut c_void,
}

impl LlVideoFrame {
    /// The all-null value, which is what a failed or empty `try_recv` must
    /// leave behind: a caller that ignores the return code still cannot
    /// read a stale pointer.
    fn empty() -> Self {
        Self {
            data: std::ptr::null(),
            len: 0,
            width: 0,
            height: 0,
            row_bytes: 0,
            rtp_time: 0,
            arrival_ns: 0,
            incomplete: 0,
            missing_packets: 0,
            index: 0,
            token: std::ptr::null_mut(),
        }
    }
}

/// A session's counters, flattened for C.
///
/// A subset of `SessionStatsSnapshot`, chosen for what a host actually
/// displays: is the stream whole, and if frames are missing, whose fault is
/// it — the network's (`packets_lost`), the pool's
/// (`frames_dropped_no_buffer`), or the host's own tick
/// (`frames_dropped_consumer`). The full snapshot stays in Rust.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlReceiverStats {
    /// Frames assembled whole.
    pub frames_completed: u64,
    /// Frames assembled with holes and delivered flagged. Stream health:
    /// the network is losing packets.
    pub frames_damaged: u64,
    /// Frames the consumer never saw because its queue was full or it had
    /// gone. The *host's* tick is behind, not the network.
    pub frames_dropped_consumer: u64,
    /// Frames abandoned mid-assembly because no pool buffer was free —
    /// which, for a C consumer, usually means a token was never released.
    pub frames_dropped_no_buffer: u64,
    /// Packets whose pixels reached a frame.
    pub packets_placed: u64,
    /// Packets detected missing from frames (summed sequence gaps).
    pub packets_lost: u64,
    /// Distinct gaps behind `packets_lost` — one long outage and a thousand
    /// scattered single drops are very different problems.
    pub loss_events: u64,
}

/// Open a receiver on the stream `sdp` describes.
///
/// `iface` names the interface to join on (`"en7"`); null or empty leaves
/// the choice to the kernel, which is right on a single-homed host and
/// wrong on any machine with a media network and a management network.
///
/// On success writes a handle to `*out` and returns [`LL_OK`]; on failure
/// leaves `*out` null, returns one of [`LL_ERR_SDP`], [`LL_ERR_CONFIG`],
/// [`LL_ERR_OPEN`], and leaves the reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `engine` must be a live handle from `lunalux_engine_new`. `sdp` and
/// `iface` must be null or NUL-terminated C strings. `out` must point to
/// writable storage for one pointer.
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_open_sdp(
    engine: *mut LlEngine,
    sdp: *const c_char,
    iface: *const c_char,
    out: *mut *mut LlReceiver,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // Cleared first: a caller that ignores the return code must not find a
    // pointer from a previous call here.
    // SAFETY: checked non-null immediately above; the caller guarantees it
    // points at writable storage for one pointer.
    unsafe { *out = std::ptr::null_mut() };
    if engine.is_null() {
        return null_arg("engine");
    }
    if sdp.is_null() {
        return null_arg("sdp");
    }

    // SAFETY: the caller contract — `engine` is a live handle, so the
    // reference lives as long as this call; `sdp`/`iface` are NUL-terminated
    // or null, and the borrows end before this function returns.
    let shared = unsafe { (*engine).shared() }.clone();
    let sdp_text = match unsafe { CStr::from_ptr(sdp) }.to_str() {
        Ok(text) => text,
        Err(_) => return set_error(LL_ERR_SDP, "SDP text is not valid UTF-8"),
    };
    let interface = match unsafe { interface_selector(iface) } {
        Ok(selector) => selector,
        Err(code) => return code,
    };

    let outcome = guard::catch(|| open(&shared, sdp_text, interface));
    let opened = match outcome {
        Ok(Ok(receiver)) => receiver,
        Ok(Err((code, message))) => return set_error(code, message),
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };

    clear_error();
    // SAFETY: `out` was checked non-null at the top of this function.
    unsafe { *out = Box::into_raw(Box::new(opened)) };
    LL_OK
}

/// The fallible body of `lunalux_receiver_open_sdp`, in ordinary Rust so
/// the entry point above is only the boundary work.
fn open(
    shared: &SharedEngine,
    sdp_text: &str,
    interface: InterfaceSelector,
) -> Result<LlReceiver, (i32, String)> {
    let parsed = lunalux_sdp::parse(sdp_text).map_err(|e| (LL_ERR_SDP, e.to_string()))?;
    let config = lunalux_stream::ReceiverConfig::from_stream_description(&parsed.description)
        .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
        .with_interface(interface);

    let info = LlStreamInfo {
        width: config.width,
        height: config.height,
        fps_num: config.frame_rate.num,
        fps_den: config.frame_rate.den,
        frame_bytes: config.frame_bytes(),
        colorimetry: config.format.colorimetry.into(),
        interlaced: i32::from(config.format.scan != ScanMode::Progressive),
    };

    let receiver = lock(shared)
        .add_receiver(config)
        .map_err(|e| (LL_ERR_OPEN, e.to_string()))?;
    Ok(LlReceiver {
        engine: shared.clone(),
        session: receiver.id(),
        receiver,
        info,
    })
}

/// Parse the `iface` argument into a selector.
///
/// Accepts a kernel name (`en7`) or an IPv4 address (`10.0.0.4`) — the two
/// things an operator actually has to hand. An address is tried first only
/// when the text parses as one, so an interface that happens to be named
/// like a number is still found by name.
///
/// # Safety
///
/// `iface` must be null or a NUL-terminated C string.
pub(crate) unsafe fn interface_selector(iface: *const c_char) -> Result<InterfaceSelector, i32> {
    if iface.is_null() {
        return Ok(InterfaceSelector::Default);
    }
    // SAFETY: the caller contract above.
    let text = match unsafe { CStr::from_ptr(iface) }.to_str() {
        Ok(text) => text.trim(),
        Err(_) => {
            return Err(set_error(
                LL_ERR_CONFIG,
                "interface name is not valid UTF-8",
            ))
        }
    };
    if text.is_empty() {
        return Ok(InterfaceSelector::Default);
    }
    Ok(match std::net::Ipv4Addr::from_str(text) {
        Ok(address) => InterfaceSelector::Address(address),
        Err(_) => InterfaceSelector::Name(text.to_string()),
    })
}

/// What the stream declared itself to be. Cannot fail on a live handle.
///
/// # Safety
///
/// `receiver` must be a live handle from [`lunalux_receiver_open_sdp`];
/// `out` must point to writable storage for one [`LlStreamInfo`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_info(
    receiver: *const LlReceiver,
    out: *mut LlStreamInfo,
) -> i32 {
    if receiver.is_null() {
        return null_arg("receiver");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both pointers checked non-null; the caller guarantees they
    // are live and, for `out`, writable.
    let handle = unsafe { &*receiver };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = handle.info };
    LL_OK
}

/// Take the newest queued frame, discarding any older ones, and report how
/// many were discarded.
///
/// Newest-wins is the whole point: a host whose tick and the stream's rate
/// disagree wants the current picture, never a backlog that is stale by
/// definition. `skipped` may be null if the caller does not care, but a
/// host that shows counters should watch it — a steady non-zero value is
/// the stream outrunning the tick.
///
/// Returns [`LL_OK`] with `frame` filled, or [`LL_AGAIN`] with `frame`
/// zeroed when nothing is waiting. **Never blocks**, which is what makes it
/// safe to call from a display thread.
///
/// Every [`LL_OK`] must be matched by exactly one
/// [`lunalux_video_frame_release`].
///
/// # Safety
///
/// `receiver` must be a live handle; `frame` must point to writable storage
/// for one [`LlVideoFrame`]; `skipped` must be null or point to writable
/// storage for one `size_t`.
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_try_recv_latest(
    receiver: *mut LlReceiver,
    frame: *mut LlVideoFrame,
    skipped: *mut usize,
) -> i32 {
    if frame.is_null() {
        return null_arg("frame");
    }
    // SAFETY: checked non-null immediately above. Zeroed first so a caller
    // that ignores the return code cannot read a stale pointer.
    unsafe { *frame = LlVideoFrame::empty() };
    if !skipped.is_null() {
        // SAFETY: checked non-null; caller guarantees it is writable.
        unsafe { *skipped = 0 };
    }
    if receiver.is_null() {
        return null_arg("receiver");
    }

    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*receiver };
    let taken = match guard::catch(|| handle.receiver.frames().try_recv_latest()) {
        Ok(taken) => taken,
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    let Some((video, discarded)) = taken else {
        clear_error();
        return LL_AGAIN;
    };

    // Box first, then take the pointer: `data` must point into the frame
    // the token owns, not into a temporary that is about to move.
    let row_bytes = video.row_bytes();
    let boxed = Box::new(video);
    let filled = LlVideoFrame {
        data: boxed.data.as_ptr(),
        len: boxed.data.len(),
        width: boxed.width,
        height: boxed.height,
        row_bytes,
        rtp_time: boxed.rtp_time,
        arrival_ns: boxed.arrival.0,
        incomplete: i32::from(!boxed.is_complete()),
        missing_packets: boxed.missing_packets(),
        index: boxed.index,
        token: into_token(*boxed),
    };

    clear_error();
    if !skipped.is_null() {
        // SAFETY: checked non-null above.
        unsafe { *skipped = discarded };
    }
    // SAFETY: `frame` checked non-null at the top of this function.
    unsafe { *frame = filled };
    LL_OK
}

/// Give a delivered frame's buffer back to the pool.
///
/// Idempotent against a zeroed frame (a null token is a no-op), so the
/// natural C shape — release on every path out of a tick — is safe even
/// when the tick took nothing.
///
/// # Safety
///
/// `frame` must be null, or point to an [`LlVideoFrame`] filled by
/// [`lunalux_receiver_try_recv_latest`] and not already released. The
/// frame's `data` must not be read afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_video_frame_release(frame: *mut LlVideoFrame) {
    if frame.is_null() {
        return;
    }
    // SAFETY: checked non-null; the caller guarantees it is a frame this
    // library filled.
    let token = unsafe { (*frame).token };
    if token.is_null() {
        return;
    }
    // Cleared before the drop, so a double release is a no-op rather than a
    // double free: the second call sees a null token and returns.
    // SAFETY: as above.
    unsafe { *frame = LlVideoFrame::empty() };
    let _ = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_receiver_try_recv_latest`, handed back exactly once —
        // the release above makes "exactly once" true even if C calls twice.
        drop(unsafe { Box::from_raw(token.cast::<VideoFrame>()) });
    });
}

/// This session's counters as of now.
///
/// # Safety
///
/// `receiver` must be a live handle; `out` must point to writable storage
/// for one [`LlReceiverStats`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_stats(
    receiver: *const LlReceiver,
    out: *mut LlReceiverStats,
) -> i32 {
    if receiver.is_null() {
        return null_arg("receiver");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; caller guarantees liveness and
    // writability.
    let handle = unsafe { &*receiver };
    let stats = match guard::catch(|| {
        let snapshot = handle.receiver.stats();
        LlReceiverStats {
            frames_completed: snapshot.frames_completed,
            frames_damaged: snapshot.frames_damaged,
            frames_dropped_consumer: snapshot.frames_dropped_consumer,
            frames_dropped_no_buffer: snapshot.frames_dropped_no_buffer,
            packets_placed: snapshot.packets_placed,
            packets_lost: snapshot.packets_lost,
            loss_events: snapshot.loss_events,
        }
    }) {
        Ok(stats) => stats,
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = stats };
    LL_OK
}

/// Which receive backend this session's packets are actually arriving over,
/// and why it is not the preferred one if it is not.
///
/// Worth a host printing at open, and the reason this is in the minimal
/// surface at all: on Darwin the difference between the BPF path and the
/// socket path is the difference between a clean 1080p60 and half of it
/// (ADR 0012), so a report that did not record which one was used cannot be
/// interpreted. A plugin inherits its *host's* entitlements, so the answer
/// inside another application is not knowable in advance — it has to be
/// read.
///
/// Returns a string to free with `lunalux_string_free`, or null if the
/// handle is null.
///
/// # Safety
///
/// `receiver` must be null or a live handle.
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_receive_path(receiver: *const LlReceiver) -> *mut c_char {
    if receiver.is_null() {
        null_arg("receiver");
        return std::ptr::null_mut();
    }
    // SAFETY: checked non-null; the caller guarantees the handle is live.
    let handle = unsafe { &*receiver };
    let described = guard::catch(|| {
        let path = handle
            .receiver
            .receive_path()
            .map(|p| p.describe().to_string())
            .unwrap_or_else(|| "no network source".to_string());
        match handle.receiver.receive_path_note() {
            Some(note) => format!("{path} ({note})"),
            None => path,
        }
    });
    match described {
        Ok(text) => {
            clear_error();
            into_c_string(text)
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Stop this handle's session and release it.
///
/// Frames already taken stay valid until their own release: a token owns
/// its buffer, and the pool outlives the session for exactly as long as one
/// is outstanding. Null is a no-op.
///
/// # Safety
///
/// `receiver` must be a handle from [`lunalux_receiver_open_sdp`] that has
/// not already been freed, and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_receiver_free(receiver: *mut LlReceiver) {
    if receiver.is_null() {
        return;
    }
    // SAFETY: the caller contract above — the pointer
    // `lunalux_receiver_open_sdp` boxed, handed back exactly once.
    let owned = unsafe { Box::from_raw(receiver) };
    let _ = guard::catch(|| {
        lock(&owned.engine).stop_session(owned.session);
    });
    clear_error();
}

/// Every network interface on this host, one per line, in the kernel's own
/// `getifaddrs` order — what a properties panel puts in its picker.
///
/// Each line is six tab-separated fields:
///
/// | # | field | example | meaning |
/// |---|-------|---------|---------|
/// | 1 | name | `en5` | the kernel name, and the string to pass back as the interface |
/// | 2 | usable | `1` | `1` if a media flow could be joined on it right now, else `0` |
/// | 3 | addresses | `10.0.0.100` | IPv4 addresses, comma-separated; **empty** if it has none |
/// | 4 | MTU | `9000` | empty if the kernel would not say |
/// | 5 | link | `up` | `up`, `no-link` (nothing plugged in) or `down` (switched off) |
/// | 6 | note | `10.0.0.100 · MTU 9000 · up` | the whole of the above as a person reads it |
///
/// A picker that shows what Bench shows needs fields 1, 2 and 6, and the
/// label is `name — note` with an unusable interface marked as such; the
/// middle fields are the same facts in a form something can sort or filter
/// on without parsing prose. The note is guaranteed to contain neither a
/// tab nor a newline.
///
/// **Every interface is listed, addressed or not** — an addressless NIC
/// is why somebody is looking at this list, and hiding it only sends them
/// hunting for a NIC that "isn't there". Field 2 is what says it is not a
/// media choice.
///
/// Returns a string to free with `lunalux_string_free`, or null if the
/// interfaces could not be enumerated (reason in `lunalux_last_error()`).
#[no_mangle]
pub extern "C" fn lunalux_interface_list() -> *mut c_char {
    let listed = guard::catch(|| {
        lunalux_net::list_interfaces().map(|interfaces| {
            interfaces
                .into_iter()
                .map(|iface| {
                    let addresses = iface
                        .ipv4
                        .iter()
                        .map(|a| a.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let mtu = iface.mtu.map(|m| m.to_string()).unwrap_or_default();
                    format!(
                        "{}\t{}\t{addresses}\t{mtu}\t{}\t{}",
                        // The kernel's names are short and alphanumeric,
                        // but this is the one field of the six that comes
                        // from outside this library, and a tab in it would
                        // silently shift every field after it.
                        one_field(&iface.name),
                        u8::from(iface.is_usable_for_media()),
                        iface.link_state().token(),
                        iface.picker_note(),
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
    });
    match listed {
        Ok(Ok(listing)) => {
            clear_error();
            into_c_string(listing)
        }
        Ok(Err(error)) => {
            set_error(LL_ERR_OPEN, error.to_string());
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// The interface this machine's media network is on: what a new receiver
/// should join on when nobody has said otherwise.
///
/// The same choice Bench makes, from the same place: the interface in this
/// machine's settings file (`[network] interface`, which Bench's Settings
/// page writes), and when that is empty, the rule Bench's first run uses —
/// a usable, addressed, non-loopback interface, preferring one with **no**
/// default route on it, because a 2110 media network is an island
/// (LX-03; `lunalux_config::discover_interface`). The settings file is read,
/// never written.
///
/// OBS-08: a source added in OBS used to join on "the kernel's choice",
/// which on a machine with a management NIC and a media NIC is the
/// management one — no BPF tap, no multicast from the plant, and a black
/// source two seconds later. A consumer puts this in a new resource's
/// defaults, so a fresh one is a working configuration.
///
/// Returns a string to free with `lunalux_string_free`, or null if this
/// machine has no interface a media flow could use (reason in
/// `lunalux_last_error()`).
#[no_mangle]
pub extern "C" fn lunalux_media_interface() -> *mut c_char {
    let chosen = guard::catch(|| {
        let configured = lunalux_config::Config::open(None)
            .ok()
            .and_then(|loaded| loaded.config.interface(None));
        configured.or_else(|| {
            lunalux_net::list_interfaces()
                .ok()
                .and_then(|interfaces| lunalux_config::discover_interface(&interfaces))
        })
    });
    match chosen {
        Ok(Some(name)) => {
            clear_error();
            into_c_string(name)
        }
        Ok(None) => {
            set_error(
                LL_ERR_OPEN,
                "this machine has no interface a media flow could use: none is up, \
                 addressed and multicast-capable",
            );
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Whether `name` is the interface this machine's default route leaves by.
///
/// That is the management network on a 2110 machine, almost always — the
/// media network has no gateway — so a receiver about to join on it is
/// worth a sentence to the person who chose it. Returns 1 if it is, 0 if it
/// is not or the platform cannot say (an empty answer is "no opinion", never
/// a guess), and 0 for null.
///
/// # Safety
///
/// `name` must be null or a NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn lunalux_interface_has_default_route(name: *const c_char) -> i32 {
    if name.is_null() {
        return 0;
    }
    // SAFETY: the caller contract — NUL-terminated, borrowed for this call.
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return 0;
    };
    let name = name.to_string();
    let routed = guard::catch(move || {
        lunalux_net::default_route_interfaces()
            .iter()
            .any(|routed| routed == &name)
    });
    clear_error();
    i32::from(routed.unwrap_or(false))
}

/// A string with nothing in it that a line-and-tab reader would take for a
/// field or a line break.
fn one_field(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// Hand a Rust string to C as an owned `char *`.
pub(crate) fn into_c_string(text: String) -> *mut c_char {
    match CString::new(text) {
        Ok(owned) => owned.into_raw(),
        // Unreachable for the strings this crate builds, and not worth a
        // failure path in the caller: an interior NUL becomes an empty
        // string rather than a null pointer.
        Err(_) => CString::default().into_raw(),
    }
}
