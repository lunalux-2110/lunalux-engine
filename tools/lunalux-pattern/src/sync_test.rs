//! `pattern sync-test`: the beep-and-flash A/V sync reference (G-03).
//!
//! Three short beeps at one pitch and a fourth at another, with a circle
//! lighting on each and the fourth one visibly different — the standard
//! broadcast lip-sync test, and the **human** half of M5-01 Phase 2's A/V
//! pairing. Phase 2 measures skew as a number; this makes the same skew
//! visible and audible, so a person can confirm the number and catch
//! whatever the number misses.
//!
//! # Everything here is one schedule, in one place
//!
//! The value of this signal is that it is exact *at the source*: any skew
//! a viewer shows is then the network's or the receiver's, never the
//! generator's. So the picture and the sound are not two implementations
//! that agree — they are two readings of [`SyncSignal`], which owns the
//! schedule and nothing else owns any part of it.
//!
//! The schedule is defined in **video frames**, and the audio is derived
//! from it:
//!
//! ```text
//!   onset_frame(k)  = k * period_frames                  (exact)
//!   onset_sample(k) = onset_frame(k) * sample_rate / fps (one conversion)
//! ```
//!
//! Defining it the other way round would be worse. A blip period chosen in
//! milliseconds lands between frames, and a circle can only appear *on*
//! one — so the video would round and the audio would not, and the error
//! would be up to half a frame with nowhere to put the blame. Anchoring on
//! the frame grid makes the video exact by construction and leaves the
//! audio's conversion as the only rounding in the system. At every frame
//! rate that divides 48 kHz — 24, 25, 30, 50, 60 — that conversion is
//! exact too, and at the rest it is under one sample, which is 20.8 µs
//! against a frame of 16 700 µs.
//!
//! # Both timelines start from the same epoch
//!
//! `lunalux_stream`'s sender gives video frame `i` the media instant
//! `epoch + i·den/num` and audio sample frame `a` the instant
//! `epoch + a/rate` — one epoch, fixed by the first frame. That is what
//! makes `frame_to_sample` a true conversion rather than an assumption,
//! and it is the same property M5-01a built `--with-tone` on.
//!
//! **The one thing that can break it** is the producer falling behind the
//! grid: a skipped slot moves the picture forward without moving the
//! sound, so frame `tick` lands at grid index `tick + skipped`. That does
//! not happen on a healthy sender — the producer paces itself against the
//! send queue — and when it does, `main.rs` says so and says the run is
//! not a valid reference. A test signal that quietly lies about its own
//! alignment would be worse than no test signal.

use std::ops::Range;

use lunalux_stream::AudioSource;
use st2110_core::audio::AudioFormat;
use st2110_core::convert::{LUMA_BLACK, LUMA_WHITE};
use st2110_core::pgroup::PixelGroup;

use crate::color::BARS_100;

/// The pitch of the three ordinary blips: the broadcast line-up tone.
pub const DEFAULT_FREQ_HZ: u32 = 1000;
/// The pitch of the fourth: an octave up, which is unmistakable next to
/// the other three and still nowhere near any sample-rate artefact.
pub const DEFAULT_ACCENT_FREQ_HZ: u32 = 2000;
/// Milliseconds between one blip onset and the next.
pub const DEFAULT_PERIOD_MS: u64 = 1000;
/// How long a blip sounds, and — converted to frames — how long its circle
/// stays lit. One knob, so the two cannot be given different answers.
pub const DEFAULT_BLIP_MS: u64 = 60;
/// Blips to a bar. The last one is the accent.
pub const DEFAULT_PER_BAR: u32 = 4;

/// Attack and release ramp on each beep, in milliseconds.
///
/// A quarter of a millisecond: twelve samples at 48 kHz. Long enough that
/// the beep starts and stops without the broadband click a hard edge makes
/// of a sine, short enough that the attack is still a transient the ear
/// localises sharply — which is the entire point of the signal. The
/// **onset is still exact**: the envelope is zero at the onset sample and
/// rising immediately after it, so the first sample of a beep is the first
/// sample of the beep whatever the ramp does.
const RAMP_MS: f64 = 0.25;

/// The smallest picture this pattern will draw itself into.
///
/// Below this the circles are a few pixels across and the signal is not
/// readable by a person, which is the only thing it is for. Refused by
/// name rather than drawn badly.
pub const MIN_WIDTH: u32 = 128;
pub const MIN_HEIGHT: u32 = 64;

/// Blips to a bar, bounded. One is not a rhythm; more than this and the
/// circles are too narrow to tell apart on any sensible raster.
const MIN_PER_BAR: u32 = 2;
const MAX_PER_BAR: u32 = 16;

// =====================================================================
// The schedule
// =====================================================================

/// When every blip starts, how long it lasts, and what it sounds like.
///
/// `Copy`, deliberately: the pattern and the audio source each hold one,
/// and they must be the same schedule rather than two copies free to
/// drift. Since it is a handful of scalars derived once, copying it *is*
/// sharing it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncSignal {
    sample_rate: u32,
    fps: u32,
    channels: u16,
    /// Frames between one blip onset and the next.
    period_frames: u32,
    /// Blips in a bar; the last is the accent.
    per_bar: u32,
    /// Frames a circle stays lit.
    lit_frames: u32,
    /// Sample frames a beep sounds for.
    beep_samples: u64,
    /// Attack/release length in sample frames.
    ramp_samples: u64,
    freq_hz: u32,
    accent_freq_hz: u32,
    /// Peak sample value: `amplitude × full scale`, precomputed.
    peak: f64,
    min: i32,
    max: i32,
}

impl SyncSignal {
    /// Build the schedule, or say what cannot be built.
    ///
    /// Every refusal names the flag to change, in the operator's own
    /// units, per this crate's habit — and there are more of them than
    /// usual because a signal that is *nearly* right is worse than one
    /// that refuses: it would be believed.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        format: &AudioFormat,
        fps: u32,
        period_ms: u64,
        per_bar: u32,
        blip_ms: u64,
        freq_hz: u32,
        accent_freq_hz: u32,
        amplitude: f64,
    ) -> Result<Self, String> {
        if fps == 0 {
            return Err("--rate must be at least 1 frame per second".to_string());
        }
        if !(MIN_PER_BAR..=MAX_PER_BAR).contains(&per_bar) {
            return Err(format!(
                "--per-bar {per_bar} is outside {MIN_PER_BAR}..={MAX_PER_BAR}: one blip is not a \
                 rhythm, and more than {MAX_PER_BAR} circles do not read on any sensible raster"
            ));
        }
        // The schedule is in frames, so the period has to be a whole
        // number of them — see the module docs on why this direction.
        let period_frames = (period_ms * u64::from(fps)).div_ceil(1000).max(1);
        let period_frames = u32::try_from(period_frames)
            .map_err(|_| format!("--period {period_ms} ms is longer than this pattern can hold"))?;
        let beep_samples = blip_ms * u64::from(format.sample_rate) / 1000;
        if beep_samples == 0 {
            return Err(format!(
                "--blip {blip_ms} ms is less than one sample at {} Hz",
                format.sample_rate
            ));
        }
        let lit_frames = u32::try_from((blip_ms * u64::from(fps)).div_ceil(1000).max(1))
            .unwrap_or(u32::MAX)
            .min(period_frames);
        if beep_samples >= frame_to_sample(u64::from(period_frames), format.sample_rate, fps) {
            return Err(format!(
                "--blip {blip_ms} ms does not fit inside a --period of {period_ms} ms: the blips \
                 would run into each other and there would be no onset to see"
            ));
        }
        for (flag, hz) in [("--freq", freq_hz), ("--accent-freq", accent_freq_hz)] {
            if hz == 0 {
                return Err(format!(
                    "{flag} must be at least 1 Hz: zero is silence, not a beep"
                ));
            }
            if hz * 2 > format.sample_rate {
                return Err(format!(
                    "{flag} {hz} is above the Nyquist limit of {} Hz for a {} Hz essence: what \
                     would go on the wire is a different, lower pitch",
                    format.sample_rate / 2,
                    format.sample_rate
                ));
            }
        }
        if freq_hz == accent_freq_hz {
            return Err(
                "--freq and --accent-freq are the same pitch: the fourth blip is the sync point \
                 and it has to be the one you can hear coming"
                    .to_string(),
            );
        }
        if !(amplitude > 0.0 && amplitude <= 1.0) {
            return Err(format!(
                "--amplitude {amplitude} is not a fraction of full scale in (0, 1]"
            ));
        }
        let (min, max) = format.sample.range();
        Ok(Self {
            sample_rate: format.sample_rate,
            fps,
            channels: format.channels,
            period_frames,
            per_bar,
            lit_frames,
            beep_samples,
            ramp_samples: ((RAMP_MS * f64::from(format.sample_rate) / 1000.0) as u64).max(1),
            freq_hz,
            accent_freq_hz,
            peak: amplitude * f64::from(format.sample.full_scale()),
            min,
            max,
        })
    }

    /// Blips in a bar.
    pub fn per_bar(&self) -> u32 {
        self.per_bar
    }

    /// Frames between one blip and the next.
    pub fn period_frames(&self) -> u32 {
        self.period_frames
    }

    /// One phrase naming what this signal is, for the banner and the log.
    ///
    /// The period is given in frames *and* seconds because both matter to
    /// different readers: the frame count is the thing the alignment is
    /// exact in, and the seconds are what an operator set.
    pub fn describe(&self) -> String {
        format!(
            "{} x {} Hz then {} Hz every {} frames ({:.3} s), {:.0} ms each",
            self.per_bar - 1,
            self.freq_hz,
            self.accent_freq_hz,
            self.period_frames,
            f64::from(self.period_frames) / f64::from(self.fps),
            self.beep_samples as f64 * 1000.0 / f64::from(self.sample_rate),
        )
    }

    /// The video frame blip `blip` starts on. Exact by construction: the
    /// schedule is defined in frames.
    pub fn onset_frame(&self, blip: u64) -> u64 {
        blip * u64::from(self.period_frames)
    }

    /// The audio sample frame blip `blip` starts on — **the same instant**
    /// as [`onset_frame`](Self::onset_frame), converted once, here, and
    /// nowhere else.
    pub fn onset_sample(&self, blip: u64) -> u64 {
        frame_to_sample(self.onset_frame(blip), self.sample_rate, self.fps)
    }

    /// Whether this blip is the accent — the fourth of four, the sync
    /// point, the one that looks and sounds different.
    pub fn is_accent(&self, blip: u64) -> bool {
        blip % u64::from(self.per_bar) == u64::from(self.per_bar) - 1
    }

    /// Which blip a video frame belongs to, and how far into it the frame
    /// is.
    pub fn blip_at_frame(&self, frame: u64) -> (u64, u32) {
        let period = u64::from(self.period_frames);
        (frame / period, (frame % period) as u32)
    }

    /// Whether this frame's circle is lit.
    pub fn lit_at_frame(&self, frame: u64) -> bool {
        self.blip_at_frame(frame).1 < self.lit_frames
    }

    /// Which blip an audio sample frame belongs to, and how far into it it
    /// is.
    ///
    /// The division is an *estimate* and then corrected, because
    /// [`onset_sample`](Self::onset_sample) floors a rational and a naive
    /// divide can therefore land one blip either side of the truth. The
    /// correction is at most one step in each direction, which
    /// `the_estimate_is_never_more_than_one_blip_out` checks exhaustively
    /// — this is the one piece of arithmetic in the file where "obviously
    /// right" was not good enough.
    pub fn blip_at_sample(&self, at: u64) -> (u64, u64) {
        let per_blip = u128::from(self.period_frames) * u128::from(self.sample_rate);
        let mut blip = ((u128::from(at) * u128::from(self.fps)) / per_blip) as u64;
        while self.onset_sample(blip + 1) <= at {
            blip += 1;
        }
        while blip > 0 && self.onset_sample(blip) > at {
            blip -= 1;
        }
        (blip, at - self.onset_sample(blip))
    }

    /// Channel 0's sample at absolute sample frame `at`: the beep if one
    /// is sounding, digital silence otherwise.
    ///
    /// Silence between blips rather than a quiet tone, deliberately — the
    /// gap is what makes the rhythm, and a person judging sync is
    /// listening for an onset against nothing.
    pub fn sample_at(&self, at: u64) -> i32 {
        let (blip, since) = self.blip_at_sample(at);
        if since >= self.beep_samples {
            return 0;
        }
        let freq = if self.is_accent(blip) {
            self.accent_freq_hz
        } else {
            self.freq_hz
        };
        // Phase from the position *within the beep*, so every beep starts
        // at phase zero: no step at the onset, and the attack is the same
        // transient every time, which is what the ear is being asked to
        // locate.
        let phase = 2.0 * std::f64::consts::PI * f64::from(freq) * (since as f64)
            / f64::from(self.sample_rate);
        let value = (self.peak * self.envelope(since) * phase.sin()).round() as i32;
        value.clamp(self.min, self.max)
    }

    /// A raised-cosine attack and release. Zero at the first sample of the
    /// beep and at the last, one in between.
    ///
    /// `remaining` counts from the beep's **last** sample rather than from
    /// one past it, so the release actually reaches zero inside the beep:
    /// a beep whose final sample is still at a fifth of full scale ends
    /// with the step the ramp exists to remove.
    fn envelope(&self, since: u64) -> f64 {
        let ramp = self.ramp_samples;
        let rising = since < ramp;
        let remaining = (self.beep_samples - 1).saturating_sub(since);
        let falling = remaining <= ramp;
        let position = match (rising, falling) {
            // A beep shorter than two ramps: whichever end is nearer wins,
            // so the envelope still starts and ends at zero.
            (true, true) => since.min(remaining),
            (true, false) => since,
            (false, true) => remaining,
            (false, false) => return 1.0,
        };
        0.5 * (1.0 - (std::f64::consts::PI * position as f64 / ramp as f64).cos())
    }
}

/// One video frame's media instant expressed in audio sample frames.
///
/// `u128` so the multiply cannot overflow on a stream that runs for years,
/// and floor rather than round so the conversion is monotone: the `n`th
/// blip's onset is never after the `n+1`th's.
fn frame_to_sample(frame: u64, sample_rate: u32, fps: u32) -> u64 {
    ((u128::from(frame) * u128::from(sample_rate)) / u128::from(fps.max(1))) as u64
}

// =====================================================================
// The audio essence
// =====================================================================

/// The blips, as an [`AudioSource`]: a pure function of position, exactly
/// like [`crate::tone::Tone`] and for the same reason.
#[derive(Debug, Clone, Copy)]
pub struct Blips {
    signal: SyncSignal,
    channels: usize,
}

impl Blips {
    pub fn new(signal: SyncSignal) -> Self {
        Self {
            channels: signal.channels as usize,
            signal,
        }
    }
}

impl AudioSource for Blips {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        for (frame, chunk) in samples.chunks_mut(self.channels).enumerate() {
            let value = self.signal.sample_at(at + frame as u64);
            // Every channel the same, and in phase — unlike the line-up
            // tone, which puts odd channels in antiphase to make a wiring
            // mistake audible. Here the job is the opposite: the onset
            // must be the loudest thing in the room on whatever pair of
            // speakers it reaches, and two antiphase channels summed by a
            // mono speaker are silence.
            chunk.fill(value);
        }
    }
}

// =====================================================================
// The picture
// =====================================================================

/// Where the circles and the ball sit, in pixels, for one geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    width: u32,
    height: u32,
    /// Centre row of the line of circles.
    row_cy: i64,
    /// Circle centres, left to right — one per position in a bar.
    centres: Vec<i64>,
    radius: i64,
    accent_radius: i64,
    ball_radius: i64,
    /// How high the ball rises between landings.
    arc: f64,
}

impl Layout {
    /// Lay the signal out for one geometry, or say why it will not fit.
    pub fn new(width: u32, height: u32, per_bar: u32) -> Result<Self, String> {
        if width < MIN_WIDTH || height < MIN_HEIGHT {
            return Err(format!(
                "--size {width}x{height} is too small for the sync test: below \
                 {MIN_WIDTH}x{MIN_HEIGHT} the circles are a few pixels across and nobody can read \
                 the signal, which is the only thing it is for"
            ));
        }
        // Two thirds down, so the ball has room to fall into frame above
        // it and the circles are not competing with the identity plate in
        // the corner.
        let row_cy = i64::from(height) * 2 / 3;
        // Sized off the shorter axis so a very wide raster does not get
        // circles taller than the picture.
        let radius = (i64::from(height) / 14).max(2);
        let accent_radius = radius * 3 / 2;
        let spread = i64::from(width) * 7 / 10;
        let left = (i64::from(width) - spread) / 2;
        let step = if per_bar > 1 {
            spread / i64::from(per_bar - 1)
        } else {
            0
        };
        let centres = (0..i64::from(per_bar)).map(|i| left + i * step).collect();
        Ok(Self {
            width,
            height,
            row_cy,
            centres,
            radius,
            accent_radius,
            ball_radius: (radius * 2 / 3).max(2),
            // Enough rise to be unmistakable, bounded so the ball stays on
            // screen at every geometry.
            arc: (row_cy - accent_radius - radius).max(1) as f64 * 0.8,
        })
    }

    fn centre_x(&self, position: u32) -> i64 {
        let index = (position as usize) % self.centres.len().max(1);
        self.centres.get(index).copied().unwrap_or(0)
    }

    fn radius_for(&self, accent: bool) -> i64 {
        if accent {
            self.accent_radius
        } else {
            self.radius
        }
    }

    /// Where the ball's centre sits when it is resting on blip `blip`'s
    /// circle — its lowest point, and the instant a viewer reads as the
    /// landing.
    fn landing_y(&self, accent: bool) -> i64 {
        self.row_cy - self.radius_for(accent) - self.ball_radius
    }
}

/// The whole drawable signal: the schedule, the geometry it is drawn at,
/// and whether the ball is bouncing.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncTest {
    signal: SyncSignal,
    layout: Layout,
    bounce: bool,
}

/// The colours. Taken from the checked-in 100% bar table rather than
/// re-derived, so this pattern's white is the same white every other
/// pattern in this tool sends.
const WHITE: (u16, u16, u16) = BARS_100[0];
const YELLOW: (u16, u16, u16) = BARS_100[1];
const CYAN: (u16, u16, u16) = BARS_100[2];
/// An unlit circle: neutral, dim, and clearly not "on" — there so the eye
/// knows where the next blip is going to appear before it does.
const UNLIT: (u16, u16, u16) = (LUMA_BLACK + (LUMA_WHITE - LUMA_BLACK) / 6, 512, 512);

impl SyncTest {
    pub fn new(signal: SyncSignal, width: u32, height: u32, bounce: bool) -> Result<Self, String> {
        Ok(Self {
            layout: Layout::new(width, height, signal.per_bar())?,
            signal,
            bounce,
        })
    }

    /// Where this signal is drawn, for a test that needs to know where to
    /// look.
    #[cfg(test)]
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The pgroups of `row` this frame's content touches, or `None`.
    ///
    /// The union of every circle and the ball, so [`crate::patterns`]
    /// repacks each row once and repacks only what moved — the same
    /// discipline every other pattern here follows (P-01).
    pub fn dirty_span(&self, row: u32, per_row: usize, frame: u64) -> Option<Range<usize>> {
        let mut span: Option<Range<usize>> = None;
        let mut add = |other: Option<Range<usize>>| {
            if let Some(other) = other.filter(|r| r.start < r.end) {
                span = Some(match span.take() {
                    Some(have) => have.start.min(other.start)..have.end.max(other.end),
                    None => other,
                });
            }
        };
        for position in 0..self.signal.per_bar() {
            // The accent circle is the largest thing on the row, and which
            // position is the accent never changes — so its span is asked
            // for whether or not it is lit this frame.
            let accent = position == self.signal.per_bar() - 1;
            add(disc_span(
                self.layout.centre_x(position),
                self.layout.row_cy,
                self.layout.radius_for(accent),
                row,
                self.layout.width,
                per_row,
            ));
        }
        if self.bounce {
            let (bx, by) = self.ball_centre(frame);
            add(disc_span(
                bx,
                by,
                self.layout.ball_radius,
                row,
                self.layout.width,
                per_row,
            ));
        }
        span
    }

    /// Draw this frame's circles and ball onto one row of pgroups.
    pub fn draw_row(&self, groups: &mut [PixelGroup], row: u32, frame: u64) {
        let per_row = groups.len();
        let (blip, _) = self.signal.blip_at_frame(frame);
        let lit_position = (blip % u64::from(self.signal.per_bar())) as u32;
        let lit = self.signal.lit_at_frame(frame);

        for position in 0..self.signal.per_bar() {
            let accent = position == self.signal.per_bar() - 1;
            let on = lit && position == lit_position;
            // An unlit circle is drawn at the *ordinary* radius even when
            // it is the accent's: the accent growing as it lights is half
            // of what makes the fourth blip unmistakable.
            let radius = if on {
                self.layout.radius_for(accent)
            } else {
                self.layout.radius
            };
            let color = match (on, accent) {
                (true, true) => YELLOW,
                (true, false) => WHITE,
                (false, _) => UNLIT,
            };
            fill_disc(
                groups,
                self.layout.centre_x(position),
                self.layout.row_cy,
                radius,
                row,
                self.layout.width,
                per_row,
                color,
            );
        }

        if self.bounce {
            let (bx, by) = self.ball_centre(frame);
            fill_disc(
                groups,
                bx,
                by,
                self.layout.ball_radius,
                row,
                self.layout.width,
                per_row,
                CYAN,
            );
        }
    }

    /// The ball's centre on `frame`.
    ///
    /// It lands on **every** blip, not only the accent. The brief asks for
    /// a landing on the fourth and that is what the acceptance asserts,
    /// but a ball that sat still for three beats and moved on the fourth
    /// would read as a broken picture rather than a metronome — and a
    /// landing on each blip gives the eye a rhythm to predict the accent
    /// against, which is the whole reason a clapperboard works.
    ///
    /// **At the onset frame the arc term is exactly zero**, so the ball is
    /// exactly at the landing point on the frame whose media instant is
    /// the beep's first sample. That is the property the test checks.
    fn ball_centre(&self, frame: u64) -> (i64, i64) {
        let (blip, since) = self.signal.blip_at_frame(frame);
        let progress = f64::from(since) / f64::from(self.signal.period_frames());
        let from = self.layout.centre_x(lit_position(&self.signal, blip));
        let to = self.layout.centre_x(lit_position(&self.signal, blip + 1));
        let land_from = self.layout.landing_y(self.signal.is_accent(blip));
        let land_to = self.layout.landing_y(self.signal.is_accent(blip + 1));

        let x = from as f64 + (to - from) as f64 * progress;
        let rest = land_from as f64 + (land_to - land_from) as f64 * progress;
        // A parabola that is zero at both ends and peaks in the middle:
        // the ball leaves one circle and arrives at the next, and `4p(1-p)`
        // is exactly zero at p=0, which is what makes the landing frame the
        // onset frame and not one either side of it.
        let rise = self.layout.arc * 4.0 * progress * (1.0 - progress);
        (x.round() as i64, (rest - rise).round() as i64)
    }
}

fn lit_position(signal: &SyncSignal, blip: u64) -> u32 {
    (blip % u64::from(signal.per_bar())) as u32
}

/// The pgroups of `row` a disc of radius `r` centred on `(cx, cy)` covers.
///
/// Pgroup granularity, not pixel: a pgroup is two horizontal pixels
/// sharing one Cb and one Cr, so a half-covered pgroup could not carry the
/// right chroma anyway. Two pixels of quantisation on a circle tens of
/// pixels across is invisible, and pretending otherwise would be the kind
/// of precision that is not there.
fn disc_span(
    cx: i64,
    cy: i64,
    r: i64,
    row: u32,
    width: u32,
    per_row: usize,
) -> Option<Range<usize>> {
    let dy = i64::from(row) - cy;
    if dy.abs() > r {
        return None;
    }
    let half = (((r * r - dy * dy) as f64).sqrt()) as i64;
    let left = (cx - half).max(0);
    let right = (cx + half).min(i64::from(width) - 1);
    if left > right {
        return None;
    }
    let start = (left / 2) as usize;
    let end = ((right / 2) as usize + 1).min(per_row);
    (start < end).then_some(start..end)
}

/// Fill the part of `row` a disc covers with one colour.
#[allow(clippy::too_many_arguments)]
fn fill_disc(
    groups: &mut [PixelGroup],
    cx: i64,
    cy: i64,
    r: i64,
    row: u32,
    width: u32,
    per_row: usize,
    (y, cb, cr): (u16, u16, u16),
) {
    let Some(span) = disc_span(cx, cy, r, row, width, per_row) else {
        return;
    };
    for group in &mut groups[span] {
        *group = PixelGroup {
            cb,
            y0: y,
            cr,
            y1: y,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patterns::{FrameCache, FrameContext, Pattern};
    use st2110_core::pgroup::{self, PGROUP_BYTES};
    use std::time::Duration;

    const RATE: u32 = 48_000;
    /// Small enough that a test can render a couple of hundred frames of
    /// it in a debug build, large enough that `Layout` will accept it.
    const WIDTH: u32 = 256;
    const HEIGHT: u32 = 128;

    fn format() -> AudioFormat {
        AudioFormat::l24_48k_stereo()
    }

    fn signal(fps: u32) -> SyncSignal {
        SyncSignal::new(
            &format(),
            fps,
            DEFAULT_PERIOD_MS,
            DEFAULT_PER_BAR,
            DEFAULT_BLIP_MS,
            DEFAULT_FREQ_HZ,
            DEFAULT_ACCENT_FREQ_HZ,
            0.5,
        )
        .expect("the defaults are generatable")
    }

    // -----------------------------------------------------------------
    // Reading the emitted streams
    // -----------------------------------------------------------------

    /// Channel 0 of `frames` sample frames of the essence, taken through
    /// the real [`AudioSource`] in packet-sized calls — which is how the
    /// sender asks for it, and therefore the only way worth testing.
    fn emitted_audio(signal: SyncSignal, frames: u64) -> Vec<i32> {
        let mut blips = Blips::new(signal);
        let channels = 2usize;
        let per_packet = 48usize;
        let mut packet = vec![0i32; per_packet * channels];
        let mut out = Vec::with_capacity(frames as usize);
        let mut at = 0u64;
        while at < frames {
            blips.fill(at, &mut packet);
            out.extend(packet.iter().step_by(channels));
            at += per_packet as u64;
        }
        out.truncate(frames as usize);
        out
    }

    /// One contiguous stretch of sound in the emitted audio.
    #[derive(Debug)]
    struct Beep {
        /// Index of its first non-silent sample.
        first: u64,
        /// Pitch, estimated from zero crossings — nothing about the
        /// schedule is used to work out which beep is which.
        hz: f64,
    }

    /// Find every beep in `samples` by looking at the samples, the way a
    /// receiver would have to.
    ///
    /// A beep ends at a *run* of zeros, not at one: a sine is exactly zero
    /// at every crossing, so "the first zero sample" would cut every beep
    /// into a hundred fragments a millisecond long. `SILENCE` is longer
    /// than a whole cycle of the lowest pitch here (48 samples at 1 kHz)
    /// and far shorter than the gap between blips.
    const SILENCE: usize = 96;

    fn beeps_in(samples: &[i32], sample_rate: u32) -> Vec<Beep> {
        let mut beeps = Vec::new();
        let mut index = 0usize;
        while index < samples.len() {
            if samples[index] == 0 {
                index += 1;
                continue;
            }
            let first = index;
            let mut last_sound = index;
            while index < samples.len() && index - last_sound < SILENCE {
                if samples[index] != 0 {
                    last_sound = index;
                }
                index += 1;
            }
            let run = &samples[first..=last_sound];
            // A sine crosses zero twice per cycle.
            let crossings = run.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count() as f64;
            let seconds = run.len() as f64 / f64::from(sample_rate);
            beeps.push(Beep {
                first: first as u64,
                hz: crossings / 2.0 / seconds,
            });
        }
        beeps
    }

    /// Render frame `tick` of the sync pattern and hand back its pgroups —
    /// the wire-native bytes, unpacked, so what is asserted is what would
    /// go out rather than what the drawing code intended.
    fn emitted_frame(
        test: &SyncTest,
        cache: &mut FrameCache,
        pattern: &Pattern,
        tick: u64,
    ) -> Vec<PixelGroup> {
        let _ = test;
        let per_row = (WIDTH / 2) as usize;
        let mut bytes = vec![0u8; per_row * PGROUP_BYTES * HEIGHT as usize];
        let ctx = FrameContext {
            tick,
            elapsed: Duration::from_millis(tick * 16),
            moving: false,
            overlay: None,
            ident: None,
        };
        crate::patterns::render_frame(pattern, &mut bytes, &ctx, cache);
        let mut groups = vec![PixelGroup::default(); per_row * HEIGHT as usize];
        pgroup::unpack(&bytes, &mut groups).expect("what was packed unpacks");
        groups
    }

    /// Rows of the emitted frame holding at least one pgroup of `color`.
    fn rows_with(groups: &[PixelGroup], (y, cb, cr): (u16, u16, u16)) -> Vec<u32> {
        let per_row = (WIDTH / 2) as usize;
        (0..HEIGHT)
            .filter(|row| {
                let at = *row as usize * per_row;
                groups[at..at + per_row]
                    .iter()
                    .any(|g| g.y0 == y && g.cb == cb && g.cr == cr)
            })
            .collect()
    }

    // -----------------------------------------------------------------
    // The acceptance
    // -----------------------------------------------------------------

    /// **The acceptance the brief names, and the reason this pattern
    /// exists.**
    ///
    /// Nothing here consults the schedule. The accent beep is found by
    /// looking at the emitted samples and measuring their pitch; the
    /// accent circle is found by looking at the emitted pgroups for a
    /// colour none of the other circles use. Then the two media-clock
    /// instants are compared. If the source is not aligned, the tool is
    /// worthless — so this is the test that decides whether it is a tool.
    #[test]
    fn the_accent_beep_and_the_accent_circle_are_the_same_instant() {
        for fps in [24, 25, 30, 50, 60] {
            let signal = signal(fps);
            let test = SyncTest::new(signal, WIDTH, HEIGHT, false).expect("a drawable geometry");
            let pattern = Pattern::sync_test(WIDTH, test.clone());
            let mut cache = FrameCache::new(&pattern, WIDTH, HEIGHT);

            // Six seconds: enough for a whole bar at the default period,
            // whatever the frame rate.
            let audio = emitted_audio(signal, u64::from(RATE) * 6);
            let beeps = beeps_in(&audio, RATE);
            assert!(beeps.len() >= 4, "{fps} fps: only {} beeps", beeps.len());

            // The accent is the one whose measured pitch is nearer 2 kHz
            // than 1 kHz. Read off the wire, not off the schedule.
            let accent = beeps
                .iter()
                .find(|b| (b.hz - 2000.0).abs() < (b.hz - 1000.0).abs())
                .unwrap_or_else(|| panic!("{fps} fps: no accent beep in {beeps:?}"));
            assert_eq!(
                beeps.iter().position(|b| b.first == accent.first),
                Some(3),
                "{fps} fps: the accent is not the fourth beep"
            );
            assert!(
                (accent.hz - 2000.0).abs() < 60.0,
                "{fps} fps: the accent measured {:.0} Hz",
                accent.hz
            );

            // The first frame carrying accent-coloured pixels.
            let mut accent_frame = None;
            for tick in 0..u64::from(fps) * 6 {
                let groups = emitted_frame(&test, &mut cache, &pattern, tick);
                if !rows_with(&groups, YELLOW).is_empty() {
                    accent_frame = Some(tick);
                    break;
                }
            }
            let accent_frame =
                accent_frame.unwrap_or_else(|| panic!("{fps} fps: no accent circle was drawn"));

            let audio_ns = accent.first as i128 * 1_000_000_000 / i128::from(RATE);
            let video_ns = accent_frame as i128 * 1_000_000_000 / i128::from(fps);
            let frame_ns = 1_000_000_000i128 / i128::from(fps);
            assert!(
                (audio_ns - video_ns).abs() <= frame_ns,
                "{fps} fps: the accent beep starts at {audio_ns} ns and its circle at {video_ns} \
                 ns — {} ns apart, more than the {frame_ns} ns frame this is allowed",
                (audio_ns - video_ns).abs()
            );
        }
    }

    /// And with `--bounce`, the ball is *on* the accent circle on that
    /// same frame — which is what the eye actually reads, and a sharper
    /// cue than something switching on.
    #[test]
    fn the_ball_lands_on_the_accent_circle_on_the_accent_frame() {
        let fps = 60;
        let signal = signal(fps);
        let test = SyncTest::new(signal, WIDTH, HEIGHT, true).expect("a drawable geometry");
        let pattern = Pattern::sync_test(WIDTH, test.clone());
        let mut cache = FrameCache::new(&pattern, WIDTH, HEIGHT);

        let accent_frame = (0..u64::from(fps) * 6)
            .find(|tick| {
                let groups = emitted_frame(&test, &mut cache, &pattern, *tick);
                !rows_with(&groups, YELLOW).is_empty()
            })
            .expect("an accent circle");

        let groups = emitted_frame(&test, &mut cache, &pattern, accent_frame);
        let accent_rows = rows_with(&groups, YELLOW);
        let ball_rows = rows_with(&groups, CYAN);
        assert!(!ball_rows.is_empty(), "the ball was not drawn");

        let accent_top = *accent_rows.first().expect("accent rows");
        let ball_bottom = *ball_rows.last().expect("ball rows");
        // The ball rests *on* the circle: its lowest row is the circle's
        // highest. Two rows of slack for the integer square root that
        // decides where a disc's edge falls.
        assert!(
            (i64::from(accent_top) - i64::from(ball_bottom)).abs() <= 2,
            "the ball's lowest row is {ball_bottom} and the accent circle's top is {accent_top}: \
             it did not land on it"
        );

        // ...and it is not resting there the whole time, which would make
        // the landing meaningless.
        let mid = accent_frame + u64::from(signal.period_frames()) / 2;
        let airborne = emitted_frame(&test, &mut cache, &pattern, mid);
        let high = *rows_with(&airborne, CYAN)
            .last()
            .expect("the ball mid-flight");
        assert!(
            high + 4 < ball_bottom,
            "the ball is at row {high} mid-flight and {ball_bottom} at the landing: it is not \
             bouncing"
        );
    }

    // -----------------------------------------------------------------
    // The arithmetic underneath it
    // -----------------------------------------------------------------

    /// `blip_at_sample` estimates and then corrects, and the correction is
    /// only ever one step. Checked exhaustively against a walk, including
    /// at frame rates that do not divide the sample rate — which is where
    /// the flooring in `onset_sample` actually bites.
    #[test]
    fn the_estimate_is_never_more_than_one_blip_out() {
        for fps in [7, 13, 24, 25, 29, 30, 50, 60, 119] {
            let signal = signal(fps);
            let mut expected = 0u64;
            for at in 0..u64::from(RATE) * 5 {
                while signal.onset_sample(expected + 1) <= at {
                    expected += 1;
                }
                let (blip, since) = signal.blip_at_sample(at);
                assert_eq!(blip, expected, "{fps} fps, sample {at}");
                assert_eq!(
                    since,
                    at - signal.onset_sample(blip),
                    "{fps} fps, sample {at}"
                );
            }
        }
    }

    /// The two timelines are one timeline: the onset of every blip is the
    /// same instant expressed twice, to within the single sample the
    /// frame→sample conversion may floor away.
    #[test]
    fn every_onset_is_the_same_instant_in_both_units() {
        for fps in [7, 24, 25, 30, 50, 60] {
            let signal = signal(fps);
            for blip in 0..200u64 {
                let from_frames =
                    signal.onset_frame(blip) as i128 * i128::from(RATE) / i128::from(fps);
                let from_samples = signal.onset_sample(blip) as i128;
                assert!(
                    (from_frames - from_samples).abs() <= 1,
                    "{fps} fps, blip {blip}: {from_frames} vs {from_samples} samples"
                );
            }
        }
        // At every rate that divides 48 kHz there is no rounding at all.
        for fps in [24, 25, 30, 50, 60] {
            let signal = signal(fps);
            for blip in 0..200u64 {
                assert_eq!(
                    signal.onset_sample(blip),
                    signal.onset_frame(blip) * u64::from(RATE) / u64::from(fps),
                    "{fps} fps is an exact conversion and should have no remainder"
                );
            }
        }
    }

    /// Between blips the essence is digital silence, not a quiet tone: the
    /// gap is what makes the onset an onset.
    #[test]
    fn the_gaps_between_blips_are_silent() {
        let signal = signal(60);
        let audio = emitted_audio(signal, u64::from(RATE) * 2);
        let beeps = beeps_in(&audio, RATE);
        assert!(beeps.len() >= 2, "{beeps:?}");
        let gap_start = beeps[0].first as usize + signal.beep_samples as usize;
        let gap_end = beeps[1].first as usize;
        assert!(gap_end > gap_start + 1000, "the gap is too short to check");
        assert!(
            audio[gap_start..gap_end].iter().all(|s| *s == 0),
            "something is sounding between the blips"
        );
    }

    /// The envelope starts and ends at zero, so neither edge of a beep is
    /// a click — and the first sample *after* the onset is already well
    /// above the noise, so the onset is still a transient.
    #[test]
    fn a_beep_starts_and_ends_without_a_step() {
        let signal = signal(60);
        assert_eq!(signal.sample_at(signal.onset_sample(0)), 0);
        assert_eq!(
            signal.sample_at(signal.onset_sample(0) + signal.beep_samples - 1),
            0,
            "the last sample of a beep is not zero, so it ends with a step"
        );
        assert_eq!(signal.envelope(0), 0.0);
        assert_eq!(signal.envelope(signal.beep_samples - 1), 0.0);
        assert!((signal.envelope(signal.beep_samples / 2) - 1.0).abs() < 1e-9);
        let early = signal.sample_at(signal.onset_sample(0) + 3);
        assert!(
            early.unsigned_abs() > 10_000,
            "three samples in, the beep is still at {early}: the attack is too slow to localise"
        );
    }

    /// Every sample must be inside the wire format's range, or the sender
    /// counts a packetize error instead of sending the packet.
    #[test]
    fn full_amplitude_still_fits_the_wire_format() {
        for format in [
            AudioFormat::l24_48k_stereo(),
            AudioFormat::new(st2110_core::audio::SampleFormat::L16, 48_000, 2).unwrap(),
        ] {
            let signal = SyncSignal::new(&format, 60, 500, 4, 40, 997, 1994, 1.0)
                .expect("full scale is allowed");
            let (min, max) = format.sample.range();
            let mut blips = Blips::new(signal);
            let mut packet = vec![0i32; 48 * 2];
            for index in 0..2_000u64 {
                blips.fill(index * 48, &mut packet);
                assert!(
                    packet.iter().all(|s| *s >= min && *s <= max),
                    "{format} produced a sample outside {min}..={max}"
                );
            }
        }
    }

    /// Refusals name the flag to change. A signal that is *nearly* right
    /// is worse than one that refuses, because it would be believed.
    #[test]
    fn what_cannot_be_generated_is_refused_by_name() {
        let f = format();
        let err = |per_bar, blip, freq, accent, amp| {
            SyncSignal::new(&f, 60, 1000, per_bar, blip, freq, accent, amp).unwrap_err()
        };
        assert!(err(1, 60, 1000, 2000, 0.5).contains("--per-bar"));
        assert!(err(4, 0, 1000, 2000, 0.5).contains("--blip"));
        assert!(err(4, 2000, 1000, 2000, 0.5).contains("--period"));
        assert!(err(4, 60, 0, 2000, 0.5).contains("--freq"));
        assert!(err(4, 60, 1000, 40_000, 0.5).contains("Nyquist"));
        assert!(err(4, 60, 1000, 1000, 0.5).contains("--accent-freq"));
        assert!(err(4, 60, 1000, 2000, 0.0).contains("--amplitude"));

        let too_small = SyncTest::new(signal(60), 64, 32, false).unwrap_err();
        assert!(too_small.contains("--size"), "{too_small}");
        assert!(too_small.contains("nobody can read"), "{too_small}");
    }

    /// The layout puts the accent circle last and makes it bigger, which
    /// is half of what makes the fourth blip unmistakable.
    #[test]
    fn the_accent_circle_is_the_last_one_and_the_big_one() {
        let test = SyncTest::new(signal(60), 1920, 1080, false).expect("a drawable geometry");
        let layout = test.layout();
        assert!(layout.accent_radius > layout.radius);
        assert_eq!(layout.centres.len(), DEFAULT_PER_BAR as usize);
        assert!(
            layout.centres.windows(2).all(|w| w[0] < w[1]),
            "the circles are not left to right"
        );
        assert!(
            layout.centres[0] > layout.accent_radius,
            "the first circle runs off the left edge"
        );
        assert!(
            *layout.centres.last().unwrap() + layout.accent_radius < i64::from(layout.width),
            "the accent circle runs off the right edge"
        );
    }
}
