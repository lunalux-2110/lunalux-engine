//! The machine node service: how an application on this machine puts its
//! senders and receivers on this machine's NMOS node.
//!
//! **ADR 0022** — *the NMOS node is a machine service, not a Bench
//! feature*. ADR 0018 put one IS-04 node per machine and made LunaLux Bench
//! its host. The OBS plugin is the first *second* application that needs to
//! contribute resources to that node, and it cannot host one of its own
//! without recreating the two-nodes-one-machine race 0018 forbids. So the
//! node is reached through this: a small, versioned, **loopback-only**
//! registration API, *served by Bench today and by a dedicated daemon
//! later, with the client never learning which*.
//!
//! The design it implements is `research/nmos-shared-node.md` (N-01).
//!
//! # The two halves
//!
//! - [`Service`] is the **host** half: it owns nothing but a reference to
//!   the [`Node`](lunalux_nmos_node::Node) the host is already serving, and
//!   answers requests. No HTTP server, no threads — a host hands it a
//!   method, a path and a body, exactly as it does the node crate.
//! - [`ptp`] is the machine's **other** switchable subsystem: one PTP
//!   follower for the host, publishing a shared clock every tool reads
//!   (ADR 0030). It is here for the same reason as the node — this is the
//!   machine's service, whoever is hosting it today.
//! - [`Client`] is the **app** half: it keeps an app's resources registered
//!   and hands back the activations a controller sends, and **nothing it
//!   offers ever blocks the app**. An app with no service to talk to is an
//!   app with no NMOS presence, which is a sentence in its UI and not an
//!   error (N-01 §6).
//!
//! Both speak [`wire`], which is the contract: one module, so a field
//! renamed on one side fails to compile on the other rather than failing at
//! a bench six weeks later.
//!
//! # What crosses
//!
//! ```text
//!   attach ──────────────► token + lease
//!   receiver / sender ───► register or update, under a stable key
//!   remove ──────────────► take it off the node, keep its identity
//!   receiver-closed ─────► "I could not show it after all"
//!   sender-transmitting ─► "it is (not) on the wire"
//!   receiver-report ─────► "this is what my receivers are getting" (1 Hz)
//!   changes  ◄───────────  the long poll: what a controller has asked for
//!   resources ◄──────────  everything, for a resync
//!   detach ──────────────► give the lease back now
//! ```
//!
//! Four rules hold across all of it:
//!
//! 1. **Identity is the key, not the label.** The same key is the same NMOS
//!    resource with the same UUID, across renames, restarts and crashes. The
//!    app persists nothing; the node's state file remembers (ADR 0018).
//! 2. **Activations cross as state to reconcile, not edges to catch.** A
//!    missed message costs a resync, never a wrong send state.
//! 3. **A lease is what makes a crash and a clean quit the same problem.**
//!    Either way the resources come off the node, off the wire first, with
//!    their identities kept.
//! 4. **An app's keys live in the app's namespace.** The service prefixes
//!    them, so no app can register as one of the host's own resources and
//!    no two apps can collide.
//!
//! # Trust
//!
//! Loopback only, and no authentication beyond the lease token — the same
//! posture as Bench's own page, and ADR 0020 §4's line that interface
//! binding is LunaLux's whole security model at this stage. Nothing here is
//! reachable from a wire. A host that binds this to anything but `127.0.0.1`
//! has changed the security model of the machine, not just a port.

#![deny(missing_docs)]

mod client;
pub mod groups;
mod http;
pub mod ptp;
pub mod report;
mod service;
pub mod wire;

pub use client::{Build, Client, Presence};
pub use groups::{GroupCheck, GroupOracle, GroupSuggestion};
pub use http::{Fault, Reply};
pub use ptp::{PtpSettings, PtpStatus, PtpSupervisor};
pub use report::{
    raster_mismatch_reason, two_senders_reason, Counters, Meter, Picture, ReceiverReport,
    NOTHING_ARRIVING,
};
pub use service::{
    AttachmentSummary, Service, ServiceResponse, DEFAULT_LEASE, DEFAULT_MAX_WAIT,
    DEFAULT_MAX_WAITERS,
};
