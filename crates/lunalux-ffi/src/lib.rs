//! A minimal C ABI over the LunaLux receiver, and over this machine's NMOS
//! node.
//!
//! This crate exists so a host application that is not Rust can carry ST
//! 2110-20 video in either direction: receive a stream (open a receiver
//! from an SDP string, take the newest frame, close) and send one (describe
//! it, open it, fill frames, close). Its consumer is the `lunalux-obs`
//! plugin — the source (O-02) and the output (O-03) — and the surface is
//! deliberately sized to it.
//! Goal doc for the layer beneath it: `../lunalux-meta/goals/lunalux-stream.md`.
//!
//! **N-03 added the second half of the door** (ADR 0022): `lunalux_node_*`,
//! which is how an application puts its own resources on this machine's one
//! NMOS node and hears what a controller asks of them. It is the same
//! shape of surface for the same reason — the plugin speaks C to us and we
//! speak the project's own Rust to the engine — and it is documented in
//! [`node`]. Nothing there blocks, and an application with no node service
//! on its machine simply has no NMOS presence, which is a sentence rather
//! than an error.
//!
//! # Why so small
//!
//! Two existing design choices carry almost all of it. A receiver's *entire*
//! configuration is an SDP string, because
//! `ReceiverConfig::from_stream_description` already exists — so there is
//! no config struct to flatten, no geometry to validate on this side, and
//! nothing for a host to get wrong except the text an operator pasted. And
//! `FrameReceiver::try_recv_latest` is already newest-wins and never
//! blocks, which is exactly what a display's tick wants and is what makes
//! this ABI safe to call from a host's video thread.
//!
//! **O-03 added the sender half**, on the same terms: the OBS *output* is
//! a second real consumer, so the surface is sized to it and no further.
//! It is not the receiver's mirror image, because the two are not
//! symmetrical facts — a receiver is configured by an SDP it is given, a
//! sender generates one — but the *rules* are the same, and that is the
//! part a consumer has to learn only once. See [`sender`].
//!
//! **TOOL-08 added a run log** (`lunalux_log_*`): a host opens this
//! process's log the way a CLI tool's `--log` does and writes `stages`
//! records into it, so Bench's Timing page draws where the host's time goes
//! beside the wall's. See [`runlog`].
//!
//! # What crosses, and how
//!
//! ```c
//! LlEngine *engine = lunalux_engine_new();
//!
//! LlReceiver *rx = NULL;
//! if (lunalux_receiver_open_sdp(engine, sdp_text, "en7", &rx) != LL_OK) {
//!         fprintf(stderr, "%s\n", lunalux_last_error());   /* readable, not a code */
//!         return;
//! }
//!
//! LlStreamInfo info;
//! lunalux_receiver_info(rx, &info);            /* geometry, rate, colorimetry */
//!
//! for (;;) {                                   /* the host's tick */
//!         LlVideoFrame frame;
//!         size_t skipped;
//!         if (lunalux_receiver_try_recv_latest(rx, &frame, &skipped) != LL_OK)
//!                 continue;                    /* LL_AGAIN: nothing waiting */
//!         use_pixels(frame.data, frame.len);   /* wire-native pgroups */
//!         lunalux_video_frame_release(&frame); /* exactly once, always */
//! }
//!
//! lunalux_receiver_free(rx);
//! lunalux_engine_free(engine);
//! ```
//!
//! and the send path is the same picture backwards — `acquire` a buffer,
//! fill it with wire-native pixels, `submit` it:
//!
//! ```c
//! LlSenderConfig config = { .destination = "239.21.10.9:5004", .interface = "en7",
//!                           .width = 1920, .height = 1080,
//!                           .fps_num = 60, .fps_den = 1,
//!                           .colorimetry = LlColorimetry_Bt709 };
//!
//! LlSender *tx = NULL;
//! if (lunalux_sender_open(engine, &config, &tx) != LL_OK)
//!         return;                              /* lunalux_last_error() says why */
//!
//! LlSenderFrame frame;                         /* the host's every frame */
//! if (lunalux_sender_acquire(tx, &frame) == LL_OK) {
//!         pack_pixels(frame.data, frame.len, frame.row_bytes);
//!         lunalux_sender_submit(tx, &frame);   /* takes the token back */
//! }                                            /* LL_AGAIN: skip this one */
//!
//! lunalux_sender_free(tx);
//! ```
//!
//! Four rules hold across the whole surface, and they are the whole
//! contract:
//!
//! 1. **Every entry point catches panics.** Unwinding into C is undefined
//!    behaviour. See [`guard`].
//! 2. **Every failure leaves a sentence, not just a code.**
//!    [`lunalux_last_error`](error::lunalux_last_error) is thread-local and
//!    valid until the next call on that thread.
//! 3. **Every frame token is handed back exactly once.** An `LL_OK` from
//!    `try_recv_latest` owes one `lunalux_video_frame_release`; an `LL_OK`
//!    from `lunalux_sender_acquire` owes one `lunalux_sender_submit` or
//!    one `lunalux_sender_frame_release`. The token owns a pooled buffer;
//!    a lost token is a buffer the pool never gets back.
//! 4. **Nothing on the frame path takes the engine lock**, so a host's
//!    video thread cannot block behind its UI thread.
//!
//! # The header
//!
//! `include/lunalux.h` is generated by `cbindgen` from this crate and
//! checked in, so consumers need no Rust tooling to build against it, and
//! `tests/header_matches.rs` fails if it drifts from the exports. Regenerate
//! with `cbindgen --config cbindgen.toml --crate lunalux-ffi --output
//! include/lunalux.h`.
//!
//! # Licensing note for GPL consumers
//!
//! This crate is `MIT OR Apache-2.0` like the rest of the workspace. A
//! GPLv2 consumer (`lunalux-obs`) must take the **MIT** arm: the FSF does
//! not consider Apache-2.0 compatible with GPLv2. ADR 0003, amended
//! 2026-09-13.

// This crate is a boundary: `unsafe` is the job, not an exception. Every
// block carries the SAFETY comment conventions.md asks for, and the
// established FFI pattern (`lunalux-net/src/sys.rs`,
// `lunalux-timebase/src/sys/darwin.rs`) is the precedent it follows.
#![deny(missing_docs)]

mod audio;
mod audio_receiver;
mod codec;
mod engine;
mod error;
mod groups;
mod guard;
mod node;
mod receiver;
mod runlog;
mod sender;

pub use audio_receiver::{
    lunalux_audio_receiver_free, lunalux_audio_receiver_info, lunalux_audio_receiver_note_video,
    lunalux_audio_receiver_open_sdp, lunalux_audio_receiver_read, lunalux_audio_receiver_stats,
    lunalux_audio_receiver_sync_note, LlAudioInfo, LlAudioRead, LlAudioReceiver, LlAudioStats,
    LlAvAlignment, LL_AUDIO_MAX_FILL_MS,
};
pub use codec::lunalux_codec_list;
pub use engine::{
    lunalux_engine_free, lunalux_engine_new, lunalux_engine_new_on_host_clock,
    lunalux_engine_now_ns, lunalux_string_free, lunalux_version, LlEngine,
};
pub use error::{
    lunalux_last_error, LL_AGAIN, LL_ERR_CODEC, LL_ERR_CONFIG, LL_ERR_NULL_ARG, LL_ERR_OPEN,
    LL_ERR_PANIC, LL_ERR_SDP, LL_OK,
};
pub use groups::{lunalux_group_check, lunalux_group_suggest, LL_GROUP_TAKEN};
pub use node::{
    lunalux_node_attach, lunalux_node_attach_as, lunalux_node_change_release, lunalux_node_detach,
    lunalux_node_host_version, lunalux_node_leave, lunalux_node_presence,
    lunalux_node_receiver_closed, lunalux_node_receiver_report, lunalux_node_receiver_report_audio,
    lunalux_node_register_receiver, lunalux_node_register_receiver_accepting,
    lunalux_node_register_sender, lunalux_node_remove, lunalux_node_sender_transmitting,
    lunalux_node_take_change, lunalux_node_take_sender_change, LlNode, LlNodeChange,
};
pub use runlog::{lunalux_log_close, lunalux_log_open, lunalux_log_stages, lunalux_log_wanted};
pub use sender::{
    lunalux_sender_acquire, lunalux_sender_audio_push, lunalux_sender_describe,
    lunalux_sender_fill_planar, lunalux_sender_finish, lunalux_sender_frame_release,
    lunalux_sender_free, lunalux_sender_info, lunalux_sender_open, lunalux_sender_sdp,
    lunalux_sender_stats, lunalux_sender_submit, lunalux_sender_take_interval, LlCodecInterval,
    LlEssence, LlPlanarFill, LlPlanarFrame, LlSender, LlSenderConfig, LlSenderContinuity,
    LlSenderFrame, LlSenderInfo, LlSenderStats, LlThreadReservation, LL_FRAMES_PGROUPS,
    LL_FRAMES_PLANAR_444, LL_TAKE_LIVE, LL_TAKE_QUEUED,
};

pub use receiver::{
    lunalux_interface_has_default_route, lunalux_interface_list, lunalux_media_interface,
    lunalux_receiver_capture_fallback, lunalux_receiver_essence, lunalux_receiver_free,
    lunalux_receiver_info, lunalux_receiver_open_sdp, lunalux_receiver_open_sdp_with_codecs,
    lunalux_receiver_receive_path, lunalux_receiver_stats, lunalux_receiver_try_recv_latest,
    lunalux_video_frame_release, LlColorimetry, LlReceiver, LlReceiverStats, LlStreamInfo,
    LlVideoFrame,
};
