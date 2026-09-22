//! The sender half of the C ABI: describe a stream, open it, fill frames,
//! close.
//!
//! O-02 built the receiver half because the OBS *source* was the whole
//! consumer. O-03 is the other direction — an OBS scene leaving this
//! machine as an ST 2110-20 flow — and this is the door it goes through.
//! The shape mirrors [`crate::receiver`] deliberately, because a consumer
//! that has learned one half should not have to learn a second set of
//! rules for the other.
//!
//! # The one asymmetry worth knowing
//!
//! A receiver is configured by an SDP it is *given*; a sender is
//! configured by [`LlSenderConfig`] and *generates* the SDP. That is
//! `lunalux-stream`'s own rule (`sender_config.rs`: "a sender declares what
//! it is, never what it wishes it were"), not a choice made here, and it is
//! why there are two ways to ask for the description:
//!
//! - [`lunalux_sender_describe`] answers for a sender that does not exist
//!   yet — what it *would* send, which is what a standing NMOS sender is
//!   advertised by before a controller has enabled it (ADR 0022, and
//!   `SenderRegistration::controllable`).
//! - [`lunalux_sender_sdp`] answers for a running one, and is the
//!   authority: its `o=` line carries the address the flow actually leaves
//!   from and its `ts-refclk` what the clock actually said at session
//!   start, neither of which is knowable before the sockets are open.
//!
//! # The frame contract, which is the receiver's read backwards
//!
//! The receive path hands C a window into a pooled buffer and takes it back
//! at [`crate::receiver::lunalux_video_frame_release`]. The send path does
//! the same in reverse: [`lunalux_sender_acquire`] hands out a **writable**
//! window into a pooled frame buffer, the host fills it with wire-native
//! pixel groups, and [`lunalux_sender_submit`] takes the token back and
//! queues the frame. Nothing is copied on this side of the wall — a host
//! that packs its pixels straight into the buffer has packed them into the
//! bytes the packetizer will read.
//!
//! Every [`LL_OK`] from `acquire` therefore owes exactly one `submit` or
//! one [`lunalux_sender_frame_release`], and for the same reason the
//! receive path's token does: a lost token is a pool buffer that never
//! comes back, and a sender whose pool empties has no frame to send on the
//! next tick of its media clock (counted as `slots_skipped`, never a
//! silent stall).
//!
//! # Backpressure is not failure
//!
//! `acquire` returns [`LL_AGAIN`] when every buffer is still in flight.
//! That is the producer being ahead of the media clock, which is ordinary;
//! the answer is to drop that frame and offer the next one, never to wait.
//! Nothing here blocks, so a host's video thread may call all of it.

use std::ffi::{c_char, c_void, CStr};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;
use std::sync::Arc;

use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::{MediaType, Rational};
use lunalux_stream::{host_clock_identity, AudioConfig, FrameBuf, SenderConfig, SessionId};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::audio::{AudioFormat, SampleFormat};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::audio::{AudioRing, RingSource};
use crate::engine::{into_token, lock, null_arg, LlEngine, SharedEngine};
use crate::error::{
    clear_error, set_error, LL_AGAIN, LL_ERR_CONFIG, LL_ERR_OPEN, LL_ERR_PANIC, LL_OK,
};
use crate::guard;
use crate::receiver::{interface_selector, into_c_string, LlColorimetry};

/// The sampling frequency this ABI sends audio at.
///
/// ST 2110-30's conformance level A, and what every 2110 device on a plant
/// speaks. Not configurable for the reason `LlSenderConfig::audio_channels`
/// gives: a format matrix nobody has interoperated against would be surface
/// without evidence behind it.
const AUDIO_SAMPLE_RATE: u32 = 48_000;

/// An opaque sender handle, as C sees it.
///
/// Not `repr(C)`, for the same reason [`LlEngine`] is not: C holds the
/// pointer and hands it back.
pub struct LlSender {
    /// Kept so [`lunalux_sender_free`] can stop this handle's session, and
    /// so the `Engine` outlives every handle cut from it.
    engine: SharedEngine,
    session: SessionId,
    sender: lunalux_stream::Sender,
    info: LlSenderInfo,
    /// The buffer between the host's audio callback and this sender's
    /// audio essence, or `None` for a video-only sender. See
    /// [`crate::audio`] for the whole of its contract.
    audio: Option<Arc<AudioRing>>,
}

/// Which essence of a sender a description should describe.
///
/// A sender carrying both video and audio has one description with two
/// media sections, which is what a receiver wants and what
/// [`lunalux_sender_sdp`] hands out by default. NMOS wants something
/// different: IS-04 has no way to say "one sender, two flows", so a host
/// that wants both essences routable registers **two senders, each with a
/// single-essence description**. This is how it asks for one.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlEssence {
    /// Every essence this sender carries — the file to hand a receiver.
    All = 0,
    /// The `m=video` section alone.
    Video = 1,
    /// The `m=audio` section alone.
    Audio = 2,
}

/// Everything a sender needs to be told, with nothing left to interpret.
///
/// Only the pixel format is missing, and deliberately: this ABI sends
/// YCbCr 4:2:2 10-bit progressive and nothing else, which is what
/// `lunalux-stream` packetizes and what the receive half already unpacks.
/// A field offering a choice that does not exist would be a lie in a
/// header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LlSenderConfig {
    /// The SDP session name (`s=`) and the name in logs. Null or empty
    /// takes `<address>:<port>`, which is what `lunalux-stream` defaults
    /// to.
    pub name: *const c_char,
    /// Where the RTP goes: `"239.21.10.9:5004"`, or a unicast address for
    /// a loopback or point-to-point flow. Required.
    pub destination: *const c_char,
    /// Which interface to leave by — a kernel name (`"en7"`) or an IPv4
    /// address. Null or empty leaves the choice to the kernel, which is
    /// right on a single-homed host and wrong on any machine with a media
    /// network and a management network. It is also where the `localmac`
    /// clock identity in the SDP comes from.
    pub interface: *const c_char,
    /// Picture width in pixels. Must be even: a 4:2:2 pixel group carries
    /// two.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Frame rate numerator, exact — `60000` with `fps_den` `1001`, never
    /// a rounded `59.94`.
    pub fps_num: u32,
    /// Frame rate denominator; `1` for the integer rates.
    pub fps_den: u32,
    /// The colorimetry to **declare**. Nothing is converted: this says
    /// what the pixels handed to [`lunalux_sender_submit`] already are, so
    /// a host must pass what its own compositor produced rather than a
    /// preference. Zero (`LlColorimetry_Unspecified`) declares none, which
    /// leaves a receiver to guess — say BT.709 if that is what it is.
    pub colorimetry: LlColorimetry,
    /// Multicast TTL, and the `/<ttl>` suffix on the SDP's `c=` line. Zero
    /// takes this project's default.
    pub ttl: u32,
    /// Non-zero asks the IP stack to loop this host's own multicast back
    /// to sockets on the same machine. Off is right for every real flow;
    /// a self-interop test on one box is the reason it exists.
    pub multicast_loop: i32,
    /// Where the ST 2110-30 audio essence goes: `"239.21.10.9:5006"`.
    /// **Null or empty is a video-only sender** — no audio socket, no
    /// `m=audio` section, and [`lunalux_sender_audio_push`] refuses by
    /// name.
    ///
    /// A separate address and port from the video, because 2110 carries
    /// each essence as its own flow so a receiver can take the sound
    /// without the picture's bandwidth. Two past the video port is the
    /// project's own default and what `lunalux-pattern` uses; the video
    /// flow's RTCP owns the port in between.
    pub audio_destination: *const c_char,
    /// Channels in one sample frame. Zero means two, which is what almost
    /// every plant carries and what a host that has not thought about it
    /// wants.
    ///
    /// The format itself is not a field: this ABI sends **L24 at 48 kHz**,
    /// ST 2110-30's conformance level A, because that is what every 2110
    /// device speaks and a format matrix nobody has interoperated against
    /// would be surface without evidence.
    pub audio_channels: u16,
    /// Microseconds of audio in one packet (`a=ptime`). **Zero takes ST
    /// 2110-30's 1 ms**, which is what an ordinary 2110-30 receiver
    /// expects.
    ///
    /// It is a field because one real receiver needs it to be. A
    /// Blackmagic converter advertises 2ch/1 ms in its NMOS capabilities
    /// and answers `200` to that carve — then silently declines to embed
    /// it into its SDI output, and embeds only its native **16 channels
    /// at 125 µs** (measured at the bench, 2026-09-21; see PTP-02's
    /// notes). Receiver capabilities are advertising, not behaviour.
    ///
    /// Shorter packets are not free: at 125 µs an essence sends eight
    /// times as many datagrams as at 1 ms for the same audio. Pass zero
    /// unless something at the far end has told you otherwise.
    pub audio_packet_time_us: u32,
}

/// What a sender is, read once at open.
///
/// [`frame_bytes`](Self::frame_bytes) and [`row_bytes`](Self::row_bytes)
/// are the two a host has to have and must not derive: they are the size of
/// the buffer [`lunalux_sender_acquire`] hands out and the stride the pixel
/// groups are packed at.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlSenderInfo {
    /// Picture width in pixels, as configured.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Frame rate numerator, exact.
    pub fps_num: u32,
    /// Frame rate denominator.
    pub fps_den: u32,
    /// Bytes in one whole wire-native frame — the length of every buffer
    /// [`lunalux_sender_acquire`] hands out.
    pub frame_bytes: usize,
    /// Bytes per packed scan row, which is `(width / 2) * 5` for this
    /// format. Read it rather than recomputing it, the same rule the
    /// receive half states.
    pub row_bytes: usize,
    /// The RTP port this flow's Sender Reports go to, or zero if it is
    /// emitting none.
    pub rtcp_port: u16,
    /// Channels this sender's audio essence carries, or **zero for a
    /// video-only sender** — which is the flag to read before calling
    /// [`lunalux_sender_audio_push`].
    pub audio_channels: u16,
    /// The audio essence's sampling frequency, which is also its RTP clock
    /// rate. Zero on a video-only sender.
    pub audio_sample_rate: u32,
}

/// One frame buffer on loan from a sender's pool, and the token that owns
/// it.
///
/// `data` is **writable** and is `len` bytes of wire-native ST 2110-20
/// pixel groups — the exact bytes the packetizer will read. It is valid
/// until [`lunalux_sender_submit`] or [`lunalux_sender_frame_release`],
/// and never afterwards.
#[repr(C)]
#[derive(Debug)]
pub struct LlSenderFrame {
    /// The buffer to fill. Never null on an [`LL_OK`] return.
    pub data: *mut u8,
    /// Bytes behind `data` — one whole frame, always.
    pub len: usize,
    /// Bytes per packed scan row, repeated here so a fill loop needs only
    /// the frame it is holding.
    pub row_bytes: usize,
    /// Opaque; hand it back exactly once, to `submit` or to `release`.
    pub token: *mut c_void,
}

impl LlSenderFrame {
    /// The all-null value, which is what a failed or refused `acquire`
    /// must leave behind: a caller that ignores the return code still
    /// cannot write through a stale pointer.
    fn empty() -> Self {
        Self {
            data: std::ptr::null_mut(),
            len: 0,
            row_bytes: 0,
            token: std::ptr::null_mut(),
        }
    }
}

/// A sender session's counters, flattened for C.
///
/// Chosen for the two questions a host's status line has to answer. *Is it
/// sending?* — `frames_sent`, `packets_sent`. *If something is wrong, whose
/// fault is it?* — the host's own producer (`frames_dropped_queue_full`,
/// `slots_skipped`), or this machine's ability to hold the pacing
/// (`packets_late`, `late_ns_max`, `drops_send_blocked`). The last three
/// are the sender-side honesty counters ADR 0008/0009 exist for, and P-06
/// is the reason they are worth a plugin printing rather than hiding: a
/// fanless Mac holds a 1080p60 flow for a while and then does not.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlSenderStats {
    /// Frames a producer handed over and this sender accepted.
    pub frames_submitted: u64,
    /// Frames fully packetized and handed to the TX thread.
    pub frames_sent: u64,
    /// Frames evicted from the submit queue to make room for a newer one:
    /// the producer is outrunning the media clock. Newest-wins.
    pub frames_dropped_queue_full: u64,
    /// Frame periods that went by with no frame to send. The media clock
    /// keeps its grid across one of these, so a receiver sees a missing
    /// frame rather than a rate change.
    pub slots_skipped: u64,
    /// Media datagrams handed to the TX thread.
    pub packets_queued: u64,
    /// Datagrams the TX thread actually handed to the kernel.
    pub packets_sent: u64,
    /// RTP payload bytes in those datagrams, headers excluded.
    pub payload_bytes: u64,
    /// Packets whose burst departed later than the pacing allows. The
    /// honesty counter: non-zero means this machine did not hold the grid.
    pub packets_late: u64,
    /// The worst single lateness seen, nanoseconds.
    pub late_ns_max: u64,
    /// Packets the kernel had no room for — a real drop, not a delay.
    pub drops_send_blocked: u64,

    /// Sample frames of audio the host handed over and this sender took.
    pub audio_frames_pushed: u64,
    /// Sample frames refused because the buffer was full — the host is
    /// ahead of the media clock. A block that would not fit is refused
    /// whole rather than half-written; see [`crate::audio`].
    pub audio_frames_dropped: u64,
    /// Sample frames of silence sent because the buffer was empty — the
    /// host is behind. Never a repeat of the last packet: concealment is a
    /// decision for whoever plays the audio.
    pub audio_frames_silence: u64,
    /// Samples outside the wire format's range, clamped to it. A host
    /// mixer's float legitimately exceeds ±1.0, and this is how often it
    /// did.
    pub audio_samples_clipped: u64,
    /// Sample frames waiting to be sent right now. **This is the delay
    /// between the host's audio and this sender's video**, in frames —
    /// divide by [`LlSenderInfo::audio_sample_rate`] for seconds. It is
    /// reported rather than left to be guessed at, because nothing else
    /// measures it: the two essences' RTP timestamps are stamped at send
    /// time, so a receiver's A/V skew figure cannot see this at all.
    pub audio_buffer_frames: u32,
    /// The fullest the buffer has been, in sample frames.
    pub audio_buffer_peak_frames: u32,
}

/// The SDP a sender with this configuration **would** emit, without
/// opening a socket.
///
/// This is how a standing sender is advertised before anything has started
/// it: NMOS wants a transport file at registration, and a controller reads
/// it to decide what to route (ADR 0022). Two of the description's facts
/// are predictions rather than measurements — the address the flow will
/// leave from, read off the named interface, and what this machine's clock
/// says about itself right now — which is exactly why
/// [`lunalux_sender_sdp`] exists for a running sender and why that one is
/// the authority.
///
/// **`engine` is the clock this prediction is made on**, and passing the
/// one the sender will actually be opened on is the whole point of the
/// argument. PTP-02 left a note here saying that the day an FFI engine
/// gained a disciplined timebase, describing against a freshly-made system
/// clock would become the OBS-FIX-03 bug again — a prediction and an
/// authority deriving `ts-refclk` from two different clocks. OBS-05 gave
/// it one ([`lunalux_engine_new_on_host_clock`](crate::engine::
/// lunalux_engine_new_on_host_clock)), so this takes the engine and the
/// note is discharged.
///
/// Null `engine` predicts on the system clock — free-running, `localmac`
/// — which is the honest answer for a caller that has no engine and is
/// what every caller got before this argument existed.
///
/// Returns a string to free with `lunalux_string_free`, or null with the
/// reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `engine` must be null or a live handle from `lunalux_engine_new` /
/// `lunalux_engine_new_on_host_clock`. `config` must point to one readable
/// [`LlSenderConfig`] whose strings are null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_describe(
    engine: *const LlEngine,
    config: *const LlSenderConfig,
    essence: LlEssence,
) -> *mut c_char {
    if config.is_null() {
        null_arg("config");
        return std::ptr::null_mut();
    }
    // SAFETY: the caller contract — one readable config, borrowed for this
    // call only.
    let read = match unsafe { plan(&*config) } {
        Ok(read) => read,
        Err((code, message)) => {
            set_error(code, message);
            return std::ptr::null_mut();
        }
    };

    // The engine's own clock, read once, before the closure — so the
    // prediction and the sender that will run on this engine derive
    // `ts-refclk` from the same clock, which is what PTP-02's note asked
    // for. A null engine has no clock and gets the honest free-running
    // one.
    let quality = if engine.is_null() {
        SystemTimeBase::new().quality()
    } else {
        // SAFETY: the caller contract — null or a live engine handle,
        // borrowed for this call only.
        let engine = unsafe { &*engine };
        let guard = crate::engine::lock(engine.shared());
        guard.timebase().quality()
    };

    let described = guard::catch(|| {
        let origin = origin_address(&read.interface);
        let description = read.config.to_stream_description(origin, &quality);
        only(description, essence)
    });
    match described {
        Ok(Ok(text)) => {
            clear_error();
            into_c_string(text)
        }
        Ok(Err((code, message))) => {
            set_error(code, message);
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Open a sender and start its session.
///
/// The session begins on its media clock immediately and sends nothing
/// until frames arrive — a starved sender skips slots rather than slowing
/// down, which is what keeps its grid true while a host gets going.
///
/// On success writes a handle to `*out` and returns [`LL_OK`]; on failure
/// leaves `*out` null, returns [`LL_ERR_CONFIG`] (a geometry, rate or
/// address this sender cannot take) or [`LL_ERR_OPEN`] (the sockets would
/// not open: no such interface, the group was refused, permission denied),
/// and leaves the reason in `lunalux_last_error()`.
///
/// # Safety
///
/// `engine` must be a live handle from `lunalux_engine_new`; `config` must
/// point to one readable [`LlSenderConfig`] whose strings are null or
/// NUL-terminated; `out` must point to writable storage for one pointer.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_open(
    engine: *mut LlEngine,
    config: *const LlSenderConfig,
    out: *mut *mut LlSender,
) -> i32 {
    if out.is_null() {
        return null_arg("out");
    }
    // Cleared first: a caller that ignores the return code must not find a
    // pointer from a previous call here.
    // SAFETY: checked non-null immediately above.
    unsafe { *out = std::ptr::null_mut() };
    if engine.is_null() {
        return null_arg("engine");
    }
    if config.is_null() {
        return null_arg("config");
    }

    // SAFETY: the caller contract — a live handle and one readable config,
    // both borrowed only for this call.
    let shared = unsafe { (*engine).shared() }.clone();
    let read = match unsafe { plan(&*config) } {
        Ok(read) => read,
        Err((code, message)) => return set_error(code, message),
    };

    let opened = match guard::catch(|| open(&shared, read)) {
        Ok(Ok(sender)) => sender,
        Ok(Err((code, message))) => return set_error(code, message),
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };

    clear_error();
    // SAFETY: `out` was checked non-null at the top of this function.
    unsafe { *out = Box::into_raw(Box::new(opened)) };
    LL_OK
}

/// What this sender is. Cannot fail on a live handle.
///
/// # Safety
///
/// `sender` must be a live handle from [`lunalux_sender_open`]; `out` must
/// point to writable storage for one [`LlSenderInfo`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_info(
    sender: *const LlSender,
    out: *mut LlSenderInfo,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness and,
    // for `out`, writability.
    let handle = unsafe { &*sender };
    clear_error();
    // SAFETY: `out` checked non-null above.
    unsafe { *out = handle.info };
    LL_OK
}

/// The SDP this running sender is emitting — the one to hand a receiver,
/// and the one to advertise.
///
/// The authority, as [`lunalux_sender_describe`] is not: the `o=` line
/// carries the address the flow really leaves from and the `ts-refclk`
/// what the clock really said when the session started.
///
/// Returns a string to free with `lunalux_string_free`, or null if the
/// handle is null.
///
/// # Safety
///
/// `sender` must be null or a live handle.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_sdp(
    sender: *const LlSender,
    essence: LlEssence,
) -> *mut c_char {
    if sender.is_null() {
        null_arg("sender");
        return std::ptr::null_mut();
    }
    // SAFETY: checked non-null; the caller guarantees the handle is live.
    let handle = unsafe { &*sender };
    match guard::catch(|| only(handle.sender.stream_description().clone(), essence)) {
        Ok(Ok(text)) => {
            clear_error();
            into_c_string(text)
        }
        Ok(Err((code, message))) => {
            set_error(code, message);
            std::ptr::null_mut()
        }
        Err(message) => {
            set_error(LL_ERR_PANIC, message);
            std::ptr::null_mut()
        }
    }
}

/// Take a frame buffer to fill.
///
/// Returns [`LL_OK`] with `frame` filled, or [`LL_AGAIN`] with `frame`
/// zeroed when every buffer is still in flight. **`LL_AGAIN` is not an
/// error**: it is the producer running ahead of the media clock, and the
/// answer is to skip that frame rather than wait. Never blocks.
///
/// The buffer's contents are whatever the last frame left in it — the pool
/// recycles, it does not clear — so fill all `len` bytes.
///
/// Every [`LL_OK`] must be matched by exactly one [`lunalux_sender_submit`]
/// or one [`lunalux_sender_frame_release`].
///
/// # Safety
///
/// `sender` must be a live handle; `frame` must point to writable storage
/// for one [`LlSenderFrame`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_acquire(
    sender: *mut LlSender,
    frame: *mut LlSenderFrame,
) -> i32 {
    if frame.is_null() {
        return null_arg("frame");
    }
    // SAFETY: checked non-null immediately above. Zeroed first so a caller
    // that ignores the return code cannot write through a stale pointer.
    unsafe { *frame = LlSenderFrame::empty() };
    if sender.is_null() {
        return null_arg("sender");
    }

    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let taken = match guard::catch(|| handle.sender.acquire()) {
        Ok(taken) => taken,
        Err(message) => return set_error(LL_ERR_PANIC, message),
    };
    let Some(buf) = taken else {
        clear_error();
        return LL_AGAIN;
    };

    // Box first, then take the pointer: `data` must point into the buffer
    // the token owns, not into a temporary that is about to move.
    let mut boxed = Box::new(buf);
    let window = boxed.fill_mut();
    let filled = LlSenderFrame {
        data: window.as_mut_ptr(),
        len: window.len(),
        row_bytes: handle.info.row_bytes,
        token: into_token(*boxed),
    };
    clear_error();
    // SAFETY: `frame` checked non-null at the top of this function.
    unsafe { *frame = filled };
    LL_OK
}

/// Hand a filled frame to the sender, and take the token back.
///
/// Never blocks and never fails on a live handle. [`LL_AGAIN`] means the
/// submit queue was full and the **oldest** queued frame was dropped to
/// make room for this one — newest-wins, because a live source that falls
/// behind should send the current picture rather than crawl through a
/// backlog. The frame was still accepted; the code is there so a host can
/// count what its own producer cost.
///
/// The frame is zeroed on return either way, so the natural C shape — one
/// exit path that submits — cannot submit twice.
///
/// # Safety
///
/// `sender` must be a live handle; `frame` must point to an
/// [`LlSenderFrame`] filled by [`lunalux_sender_acquire`] and not already
/// submitted or released.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_submit(
    sender: *mut LlSender,
    frame: *mut LlSenderFrame,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if frame.is_null() {
        return null_arg("frame");
    }
    // SAFETY: checked non-null; the caller guarantees this is a frame this
    // library filled.
    let token = unsafe { (*frame).token };
    if token.is_null() {
        return null_arg("frame.token");
    }
    // Cleared before the submit, so a double submit is a named refusal
    // rather than a double free: the second call finds a null token.
    // SAFETY: as above.
    unsafe { *frame = LlSenderFrame::empty() };

    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let delivered = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_sender_acquire`, handed back exactly once — the clear
        // above makes "exactly once" true even if C calls twice.
        let buf = unsafe { Box::from_raw(token.cast::<FrameBuf>()) };
        handle.sender.submit(*buf)
    });
    match delivered {
        Ok(lunalux_stream::Delivery::EvictedOldest) => {
            clear_error();
            LL_AGAIN
        }
        Ok(_) => {
            clear_error();
            LL_OK
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

/// Give a frame buffer back unsent.
///
/// For the path where a host acquired a buffer and then could not fill it.
/// Idempotent against a zeroed frame (a null token is a no-op), so the
/// natural C shape — release on every path out that did not submit — is
/// safe even when there was nothing to release.
///
/// # Safety
///
/// `frame` must be null, or point to an [`LlSenderFrame`] filled by
/// [`lunalux_sender_acquire`] and not already submitted or released. Its
/// `data` must not be written afterwards.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_frame_release(frame: *mut LlSenderFrame) {
    if frame.is_null() {
        return;
    }
    // SAFETY: checked non-null; the caller guarantees this is a frame this
    // library filled.
    let token = unsafe { (*frame).token };
    if token.is_null() {
        return;
    }
    // Cleared before the drop, so a double release is a no-op rather than a
    // double free.
    // SAFETY: as above.
    unsafe { *frame = LlSenderFrame::empty() };
    let _ = guard::catch(|| {
        // SAFETY: `token` is the `Box::into_raw` from
        // `lunalux_sender_acquire`, handed back exactly once — the clear
        // above makes "exactly once" true even if C calls twice.
        drop(unsafe { Box::from_raw(token.cast::<FrameBuf>()) });
    });
}

/// This session's counters as of now.
///
/// # Safety
///
/// `sender` must be a live handle; `out` must point to writable storage for
/// one [`LlSenderStats`].
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_stats(
    sender: *const LlSender,
    out: *mut LlSenderStats,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if out.is_null() {
        return null_arg("out");
    }
    // SAFETY: both checked non-null; the caller guarantees liveness and
    // writability.
    let handle = unsafe { &*sender };
    let stats = match guard::catch(|| {
        let snapshot = handle.sender.stats();
        let audio = handle
            .audio
            .as_ref()
            .map_or((0, 0, 0, 0, 0), |ring| ring.counters());
        let buffered = handle
            .audio
            .as_ref()
            .map_or(0, |ring| ring.buffered_frames() as u32);
        LlSenderStats {
            frames_submitted: snapshot.frames_submitted,
            frames_sent: snapshot.frames_sent,
            frames_dropped_queue_full: snapshot.frames_dropped_queue_full,
            slots_skipped: snapshot.slots_skipped,
            packets_queued: snapshot.packets_queued,
            packets_sent: snapshot.tx.packets,
            payload_bytes: snapshot.payload_bytes,
            packets_late: snapshot.tx.packets_late,
            late_ns_max: snapshot.tx.late_ns_max,
            drops_send_blocked: snapshot.tx.drops_send_blocked,
            audio_frames_pushed: audio.0,
            audio_frames_dropped: audio.1,
            audio_frames_silence: audio.2,
            audio_samples_clipped: audio.3,
            audio_buffer_frames: buffered,
            audio_buffer_peak_frames: audio.4 as u32,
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

/// Stop this sender and release it.
///
/// The frame in flight is finished rather than truncated and the packets
/// already queued are given time to depart, so this can take up to a frame
/// period — a stream that ends mid-frame is a damaged frame at the far end,
/// and ending cleanly is worth the millisecond. Null is a no-op.
///
/// # Safety
///
/// `sender` must be a handle from [`lunalux_sender_open`] that has not
/// already been freed, and must not be used afterwards. Any frame acquired
/// from it must have been submitted or released first.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_free(sender: *mut LlSender) {
    if sender.is_null() {
        return;
    }
    // SAFETY: the caller contract above — the pointer `lunalux_sender_open`
    // boxed, handed back exactly once.
    let owned = unsafe { Box::from_raw(sender) };
    let _ = guard::catch(|| {
        lock(&owned.engine).stop_sender(owned.session);
    });
    clear_error();
}

/// Hand this sender a block of the host's audio.
///
/// `samples` is **channel-interleaved 32-bit float**, `frames ×
/// LlSenderInfo::audio_channels` values long, nominally in ±1.0. A host
/// with planar audio interleaves it first, or asks its own pipeline for
/// interleaved — which is one call in OBS and is what the plugin does.
///
/// Returns [`LL_OK`] when the block was taken, [`LL_AGAIN`] when the
/// buffer had no room for the whole of it and it was **refused whole**
/// (half a block is a click in the middle of somebody's sentence), and
/// [`LL_ERR_CONFIG`] on a sender with no audio essence.
///
/// **Never blocks**, which is what makes it safe to call from a host's
/// audio callback — a callback that waits stalls the host's whole audio
/// pipeline. Nothing here allocates or takes a lock either.
///
/// Samples outside the wire format's range are clamped to it and counted
/// in [`LlSenderStats::audio_samples_clipped`]. That decision is made here
/// rather than deeper down, deliberately: see the crate's `audio` module
/// docs.
///
/// # Safety
///
/// `sender` must be a live handle; `samples` must point to at least
/// `frames × channels` readable `float`s.
#[no_mangle]
pub unsafe extern "C" fn lunalux_sender_audio_push(
    sender: *mut LlSender,
    samples: *const f32,
    frames: u32,
) -> i32 {
    if sender.is_null() {
        return null_arg("sender");
    }
    if samples.is_null() {
        return null_arg("samples");
    }
    // SAFETY: the caller contract — a live handle, borrowed for this call.
    let handle = unsafe { &*sender };
    let Some(ring) = handle.audio.as_ref() else {
        return set_error(
            LL_ERR_CONFIG,
            "this sender has no audio essence — give it an `audio_destination` to open one",
        );
    };
    if frames == 0 {
        clear_error();
        return LL_OK;
    }

    let count = frames as usize * ring.channels();
    // SAFETY: the caller contract above — `frames × channels` readable
    // floats, borrowed only for this call.
    let block = unsafe { std::slice::from_raw_parts(samples, count) };
    match guard::catch(|| ring.push(block, frames as usize)) {
        Ok(true) => {
            clear_error();
            LL_OK
        }
        Ok(false) => {
            clear_error();
            LL_AGAIN
        }
        Err(message) => set_error(LL_ERR_PANIC, message),
    }
}

// ------------------------------------------------------------------ helpers

/// One essence's description as SDP text.
///
/// [`LlEssence::All`] is the description as it stands. The other two keep
/// only their own `m=` section — which is a complete and valid description
/// on its own, because every LunaLux sender writes its `c=`,
/// `a=source-filter`, `a=rtcp`, `a=ts-refclk` and `a=mediaclk` at the
/// *media* level rather than the session level. Nothing is rewritten; a
/// section is either there or it is not.
fn only(
    mut description: lunalux_sdp::model::StreamDescription,
    essence: LlEssence,
) -> Result<String, (i32, String)> {
    let wanted = match essence {
        LlEssence::All => return Ok(description.to_sdp_string()),
        LlEssence::Video => MediaType::Video,
        LlEssence::Audio => MediaType::Audio,
    };
    description.media.retain(|media| media.media_type == wanted);
    if description.media.is_empty() {
        return Err((
            LL_ERR_CONFIG,
            format!(
                "this sender carries no {} essence",
                match essence {
                    LlEssence::Audio => "audio",
                    _ => "video",
                }
            ),
        ));
    }
    Ok(description.to_sdp_string())
}

/// A configuration read across the wall, with the interface kept beside it
/// because both the SDP's origin address and the session need it.
struct Planned {
    config: SenderConfig,
    interface: InterfaceSelector,
}

/// Read one [`LlSenderConfig`] into a `SenderConfig`, refusing anything
/// `lunalux-stream` would refuse and naming the field at fault.
///
/// # Safety
///
/// `config`'s strings must be null or NUL-terminated C strings that outlive
/// the call.
unsafe fn plan(config: &LlSenderConfig) -> Result<Planned, (i32, String)> {
    if config.destination.is_null() {
        return Err((
            LL_ERR_CONFIG,
            "say where this sender sends (`destination`), as address:port".to_string(),
        ));
    }
    // SAFETY: the caller contract — NUL-terminated, borrowed for this call.
    let destination = unsafe { CStr::from_ptr(config.destination) }
        .to_str()
        .map_err(|_| {
            (
                LL_ERR_CONFIG,
                "the destination is not valid UTF-8".to_string(),
            )
        })?
        .trim();
    let destination = SocketAddrV4::from_str(destination).map_err(|_| {
        (
            LL_ERR_CONFIG,
            format!("`{destination}` is not an address:port — try 239.21.10.9:5004"),
        )
    })?;

    // SAFETY: as above; `interface_selector` states the same contract.
    let interface = unsafe { interface_selector(config.interface) }
        .map_err(|code| (code, "the interface name is not valid UTF-8".to_string()))?;

    let format = VideoFormat::ycbcr422_10(Colorimetry::from(config.colorimetry));
    let mut planned = SenderConfig::new(
        destination,
        format,
        config.width,
        config.height,
        Rational::new(config.fps_num, config.fps_den),
    )
    .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?
    .with_interface(interface.clone())
    // Whose clock this sender free-runs on, resolved *here* rather than
    // left to the engine. The engine fills it in when it opens a session,
    // which is enough for a sender that is running — but a standing NMOS
    // sender is advertised by `lunalux_sender_describe`, which never opens
    // one, and a transport file with no `a=ts-refclk` is refused outright
    // by receivers that mandate the line (OBS-FIX-03: a Blackmagic
    // converter 400s the IS-05 patch). Resolving it on this path is also
    // what makes the prediction and the authority agree.
    .with_local_mac(host_clock_identity(&interface))
    .with_multicast_loop(config.multicast_loop != 0);
    if config.ttl != 0 {
        planned = planned.with_ttl(config.ttl);
    }
    if !config.name.is_null() {
        // SAFETY: the caller contract — null or NUL-terminated.
        let name = unsafe { CStr::from_ptr(config.name) }
            .to_str()
            .map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    "the sender name is not valid UTF-8".to_string(),
                )
            })?
            .trim();
        if !name.is_empty() {
            planned = planned.with_name(name);
        }
    }
    // The audio essence, when one is asked for. Everything about it is
    // fixed except where it goes and how wide it is — see
    // `LlSenderConfig::audio_channels` on why there is no format field.
    if !config.audio_destination.is_null() {
        // SAFETY: the caller contract — null or NUL-terminated.
        let text = unsafe { CStr::from_ptr(config.audio_destination) }
            .to_str()
            .map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    "the audio destination is not valid UTF-8".to_string(),
                )
            })?
            .trim();
        if !text.is_empty() {
            let destination = SocketAddrV4::from_str(text).map_err(|_| {
                (
                    LL_ERR_CONFIG,
                    format!("`{text}` is not an audio address:port — try 239.21.10.9:5006"),
                )
            })?;
            let channels = if config.audio_channels == 0 {
                2
            } else {
                config.audio_channels
            };
            let format = AudioFormat::new(SampleFormat::L24, AUDIO_SAMPLE_RATE, channels)
                .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
            let mut audio = AudioConfig::new(destination).with_format(format);
            if config.audio_packet_time_us != 0 {
                audio = audio.with_ptime_ns(u64::from(config.audio_packet_time_us) * 1_000);
            }
            // Refused here rather than at session start, so a bad channel
            // count names itself instead of arriving as a packetize error.
            audio
                .samples_per_packet()
                .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?;
            planned = planned.with_audio(audio);
        }
    }

    Ok(Planned {
        config: planned,
        interface,
    })
}

/// The fallible body of [`lunalux_sender_open`], in ordinary Rust.
fn open(shared: &SharedEngine, read: Planned) -> Result<LlSender, (i32, String)> {
    let audio_format = read.config.audio.as_ref().map(|audio| audio.format);
    let info = LlSenderInfo {
        width: read.config.width,
        height: read.config.height,
        fps_num: read.config.frame_rate.num,
        fps_den: read.config.frame_rate.den,
        frame_bytes: read.config.frame_bytes(),
        row_bytes: read
            .config
            .format
            .row_bytes(read.config.width)
            .map_err(|e| (LL_ERR_CONFIG, e.to_string()))?,
        rtcp_port: read.config.rtcp_port.unwrap_or(0),
        audio_channels: audio_format.map_or(0, |format| format.channels),
        audio_sample_rate: audio_format.map_or(0, |format| format.sample_rate),
    };

    // The ring is created before the session, and the session is handed the
    // other end of it: a sender with an audio essence emits from the first
    // packet, and what it emits until the host pushes anything is silence —
    // `lunalux-stream`'s own rule, deliberately a real stream rather than an
    // absent one.
    let ring = audio_format.map(|format| AudioRing::new(&format));
    let source: Box<dyn lunalux_stream::AudioSource> = match &ring {
        Some(ring) => Box::new(RingSource::new(Arc::clone(ring))),
        None => Box::new(lunalux_stream::Silence),
    };
    let sender = lock(shared)
        .add_sender_with_audio(read.config, source)
        .map_err(|e| (LL_ERR_OPEN, e.to_string()))?;
    Ok(LlSender {
        engine: shared.clone(),
        session: sender.id(),
        sender,
        info,
        audio: ring,
    })
}

/// The address a described sender's `o=` line will carry.
///
/// Read off the named interface, exactly as Bench predicts its own standing
/// senders' descriptions (`pattern_sender::registration`). Unspecified when
/// there is no such interface or it has no address — an honest `0.0.0.0`
/// rather than a guess at which of this machine's addresses is meant.
fn origin_address(interface: &InterfaceSelector) -> Ipv4Addr {
    match interface {
        InterfaceSelector::Address(address) => *address,
        InterfaceSelector::Name(name) => lunalux_net::find_interface(name)
            .ok()
            .flatten()
            .and_then(|found| found.primary_ipv4())
            .unwrap_or(Ipv4Addr::UNSPECIFIED),
        _ => Ipv4Addr::UNSPECIFIED,
    }
}

impl From<LlColorimetry> for Colorimetry {
    fn from(value: LlColorimetry) -> Self {
        match value {
            LlColorimetry::Unspecified => Colorimetry::Unspecified,
            LlColorimetry::Bt601 => Colorimetry::Bt601,
            LlColorimetry::Bt709 => Colorimetry::Bt709,
            LlColorimetry::Bt2020 => Colorimetry::Bt2020,
            LlColorimetry::Bt2100 => Colorimetry::Bt2100,
        }
    }
}
