//! LunaLux dev viewer: an ST 2110 stream in a window, unpacked to RGB on
//! the GPU.
//!
//! Goal doc: ADR 0004 (`../lunalux-meta/decisions/0004-graphics-and-gui.md`),
//! which carves this tool out as the "internal dev tool" egui is allowed in
//! and calls it explicitly throwaway-adjacent: **its value is proving the
//! wgpu video path, not its chrome.** So the parts worth reading twice are
//! [`unpack`] (the shader and its CPU-parity contract) and [`gpu`] (how a
//! device is obtained, with and without a window); the window itself is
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
//!                                        RGBA8 texture ─▶ blit ─▶ window
//! ```
//!
//! This is a package with a library target only so its pieces can be
//! tested: `tests/shader_cpu_parity.rs` runs the shader headlessly against
//! `st2110_core::convert`, which is the one acceptance criterion of M3-01
//! that a screenshot cannot demonstrate. Nothing outside this package is
//! meant to depend on it.

pub mod app;
/// M5-01b: the second essence — ST 2110-30 out of the speakers, and the
/// measured A/V skew beside the picture.
pub mod audio;
pub mod autopick;
pub mod gpu;
pub mod parent_watch;
pub mod profile;
// The GPU thread P-02 moved the frame path onto. Internal: nothing
// outside this package should be reaching for it.
pub(crate) mod render;
pub mod responsiveness;
// L-01: what a viewer run puts in its log file, and how often. Internal
// for the same reason `render` is.
pub(crate) mod runlog;
pub mod snapshot;
pub mod source;
pub mod synthetic;
pub mod unpack;
pub mod viewstats;
