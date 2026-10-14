//! Why a clock left lock: one line per event, with the cause (PTP-09).
//!
//! N-31 watched prawnstar's clock go locked → settling for 5.8 s → locked,
//! the error 9.6 µs → 151 µs, and nothing anywhere said why. Every sender
//! on the machine waits for the clock through that, and a controller sees
//! the machine's PTP go amber. [`LockWatch`] reads the follower's samples
//! and says, at the moment it happens, what the clock did and what was
//! going on around it.
//!
//! It only reads samples and never steers anything, so a recorded run
//! replays through it to the same words.

use std::collections::VecDeque;

use crate::follower::OffsetSample;
use crate::servo::LockState;

/// How far back the facts around a lock loss are gathered. The servo acts
/// on a median of 31 samples — about four seconds — so whatever moved it
/// started within that, and a little more.
pub const LOOK_BACK_NS: f64 = 6e9;

/// A grandmaster time jump this large in one Sync interval is a step of
/// the grandmaster's clock, not arrival noise. M7-01 put this Mac's
/// socket-stamp noise at 356 µs p99, and a jump is the difference of two
/// such stamps; a millisecond is clear of both.
pub const GRANDMASTER_JUMP_NS: f64 = 1_000_000.0;

/// A Sync whose offset sits this far above the filtered one arrived late:
/// the network held it. Arrival noise on a Mac is a few hundred
/// microseconds at worst (M7-01); a millisecond is a queue.
pub const LATE_SYNC_NS: f64 = 1_000_000.0;

/// A Sync read this late after its stamp means the machine was busy.
pub const LATE_READ_NS: f64 = 20_000_000.0;

/// Why a lock was lost, as far as the follower can see.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LossCause {
    /// The follower stepped its clock.
    Stepped,
    /// The grandmaster's own time jumped by this much, and stayed there.
    GrandmasterJumped { by_ns: f64 },
    /// Syncs arrived up to this late, and this many never came: the
    /// network was holding them — a full link, or a busy switch. A late
    /// Sync looks like a grandmaster jump that the next one takes back.
    SyncsLate { worst_ns: f64, missed: u32 },
    /// Syncs stopped arriving: this many missed, the longest gap this long.
    SyncsMissed { missed: u32, longest_gap_ns: f64 },
    /// This machine read a Sync this late after it arrived.
    Busy { worst_lag_ns: f64 },
    /// The path-delay estimate moved by this much since the lock, and the
    /// offset moved with it.
    PathDelayMoved { from_ns: f64, to_ns: f64 },
    /// None of the above: the offset itself wandered out of the band.
    Wander,
}

impl LossCause {
    /// One word, for a log line and an API field.
    pub fn name(self) -> &'static str {
        match self {
            LossCause::Stepped => "step",
            LossCause::GrandmasterJumped { .. } => "grandmaster_jump",
            LossCause::SyncsLate { .. } => "syncs_late",
            LossCause::SyncsMissed { .. } => "syncs_missed",
            LossCause::Busy { .. } => "busy",
            LossCause::PathDelayMoved { .. } => "path_delay_moved",
            LossCause::Wander => "wander",
        }
    }

    /// A sentence for a person.
    pub fn words(self) -> String {
        match self {
            LossCause::Stepped => "The clock was stepped.".to_string(),
            LossCause::GrandmasterJumped { by_ns } => format!(
                "The grandmaster's clock jumped by {}.",
                crate::run::fmt_ns(by_ns)
            ),
            LossCause::SyncsLate { worst_ns, missed } => format!(
                "Sync messages arrived up to {} late{}. The network was holding them: \
                 a full link, or a busy switch.",
                crate::run::fmt_ns(worst_ns),
                if missed > 0 {
                    format!(", and {missed} never came")
                } else {
                    String::new()
                }
            ),
            LossCause::SyncsMissed {
                missed,
                longest_gap_ns,
            } => format!(
                "{missed} Sync message(s) did not arrive; the longest gap was {}.",
                crate::run::fmt_ns(longest_gap_ns)
            ),
            LossCause::Busy { worst_lag_ns } => format!(
                "This machine was busy: a Sync waited {} to be read.",
                crate::run::fmt_ns(worst_lag_ns)
            ),
            LossCause::PathDelayMoved { from_ns, to_ns } => format!(
                "The measured path delay moved from {} to {}.",
                crate::run::fmt_ns(from_ns),
                crate::run::fmt_ns(to_ns)
            ),
            LossCause::Wander => "The offset wandered out of the lock band.".to_string(),
        }
    }
}

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClockEventKind {
    /// Locked → not locked.
    LockLost { cause: LossCause },
    /// Not locked → locked; `out_for_ns` since it was lost, if it was.
    Locked { out_for_ns: Option<f64> },
    /// The follower stepped its clock.
    Stepped { by_ns: f64 },
}

/// One event, with the facts around it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockEvent {
    /// Local timestamp domain, nanoseconds.
    pub local_ns: f64,
    pub kind: ClockEventKind,
    /// The filtered offset at the event, and the last one while locked.
    pub filtered_offset_ns: f64,
    pub locked_offset_ns: Option<f64>,
    pub raw_offset_ns: f64,
    pub path_delay_ns: f64,
    /// The path delay at the start of the look-back window — what it was
    /// before whatever happened.
    pub earlier_path_delay_ns: f64,
    pub freq_ppb: f64,
    /// Over [`LOOK_BACK_NS`]:
    pub syncs_missed: u32,
    pub longest_gap_ns: f64,
    pub worst_read_lag_ns: f64,
    pub worst_origin_jump_ns: f64,
    /// The sum of the grandmaster's time jumps over the window: a step of
    /// its clock stays in it, a late Sync's jump and the next one's
    /// return cancel.
    pub net_origin_jump_ns: f64,
    /// How far the latest-arriving Sync's offset sat above the filtered
    /// offset of its moment.
    pub worst_late_ns: f64,
}

impl ClockEvent {
    /// The event's name, one word.
    pub fn name(&self) -> &'static str {
        match self.kind {
            ClockEventKind::LockLost { .. } => "lock_lost",
            ClockEventKind::Locked { .. } => "locked",
            ClockEventKind::Stepped { .. } => "step",
        }
    }

    /// `event <name> key=value ...`, one line, `t` in seconds from
    /// `start_ns` (the run's first sample).
    pub fn line(&self, start_ns: f64) -> String {
        let us = |ns: f64| format!("{:.1}", ns / 1e3);
        let mut out = format!(
            "event {} t={:.3}s offset_us={} raw_us={} path_delay_us={}",
            self.name(),
            (self.local_ns - start_ns) / 1e9,
            us(self.filtered_offset_ns),
            us(self.raw_offset_ns),
            us(self.path_delay_ns),
        );
        match self.kind {
            ClockEventKind::LockLost { cause } => {
                if let Some(o) = self.locked_offset_ns {
                    out.push_str(&format!(" locked_offset_us={}", us(o)));
                }
                out.push_str(&format!(
                    " path_delay_before_us={}",
                    us(self.earlier_path_delay_ns)
                ));
                out.push_str(&format!(
                    " freq_ppb={:.0} syncs_missed={} longest_gap_ms={:.1} \
                     worst_read_lag_ms={:.2} worst_late_ms={:.2} worst_gm_jump_us={} \
                 net_gm_jump_us={} cause={} why=\"{}\"",
                    self.freq_ppb,
                    self.syncs_missed,
                    self.longest_gap_ns / 1e6,
                    self.worst_read_lag_ns / 1e6,
                    self.worst_late_ns / 1e6,
                    us(self.worst_origin_jump_ns),
                    us(self.net_origin_jump_ns),
                    cause.name(),
                    cause.words()
                ));
            }
            ClockEventKind::Locked { out_for_ns } => {
                if let Some(ns) = out_for_ns {
                    out.push_str(&format!(" out_for_s={:.1}", ns / 1e9));
                }
            }
            ClockEventKind::Stepped { by_ns } => {
                out.push_str(&format!(" by_us={}", us(by_ns)));
            }
        }
        out
    }
}

/// Reads samples, says what happened.
#[derive(Debug, Clone)]
pub struct LockWatch {
    /// The unlock band; a path-delay move of half of it is enough to have
    /// carried the offset out on its own.
    unlock_band_ns: f64,
    recent: VecDeque<OffsetSample>,
    state: LockState,
    lost_at: Option<f64>,
    locked_offset: Option<f64>,
}

impl LockWatch {
    pub fn new(unlock_band_ns: f64) -> LockWatch {
        LockWatch {
            unlock_band_ns,
            recent: VecDeque::new(),
            state: LockState::Unlocked,
            lost_at: None,
            locked_offset: None,
        }
    }

    /// Feeds one sample; returns what it changed, if anything.
    pub fn on_sample(&mut self, s: &OffsetSample) -> Vec<ClockEvent> {
        while self
            .recent
            .front()
            .is_some_and(|r| s.local_ns - r.local_ns > LOOK_BACK_NS)
        {
            self.recent.pop_front();
        }
        self.recent.push_back(*s);

        let mut events = Vec::new();
        let was = self.state;
        self.state = s.state;

        if s.stepped && was != LockState::Unlocked {
            events.push(self.event(s, ClockEventKind::Stepped { by_ns: s.offset_ns }));
        }
        if was.is_locked() && !s.state.is_locked() {
            let cause = self.cause(s);
            events.push(self.event(s, ClockEventKind::LockLost { cause }));
            self.lost_at = Some(s.local_ns);
        } else if !was.is_locked() && s.state.is_locked() {
            let out_for_ns = self.lost_at.take().map(|at| s.local_ns - at);
            events.push(self.event(s, ClockEventKind::Locked { out_for_ns }));
        }
        if s.state.is_locked() {
            self.locked_offset = Some(s.filtered_offset_ns);
        }
        events
    }

    fn event(&self, s: &OffsetSample, kind: ClockEventKind) -> ClockEvent {
        let mut missed = 0u32;
        let mut longest_gap = 0.0_f64;
        let mut worst_lag = 0.0_f64;
        let mut worst_jump = 0.0_f64;
        let mut net_jump = 0.0_f64;
        let mut worst_late = 0.0_f64;
        // The window's first sample's jump reaches back before it.
        for (i, r) in self.recent.iter().enumerate() {
            if i > 0 {
                net_jump += r.seen.origin_jump_ns;
            }
            if !r.stepped {
                worst_late = worst_late.max(r.offset_ns - r.filtered_offset_ns);
            }
            missed += u32::from(r.seen.syncs_missed);
            longest_gap = longest_gap.max(r.seen.since_last_ns);
            worst_lag = worst_lag.max(r.seen.read_lag_ns);
            if r.seen.origin_jump_ns.abs() > worst_jump.abs() {
                worst_jump = r.seen.origin_jump_ns;
            }
        }
        ClockEvent {
            local_ns: s.local_ns,
            kind,
            filtered_offset_ns: s.filtered_offset_ns,
            locked_offset_ns: self.locked_offset,
            raw_offset_ns: s.offset_ns,
            path_delay_ns: s.path_delay_ns,
            earlier_path_delay_ns: self
                .recent
                .front()
                .map_or(s.path_delay_ns, |r| r.path_delay_ns),
            freq_ppb: s.freq_ppb,
            syncs_missed: missed,
            longest_gap_ns: longest_gap,
            worst_read_lag_ns: worst_lag,
            worst_origin_jump_ns: worst_jump,
            net_origin_jump_ns: net_jump,
            worst_late_ns: worst_late,
        }
    }

    /// The cause, in the order the evidence is believed: a step is
    /// certain; a grandmaster jump is a move of its time that stays;
    /// late and missing Syncs and a busy machine are measured directly; a
    /// moved path delay is arithmetic on the offset. Wander is what is
    /// left.
    fn cause(&self, s: &OffsetSample) -> LossCause {
        if self.recent.iter().any(|r| r.stepped) {
            return LossCause::Stepped;
        }
        let ev = self.event(s, ClockEventKind::Stepped { by_ns: 0.0 });
        if ev.net_origin_jump_ns.abs() >= GRANDMASTER_JUMP_NS {
            return LossCause::GrandmasterJumped {
                by_ns: ev.net_origin_jump_ns,
            };
        }
        if ev.worst_late_ns >= LATE_SYNC_NS {
            return LossCause::SyncsLate {
                worst_ns: ev.worst_late_ns,
                missed: ev.syncs_missed,
            };
        }
        // Four missed is half a second without the grandmaster at 8 Sync/s.
        if ev.syncs_missed >= 4 {
            return LossCause::SyncsMissed {
                missed: ev.syncs_missed,
                longest_gap_ns: ev.longest_gap_ns,
            };
        }
        if ev.worst_read_lag_ns >= LATE_READ_NS {
            return LossCause::Busy {
                worst_lag_ns: ev.worst_read_lag_ns,
            };
        }
        if (s.path_delay_ns - ev.earlier_path_delay_ns).abs() >= self.unlock_band_ns / 2.0 {
            return LossCause::PathDelayMoved {
                from_ns: ev.earlier_path_delay_ns,
                to_ns: s.path_delay_ns,
            };
        }
        LossCause::Wander
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::follower::SyncSeen;

    const BAND: f64 = 150_000.0;

    /// A sample every 125 ms: `filtered` offset, `path_delay`, and what
    /// was seen around it.
    fn sample(
        i: u32,
        state: LockState,
        filtered: f64,
        path_delay: f64,
        seen: SyncSeen,
    ) -> OffsetSample {
        OffsetSample {
            local_ns: i as f64 * 125e6,
            offset_ns: filtered,
            filtered_offset_ns: filtered,
            path_delay_ns: path_delay,
            freq_ppb: -4_000.0,
            state,
            stepped: false,
            seen: SyncSeen {
                since_last_ns: 125e6,
                ..seen
            },
        }
    }

    /// Forty locked samples, then one out of the band with `seen` on the
    /// sample before it; returns the events of the last.
    fn lose_with(seen: SyncSeen, path_delay_after: f64) -> Vec<ClockEvent> {
        lose_after(&[seen], path_delay_after)
    }

    /// As [`lose_with`], with several samples' `seen` before the loss.
    fn lose_after(seens: &[SyncSeen], path_delay_after: f64) -> Vec<ClockEvent> {
        let mut watch = LockWatch::new(BAND);
        for i in 0..40 {
            watch.on_sample(&sample(
                i,
                LockState::Locked,
                20_000.0,
                250_000.0,
                SyncSeen::default(),
            ));
        }
        let mut i = 40;
        for seen in seens {
            watch.on_sample(&sample(
                i,
                LockState::Locked,
                120_000.0,
                path_delay_after,
                *seen,
            ));
            i += 1;
        }
        watch.on_sample(&sample(
            i,
            LockState::Settling,
            160_000.0,
            path_delay_after,
            SyncSeen::default(),
        ))
    }

    fn cause_of(events: &[ClockEvent]) -> LossCause {
        match events.first().map(|e| e.kind) {
            Some(ClockEventKind::LockLost { cause }) => cause,
            other => panic!("expected a lock loss, got {other:?}"),
        }
    }

    #[test]
    fn a_loss_with_nothing_around_it_is_wander() {
        let events = lose_with(SyncSeen::default(), 250_000.0);
        assert_eq!(events.len(), 1);
        assert_eq!(cause_of(&events), LossCause::Wander);
        let line = events[0].line(0.0);
        assert!(
            line.starts_with("event lock_lost t=5.125s offset_us=160.0"),
            "{line}"
        );
        assert!(line.contains("locked_offset_us=120.0"), "{line}");
        assert!(line.contains("cause=wander"), "{line}");
    }

    #[test]
    fn missing_syncs_are_the_cause_when_enough_went_missing() {
        let seen = SyncSeen {
            syncs_missed: 6,
            ..SyncSeen::default()
        };
        let mut events = lose_with(seen, 250_000.0);
        // `since_last_ns` is pinned at 125 ms by `sample`; the gap is the
        // count's to say here.
        assert!(matches!(
            cause_of(&events),
            LossCause::SyncsMissed { missed: 6, .. }
        ));
        let words = match events.remove(0).kind {
            ClockEventKind::LockLost { cause } => cause.words(),
            _ => unreachable!(),
        };
        assert!(
            words.starts_with("6 Sync message(s) did not arrive"),
            "{words}"
        );
    }

    #[test]
    fn a_sync_read_late_is_a_busy_machine() {
        let seen = SyncSeen {
            read_lag_ns: 35e6,
            ..SyncSeen::default()
        };
        assert_eq!(
            cause_of(&lose_with(seen, 250_000.0)),
            LossCause::Busy { worst_lag_ns: 35e6 }
        );
    }

    #[test]
    fn a_grandmaster_jump_outranks_everything_local() {
        let seen = SyncSeen {
            origin_jump_ns: 2_500_000.0,
            read_lag_ns: 35e6,
            syncs_missed: 6,
            ..SyncSeen::default()
        };
        assert_eq!(
            cause_of(&lose_with(seen, 250_000.0)),
            LossCause::GrandmasterJumped { by_ns: 2_500_000.0 }
        );
    }

    /// PTP-09's lab-brat wall: a full link held Syncs for milliseconds.
    /// Each late one looks like a grandmaster jump, and the next takes it
    /// back — so it is the network, not the grandmaster.
    #[test]
    fn syncs_held_by_a_full_link_are_late_not_a_grandmaster_jump() {
        let late = SyncSeen {
            origin_jump_ns: -5_200_000.0,
            syncs_missed: 4,
            ..SyncSeen::default()
        };
        let back = SyncSeen {
            origin_jump_ns: 5_700_000.0,
            ..SyncSeen::default()
        };
        let mut watch = LockWatch::new(BAND);
        for i in 0..40 {
            watch.on_sample(&sample(
                i,
                LockState::Locked,
                20_000.0,
                250_000.0,
                SyncSeen::default(),
            ));
        }
        let mut held = sample(40, LockState::Locked, 120_000.0, 250_000.0, late);
        held.offset_ns = 4_800_000.0;
        watch.on_sample(&held);
        watch.on_sample(&sample(41, LockState::Locked, 130_000.0, 250_000.0, back));
        let events = watch.on_sample(&sample(
            42,
            LockState::Settling,
            160_000.0,
            250_000.0,
            SyncSeen::default(),
        ));
        assert_eq!(
            cause_of(&events),
            LossCause::SyncsLate {
                worst_ns: 4_680_000.0,
                missed: 4
            }
        );
        let words = cause_of(&events).words();
        assert!(
            words.starts_with("Sync messages arrived up to 4.680 ms late, and 4 never came."),
            "{words}"
        );

        // A jump that stays is the grandmaster's.
        let stayed = lose_after(
            &[SyncSeen {
                origin_jump_ns: 2_000_000.0,
                ..SyncSeen::default()
            }],
            250_000.0,
        );
        assert_eq!(
            cause_of(&stayed),
            LossCause::GrandmasterJumped { by_ns: 2_000_000.0 }
        );
    }

    #[test]
    fn a_path_delay_that_moved_half_the_band_is_named() {
        assert_eq!(
            cause_of(&lose_with(SyncSeen::default(), 100_000.0)),
            LossCause::PathDelayMoved {
                from_ns: 250_000.0,
                to_ns: 100_000.0
            }
        );
    }

    /// Regaining the lock says how long it was out; a lock that was never
    /// lost says nothing about being out.
    #[test]
    fn a_relock_says_how_long_the_clock_was_out() {
        let mut watch = LockWatch::new(BAND);
        let first = watch.on_sample(&sample(
            0,
            LockState::Locked,
            0.0,
            250_000.0,
            SyncSeen::default(),
        ));
        assert!(matches!(
            first[0].kind,
            ClockEventKind::Locked { out_for_ns: None }
        ));
        watch.on_sample(&sample(
            1,
            LockState::Settling,
            160_000.0,
            250_000.0,
            SyncSeen::default(),
        ));
        let back = watch.on_sample(&sample(
            49,
            LockState::Locked,
            0.0,
            250_000.0,
            SyncSeen::default(),
        ));
        assert!(matches!(
            back[0].kind,
            ClockEventKind::Locked { out_for_ns: Some(ns) } if ns == 48.0 * 125e6
        ));
        assert!(back[0].line(0.0).ends_with("out_for_s=6.0"));
    }
}
