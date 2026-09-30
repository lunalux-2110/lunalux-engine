//! LunaLux's window: received ST 2110 streams, unpacked to RGB on the GPU
//! and composed into one surface.
//!
//! Goal doc: ADR 0004 (`../lunalux-meta/decisions/0004-graphics-and-gui.md`),
//! which carves the dev viewer out as the "internal dev tool" egui is
//! allowed in and calls it explicitly throwaway-adjacent: **its value is
//! proving the wgpu video path, not its chrome.** So the parts worth
//! reading twice are [`unpack`] (the shader and its CPU-parity contract),
//! [`gpu`] (how a device is obtained, with and without a window) and
//! [`layout`] (where each stream's picture lands); the window itself is
//! deliberately plain.
//!
//! ```text
//!   pcap fixture ──┐
//!                  ├─▶ PacketSource ─▶ lunalux-stream session ─▶ VideoFrame
//!   live socket ───┘                                              │
//!                                                   wire-native pgroups
//!                                                                 ▼
//!                            unpack_ycbcr422_10.wgsl  (compute, on the GPU)
//!                                                                 ▼
//!                       RGBA8 texture ─▶ blit into this stream's tile ─▶ window
//! ```
//!
//! # Why this is a crate and not a tool
//!
//! It was `lunalux-viewer-dev`'s library target until MV-01, when the
//! multiviewer became its second caller — the same rule that made
//! `lunalux-pcap` a crate once a third tool wanted to read a capture
//! (M2-02's rule). Two binaries now sit on it:
//!
//! | Binary | What it adds |
//! |---|---|
//! | `viewer-dev` | argument handling for one window of N streams |
//! | `lunalux-multiview` | a [`layout`], a layout *file*, and tiles a controller can patch |
//!
//! The split is deliberately at the *window*, not below it: invariant 4 of
//! `goals/app-family.md` says windows are composition surfaces and
//! one-stream-one-window is policy rather than architecture, so everything
//! here takes N streams and the binaries differ only in where the pictures
//! go and what is written over them.
//!
//! # One process, one tap
//!
//! Whatever is on top, the sharing stops at the process boundary: N
//! streams in one process ride one RX thread and one BPF tap
//! ([`source::start`] → `Engine::add_receivers`), and two processes are
//! two taps however they were started. M4-08 measured three separate taps
//! on one interface at 37.6% loss where one shared tap lost nothing.

pub mod app;
/// M5-01b: the second essence — ST 2110-30 out of the speakers, and the
/// measured A/V skew beside the picture.
pub mod audio;
pub mod autopick;
/// MV-10: the operator's wall — its menu, hiding pointer, quit prompt and
/// per-tile debug block; MV-17: its MENU button and Mac menu bar.
pub mod chrome;
/// MV-02: the composed wall as three 10-bit planes, written on the GPU
/// straight into the frames the codec encodes. Built where `interop` below
/// is: every entry point that does work writes into plane textures
/// imported from a platform surface — an `IOSurface` (ADR 0025) or, since
/// LX-11, a dma-buf — and the compositor without them is a pipeline
/// nothing can bind.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod compose;
/// MV-12: a tile showing one tile's picture minus another's — the frames
/// matched, the subtraction on the 10-bit samples, and a PSNR.
pub(crate) mod difference;
pub mod gpu;
/// What each stage of a window's pass costs the GPU (MV-19).
pub(crate) mod gpu_timing;
/// A raw frame, read by the GPU where reassembly wrote it (MV-19).
#[cfg(target_os = "macos")]
mod host_frames;
/// MV-02: an `IOSurface` plane imported into `wgpu` as a writable texture,
/// so the composed wall is written straight into the frames the codec
/// reads; V-06: a decoded plane imported read-only, so a compressed stream
/// reaches the window with nothing copied; LX-11: a dma-buf plane imported
/// writable on Linux, so the wall is composed there too.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod interop;
/// MV-09: a tile's UMD — what it says and how it is drawn, one painter
/// for the window and the wire alike (MV-04 had two).
pub mod labels;
/// MV-01: where each stream's picture lands in the window — grid presets
/// and the fractional rectangles a custom layout file names.
pub mod layout;
/// MV-17: a wall's app menu in the Mac menu bar — Settings… on ⌘, and a
/// Quit that asks.
#[cfg(target_os = "macos")]
mod menubar;
pub mod parent_watch;
/// LX-09 / V-06: a compressed stream's decoded GPU planes (dma-bufs on
/// Linux, `IOSurface`s on macOS) imported into the window's own device.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod planar_view;
pub mod profile;
// The GPU thread P-02 moved the frame path onto. Internal: nothing
// outside this crate should be reaching for it.
pub(crate) mod render;
/// MV-02: the composed wall on its way out as its own ST 2110-22 stream —
/// the render thread's half, which knows nothing about codecs.
pub mod resend;
pub mod responsiveness;
// L-01: what a run puts in its log file, and how often. Internal for the
// same reason `render` is.
pub(crate) mod runlog;
pub mod snapshot;
pub mod source;
pub mod synthetic;
/// MV-24: `SIGTERM`/`SIGINT`/`SIGHUP` as a clean quit — Viewer's and the
/// wall's one copy of the pattern R-43 gave the engine.
pub mod termination;
pub mod unpack;
pub mod viewstats;
