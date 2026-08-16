//! NMOS node: IS-04 registration/discovery and IS-05 connection management.
//!
//! Control-plane crate (async is appropriate here, per ADR 0001's rider).
//! Makes LunaLux senders/receivers visible to and patchable by broadcast
//! control systems — including the Blackmagic converter's built-in registry.
//! Goal doc: `../lunalux-meta/goals/lunalux-nmos.md`. Implementation at M6.
