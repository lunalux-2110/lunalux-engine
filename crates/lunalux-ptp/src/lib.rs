//! LunaLux PTP — a follower-only IEEE 1588-2008 client for the SMPTE
//! ST 2059-2 profile.
//!
//! Goal doc: `../lunalux-meta/decisions/0027-ptp-follower-mac-first.md`.
//!
//! # What this crate is for
//!
//! Everything LunaLux sends today declares `a=ts-refclk:localmac` — a
//! free-running clock related to nothing. The 2026-09-20 bench day proved
//! the cost: a PTP-locked Blackmagic converter genlocks our free-running
//! *video* but will not embed our free-running *audio* into its SDI output
//! (NMOS-FIX-02). Audio to real broadcast gear needs LunaLux to be a PTP
//! follower on the house clock.
//!
//! # The three decisions that shape it
//!
//! **Follower only, never a grandmaster** (ADR 0027 §1). There is no
//! Announce transmitter, no Sync transmitter and no BMCA participation in
//! this crate. The only message it emits is a `Delay_Req`.
//!
//! **It disciplines a virtual clock, never the operating system's.** macOS
//! has no PHC and no supported way to slew the system clock; `research/01`
//! banned NTP-disciplined clocks from media timing; and the bench
//! grandmaster runs an *arbitrary* timescale whose "time" is a counter
//! since it booted. [`servo::DisciplinedClock`] is an affine estimator
//! from the local timestamp domain onto the grandmaster's, which needs no
//! privilege on macOS and makes the ARB timescale a label rather than a
//! problem.
//!
//! **Timestamp quality is a first-class fact, not a footnote** (ADR 0027
//! §5). [`servo::TimestampQuality`] picks the servo's gains, appears in
//! every report, and is the reason this crate's Linux and macOS paths are
//! measured against each other rather than assumed equivalent.
//!
//! # The bring-up finding
//!
//! `ptp4l` reaches `UNCALIBRATED` against the bench grandmaster and stays
//! there forever, emitting no offset samples — the state LX-01 §3 handed
//! over. **It is not the ARB timescale**, which is what its log points at
//! and which costs this crate nothing.
//!
//! It is the delay exchange. The grandmaster answers a Delay_Req encoded
//! the 1588-2008 way (`PTPv2`, `controlField` 1 — ours) with our identity
//! and sequence correctly echoed, and answers `ptp4l`'s 1588-2019-style
//! request (`PTPv2.1`, `controlField` 0) with **a different device's
//! `requestingPortIdentity`** and **its own Sync sequence counter**.
//! `ptp4l` correctly discards those, never obtains a path delay, and so
//! never emits an offset. This crate's follower locks against the same
//! grandmaster under spec-strict matching. See
//! [`follower::DelayRespMatch`] for the measured comparison.
//!
//! # Using it
//!
//! ```no_run
//! use lunalux_ptp::{run, servo::TimestampQuality, follower::DelayRespMatch, wire};
//! # fn main() -> std::io::Result<()> {
//! let cfg = run::RunConfig {
//!     interface: "en5".to_string(),
//!     group: wire::PRIMARY_GROUP,
//!     domain: wire::SMPTE_DEFAULT_DOMAIN,
//!     seconds: 45.0,
//!     quality: TimestampQuality::Software,
//!     servo: lunalux_ptp::servo::ServoConfig::for_quality(TimestampQuality::Software),
//!     match_mode: DelayRespMatch::Strict,
//!     delay_req_interval_s: 1.0,
//!     path_delay_filter_len: 8,
//!     warmup_samples: 120,
//! };
//! let mut io = lunalux_ptp::open_io(&cfg)?;
//! let summary = run::run(io.as_mut(), &cfg, "studio-mac")?;
//! println!("{}", summary.render_text());
//! # Ok(())
//! # }
//! ```

pub mod bridge;
pub mod follower;
pub mod lockwatch;
pub mod run;
pub mod scan;
pub mod service;
pub mod servo;
pub mod sys;
pub mod wire;

use std::io;

/// Opens the platform's PTP sockets for a run.
///
/// macOS ignores [`run::RunConfig::quality`] beyond reporting it: there is
/// no hardware timestamping to ask for (ADR 0027).
pub fn open_io(cfg: &run::RunConfig) -> io::Result<Box<dyn sys::PtpIo>> {
    #[cfg(target_os = "macos")]
    {
        if cfg.quality == servo::TimestampQuality::Hardware {
            return Err(io::Error::other(
                "macOS has no NIC PHC and no hardware timestamping (ADR 0027); \
                 run with software timestamps",
            ));
        }
        Ok(Box::new(sys::darwin::DarwinIo::open(
            &cfg.interface,
            cfg.group,
        )?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(sys::linux::LinuxIo::open(
            &cfg.interface,
            cfg.group,
            cfg.quality,
        )?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = cfg;
        Err(io::Error::other(
            "lunalux-ptp has socket timestamping backends for macOS and Linux only",
        ))
    }
}
