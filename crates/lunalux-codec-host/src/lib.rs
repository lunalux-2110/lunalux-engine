//! The codec plugin host: ADR 0015's boundary, from the engine's side.
//!
//! **The engine ships no codec.** It ships this — the ability to load one
//! somebody else wrote, across a stable C ABI, so that a codec's licence
//! and patent exposure belong to its author and LunaLux's permissive
//! promise stays literal (ADR 0015 §3). The first plugin behind this
//! boundary is first-party (`lunalux-codec-pyrowave`, C-03) and the
//! boundary holds for it anyway, because the point is the ecosystem as
//! much as the licensing: someone can add a codec without asking us.
//!
//! The contract is `lunalux-meta/interfaces/codec-plugin.md`; its exact
//! spelling is `include/lunalux_codec.h`, which is committed here and is
//! what a plugin author compiles against.
//!
//! ```text
//!   ~/Library/Application Support/LunaLux/codecs/*.dylib   (or --codec-dir)
//!   ~/.local/share/lunalux/codecs/*.so                     (off the Mac)
//!        │
//!        ▼
//!   CodecRegistry::load_dir  ─── dlopen, describe, validate ──▶ LoadNote per file
//!        │                                                      (loaded / skipped and why)
//!        ▼
//!   CodecPlugin ── encoder(config) ─▶ Encoder ── begin(frame) ─▶ packet count
//!        │                                   └── take(i, buf) ─▶ coded bytes
//!        └──────── decoder(config) ─▶ Decoder ── packet(bytes) ─▶ (any number, lossy)
//!                                            └── finish(&mut frame)
//! ```
//!
//! # What this crate is careful about
//!
//! Loading someone else's code into the process is the least safe thing a
//! program can do, and this crate's job is to make every part of it that
//! *can* be made airtight airtight. Two structural guarantees carry most
//! of the weight:
//!
//! - **Nothing outlives the library it came from.** Plugins and instances
//!   hold an `Arc` to the open library, so `dlclose` happens after the last
//!   of them drops. A dangling function pointer into an unmapped page is
//!   excluded by construction, not by care.
//! - **Everything `describe` promises is checked before anything is
//!   called.** ABI version first; then strings; then every entry point the
//!   plugin's own capability flags require. A plugin that says it encodes
//!   and leaves `encode_begin` null is refused by name at load, not
//!   discovered at the first frame.
//!
//! What no amount of this survives is a plugin that segfaults. Process
//! isolation is the answer to that, and `codec-plugin.md` rule 3 says in
//! terms not to build it speculatively — so v1's containment is
//! procedural, and the landmine tests in `tests/` are what keep it honest.
//!
//! # Testing it without a codec
//!
//! `lunalux-codec-null` is an identity "codec" that moves bytes and
//! compresses nothing, built as a real `.dylib` and loaded through this
//! crate's real loader. It is what proves the host works before any real
//! codec exists, and it stays afterwards as the ABI's conformance fixture:
//! a second implementation of the contract, which is the only thing that
//! can tell "the host is right" apart from "the host and the one plugin
//! agree".

pub mod abi;
mod error;
mod frame;
mod gpu_lock;
mod library;
mod plugin;
mod registry;

pub use error::CodecError;
pub use frame::{CodecFrame, CodecFrameMut, FrameStorage, FrameStorageMut, Plane, PlaneMut};
pub use gpu_lock::{gpu_start_up, GpuStartUp};
pub use plugin::{Chroma, CodecConfig, CodecInfo, CodecPlugin, Decoder, Depth, Encoder};
pub use registry::{decodable_media_types, CodecRegistry, LoadNote, PLUGIN_EXTENSION};
