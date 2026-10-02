//! When a sender takes a frame, and when it builds its sound (LAT-03).
//!
//! Two measured figures both senders share:
//!
//! - **[`LeadNeeded`]** — how long before its slot a frame must be taken to
//!   go out whole and on time: the slowest recent time from taking a frame
//!   to queueing its first packet, plus [`LEAD_MARGIN`]. MV-25 built it for
//!   the coded sender's deferral rule, where that time holds the encode. A
//!   live take ([`TakeMode::Live`](crate::TakeMode::Live)) takes a frame at
//!   the slot less this, in both senders.
//! - **[`AudioAhead`]** — how long before its departure an audio packet is
//!   built, which is when its samples leave their source. A burst period,
//!   plus however late this thread has recently been to build one.
//!
//! - **[`LivePhase`]** — where a live producer's frames land against the
//!   slots, and how much they wander: what a live take's moment is chosen
//!   from, so that moment never sits where the producer's frames arrive.
//!
//! Each is a few numbers, updated with arithmetic; nothing here allocates
//! or locks.

use std::time::Duration;

/// Added to the slowest recent time to first packet to make the lead a
/// frame needs (MV-25): room for the sender's thread being woken late or
/// the encode running a little slower than the last few. Half a
/// millisecond is half a burst period at ADR 0008's default, and a quarter
/// of the-brain's PyroWave 1080p encode.
pub(crate) const LEAD_MARGIN: Duration = Duration::from_micros(500);

/// Added to the lead needed to make a live take's moment (LAT-03): room
/// for the thread waking a little after it. Without it, a frame taken the
/// moment its lead reaches what MV-25's rule asks would miss the rule by
/// the wakeup's own lateness, and every coded frame would be deferred.
pub(crate) const LIVE_TAKE_SLACK: Duration = Duration::from_micros(250);

/// Room a live take leaves either side of where the producer's frames land,
/// beyond how far they have been seen to wander (LAT-03).
pub(crate) const LIVE_GUARD: Duration = Duration::from_micros(500);

/// How much further from the deadline the producer's frames must land
/// before a live take that sends them a slot later goes back to sending
/// them in the slot they arrive before (LAT-03). Without it, frames landing
/// right at the boundary would flip the choice back and forth, a frame
/// lost at each flip.
pub(crate) const LIVE_HYSTERESIS: Duration = Duration::from_micros(500);

/// How much room for a producer's wander a live take's grid starts with
/// (LAT-03), beyond the lead its first frame needs. The grid is placed once,
/// at the first frames, and never slides; this is what keeps a producer whose
/// frames come a few milliseconds unevenly in the slot they arrive before.
///
/// 6 ms since OBS-20, which swept 3, 5, 8 and 12 through prawnstar's OBS:
/// 3 left OBS's late frames past the deadline (134 slots skipped in 41 s);
/// 5 and 8 skipped 5–15, against a queued take's 2–4 from OBS's own stalls;
/// 12 put a coded grid past a whole period (now capped).
pub(crate) const LIVE_JITTER_ROOM: Duration = Duration::from_millis(6);

/// Environment variable naming the live take's room in milliseconds, in
/// place of its default (OBS-20): the room for a producer's wander a live
/// take's grid is placed with, beyond the lead its first frame needs. A measuring seam, like the null
/// codec's delays: OBS-20 swept it through a real OBS without a rebuild per
/// value. Read once per process; unset or unparsable is the default.
pub const LIVE_ROOM_ENV: &str = "LUNALUX_LIVE_ROOM_MS";

/// The live take's room: [`LIVE_ROOM_ENV`] if set, else [`LIVE_JITTER_ROOM`].
pub(crate) fn live_jitter_room() -> Duration {
    static ROOM: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *ROOM.get_or_init(|| {
        std::env::var(LIVE_ROOM_ENV)
            .ok()
            .and_then(|ms| ms.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(LIVE_JITTER_ROOM)
    })
}

/// The lead a frame needs to go out whole in its slot: the slowest recent
/// time from taking a frame to queueing its first packet (MV-25).
///
/// A peak that follows rather than a mean, because the frames at risk are
/// exactly the slow ones: rises at once to any slower frame, and falls an
/// eighth of the way toward each faster one. One number, updated once a
/// frame; nothing allocated.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LeadNeeded {
    peak_ns: i64,
}

impl LeadNeeded {
    /// One frame's time from being taken to its first packet being queued.
    pub(crate) fn observe(&mut self, ns: i64) {
        let ns = ns.max(0);
        self.peak_ns = match ns >= self.peak_ns {
            true => ns,
            false => self.peak_ns - (self.peak_ns - ns) / 8,
        };
    }

    /// The lead below which a frame cannot go out whole in its slot: zero
    /// before the first frame, and never more than half of `period_ns`.
    pub(crate) fn needed_ns(&self, period_ns: u64) -> i64 {
        match self.peak_ns {
            0 => 0,
            peak => (peak + LEAD_MARGIN.as_nanos() as i64).min(period_ns as i64 / 2),
        }
    }

    /// How long before its slot a live take takes a frame (LAT-03): the
    /// lead needed, and [`LIVE_TAKE_SLACK`] for the wakeup. `unknown_ns`
    /// stands in for the lead before a frame has measured it: a coded
    /// sender's first frame still has its encode ahead of it.
    pub(crate) fn live_take_ns(&self, period_ns: u64, unknown_ns: i64) -> i64 {
        let needed = match self.peak_ns {
            0 => unknown_ns,
            _ => self.needed_ns(period_ns),
        };
        needed + LIVE_TAKE_SLACK.as_nanos() as i64
    }
}

/// Frames a live take watches before it places its grid (LAT-03; 16 since
/// OBS-20): about 267 ms at 60 fps.
pub(crate) const LIVE_START_FRAMES: u32 = 16;

/// Where a live take's grid goes, from the first frames a producer hands
/// over (LAT-03).
///
/// The grid is placed once and never slides, so where it goes against the
/// producer's frames decides a live take's latency for the run. A queued
/// take places it at its first frame. A producer's first frame is not
/// always on its own cadence — OBS's came a few milliseconds early against
/// the frames after it, and the steady frames then landed too close to
/// their deadline to be taken in the slot they arrived before. So a live
/// take watches [`LIVE_START_FRAMES`] frames, sends none of them, and puts
/// the slots `room` after where the **median** of them lands on the
/// producer's cadence.
///
/// The median, not the latest (OBS-20): one of OBS's start-up frames came
/// ~7 ms late, which with the room put the grid a whole period on, right on
/// OBS's own cadence. Every frame then landed at a slot boundary, its phase
/// wandering across it, and each crossing cost a slot. A frame later than
/// the room is `LivePhase`'s business, not the grid's.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LiveStart {
    first_ns: Option<i64>,
    seen: u32,
    offsets_ns: [i64; LIVE_START_FRAMES as usize],
}

impl LiveStart {
    /// A frame landed at `at_ns`. Once enough have, the epoch: `room_ns`
    /// after where the producer's next frame will land (the median of
    /// these, on its cadence), and at least `lead_ns` after `now_ns`.
    pub(crate) fn observe(
        &mut self,
        at_ns: i64,
        now_ns: i64,
        period_ns: u64,
        room_ns: i64,
        lead_ns: i64,
    ) -> Option<i64> {
        let period = (period_ns as i64).max(1);
        let first = *self.first_ns.get_or_insert(at_ns);
        // Where this frame landed against the producer's own cadence, the
        // short way round.
        let off = (at_ns - first + period / 2).rem_euclid(period) - period / 2;
        self.offsets_ns[self.seen as usize % LIVE_START_FRAMES as usize] = off;
        self.seen += 1;
        if self.seen < LIVE_START_FRAMES {
            return None;
        }
        let mut sorted = self.offsets_ns;
        sorted.sort_unstable();
        let median = sorted[sorted.len() / 2];
        // Slot 0 is the next frame's (OBS-20): its place on the cadence is
        // the first one after this frame's, and the slot goes `room` after
        // it. Placed from this frame's instead, slot 0 always went empty.
        // Rounded to this frame's own place, then one on: a frame early on
        // the cadence (OBS bunches its first frames) is still this one.
        let cadence = first + median;
        let this = ((now_ns - cadence).max(0) + period / 2) / period;
        let next = cadence + (this + 1) * period;
        let mut epoch = next + room_ns;
        while epoch < now_ns + lead_ns {
            epoch += period;
        }
        Some(epoch)
    }
}

/// Where a live producer's frames land against the slots, and how much
/// they wander (LAT-03).
///
/// The grid is placed at the first frame and never slides, so a producer on
/// its own clock lands each frame at a phase against the slots that is set
/// at start and moves only as the two clocks drift. A live take wants its
/// moment as late as the frame can still meet its slot — but never where
/// the producer's frames land. A take moment inside the producer's wander
/// would catch some frames and miss others, and every miss costs a frame
/// (the slot goes empty; the late frame is passed over for the next).
///
/// So the phase is followed (a sixteenth of the way to each frame, which
/// follows drift and smooths jitter), and so are how early and how late
/// frames land against it — separately, because a producer is typically
/// punctual with a late tail (a thread woken late, a buffer waited for):
/// at once when further out, a 64th of the way back each frame after. From
/// them [`take_ahead_ns`](Self::take_ahead_ns) chooses the moment: the
/// latest one that still meets the slot, if the latest frames land before
/// it with [`LIVE_GUARD`] to spare; otherwise one a slot later, placed before
/// the earliest of the next. Switching back waits until there is
/// [`LIVE_HYSTERESIS`] more room.
///
/// A frame landing more than [`LIVE_JITTER_ROOM`] beyond either edge is set
/// aside — a stall's catch-up lands frames anywhere, once — unless
/// [`STRAYS_TO_MOVE`] in a row do, which is the phase having moved.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LivePhase {
    period_ns: i64,
    /// How long after a slot boundary frames land, in `[0, period)`;
    /// `None` before the first.
    phase_ns: Option<i64>,
    /// How far before `phase_ns` recent frames have landed.
    early_ns: i64,
    /// How far after it.
    late_ns: i64,
    /// Whether frames go out a slot after the one they arrive before.
    later: bool,
    /// Frames in a row that landed far outside where frames land.
    strays: u32,
}

/// Frames in a row that must land far from the followed phase before it is
/// taken to have moved, rather than to have been a producer's stall and
/// catch-up (whose frames land anywhere, once).
const STRAYS_TO_MOVE: u32 = 8;

/// A following edge: an eighth of the way out toward a value further out,
/// a 64th of the way back toward a nearer one. Not at once outward
/// (OBS-20): one late frame of OBS's moved the edge past the deadline and
/// sent every frame a slot later, and back, a slot lost each way. A frame
/// that late misses its own slot; it should not move the others.
fn follow(edge: i64, seen: i64) -> i64 {
    let seen = seen.max(0);
    match seen >= edge {
        true => edge + (seen - edge + 7) / 8,
        false => edge - (edge - seen) / 64,
    }
}

impl LivePhase {
    pub(crate) fn new(period_ns: u64) -> Self {
        Self {
            period_ns: (period_ns as i64).max(1),
            phase_ns: None,
            early_ns: 0,
            late_ns: 0,
            later: false,
            strays: 0,
        }
    }

    /// A frame landed `offset_ns` after a slot boundary (any boundary: the
    /// offset is taken modulo the period).
    pub(crate) fn observe(&mut self, offset_ns: i64) {
        let period = self.period_ns;
        let landed = offset_ns.rem_euclid(period);
        let Some(phase) = self.phase_ns else {
            self.phase_ns = Some(landed);
            return;
        };
        // The short way round: a frame just before a boundary and one just
        // after it are a little apart, not a period apart.
        let off = (landed - phase + period / 2).rem_euclid(period) - period / 2;
        let room = live_jitter_room().as_nanos() as i64;
        if off > self.late_ns + room || -off > self.early_ns + room {
            self.strays += 1;
            if self.strays >= STRAYS_TO_MOVE {
                *self = Self::new(period as u64);
                self.phase_ns = Some(landed);
            }
            return;
        }
        self.strays = 0;
        self.phase_ns = Some((phase + off / 16).rem_euclid(period));
        self.late_ns = follow(self.late_ns, off);
        self.early_ns = follow(self.early_ns, -off);
    }

    /// How long before its slot to take a frame, given `needed_ns`: the
    /// least the slot allows (the lead a frame needs, and the wakeup's
    /// slack). `needed_ns` itself until a frame has been seen.
    pub(crate) fn take_ahead_ns(&mut self, needed_ns: i64) -> i64 {
        let Some(phase) = self.phase_ns else {
            return needed_ns;
        };
        let period = self.period_ns;
        let guard = LIVE_GUARD.as_nanos() as i64;
        // How long before the next slot boundary the latest and the
        // earliest frames land. Either can run past a boundary: the
        // arithmetic stays continuous rather than wrapping.
        let latest = period - (phase + self.late_ns);
        let earliest = period - (phase - self.early_ns);
        let room = latest - guard;
        self.later = match self.later {
            true => room < needed_ns + LIVE_HYSTERESIS.as_nanos() as i64,
            false => room < needed_ns,
        };
        let to_slot = match self.later {
            true => earliest + period,
            false => earliest,
        };
        // The latest moment that meets the slot, unless that is past where
        // the next frame can land.
        needed_ns.max(to_slot - period + guard)
    }

    /// Whether frames are going out a slot after the one they arrive before.
    #[cfg(test)]
    pub(crate) fn later(&self) -> bool {
        self.later
    }
}

/// How long before its departure an audio packet is built (LAT-03).
///
/// The TX thread emits, on each burst boundary, everything due before the
/// next one. A packet built one burst period before its departure is
/// therefore in the queue for the boundary that carries it, and leaves at
/// or before its departure, never after — the pacer's contract
/// (packet-model.md) — on average half a burst after it was built. A
/// packet queued a frame ahead leaves the same way, but its samples are a
/// frame older than they need be.
///
/// Half a burst would leave the same packets a little later instead: within
/// half a burst of their departure either side. A receiver pairing the two
/// essences by arrival saw that on the-brain as 0.86 ms of unexplained
/// skew (`av_sync_loopback`), so a whole burst it is.
///
/// Building that late leaves little room for this thread being late
/// itself, so the figure follows it: the latest recent build, measured
/// against when it was meant to happen, is added — at once when it grows,
/// a 128th of the way back each build after. Never more than `ceiling_ns`
/// (one frame period: no worse than before LAT-03, however late the thread
/// has been).
#[derive(Debug, Clone, Copy)]
pub(crate) struct AudioAhead {
    base_ns: i64,
    ceiling_ns: i64,
    late_peak_ns: i64,
}

impl AudioAhead {
    pub(crate) fn new(burst_period_ns: u64, ceiling_ns: i64) -> Self {
        let base_ns = burst_period_ns as i64;
        Self {
            base_ns,
            ceiling_ns: ceiling_ns.max(base_ns),
            late_peak_ns: 0,
        }
    }

    /// How long before its departure the next packet should be built.
    pub(crate) fn ahead_ns(&self) -> i64 {
        (self.base_ns + self.late_peak_ns).min(self.ceiling_ns)
    }

    /// One build, `late_ns` after it was meant to happen (negative or zero
    /// for on time).
    pub(crate) fn observe(&mut self, late_ns: i64) {
        let late_ns = late_ns.clamp(0, self.ceiling_ns);
        self.late_peak_ns = match late_ns >= self.late_peak_ns {
            true => late_ns,
            false => self.late_peak_ns - (self.late_peak_ns - late_ns) / 128,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: u64 = 16_666_667;

    #[test]
    fn a_live_take_leaves_room_for_its_own_wakeup() {
        let mut lead = LeadNeeded::default();
        lead.observe(2_000_000);
        assert_eq!(
            lead.live_take_ns(PERIOD, 0) - lead.needed_ns(PERIOD),
            LIVE_TAKE_SLACK.as_nanos() as i64
        );
    }

    const MS: i64 = 1_000_000;

    #[test]
    fn a_producer_landing_well_before_the_slot_is_taken_as_late_as_the_slot_allows() {
        let mut live = LivePhase::new(PERIOD);
        assert_eq!(live.take_ahead_ns(800_000), 800_000, "nothing seen yet");
        // Frames land 5 ms before each slot, give or take 0.3 ms.
        for i in 0..64 {
            let jitter = if i % 2 == 0 { 300_000 } else { -300_000 };
            live.observe(PERIOD as i64 - 5 * MS + jitter);
        }
        assert_eq!(live.take_ahead_ns(800_000), 800_000);
        assert!(!live.later());
    }

    #[test]
    fn a_producer_landing_at_the_deadline_goes_out_a_slot_later_after_its_frames() {
        let mut live = LivePhase::new(PERIOD);
        // Frames land 1 ms before each slot, wandering 0.5 ms: the deadline
        // (0.8 ms before the slot) is inside where they land.
        for i in 0..64 {
            let jitter = if i % 2 == 0 { 500_000 } else { -500_000 };
            live.observe(PERIOD as i64 - MS + jitter);
        }
        let ahead = live.take_ahead_ns(800_000);
        assert!(live.later());
        // Before the earliest of the next slot's frames (1.5 ms before it,
        // give or take how the phase settled), with the guard.
        assert!(
            (1_700_000..=2_600_000).contains(&ahead),
            "taken {ahead} ns before the slot"
        );
    }

    #[test]
    fn going_back_waits_for_room_beyond_the_hysteresis() {
        let mut live = LivePhase::new(PERIOD);
        for _ in 0..64 {
            live.observe(PERIOD as i64 - MS);
        }
        live.take_ahead_ns(800_000);
        assert!(
            live.later(),
            "1 ms is short of the 0.8 ms lead and the guard"
        );
        // Drift to 1.5 ms before the slot: room for the lead and guard, not
        // for the hysteresis as well.
        for _ in 0..200 {
            live.observe(PERIOD as i64 - 1_500_000);
        }
        live.take_ahead_ns(800_000);
        assert!(live.later(), "still a slot later inside the hysteresis");
        for _ in 0..200 {
            live.observe(PERIOD as i64 - 3 * MS);
        }
        live.take_ahead_ns(800_000);
        assert!(!live.later(), "back to the slot they arrive before");
    }

    #[test]
    fn a_stall_s_frames_are_set_aside_and_a_moved_phase_is_followed() {
        let mut live = LivePhase::new(PERIOD);
        for _ in 0..32 {
            live.observe(PERIOD as i64 - 5 * MS);
        }
        live.observe(PERIOD as i64 - 12 * MS);
        assert_eq!(
            (live.early_ns, live.late_ns),
            (0, 0),
            "one stray is a stall, not the phase"
        );
        for _ in 0..STRAYS_TO_MOVE {
            live.observe(PERIOD as i64 - 12 * MS);
        }
        assert_eq!(live.phase_ns, Some(PERIOD as i64 - 12 * MS), "it moved");
    }

    #[test]
    fn a_punctual_producer_with_a_late_tail_keeps_its_slot() {
        let mut live = LivePhase::new(PERIOD);
        // Most frames land 5 ms before the slot; one in four up to 3.3 ms
        // later (the bench test's producer, waiting for a buffer).
        for i in 0..200 {
            let late = if i % 4 == 0 { (i % 33) * 100_000 } else { 0 };
            live.observe(PERIOD as i64 - 5 * MS + late);
        }
        assert_eq!(live.take_ahead_ns(800_000), 800_000, "{live:?}");
        assert!(!live.later());
    }

    #[test]
    fn frames_either_side_of_a_boundary_are_close_together() {
        let mut live = LivePhase::new(PERIOD);
        live.observe(PERIOD as i64 - 100_000);
        live.observe(100_000);
        assert!(live.late_ns <= 200_000, "{live:?}");
    }

    #[test]
    fn a_coded_sender_s_first_live_take_leaves_room_for_an_encode_not_yet_measured() {
        let lead = LeadNeeded::default();
        assert_eq!(
            lead.live_take_ns(PERIOD, 8 * MS),
            8 * MS + LIVE_TAKE_SLACK.as_nanos() as i64
        );
    }

    #[test]
    fn a_live_start_places_the_grid_after_where_most_frames_land() {
        let mut start = LiveStart::default();
        let period = PERIOD as i64;
        // The first frame comes 3 ms early and the third 7 ms late against
        // the rest (OBS's start-up).
        let mut epoch = None;
        for i in 0..LIVE_START_FRAMES as i64 {
            let off = match i {
                0 => -3 * MS,
                2 => 7 * MS,
                _ => 0,
            };
            let at = 100 * MS + i * period + off;
            epoch = start.observe(at, at, PERIOD, 5 * MS, 2 * MS);
            if i + 1 < LIVE_START_FRAMES as i64 {
                assert_eq!(epoch, None);
            }
        }
        let epoch = epoch.expect("placed");
        // Slot 0 is 5 ms after the next frame lands on the cadence.
        assert_eq!(epoch, 100 * MS + LIVE_START_FRAMES as i64 * period + 5 * MS);
    }

    #[test]
    fn a_live_start_gives_slot_0_to_the_next_frame_even_if_the_last_watched_came_early() {
        let mut start = LiveStart::default();
        let period = PERIOD as i64;
        let mut epoch = None;
        for i in 0..LIVE_START_FRAMES as i64 {
            // The last watched frame comes 6 ms early.
            let early = if i == LIVE_START_FRAMES as i64 - 1 {
                6 * MS
            } else {
                0
            };
            let at = 100 * MS + i * period - early;
            epoch = start.observe(at, at, PERIOD, 5 * MS, 2 * MS);
        }
        assert_eq!(
            epoch,
            Some(100 * MS + LIVE_START_FRAMES as i64 * period + 5 * MS)
        );
    }

    #[test]
    fn sound_is_built_a_burst_ahead_when_the_thread_is_punctual() {
        let mut ahead = AudioAhead::new(1_000_000, PERIOD as i64);
        assert_eq!(ahead.ahead_ns(), 1_000_000);
        ahead.observe(-20_000);
        assert_eq!(ahead.ahead_ns(), 1_000_000, "early is on time");
    }

    #[test]
    fn a_late_build_moves_the_next_ones_earlier_and_is_forgotten_slowly() {
        let mut ahead = AudioAhead::new(1_000_000, PERIOD as i64);
        ahead.observe(300_000);
        assert_eq!(ahead.ahead_ns(), 1_300_000);
        for _ in 0..128 {
            ahead.observe(0);
        }
        let ns = ahead.ahead_ns();
        assert!((1_000_000..1_200_000).contains(&ns), "{ns}");
    }

    #[test]
    fn sound_is_never_built_more_than_the_ceiling_ahead() {
        let mut ahead = AudioAhead::new(1_000_000, PERIOD as i64);
        ahead.observe(1_000_000_000);
        assert_eq!(ahead.ahead_ns(), PERIOD as i64);
    }
}
