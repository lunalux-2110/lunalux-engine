//! LunaLux Bench — the local web app that runs the hardware bench.
//!
//! Goal doc: `../lunalux-meta/goals/lunalux-bench.md`. It exists because
//! terminal scripts turned out to be a poor interface for hardware work:
//! they demanded jargon, made the operator run `curl` by hand, and then
//! failed silently. This does every protocol ritual itself, says in plain
//! language when something physical needs doing, verifies that it was done,
//! measures, and keeps the evidence.
//!
//! ```text
//! lunalux-bench            → open http://127.0.0.1:7810
//! ```
//!
//! Which device, which interface, which groups and where results go are
//! this machine's saved settings (`lunalux-config`), edited from the
//! Settings panel on the page itself — R-01, and the reason the tool no
//! longer needs `--device`/`--iface` on the command line to start. The
//! flags remain for a one-off and still win over the file.
//!
//! The binary is a thin shell over this library: everything it does is
//! reachable from [`app::App`] and [`server::serve`], which is what lets
//! `tests/smoke.rs` drive a whole run — device, measurement, verdict,
//! manifest — with no hardware attached.
//!
//! # One receiving process at a time
//!
//! Everything here that takes video in does so from **one** process with
//! one capture tap: a measurement joins every channel of its plan through
//! `Engine::add_receivers` ([`measure`]), and Watch opens a single
//! `viewer-dev` showing every watched channel ([`watch`]). That is not
//! tidiness — on Darwin a BPF tap is charged per interface rather than per
//! stream, and three viewer processes damaged 85% of frames on this bench
//! where the same three streams in one process damaged 0.9%
//! (`fixtures/validation/m4-14-multiview/`).
//!
//! The consequence for an operator: running the bench alongside another
//! LunaLux process that is also receiving — a `probe live`, a second
//! viewer — puts a second tap on the interface and measures that as much
//! as it measures the device. The status poller is the one exception this
//! tool makes itself: it stands down its own recurring wire sample
//! whenever [`receiving::Receiving`] says something is already receiving,
//! whether that is a Run's measurement or a Watch's viewer (M4-16 —
//! Watch used to be missed).

pub mod advertise;
pub mod app;
pub mod arrival;
mod capture_setup;
pub mod catalog;
pub mod clock;
pub mod connections;
pub mod counters;
pub mod demo;
pub mod discovery;
mod events;
pub mod follow;
// UI-05: a stream's destination as the operator types it, and whether
// another sender on this node already uses it.
mod groups;
pub mod launcher;
pub mod measure;
pub mod network;
pub mod node;
pub mod pattern_sender;
pub mod procs;
pub mod receiving;
// N-05 / ADR 0021: a registry this machine can host for a plant that
// has none. Off unless `--registry-port` names a port.
pub mod registry;
pub mod results;
pub mod row_groups;
pub mod run;
// L-01: the Settings toggle that turns this launch's run log on, and
// the two affordances for getting the file off this machine.
pub mod runlog;
pub mod sdp_paste;
pub mod server;
pub mod settings;
mod started;
pub mod startup;
pub mod status;
mod timing;
pub mod ui;
pub mod utilization;
pub mod verdict;
// V-06: LunaLux Viewer from the engine's side — its page, and the
// one-time move of the old viewer slots into its windows.
pub mod viewer_app;
pub mod walls;
pub mod watch;

/// The exact build this binary came from (`build.rs`: `git describe --tags
/// --always --dirty`, falling back to the crate version with no `.git`).
///
/// Shown on the page and in `/api/status` so an operator can tell a stale
/// process apart from the one they meant to start — the gap M4-10 fell
/// into, where a four-day-old bench silently answered for a build nobody
/// running it knew was old. `lunalux-bench-app` also compares this against
/// whatever a process already on the port reports, to decide whether to
/// adopt it or refuse to start silently behind it.
pub const VERSION: &str = env!("LUNALUX_GIT_VERSION");
