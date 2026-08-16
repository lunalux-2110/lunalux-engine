//! Moving UDP packets at 2110 rates on ordinary OS network stacks —
//! the "works like Rivermax, isn't Rivermax" layer.
//!
//! Owns every platform-specific networking trick (multicast joins, buffer
//! sizing, batched RX/TX, pacing) so the crates above stay portable. Knows
//! nothing about RTP or 2110: bytes and timestamps in and out, per
//! `../lunalux-meta/interfaces/packet-model.md`. Goal doc:
//! `../lunalux-meta/goals/lunalux-net.md`. Implementation starts at M2.
