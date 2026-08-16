//! The engine proper: sessions.
//!
//! Composes `lunalux-net` + `st2110-core` + `lunalux-timebase` + `lunalux-sdp`
//! into receiver sessions ("give me this stream as frames") and, from M4,
//! sender sessions ("send these frames as this stream") — as many at once as
//! system resources allow. Frame delivery contract:
//! `../lunalux-meta/interfaces/frame-model.md`. Goal doc:
//! `../lunalux-meta/goals/lunalux-stream.md`. Implementation starts at M2.
