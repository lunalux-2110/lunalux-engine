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
//! lunalux-bench --device 10.0.0.2 --iface en5
//! → open http://127.0.0.1:7810
//! ```
//!
//! The binary is a thin shell over this library: everything it does is
//! reachable from [`app::App`] and [`server::serve`], which is what lets
//! `tests/smoke.rs` drive a whole run — device, measurement, verdict,
//! manifest — with no hardware attached.

pub mod app;
pub mod arrival;
pub mod catalog;
pub mod clock;
pub mod counters;
pub mod measure;
pub mod results;
pub mod run;
pub mod server;
pub mod status;
pub mod ui;
pub mod verdict;
pub mod watch;
