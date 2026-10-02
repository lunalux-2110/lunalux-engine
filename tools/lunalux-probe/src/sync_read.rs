//! `probe live --sync-test`: a `pattern sync-test` stream's lip-sync, read
//! off the wire (OBS-19).
//!
//! The sync-test pattern lights a circle on the same video frame its beep
//! starts (G-03). This finds each flash in the picture and each beep onset
//! in the sound, pairs them, and says how far apart they are, two ways:
//!
//! - **By RTP timestamp**: the instant the audio stamps on the beep's first
//!   sample, less the instant the video stamps on the flash. What a
//!   receiver that aligns the two essences by timestamp — the wall — plays.
//! - **By arrival**: when the beep's first sample reached this machine,
//!   less when the flash's frame did. What a receiver that plays each
//!   essence as it arrives plays.
//!
//! Positive means the sound is late, as everywhere else in this tool.
//!
//! # Why both, and why they can differ
//!
//! `AvSync`'s skew (on `probe live`'s audio line) compares the two
//! essences' *stamps* against their *arrivals*. A sender that stamps both
//! when it sends them reads zero there whatever it did to the content: a
//! picture that leaves three frames earlier against its sound is stamped
//! three frames earlier too. Only the content can see that, which is what
//! this reads.
//!
//! The RTP figure is the arrival figure less `AvSync`'s skew at that
//! moment:
//!
//! ```text
//!   by_rtp = (instant_beep - instant_flash)
//!          = (arrival_beep - arrival_flash) - (delay_audio - delay_video)
//!          = by_arrival - avsync_skew
//! ```
//!
//! `AvSync` maps each essence's RTP clock onto its sender's own clock from
//! the Sender Reports (or a shared `mediaclk`), so no RTP epoch or wrap is
//! assumed here. The two delays are the newest packet's and frame's rather
//! than the flash's and beep's own, so the figure carries one packet's
//! arrival jitter — tens of microseconds on a quiet link, against a bound
//! of a frame.
//!
//! # How the two are found
//!
//! **The flash.** The pattern draws its circles on black, two thirds of the
//! way down; the ball never reaches that row (it lands *on* a circle). On
//! that one row a lit circle is a run of near-white luma a circle's
//! diameter long, and an unlit one is a sixth of white. A frame is lit when
//! at least half a radius of that row is brighter than mid-grey, and a flash
//! is the first lit frame after an unlit one. Where along the row the light
//! is says which circle — the fourth is the accent.
//!
//! **The beep.** The sound between beeps is digital silence from the
//! pattern, and near it after any resampler. An onset is the first sample
//! frame on which any channel passes 2% of full scale after at least 200 ms
//! below it. The beep's raised-cosine attack crosses 2% three or four
//! samples in (under 0.1 ms), which is left in: it is the same on every
//! beep and a hundredth of the bound.
//!
//! **Pairing** is by arrival: each flash with the beep nearest it within
//! 400 ms, under half the pattern's one-second period. One that finds
//! nothing within 2 s is counted unpaired.
//!
//! # What it cannot see
//!
//! A flash is only as precise as the frame it lands on: if the frame that
//! first lit never reached Probe, the flash reads a frame late. Every gap
//! in the frames Probe took is counted, and a flash read straight after one
//! is reported but left out of the summary.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::time::Instant;

use st2110_core::audio::{self, AudioFormat};
use st2110_core::convert::{LUMA_BLACK, LUMA_WHITE};
use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};

/// The widest a flash and its beep may be apart and still be one pair:
/// under half the pattern's default one-second period, so a flash can
/// never be paired with the previous or next blip's beep.
pub const PAIR_WINDOW_NS: i64 = 400_000_000;

/// How long an event waits for its partner before it is counted unpaired.
const UNPAIRED_AFTER_NS: i64 = 2_000_000_000;

/// The quiet a beep onset must follow, in seconds: the blips are 60 ms
/// long and a second apart, so 200 ms of quiet is unambiguous.
const QUIET_BEFORE_ONSET_S: f64 = 0.2;

/// A beep's level threshold, as a fraction of full scale.
const ONSET_FRACTION: f64 = 0.02;

/// What `--sync-test` was asked for.
#[derive(Debug, Clone)]
pub struct SyncTestOptions {
    /// Blips to a bar, as the pattern was told (`--per-bar`). Says which
    /// circle position is the accent.
    pub per_bar: u32,
    /// A JSON Lines file to write each pair and the summary to.
    pub out: Option<PathBuf>,
}

// =====================================================================
// The picture
// =====================================================================

/// What one row of a frame says about the circles on it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowLight {
    /// Pixels on the row brighter than mid-grey.
    pub bright: u32,
    /// The mean x of those pixels, or `None` if there are none.
    pub centroid_x: Option<f64>,
}

/// Count the bright pixels on one row of 4:2:2 10-bit pgroups, and where
/// they are. `scratch` is reused between calls.
pub fn read_row(row: &[u8], width: u32, scratch: &mut Vec<PixelGroup>) -> RowLight {
    let groups = (width as usize / 2).min(row.len() / PGROUP_BYTES);
    scratch.resize(groups, PixelGroup::default());
    let bytes = &row[..groups * PGROUP_BYTES];
    if pgroup::unpack(bytes, scratch).is_err() {
        return RowLight {
            bright: 0,
            centroid_x: None,
        };
    }
    let mid = (LUMA_BLACK + LUMA_WHITE) / 2;
    let (mut bright, mut sum_x) = (0u32, 0u64);
    for (i, group) in scratch.iter().enumerate() {
        for (offset, y) in [(0, group.y0), (1, group.y1)] {
            if y > mid {
                bright += 1;
                sum_x += (2 * i + offset) as u64;
            }
        }
    }
    RowLight {
        bright,
        centroid_x: (bright > 0).then(|| sum_x as f64 / f64::from(bright)),
    }
}

/// The row the pattern draws its circles on (`sync_test::Layout`).
pub fn circle_row(height: u32) -> u32 {
    height * 2 / 3
}

/// Which circle, left to right, light centred at `x` belongs to.
///
/// The pattern spreads `per_bar` circles across the middle seven tenths of
/// the width (`sync_test::Layout::new`).
pub fn circle_position(x: f64, width: u32, per_bar: u32) -> u32 {
    let spread = f64::from(width) * 0.7;
    let left = (f64::from(width) - spread) / 2.0;
    let step = spread / f64::from(per_bar.saturating_sub(1).max(1));
    ((x - left) / step)
        .round()
        .clamp(0.0, f64::from(per_bar.saturating_sub(1))) as u32
}

/// A flash, as the picture showed it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlashSeen {
    /// Which circle lit, left to right.
    pub position: u32,
    /// Whether frames went missing just before this one, so the circle
    /// may have lit on a frame Probe never saw.
    pub after_gap: bool,
}

/// Finds flashes in the frames it is shown, in order.
#[derive(Debug, Default)]
pub struct FlashReader {
    per_bar: u32,
    lit_before: Option<bool>,
    last_index: Option<u64>,
    /// Frames the session assembled that Probe never saw.
    pub frames_missed: u64,
    scratch: Vec<PixelGroup>,
}

impl FlashReader {
    pub fn new(per_bar: u32) -> Self {
        Self {
            per_bar,
            ..Self::default()
        }
    }

    /// Look at one frame: its geometry, its circle row and its index in the
    /// session. A flash if a circle lit on it.
    pub fn note(&mut self, width: u32, height: u32, row: &[u8], index: u64) -> Option<FlashSeen> {
        let after_gap = match self.last_index {
            Some(last) if index > last + 1 => {
                self.frames_missed += index - last - 1;
                true
            }
            _ => false,
        };
        self.last_index = Some(index);

        let light = read_row(row, width, &mut self.scratch);
        // Half a radius of the row: a lit circle is a diameter, a sixth of
        // the height (H/14 each side), so this is a quarter of what one
        // shows and far above anything an unlit circle or noise makes.
        let lit = light.bright >= (height / 28).max(4);
        let was = self.lit_before.replace(lit);
        if !(lit && was == Some(false)) {
            return None;
        }
        let position = circle_position(light.centroid_x?, width, self.per_bar);
        Some(FlashSeen {
            position,
            after_gap,
        })
    }
}

// =====================================================================
// The sound
// =====================================================================

/// Finds beep onsets in the packets it is shown, in order.
#[derive(Debug)]
pub struct BeepReader {
    format: AudioFormat,
    threshold: i32,
    quiet_needed: u64,
    quiet: u64,
    next_rtp: Option<u32>,
    scratch: Vec<i32>,
}

impl BeepReader {
    pub fn new(format: AudioFormat) -> Self {
        Self {
            threshold: (f64::from(format.sample.full_scale()) * ONSET_FRACTION) as i32,
            quiet_needed: (f64::from(format.sample_rate) * QUIET_BEFORE_ONSET_S) as u64,
            // Not quiet until proven: a run that joins mid-beep must not
            // call the middle of it an onset.
            quiet: 0,
            next_rtp: None,
            scratch: Vec::new(),
            format,
        }
    }

    /// Look at one packet's payload, stamped `rtp_time`. The sample frame
    /// within it a beep starts on, if one does.
    pub fn note(&mut self, payload: &[u8], rtp_time: u32) -> Option<u32> {
        // A hole in the timeline is not quiet: what was in it is unknown.
        if self.next_rtp.is_some_and(|next| next != rtp_time) {
            self.quiet = 0;
        }
        let channels = usize::from(self.format.channels.max(1));
        let frames = self.format.sample_frames_in(payload.len()).ok()?;
        self.next_rtp = Some(rtp_time.wrapping_add(frames));
        self.scratch.resize(frames as usize * channels, 0);
        audio::unpack(&self.format, payload, &mut self.scratch).ok()?;

        let mut onset = None;
        for (frame, samples) in self.scratch.chunks(channels).enumerate() {
            let loud = samples.iter().any(|s| s.saturating_abs() > self.threshold);
            if loud {
                if self.quiet >= self.quiet_needed && onset.is_none() {
                    onset = Some(frame as u32);
                }
                self.quiet = 0;
            } else {
                self.quiet += 1;
            }
        }
        onset
    }

    pub fn sample_rate(&self) -> u32 {
        self.format.sample_rate
    }
}

// =====================================================================
// Pairing
// =====================================================================

/// One flash or one beep, placed in time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Event {
    /// When it reached this machine, on the session's timebase.
    pub arrival_ns: i64,
    /// `AvSync`'s skew when it was seen (audio delay less video delay), if
    /// it had a basis yet.
    pub avsync_skew_ns: Option<i64>,
}

/// A flash and its beep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pair {
    pub flash: Event,
    pub beep: Event,
    /// Which circle lit.
    pub position: u32,
    /// Whether that was the accent.
    pub accent: bool,
    /// Whether frames went missing just before the flash.
    pub after_gap: bool,
}

impl Pair {
    /// The beep's arrival less the flash's.
    pub fn by_arrival_ns(&self) -> i64 {
        self.beep.arrival_ns - self.flash.arrival_ns
    }

    /// The beep's stamped instant less the flash's — see the module docs.
    /// The skew is the later event's, the nearer of the two in time to
    /// whatever `AvSync` last saw.
    pub fn by_rtp_ns(&self) -> Option<i64> {
        let later = if self.beep.arrival_ns >= self.flash.arrival_ns {
            self.beep.avsync_skew_ns.or(self.flash.avsync_skew_ns)
        } else {
            self.flash.avsync_skew_ns.or(self.beep.avsync_skew_ns)
        };
        Some(self.by_arrival_ns() - later?)
    }
}

/// Matches flashes with beeps as they come.
#[derive(Debug, Default)]
pub struct Pairer {
    per_bar: u32,
    flashes: VecDeque<(Event, FlashSeen)>,
    beeps: VecDeque<Event>,
    pub unpaired_flashes: u64,
    pub unpaired_beeps: u64,
}

impl Pairer {
    pub fn new(per_bar: u32) -> Self {
        Self {
            per_bar,
            ..Self::default()
        }
    }

    pub fn add_flash(&mut self, event: Event, seen: FlashSeen) -> Option<Pair> {
        self.expire(event.arrival_ns);
        match take_nearest(&mut self.beeps, event.arrival_ns, |b| b.arrival_ns) {
            Some(beep) => Some(self.pair(event, seen, beep)),
            None => {
                self.flashes.push_back((event, seen));
                None
            }
        }
    }

    pub fn add_beep(&mut self, event: Event) -> Option<Pair> {
        self.expire(event.arrival_ns);
        match take_nearest(&mut self.flashes, event.arrival_ns, |(f, _)| f.arrival_ns) {
            Some((flash, seen)) => Some(self.pair(flash, seen, event)),
            None => {
                self.beeps.push_back(event);
                None
            }
        }
    }

    /// Count whatever is still waiting as unpaired — for the end of a run.
    pub fn finish(&mut self) {
        self.unpaired_flashes += self.flashes.len() as u64;
        self.unpaired_beeps += self.beeps.len() as u64;
        self.flashes.clear();
        self.beeps.clear();
    }

    fn pair(&self, flash: Event, seen: FlashSeen, beep: Event) -> Pair {
        Pair {
            flash,
            beep,
            position: seen.position,
            accent: seen.position + 1 == self.per_bar,
            after_gap: seen.after_gap,
        }
    }

    fn expire(&mut self, now_ns: i64) {
        while self
            .flashes
            .front()
            .is_some_and(|(f, _)| now_ns - f.arrival_ns > UNPAIRED_AFTER_NS)
        {
            self.flashes.pop_front();
            self.unpaired_flashes += 1;
        }
        while self
            .beeps
            .front()
            .is_some_and(|b| now_ns - b.arrival_ns > UNPAIRED_AFTER_NS)
        {
            self.beeps.pop_front();
            self.unpaired_beeps += 1;
        }
    }
}

/// Remove and return the waiting item nearest `at_ns`, if one is within
/// [`PAIR_WINDOW_NS`].
fn take_nearest<T>(queue: &mut VecDeque<T>, at_ns: i64, time: impl Fn(&T) -> i64) -> Option<T> {
    let (index, distance) = queue
        .iter()
        .enumerate()
        .map(|(i, item)| (i, (time(item) - at_ns).abs()))
        .min_by_key(|&(_, d)| d)?;
    if distance > PAIR_WINDOW_NS {
        return None;
    }
    queue.remove(index)
}

// =====================================================================
// The figures
// =====================================================================

/// Median, mean and extremes of a set of skews, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spread {
    pub count: usize,
    pub median_ns: i64,
    pub mean_ns: i64,
    pub min_ns: i64,
    pub max_ns: i64,
}

impl Spread {
    pub fn of(values: &[i64]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let median_ns = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2
        };
        let sum: i128 = sorted.iter().map(|&v| i128::from(v)).sum();
        Some(Self {
            count: n,
            median_ns,
            mean_ns: (sum / n as i128) as i64,
            min_ns: sorted[0],
            max_ns: sorted[n - 1],
        })
    }

    /// Whether every value is within `bound_ns` of zero.
    pub fn within(&self, bound_ns: i64) -> bool {
        self.min_ns >= -bound_ns && self.max_ns <= bound_ns
    }
}

fn ms(ns: i64) -> f64 {
    ns as f64 / 1e6
}

// =====================================================================
// The reader `probe live` drives
// =====================================================================

/// Everything `--sync-test` keeps for one run.
pub struct SyncReader {
    flashes: FlashReader,
    beeps: BeepReader,
    pairer: Pairer,
    pairs: Vec<Pair>,
    frame_ns: i64,
    start: Instant,
    json: bool,
    out: Option<BufWriter<File>>,
}

impl SyncReader {
    /// `frame_ns` is the video's frame period: the bound a skew is judged
    /// against is one frame.
    pub fn new(
        options: &SyncTestOptions,
        audio: AudioFormat,
        frame_ns: i64,
        json: bool,
    ) -> Result<Self, String> {
        let out = match &options.out {
            Some(path) => Some(BufWriter::new(
                File::create(path).map_err(|e| format!("creating {}: {e}", path.display()))?,
            )),
            None => None,
        };
        Ok(Self {
            flashes: FlashReader::new(options.per_bar),
            beeps: BeepReader::new(audio),
            pairer: Pairer::new(options.per_bar),
            pairs: Vec::new(),
            frame_ns,
            start: Instant::now(),
            json,
            out,
        })
    }

    /// A video frame, every one in order.
    pub fn note_frame(
        &mut self,
        width: u32,
        height: u32,
        row: Option<&[u8]>,
        index: u64,
        arrival_ns: i64,
        avsync_skew_ns: Option<i64>,
    ) {
        let Some(row) = row else { return };
        let Some(seen) = self.flashes.note(width, height, row, index) else {
            return;
        };
        let event = Event {
            arrival_ns,
            avsync_skew_ns,
        };
        if let Some(pair) = self.pairer.add_flash(event, seen) {
            self.report(pair);
        }
    }

    /// An audio packet, every one in order. `avsync_skew_ns` is asked for
    /// only when a beep starts in it.
    pub fn note_audio(
        &mut self,
        payload: &[u8],
        rtp_time: u32,
        arrival_ns: i64,
        avsync_skew_ns: impl FnOnce() -> Option<i64>,
    ) {
        let Some(offset) = self.beeps.note(payload, rtp_time) else {
            return;
        };
        // A receiver playing on arrival plays a packet's first sample when
        // the packet arrives, and the rest after it at the sample rate.
        let offset_ns = i64::from(offset) * 1_000_000_000 / i64::from(self.beeps.sample_rate());
        let event = Event {
            arrival_ns: arrival_ns + offset_ns,
            avsync_skew_ns: avsync_skew_ns(),
        };
        if let Some(pair) = self.pairer.add_beep(event) {
            self.report(pair);
        }
    }

    fn report(&mut self, pair: Pair) {
        self.pairs.push(pair);
        let number = self.pairs.len();
        let elapsed = self.start.elapsed().as_secs_f64();
        let line = if self.json {
            pair_json(number, elapsed, &pair)
        } else {
            pair_text(number, elapsed, &pair)
        };
        println!("{line}");
        if let Some(out) = self.out.as_mut() {
            let _ = writeln!(out, "{}", pair_json(number, elapsed, &pair));
        }
    }

    /// The run's summary: printed, and the file's last line.
    pub fn finish(&mut self) {
        self.pairer.finish();
        let summary = Summary::of(
            &self.pairs,
            self.pairer.unpaired_flashes,
            self.pairer.unpaired_beeps,
            self.flashes.frames_missed,
            self.frame_ns,
        );
        if self.json {
            println!("{}", summary.json());
        } else {
            println!("{}", summary.text());
        }
        if let Some(out) = self.out.as_mut() {
            let _ = writeln!(out, "{}", summary.json());
            let _ = out.flush();
        }
    }
}

fn pair_text(number: usize, elapsed: f64, pair: &Pair) -> String {
    let rtp = match pair.by_rtp_ns() {
        Some(ns) => format!("{:+.1} ms", ms(ns)),
        None => "— (no A/V basis yet)".to_string(),
    };
    format!(
        "[{elapsed:>8.2}s] sync: blip {number}{}{} — sound {rtp} against its flash by RTP \
         timestamp, {:+.1} ms by arrival",
        if pair.accent { " (accent)" } else { "" },
        if pair.after_gap {
            " (after missed frames: left out of the summary)"
        } else {
            ""
        },
        ms(pair.by_arrival_ns()),
    )
}

fn pair_json(number: usize, elapsed: f64, pair: &Pair) -> String {
    format!(
        "{{\"kind\":\"sync_pair\",\"blip\":{number},\"elapsed_s\":{elapsed:.3},\
         \"position\":{},\"accent\":{},\"after_gap\":{},\"by_rtp_ms\":{},\
         \"by_arrival_ms\":{:.3},\"avsync_skew_ms\":{}}}",
        pair.position,
        pair.accent,
        pair.after_gap,
        opt_ms(pair.by_rtp_ns()),
        ms(pair.by_arrival_ns()),
        opt_ms(pair.beep.avsync_skew_ns.or(pair.flash.avsync_skew_ns)),
    )
}

fn opt_ms(ns: Option<i64>) -> String {
    ns.map_or_else(|| "null".to_string(), |ns| format!("{:.3}", ms(ns)))
}

/// What a run measured, over the pairs that count.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub pairs: usize,
    /// Pairs whose flash came straight after missed frames, left out.
    pub after_gap: usize,
    pub unpaired_flashes: u64,
    pub unpaired_beeps: u64,
    pub frames_missed: u64,
    pub frame_ns: i64,
    pub by_rtp: Option<Spread>,
    pub by_arrival: Option<Spread>,
}

impl Summary {
    pub fn of(
        pairs: &[Pair],
        unpaired_flashes: u64,
        unpaired_beeps: u64,
        frames_missed: u64,
        frame_ns: i64,
    ) -> Self {
        let counted: Vec<&Pair> = pairs.iter().filter(|p| !p.after_gap).collect();
        let rtp: Vec<i64> = counted.iter().filter_map(|p| p.by_rtp_ns()).collect();
        let arrival: Vec<i64> = counted.iter().map(|p| p.by_arrival_ns()).collect();
        Self {
            pairs: pairs.len(),
            after_gap: pairs.len() - counted.len(),
            unpaired_flashes,
            unpaired_beeps,
            frames_missed,
            frame_ns,
            by_rtp: Spread::of(&rtp),
            by_arrival: Spread::of(&arrival),
        }
    }

    pub fn text(&self) -> String {
        let mut s = format!(
            "sync: {} pairs ({} after missed frames, left out); unpaired: {} flashes, {} beeps; \
             frames not seen: {}",
            self.pairs,
            self.after_gap,
            self.unpaired_flashes,
            self.unpaired_beeps,
            self.frames_missed
        );
        for (name, spread) in [
            ("by RTP timestamp", self.by_rtp),
            ("by arrival", self.by_arrival),
        ] {
            match spread {
                Some(sp) => {
                    let _ = write!(
                        s,
                        "\nsync: {name}: sound {:+.1} ms median (mean {:+.1}, {:+.1} to {:+.1}, \
                         {} pairs) — {} one frame ({:.1} ms)",
                        ms(sp.median_ns),
                        ms(sp.mean_ns),
                        ms(sp.min_ns),
                        ms(sp.max_ns),
                        sp.count,
                        if sp.within(self.frame_ns) {
                            "within"
                        } else {
                            "OUTSIDE"
                        },
                        ms(self.frame_ns),
                    );
                }
                None => {
                    let _ = write!(s, "\nsync: {name}: nothing measured");
                }
            }
        }
        s
    }

    pub fn json(&self) -> String {
        format!(
            "{{\"kind\":\"sync_summary\",\"pairs\":{},\"after_gap\":{},\"unpaired_flashes\":{},\
             \"unpaired_beeps\":{},\"frames_missed\":{},\"frame_ms\":{:.3},\"by_rtp\":{},\
             \"by_arrival\":{}}}",
            self.pairs,
            self.after_gap,
            self.unpaired_flashes,
            self.unpaired_beeps,
            self.frames_missed,
            ms(self.frame_ns),
            spread_json(self.by_rtp, self.frame_ns),
            spread_json(self.by_arrival, self.frame_ns),
        )
    }
}

fn spread_json(spread: Option<Spread>, frame_ns: i64) -> String {
    match spread {
        None => "null".to_string(),
        Some(sp) => format!(
            "{{\"count\":{},\"median_ms\":{:.3},\"mean_ms\":{:.3},\"min_ms\":{:.3},\
             \"max_ms\":{:.3},\"within_one_frame\":{}}}",
            sp.count,
            ms(sp.median_ns),
            ms(sp.mean_ns),
            ms(sp.min_ns),
            ms(sp.max_ns),
            sp.within(frame_ns)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::audio::SampleFormat;

    const BLACK: PixelGroup = PixelGroup {
        cb: 512,
        y0: LUMA_BLACK,
        cr: 512,
        y1: LUMA_BLACK,
    };
    const WHITE: PixelGroup = PixelGroup {
        cb: 512,
        y0: LUMA_WHITE,
        cr: 512,
        y1: LUMA_WHITE,
    };
    const UNLIT: PixelGroup = PixelGroup {
        cb: 512,
        y0: LUMA_BLACK + (LUMA_WHITE - LUMA_BLACK) / 6,
        cr: 512,
        y1: LUMA_BLACK + (LUMA_WHITE - LUMA_BLACK) / 6,
    };

    /// The circle row of a 1920x1080 sync-test, with circle `lit` (if any)
    /// lit: the same geometry `sync_test::Layout` draws.
    fn row_1080(lit: Option<u32>) -> Vec<u8> {
        let (width, height, per_bar) = (1920i64, 1080i64, 4i64);
        let radius = height / 14;
        let spread = width * 7 / 10;
        let left = (width - spread) / 2;
        let step = spread / (per_bar - 1);
        let mut groups = vec![BLACK; (width / 2) as usize];
        for position in 0..per_bar {
            let centre = left + position * step;
            let on = lit == Some(position as u32);
            let r = if on && position == per_bar - 1 {
                radius * 3 / 2
            } else {
                radius
            };
            for x in (centre - r).max(0)..(centre + r).min(width) {
                groups[(x / 2) as usize] = if on { WHITE } else { UNLIT };
            }
        }
        let mut bytes = vec![0u8; groups.len() * PGROUP_BYTES];
        pgroup::pack(&groups, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn an_unlit_row_has_no_bright_pixels() {
        let light = read_row(&row_1080(None), 1920, &mut Vec::new());
        assert_eq!(light.bright, 0);
        assert_eq!(light.centroid_x, None);
    }

    #[test]
    fn a_lit_circle_is_found_at_its_position() {
        for position in 0..4 {
            let light = read_row(&row_1080(Some(position)), 1920, &mut Vec::new());
            assert!(light.bright >= 1080 / 28, "{light:?}");
            assert_eq!(
                circle_position(light.centroid_x.unwrap(), 1920, 4),
                position
            );
        }
    }

    #[test]
    fn a_flash_is_the_first_lit_frame_after_an_unlit_one() {
        let mut reader = FlashReader::new(4);
        // Joined mid-flash: lit from the first frame, which is no onset.
        assert_eq!(reader.note(1920, 1080, &row_1080(Some(0)), 0), None);
        assert_eq!(reader.note(1920, 1080, &row_1080(None), 1), None);
        assert_eq!(reader.note(1920, 1080, &row_1080(None), 2), None);
        assert_eq!(
            reader.note(1920, 1080, &row_1080(Some(3)), 3),
            Some(FlashSeen {
                position: 3,
                after_gap: false
            })
        );
        // Still lit: the same flash.
        assert_eq!(reader.note(1920, 1080, &row_1080(Some(3)), 4), None);
        assert_eq!(reader.note(1920, 1080, &row_1080(None), 5), None);
        // Two frames Probe never saw, then a lit one: flagged.
        assert_eq!(
            reader.note(1920, 1080, &row_1080(Some(0)), 8),
            Some(FlashSeen {
                position: 0,
                after_gap: true
            })
        );
        assert_eq!(reader.frames_missed, 2);
    }

    fn l24_stereo() -> AudioFormat {
        AudioFormat::new(SampleFormat::L24, 48_000, 2).unwrap()
    }

    fn packet(format: &AudioFormat, samples: &[i32]) -> Vec<u8> {
        let mut bytes = vec![0u8; samples.len() * format.bytes_per_sample()];
        audio::pack(format, samples, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn a_beep_onset_needs_quiet_before_it_and_is_found_to_the_sample() {
        let format = l24_stereo();
        let mut reader = BeepReader::new(format);
        let loud = format.sample.full_scale() / 2;
        // 48 sample frames a packet (1 ms). Joined mid-beep: not an onset.
        let beep = packet(&format, &vec![loud; 96]);
        let silence = packet(&format, &[0; 96]);
        assert_eq!(reader.note(&beep, 0), None);
        let mut rtp = 48u32;
        // 199 ms of silence is not enough.
        for _ in 0..199 {
            assert_eq!(reader.note(&silence, rtp), None);
            rtp += 48;
        }
        assert_eq!(reader.note(&beep, rtp), None);
        rtp += 48;
        for _ in 0..200 {
            assert_eq!(reader.note(&silence, rtp), None);
            rtp += 48;
        }
        // Onset on sample frame 17, second channel only.
        let mut samples = vec![0; 96];
        samples[17 * 2 + 1] = loud;
        assert_eq!(reader.note(&packet(&format, &samples), rtp), Some(17));
    }

    #[test]
    fn a_hole_in_the_audio_is_not_quiet() {
        let format = l24_stereo();
        let mut reader = BeepReader::new(format);
        let silence = packet(&format, &[0; 96]);
        let mut rtp = 0u32;
        for _ in 0..300 {
            reader.note(&silence, rtp);
            rtp += 48;
        }
        // A packet lost, then a beep: the quiet before it is unproven.
        rtp += 48;
        let beep = packet(&format, &[format.sample.full_scale() / 2; 96]);
        assert_eq!(reader.note(&beep, rtp), None);
    }

    fn at(ms: i64, skew_ms: Option<i64>) -> Event {
        Event {
            arrival_ns: ms * 1_000_000,
            avsync_skew_ns: skew_ms.map(|s| s * 1_000_000),
        }
    }

    const SEEN: FlashSeen = FlashSeen {
        position: 3,
        after_gap: false,
    };

    #[test]
    fn a_flash_pairs_with_the_nearest_beep_either_side() {
        let mut pairer = Pairer::new(4);
        assert_eq!(pairer.add_beep(at(1000, Some(2))), None);
        let pair = pairer.add_flash(at(940, Some(2)), SEEN).unwrap();
        assert_eq!(pair.by_arrival_ns(), 60_000_000);
        // The beep came later, so its skew is the one used.
        assert_eq!(pair.by_rtp_ns(), Some(58_000_000));
        assert!(pair.accent);

        assert_eq!(pairer.add_flash(at(2000, None), SEEN), None);
        let pair = pairer.add_beep(at(1990, Some(-1))).unwrap();
        assert_eq!(pair.by_arrival_ns(), -10_000_000);
        // The flash came later and had no basis: the beep's is used.
        assert_eq!(pair.by_rtp_ns(), Some(-9_000_000));
    }

    #[test]
    fn events_too_far_apart_are_counted_unpaired() {
        let mut pairer = Pairer::new(4);
        assert_eq!(pairer.add_flash(at(1000, None), SEEN), None);
        assert_eq!(pairer.add_beep(at(1500, None)), None);
        // Both expire once something 2 s later arrives.
        assert_eq!(pairer.add_beep(at(3600, None)), None);
        assert_eq!((pairer.unpaired_flashes, pairer.unpaired_beeps), (1, 1));
        pairer.finish();
        assert_eq!(pairer.unpaired_beeps, 2);
    }

    #[test]
    fn the_summary_leaves_out_flashes_read_after_a_gap() {
        let pair = |arrival_ms: i64, after_gap: bool| Pair {
            flash: at(0, Some(0)),
            beep: at(arrival_ms, Some(1)),
            position: 0,
            accent: false,
            after_gap,
        };
        let pairs = [
            pair(10, false),
            pair(20, false),
            pair(30, false),
            pair(99, true),
        ];
        let summary = Summary::of(&pairs, 0, 0, 2, 16_666_667);
        assert_eq!((summary.pairs, summary.after_gap), (4, 1));
        let arrival = summary.by_arrival.unwrap();
        assert_eq!(
            (arrival.median_ns, arrival.max_ns),
            (20_000_000, 30_000_000)
        );
        assert!(!arrival.within(summary.frame_ns));
        assert_eq!(summary.by_rtp.unwrap().median_ns, 19_000_000);
        assert!(summary.json().contains("\"within_one_frame\":false"));
        assert!(summary.text().contains("OUTSIDE"));
    }
}
