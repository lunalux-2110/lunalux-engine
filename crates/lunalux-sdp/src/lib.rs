//! SDP parse/generate with the attributes ST 2110 and IPMX actually use.
//!
//! Turns SDP text into typed stream descriptions (and back). Tolerant of
//! real-device quirks: unknown attributes are preserved, problems become
//! warnings with positions, not crashes. Goal doc:
//! `../lunalux-meta/goals/lunalux-sdp.md`. Implementation starts at M1.
