//! A/V sync: putting one sender's two essences on one axis, and saying how
//! far apart they are.
//!
//! The pairing rule frame-model.md's "Open until STABLE" list has been
//! waiting for since M2/M3 close, written now that the thing it is a rule
//! about exists: M5-01a built the two essences, M5-01b built the Sender
//! Report reader, and this is what they are for.
//!
//! # What "skew" is here, precisely
//!
//! Each essence gives a receiver two timelines: the sender's RTP
//! timestamps, and our own arrival stamps. A Sender Report ties the first
//! to a clock reading, so for any packet we can ask **how long after the
//! instant it claims to be from did it reach us** — call that the
//! essence's *delay*. The A/V skew is the difference of the two delays:
//!
//! ```text
//!   skew = (arrival_audio - sender_instant_audio)
//!        - (arrival_video - sender_instant_video)
//! ```
//!
//! Positive means the audio of a given instant reaches us later than the
//! video of that same instant does, so a consumer playing both as they
//! arrive hears it late.
//!
//! **Both epochs cancel, which is the whole reason this shape was chosen.**
//! The two arrival stamps come from the receiver's timebase, whose epoch is
//! process start; the two sender instants come from the NTP fields of two
//! Sender Reports, whose epoch is either 1900 (a sender with a wallclock,
//! ADR 0014) or something arbitrary (a free-running one). Neither epoch
//! survives the subtraction. That is exactly ADR 0014's consequence note —
//! aligning two essences of *one* sender needs only that they agree — and
//! it is why this measurement works on a Mac with no PTP, against a sender
//! with no PTP, over a network with no shared clock.
//!
//! # What it is not
//!
//! It is not a claim that the *sender* timestamped its essences correctly.
//! Nothing a receiver can see distinguishes "the audio left 5 ms late" from
//! "the audio was stamped 5 ms early", and this reports the sum. It is the
//! number a consumer needs — how much to delay one essence to present them
//! together — and it is honest about being that number and not another one.
//!
//! It is also not a presentation model. [`AvSync`] measures; what a player
//! does about it (delay a buffer, print a warning, refuse) is the player's.
//!
//! # Why the expected answer is not zero
//!
//! An ST 2110-30 packet's RTP timestamp is the instant of its **first**
//! sample, and no sender can emit a millisecond of audio before that
//! millisecond exists. So an audio packet leaves at least one packet time
//! after the instant it claims, and a conformant sender leaves at exactly
//! one. Video has the mirror-image parameter in the other direction:
//! ST 2110-21's `TROFF` is how long after a frame's own instant that
//! frame's first packet goes out.
//!
//! Both numbers are *in the description* — `a=ptime` and `TROFF` — so
//! [`AvSyncConfig::from_stream_description`] computes what the sender has
//! declared its own packetization contributes, and
//! [`AvSyncSnapshot::within_tolerance`] judges the measurement against
//! *that* rather than against zero. This is frame-model.md's ratified rule
//! applied to a new number: **a consumer asking "is this stream in sync?"
//! must not have to subtract the sender's declared behaviour first.**
//!
//! Only the provable floor is accounted for. A sender that buffers *more*
//! than one packet time before transmitting reads as skew — correctly,
//! because that extra delay is exactly what a receiver has to compensate.
//! And the raw measurement is never hidden: [`AvSyncSnapshot::skew_ns`] and
//! [`AvSyncSnapshot::mean_ns`] are what was measured, with
//! [`AvSyncSnapshot::expected_ns`] beside them saying how much of it the
//! description already explained.
//!
//! # Two bases, and why the second one exists
//!
//! [`PairingBasis::SenderReports`] is the real answer and the one ADR 0010
//! scheduled. [`PairingBasis::MediaClk`] is the fallback for a sender that
//! emits no RTCP at all: if both essences declare `a=mediaclk:direct=`
//! against the *same* `a=ts-refclk`, then both RTP timelines are stated
//! functions of one clock and the sender instants can be computed from the
//! description alone.
//!
//! The fallback has a limit that is stated rather than papered over. An RTP
//! timestamp is 32 bits, so `direct=` locates a packet on the reference
//! clock only to within one wrap — 13.25 h at 90 kHz, 24.85 h at 48 kHz —
//! and the two essences wrap at different times. A receiver that held the
//! reference clock could resolve that; ours does not (ADR 0006: free-
//! running is the macOS day-one reality). So when the two essences disagree
//! by more than [`MAX_PLAUSIBLE_MEDIACLK_SKEW_NS`], this **refuses to pair
//! them** ([`PairingRefusal::MediaClkWrapAmbiguous`]) rather than reporting
//! a six-hour skew or quietly picking a wrap count. A receiver declines
//! clearly; it does not guess.

use std::fmt;

use lunalux_sdp::model::{MediaClkKind, MediaType, StreamDescription, TsRefClk};
use lunalux_timebase::MediaTime;
use st2110_core::VIDEO_RTP_CLOCK_HZ;

use crate::audio_frame::AudioFrame;
use crate::frame::VideoFrame;
use crate::rtcp::{ns_from_ntp, SenderReport};

/// The default tolerance a consumer is asked to judge skew against: ±1 ms,
/// the M5-01 brief's acceptance figure.
///
/// Far tighter than perceptibility — lip-sync research puts that in the
/// tens of milliseconds — because this is an engine measurement, not a
/// viewing one. A millisecond is one audio packet, so a skew inside it is
/// a skew smaller than the smallest thing either essence can be moved by.
pub const DEFAULT_TOLERANCE_NS: i64 = 1_000_000;

/// How far two essences may disagree before the `mediaclk` fallback stops
/// believing itself: one second.
///
/// Chosen to be enormous compared with any real skew (which is milliseconds
/// at worst) and tiny compared with the smallest RTP wrap ambiguity (hours
/// — see the module docs), so the test separates the two cases with no
/// judgement call in the middle.
pub const MAX_PLAUSIBLE_MEDIACLK_SKEW_NS: i64 = 1_000_000_000;

/// Which of a sender's two essences an observation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Essence {
    Video,
    Audio,
}

impl fmt::Display for Essence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Essence::Video => "video",
            Essence::Audio => "audio",
        })
    }
}

/// How the two RTP timelines were put on one axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingBasis {
    /// Both essences' Sender Reports have been read. The real answer.
    SenderReports,
    /// No Sender Reports, but both essences declare `a=mediaclk:direct=`
    /// against the same reference clock. See the module docs for the limit
    /// this carries.
    MediaClk,
}

impl fmt::Display for PairingBasis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PairingBasis::SenderReports => "RTCP sender reports",
            PairingBasis::MediaClk => "shared mediaclk",
        })
    }
}

/// Why there is no skew figure — always a specific reason, never a silent
/// absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingRefusal {
    /// One or both essences have delivered nothing yet.
    AwaitingMedia { video: bool, audio: bool },
    /// Media from both, but no basis: no Sender Report has arrived for one
    /// or both essences, and the description offers no shared `mediaclk`.
    AwaitingSenderReports { video: bool, audio: bool },
    /// Both essences declare `mediaclk:direct=`, but against reference
    /// clocks that are not the same one — so the two RTP timelines are not
    /// functions of a single clock and nothing may be concluded from them.
    MediaClkReferenceClocksDiffer,
    /// The `mediaclk` fallback produced a skew too large to be a skew: the
    /// 32-bit RTP wrap it cannot resolve. See the module docs.
    MediaClkWrapAmbiguous { raw_skew_ns: i64 },
}

impl fmt::Display for PairingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PairingRefusal::AwaitingMedia { video, audio } => {
                write!(f, "waiting for {} to deliver", missing(*video, *audio))
            }
            PairingRefusal::AwaitingSenderReports { video, audio } => {
                write!(
                    f,
                    "waiting for a sender report from {}",
                    missing(*video, *audio)
                )
            }
            PairingRefusal::MediaClkReferenceClocksDiffer => {
                f.write_str("the two essences declare different reference clocks")
            }
            PairingRefusal::MediaClkWrapAmbiguous { raw_skew_ns } => write!(
                f,
                "mediaclk alignment is {} s apart — an unresolved RTP wrap, not a skew",
                raw_skew_ns / 1_000_000_000
            ),
        }
    }
}

fn missing(video_missing: bool, audio_missing: bool) -> &'static str {
    match (video_missing, audio_missing) {
        (true, true) => "both essences",
        (true, false) => "the video essence",
        (false, true) => "the audio essence",
        (false, false) => "nothing",
    }
}

/// What [`AvSync`] needs to know about the pair of essences it is watching.
///
/// Everything here comes out of the description, not out of the packets:
/// the clock rates the two RTP timelines run at, and whether the sender's
/// own SDP offers a fallback if its RTCP never arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvSyncConfig {
    /// The video essence's RTP clock, always 90 kHz for ST 2110-20.
    pub video_clock_rate: u32,
    /// The audio essence's RTP clock, which for 2110-30 is its sample rate.
    pub audio_clock_rate: u32,
    /// `a=mediaclk:direct=<offset>` for each essence, when both declare it
    /// against the same reference clock. `None` disables the fallback.
    pub mediaclk: Option<MediaClkPair>,
    /// How much skew the two descriptions say the sender's own
    /// packetization contributes: the audio essence's packet time, less
    /// the video essence's `TROFF`. See the module docs — this is the
    /// provable floor, not a fudge factor, and it is what
    /// [`AvSyncSnapshot::within_tolerance`] measures departure from.
    ///
    /// Zero when nothing is known about either, which is the right answer
    /// for a consumer constructing this by hand: judge against zero unless
    /// a description says otherwise.
    pub expected_skew_ns: i64,
    /// How far from [`expected_skew_ns`](Self::expected_skew_ns) a
    /// measurement may sit before a consumer should call it out.
    pub tolerance_ns: i64,
}

/// The two `a=mediaclk:direct=` offsets, once both have been found and the
/// reference clocks they are relative to have been checked to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaClkPair {
    pub video_offset: u32,
    pub audio_offset: u32,
}

impl AvSyncConfig {
    /// Read the pair out of one description carrying both essences — the
    /// ordinary case from M5 on, and the one our own sender produces.
    ///
    /// `None` when the description does not carry both an `m=video` and an
    /// `m=audio` section: there is no pair to sync.
    pub fn from_stream_description(sdp: &StreamDescription) -> Option<Self> {
        let video = sdp
            .media
            .iter()
            .find(|m| m.media_type == MediaType::Video)?;
        let audio = sdp
            .media
            .iter()
            .find(|m| m.media_type == MediaType::Audio)?;

        let audio_clock_rate = audio
            .audio_format
            .as_ref()
            .map(|f| f.sample_rate)
            .unwrap_or(48_000);

        // The fallback is only offered when *both* essences declare
        // `direct=` and both name the same reference clock. Anything less
        // and the two RTP timelines are not provably functions of one
        // clock, which is the entire premise.
        let mediaclk = match (mediaclk_offset(video), mediaclk_offset(audio)) {
            (Some(video_offset), Some(audio_offset))
                if same_reference_clock(&video.ts_refclk, &audio.ts_refclk) =>
            {
                Some(MediaClkPair {
                    video_offset,
                    audio_offset,
                })
            }
            _ => None,
        };

        Some(Self {
            video_clock_rate: VIDEO_RTP_CLOCK_HZ,
            audio_clock_rate,
            mediaclk,
            expected_skew_ns: declared_ptime_ns(audio) - declared_troff_ns(video),
            tolerance_ns: DEFAULT_TOLERANCE_NS,
        })
    }

    /// Judge skew against a different tolerance than [`DEFAULT_TOLERANCE_NS`].
    pub fn with_tolerance_ns(mut self, tolerance_ns: i64) -> Self {
        self.tolerance_ns = tolerance_ns.abs();
        self
    }

    /// Judge the measurement against zero rather than against what the
    /// description says the sender's packetization contributes.
    ///
    /// For a consumer that wants the raw number to be the one under
    /// judgement — a conformance check on the sender, rather than a
    /// question about whether the stream can be presented in sync.
    pub fn without_declared_offset(mut self) -> Self {
        self.expected_skew_ns = 0;
        self
    }

    /// Whether the two essences declared `mediaclk` against reference
    /// clocks that do not match — the one refusal that is a property of the
    /// description rather than of what has arrived.
    fn reference_clocks_differ(sdp: &StreamDescription) -> bool {
        let (Some(video), Some(audio)) = (
            sdp.media.iter().find(|m| m.media_type == MediaType::Video),
            sdp.media.iter().find(|m| m.media_type == MediaType::Audio),
        ) else {
            return false;
        };
        mediaclk_offset(video).is_some()
            && mediaclk_offset(audio).is_some()
            && !same_reference_clock(&video.ts_refclk, &audio.ts_refclk)
    }
}

/// One audio packet's duration, from `a=ptime`.
///
/// Absent means 1 ms — the same default `AudioReceiverConfig` applies, and
/// for the same reason: a description that omits `ptime` has said "the
/// usual one", and ST 2110-30 builds its conformance levels around it.
fn declared_ptime_ns(audio: &lunalux_sdp::model::MediaDescription) -> i64 {
    match audio.audio_format.as_ref().and_then(|f| f.ptime_ms) {
        Some(ms) if ms.is_finite() && ms > 0.0 => (ms * 1e6).round() as i64,
        _ => st2110_core::audio::DEFAULT_PTIME_NS as i64,
    }
}

/// `TROFF`, in nanoseconds: how long after a frame's own instant the
/// sender says that frame's first packet leaves (ST 2110-21). Declared in
/// units of the 90 kHz media clock. Absent means the sender said nothing,
/// which this reads as zero rather than as a guess at its TP class.
fn declared_troff_ns(video: &lunalux_sdp::model::MediaDescription) -> i64 {
    let ticks = video
        .video_format
        .as_ref()
        .and_then(|f| f.troff)
        .unwrap_or(0);
    (i64::from(ticks) * 1_000_000_000) / i64::from(VIDEO_RTP_CLOCK_HZ)
}

fn mediaclk_offset(media: &lunalux_sdp::model::MediaDescription) -> Option<u32> {
    match media.mediaclk.as_ref()?.kind {
        MediaClkKind::Direct { offset } => Some(offset),
        MediaClkKind::Other(_) => None,
    }
}

/// Whether two essences name the same reference clock.
///
/// An empty list on both sides counts as the same clock: a description that
/// declares no `ts-refclk` at all for either essence is one sender's two
/// flows, and RFC 7273 does not require the attribute. What is refused is a
/// *disagreement* — one essence locked to PTP and the other to a local MAC
/// are two clocks, and `direct=` offsets against them are not comparable.
fn same_reference_clock(video: &[TsRefClk], audio: &[TsRefClk]) -> bool {
    if video.is_empty() || audio.is_empty() {
        return video.is_empty() && audio.is_empty();
    }
    video
        .iter()
        .any(|v| audio.iter().any(|a| a.source == v.source))
}

/// One essence's most recent (RTP timestamp, arrival) pair, and the most
/// recent Sender Report describing its timeline.
#[derive(Debug, Clone, Copy)]
struct EssenceState {
    rtp_time: Option<u32>,
    arrival: MediaTime,
    report: Option<SenderReport>,
    reports: u64,
    observations: u64,
}

impl Default for EssenceState {
    fn default() -> Self {
        Self {
            rtp_time: None,
            arrival: MediaTime(0),
            report: None,
            reports: 0,
            observations: 0,
        }
    }
}

impl EssenceState {
    /// The sender-side instant of the media last seen, in nanoseconds on
    /// whatever epoch `basis` implies, or `None` if this essence has not
    /// delivered anything yet.
    ///
    /// The RTP difference is taken as a *wrapping signed* one, which is
    /// what makes a 32-bit timestamp usable at all: it is correct for any
    /// gap under half a wrap — 6.6 h of video, 12.4 h of audio — between
    /// the report and the packet, and a Sender Report arrives every second.
    fn sender_instant_ns(&self, rate: u32, mediaclk_offset: Option<u32>) -> Option<i128> {
        let rtp_time = self.rtp_time?;
        let rate = rate.max(1) as i128;
        match (&self.report, mediaclk_offset) {
            (Some(report), _) => {
                let ticks = rtp_time.wrapping_sub(report.rtp_time) as i32 as i128;
                Some(ns_from_ntp(report.ntp_time) as i128 + ticks * 1_000_000_000 / rate)
            }
            (None, Some(offset)) => {
                let ticks = rtp_time.wrapping_sub(offset) as i128;
                Some(ticks * 1_000_000_000 / rate)
            }
            (None, None) => None,
        }
    }
}

/// The measured A/V skew between one sender's two essences.
///
/// Owned by whoever consumes both essences — `probe live`, the viewer, a
/// test — and fed the frames it already has. Deliberately not a session and
/// not shared: it holds no locks, spawns nothing, and does integer
/// arithmetic on two numbers each frame, so a consumer can call it on the
/// thread it already has.
#[derive(Debug, Clone)]
pub struct AvSync {
    config: AvSyncConfig,
    video: EssenceState,
    audio: EssenceState,
    skew_ns: Option<i64>,
    samples: u64,
    sum_ns: i128,
    min_ns: i64,
    max_ns: i64,
    refusal: PairingRefusal,
    basis: Option<PairingBasis>,
}

impl AvSync {
    /// Watch a pair of essences described by `config`.
    pub fn new(config: AvSyncConfig) -> Self {
        Self {
            config,
            video: EssenceState::default(),
            audio: EssenceState::default(),
            skew_ns: None,
            samples: 0,
            sum_ns: 0,
            min_ns: i64::MAX,
            max_ns: i64::MIN,
            refusal: PairingRefusal::AwaitingMedia {
                video: true,
                audio: true,
            },
            basis: None,
        }
    }

    /// Watch the pair of essences one description carries, or `None` if it
    /// carries only one.
    ///
    /// The reference-clock disagreement is latched here rather than
    /// discovered later, because it is a fact about the file: a consumer
    /// asking why there is no skew figure gets the real reason from the
    /// first snapshot, before any media has arrived.
    pub fn from_stream_description(sdp: &StreamDescription) -> Option<Self> {
        let config = AvSyncConfig::from_stream_description(sdp)?;
        let mut sync = Self::new(config);
        if AvSyncConfig::reference_clocks_differ(sdp) {
            sync.refusal = PairingRefusal::MediaClkReferenceClocksDiffer;
        }
        Some(sync)
    }

    /// What this is measuring against.
    pub fn config(&self) -> &AvSyncConfig {
        &self.config
    }

    /// Note a delivered video frame. Cheap enough for every frame.
    pub fn note_video(&mut self, frame: &VideoFrame) {
        self.note(Essence::Video, frame.rtp_time, frame.arrival);
    }

    /// Note a delivered audio packet. Cheap enough for every packet, which
    /// at 1 ms ptime means a thousand a second.
    pub fn note_audio(&mut self, frame: &AudioFrame) {
        self.note(Essence::Audio, frame.rtp_time, frame.arrival);
    }

    /// Note one essence's media directly, for a consumer that has the two
    /// numbers without holding the frame.
    pub fn note(&mut self, essence: Essence, rtp_time: u32, arrival: MediaTime) {
        let state = match essence {
            Essence::Video => &mut self.video,
            Essence::Audio => &mut self.audio,
        };
        state.rtp_time = Some(rtp_time);
        state.arrival = arrival;
        state.observations += 1;
        self.recompute();
    }

    /// Note a Sender Report that arrived for one of the essences.
    ///
    /// The report is *replaced*, not accumulated: RFC 3550's sender info is
    /// a statement about the instant it was made, and the newest one is the
    /// one whose clock reading is closest to the media being compared. The
    /// count of how many have arrived is kept, because "we have read three
    /// reports" and "we have read one, thirty seconds ago" are different
    /// levels of confidence in the same number.
    pub fn note_report(&mut self, essence: Essence, report: SenderReport) {
        let state = match essence {
            Essence::Video => &mut self.video,
            Essence::Audio => &mut self.audio,
        };
        state.report = Some(report);
        state.reports += 1;
        self.recompute();
    }

    /// Forget the measured extremes and the running mean, keeping the
    /// timeline state.
    ///
    /// For a consumer that wants a reading of *now* rather than of the
    /// whole run — a viewer whose overlay was just reset, a test moving on
    /// to a second phase. The lifetime extremes are otherwise never
    /// discarded, so a single outlier stays visible.
    pub fn reset_statistics(&mut self) {
        self.samples = 0;
        self.sum_ns = 0;
        self.min_ns = i64::MAX;
        self.max_ns = i64::MIN;
    }

    /// The measurement as of now.
    pub fn snapshot(&self) -> AvSyncSnapshot {
        AvSyncSnapshot {
            basis: self.basis,
            refusal: if self.basis.is_some() {
                None
            } else {
                Some(self.refusal)
            },
            skew_ns: self.skew_ns,
            samples: self.samples,
            mean_ns: if self.samples == 0 {
                None
            } else {
                Some((self.sum_ns / self.samples as i128) as i64)
            },
            min_ns: (self.samples > 0).then_some(self.min_ns),
            max_ns: (self.samples > 0).then_some(self.max_ns),
            expected_ns: self.config.expected_skew_ns,
            tolerance_ns: self.config.tolerance_ns,
            video_reports: self.video.reports,
            audio_reports: self.audio.reports,
            video_observations: self.video.observations,
            audio_observations: self.audio.observations,
        }
    }

    /// Recompute the skew from whatever is known. Runs on every
    /// observation, so it is integer arithmetic and nothing else.
    fn recompute(&mut self) {
        if self.video.rtp_time.is_none() || self.audio.rtp_time.is_none() {
            self.basis = None;
            self.refusal = PairingRefusal::AwaitingMedia {
                video: self.video.rtp_time.is_none(),
                audio: self.audio.rtp_time.is_none(),
            };
            return;
        }

        // Sender Reports first, and *both* essences must have one: mixing a
        // report-derived instant with a mediaclk-derived one would compare
        // two different epochs and call the difference a skew.
        let both_reported = self.video.report.is_some() && self.audio.report.is_some();
        let (basis, video_offset, audio_offset) = if both_reported {
            (PairingBasis::SenderReports, None, None)
        } else if let Some(pair) = self.config.mediaclk {
            (
                PairingBasis::MediaClk,
                Some(pair.video_offset),
                Some(pair.audio_offset),
            )
        } else {
            self.basis = None;
            if !matches!(self.refusal, PairingRefusal::MediaClkReferenceClocksDiffer) {
                self.refusal = PairingRefusal::AwaitingSenderReports {
                    video: self.video.report.is_none(),
                    audio: self.audio.report.is_none(),
                };
            }
            return;
        };

        // A basis chosen above is a basis both essences can use, so these
        // cannot be `None` — but say so with a `let else` rather than an
        // `expect`, because a library crate does not panic to make a point.
        let (Some(video_instant), Some(audio_instant)) = (
            self.video
                .sender_instant_ns(self.config.video_clock_rate, video_offset),
            self.audio
                .sender_instant_ns(self.config.audio_clock_rate, audio_offset),
        ) else {
            self.basis = None;
            return;
        };

        let video_delay = self.video.arrival.0 as i128 - video_instant;
        let audio_delay = self.audio.arrival.0 as i128 - audio_instant;
        let skew = (audio_delay - video_delay).clamp(i64::MIN as i128, i64::MAX as i128) as i64;

        if basis == PairingBasis::MediaClk && skew.abs() > MAX_PLAUSIBLE_MEDIACLK_SKEW_NS {
            self.basis = None;
            self.refusal = PairingRefusal::MediaClkWrapAmbiguous { raw_skew_ns: skew };
            return;
        }

        self.basis = Some(basis);
        self.skew_ns = Some(skew);
        self.samples += 1;
        self.sum_ns += skew as i128;
        self.min_ns = self.min_ns.min(skew);
        self.max_ns = self.max_ns.max(skew);
    }
}

/// A read of [`AvSync`] at one moment.
///
/// Field names are API, under the same rule as `SessionStatsSnapshot`'s:
/// renaming one is a breaking change that updates Probe's schema in the
/// same commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvSyncSnapshot {
    /// How the two timelines were put on one axis, or `None` if they have
    /// not been.
    pub basis: Option<PairingBasis>,
    /// Why not, when they have not been. Always `Some` when `basis` is
    /// `None`, and never both.
    pub refusal: Option<PairingRefusal>,
    /// The most recent skew, in nanoseconds: positive means audio is late
    /// relative to video. `None` until there is a basis.
    pub skew_ns: Option<i64>,
    /// Skew measurements taken since the last [`AvSync::reset_statistics`].
    pub samples: u64,
    /// Mean skew over those samples — the figure to display, because a
    /// single reading carries one packet's arrival jitter.
    pub mean_ns: Option<i64>,
    /// Smallest and largest skew seen over those samples. Kept because a
    /// wallclock step between the two essences' Sender Reports shows up
    /// here as an outlier rather than as a silent bias in the mean (ADR
    /// 0014's accepted exposure).
    pub min_ns: Option<i64>,
    pub max_ns: Option<i64>,
    /// How much of the measurement the description already accounts for:
    /// the audio essence's declared packet time, less the video essence's
    /// declared `TROFF`. See the module docs for why this is not zero for
    /// a conformant sender.
    pub expected_ns: i64,
    /// How far from [`expected_ns`](Self::expected_ns) a measurement may
    /// sit before a consumer should call it out.
    pub tolerance_ns: i64,
    /// Sender Reports read for each essence.
    pub video_reports: u64,
    pub audio_reports: u64,
    /// Frames and packets noted for each essence.
    pub video_observations: u64,
    pub audio_observations: u64,
}

impl AvSyncSnapshot {
    /// How far the mean sits from what the description accounts for — the
    /// part of the skew the sender has *not* declared, and the only part a
    /// receiver could be surprised by.
    pub fn departure_ns(&self) -> Option<i64> {
        Some(self.mean_ns? - self.expected_ns)
    }

    /// Whether the measurement is inside the tolerance, judged against
    /// [`expected_ns`](Self::expected_ns) rather than against zero — see
    /// the module docs.
    ///
    /// `None` while there is no measurement: never `Some(true)`, because
    /// "we have not looked" and "we looked and it is fine" must not read
    /// the same.
    pub fn within_tolerance(&self) -> Option<bool> {
        Some(self.departure_ns()?.abs() <= self.tolerance_ns)
    }

    /// The skew in milliseconds, for display.
    pub fn skew_ms(&self) -> Option<f64> {
        self.skew_ns.map(|ns| ns as f64 / 1e6)
    }

    /// The mean skew in milliseconds, for display.
    pub fn mean_ms(&self) -> Option<f64> {
        self.mean_ns.map(|ns| ns as f64 / 1e6)
    }

    /// One line for an overlay or a log: the measurement, or the reason
    /// there is not one.
    pub fn summary(&self) -> String {
        match (self.mean_ns, self.basis) {
            (Some(mean), Some(basis)) => {
                let verdict = if self.within_tolerance() == Some(true) {
                    "in"
                } else {
                    "OUT OF"
                };
                // The declared part is named only when there is one, so a
                // stream that declares nothing gets the short sentence.
                let declared = if self.expected_ns == 0 {
                    String::new()
                } else {
                    format!(
                        ", {:+.3} ms of it declared packetization",
                        self.expected_ns as f64 / 1e6
                    )
                };
                format!(
                    "A/V skew {:+.3} ms ({} tolerance ±{:.1} ms{declared}, {} samples, \
                     via {basis})",
                    mean as f64 / 1e6,
                    verdict,
                    self.tolerance_ns as f64 / 1e6,
                    self.samples,
                )
            }
            _ => match self.refusal {
                Some(reason) => format!("A/V skew unavailable: {reason}"),
                None => "A/V skew unavailable".to_string(),
            },
        }
    }
}

impl fmt::Display for AvSyncSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtcp::{ntp_from_media_time, ntp_from_unix_ns};

    /// A synthetic sender, so a test can state the skew it is asking the
    /// code to find rather than infer it.
    ///
    /// Everything is expressed against three arbitrary constants — the
    /// sender's clock epoch, the receiver's clock epoch, and each essence's
    /// transit time — precisely because the measurement is supposed to be
    /// independent of the first two. Tests vary them wildly on purpose.
    #[derive(Default)]
    struct Bench {
        /// Where the sender's reported clock reads zero, in its own units.
        sender_epoch_ns: i64,
        /// Where the receiver's timebase reads zero.
        receiver_epoch_ns: i64,
        video_transit_ns: i64,
        audio_transit_ns: i64,
        video_rtp_offset: u32,
        audio_rtp_offset: u32,
        /// When `true` the Sender Reports carry an NTP-epoch wallclock
        /// (ADR 0014); when `false`, a free-running reference clock.
        wallclock: bool,
    }

    impl Bench {
        fn video_rtp(&self, media_ns: i64) -> u32 {
            self.video_rtp_offset
                .wrapping_add((media_ns as i128 * 90_000 / 1_000_000_000) as u32)
        }

        fn audio_rtp(&self, media_ns: i64) -> u32 {
            self.audio_rtp_offset
                .wrapping_add((media_ns as i128 * 48_000 / 1_000_000_000) as u32)
        }

        fn ntp(&self, media_ns: i64) -> u64 {
            let on_sender_clock = self.sender_epoch_ns + media_ns;
            if self.wallclock {
                ntp_from_unix_ns(on_sender_clock as u64)
            } else {
                ntp_from_media_time(MediaTime(on_sender_clock))
            }
        }

        fn video_report(&self, media_ns: i64) -> SenderReport {
            SenderReport {
                ssrc: 1,
                ntp_time: self.ntp(media_ns),
                rtp_time: self.video_rtp(media_ns),
                packet_count: 1,
                octet_count: 1,
            }
        }

        fn audio_report(&self, media_ns: i64) -> SenderReport {
            SenderReport {
                ssrc: 2,
                ntp_time: self.ntp(media_ns),
                rtp_time: self.audio_rtp(media_ns),
                packet_count: 1,
                octet_count: 1,
            }
        }

        /// Feed one video frame and one audio packet, both of the media
        /// instant `media_ns`, each arriving after its own transit time.
        fn observe(&self, sync: &mut AvSync, media_ns: i64) {
            sync.note(
                Essence::Video,
                self.video_rtp(media_ns),
                MediaTime(self.receiver_epoch_ns + media_ns + self.video_transit_ns),
            );
            sync.note(
                Essence::Audio,
                self.audio_rtp(media_ns),
                MediaTime(self.receiver_epoch_ns + media_ns + self.audio_transit_ns),
            );
        }
    }

    /// A pair with nothing declared about packetization, so these tests
    /// judge the raw measurement against zero and the arithmetic is the
    /// only thing under test.
    fn config() -> AvSyncConfig {
        AvSyncConfig {
            video_clock_rate: 90_000,
            audio_clock_rate: 48_000,
            mediaclk: None,
            expected_skew_ns: 0,
            tolerance_ns: DEFAULT_TOLERANCE_NS,
        }
    }

    /// Nanosecond-exact is not the claim: an RTP timestamp quantises the
    /// video timeline to 11.1 µs and the audio timeline to 20.8 µs, and the
    /// NTP field to a fraction of a nanosecond. A skew figure is good to
    /// about a tick, and these assertions say so rather than pretending.
    const TICK_SLOP_NS: i64 = 25_000;

    fn assert_near(got: Option<i64>, want: i64, what: &str) {
        let got = got.unwrap_or_else(|| panic!("{what}: no measurement"));
        assert!(
            (got - want).abs() <= TICK_SLOP_NS,
            "{what}: {got} ns, expected about {want} ns"
        );
    }

    /// Two essences that arrive with the same delay are in sync, and the
    /// measurement says zero rather than something small.
    #[test]
    fn essences_that_arrive_together_measure_no_skew() {
        let bench = Bench {
            video_transit_ns: 300_000,
            audio_transit_ns: 300_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        for ms in 0..50 {
            bench.observe(&mut sync, ms * 1_000_000);
        }
        let s = sync.snapshot();
        assert_eq!(s.basis, Some(PairingBasis::SenderReports));
        assert_near(s.mean_ns, 0, "mean");
        assert_eq!(s.within_tolerance(), Some(true));
        // 50 observations, two notes each, less the very first video note
        // — which had no audio to be paired with yet. A measurement needs
        // both essences, and the code does not manufacture one.
        assert_eq!(s.samples, 99);
    }

    /// Audio that takes 5 ms longer to arrive than video, for the same
    /// media instant, is 5 ms of skew — positive, meaning late.
    #[test]
    fn audio_arriving_late_is_positive_skew() {
        let bench = Bench {
            video_transit_ns: 200_000,
            audio_transit_ns: 5_200_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        bench.observe(&mut sync, 1_000_000_000);

        let s = sync.snapshot();
        assert_near(s.skew_ns, 5_000_000, "skew");
        assert_eq!(s.within_tolerance(), Some(false), "5 ms is outside ±1 ms");
        assert!(s.summary().contains("OUT OF"), "{}", s.summary());
    }

    /// ...and video arriving late is negative, with the same magnitude.
    #[test]
    fn video_arriving_late_is_negative_skew() {
        let bench = Bench {
            video_transit_ns: 5_200_000,
            audio_transit_ns: 200_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        bench.observe(&mut sync, 1_000_000_000);
        assert_near(sync.snapshot().skew_ns, -5_000_000, "skew");
    }

    /// **The property the whole design rests on.** Neither clock's epoch
    /// may appear in the answer: the sender's reported clock is 54 years
    /// from the receiver's, the receiver's timebase started at an arbitrary
    /// point, and the two RTP timelines start at unrelated offsets. The
    /// skew is the same 2 ms regardless.
    #[test]
    fn neither_epoch_survives_the_subtraction() {
        let skews: Vec<i64> = [
            Bench {
                video_transit_ns: 100_000,
                audio_transit_ns: 2_100_000,
                ..Bench::default()
            },
            Bench {
                sender_epoch_ns: 1_710_861_580_000_000_000,
                receiver_epoch_ns: 88_000_000_000,
                video_transit_ns: 100_000,
                audio_transit_ns: 2_100_000,
                video_rtp_offset: 0xFFFF_0000,
                audio_rtp_offset: 0x1234_5678,
                wallclock: true,
            },
            Bench {
                sender_epoch_ns: 7_777_777_777,
                receiver_epoch_ns: -4_000_000_000,
                video_transit_ns: 100_000,
                audio_transit_ns: 2_100_000,
                video_rtp_offset: 3,
                audio_rtp_offset: 0xDEAD_BEEF,
                wallclock: false,
            },
        ]
        .iter()
        .map(|bench| {
            let mut sync = AvSync::new(config());
            sync.note_report(Essence::Video, bench.video_report(500_000_000));
            sync.note_report(Essence::Audio, bench.audio_report(500_000_000));
            bench.observe(&mut sync, 1_500_000_000);
            sync.snapshot().skew_ns.expect("a measurement")
        })
        .collect();

        for skew in &skews {
            assert!(
                (skew - 2_000_000).abs() <= TICK_SLOP_NS,
                "expected ~2 ms, got {skew} ns in {skews:?}"
            );
        }
    }

    /// An RTP timestamp is 32 bits and a long run walks over the end of
    /// them. A report taken before the wrap must still describe media
    /// arriving after it.
    #[test]
    fn the_rtp_wrap_does_not_move_the_answer() {
        // Both essences a few hundred ms short of wrapping.
        let bench = Bench {
            video_rtp_offset: u32::MAX - 45_000, // half a second at 90 kHz
            audio_rtp_offset: u32::MAX - 24_000, // half a second at 48 kHz
            video_transit_ns: 150_000,
            audio_transit_ns: 1_150_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));

        // Straddle the wrap: before it, on it, and well past it.
        for media_ns in [100_000_000i64, 500_000_000, 900_000_000, 2_000_000_000] {
            bench.observe(&mut sync, media_ns);
            assert_near(
                sync.snapshot().skew_ns,
                1_000_000,
                &format!("at {media_ns} ns"),
            );
        }
        assert!(
            bench.video_rtp(2_000_000_000) < bench.video_rtp(100_000_000),
            "the test did not actually cross the wrap"
        );
    }

    /// With no Sender Reports at all, two essences declaring `direct=`
    /// against one reference clock are still pairable — and must give the
    /// same answer the reports would have.
    #[test]
    fn the_mediaclk_fallback_agrees_with_the_sender_reports() {
        let bench = Bench {
            video_rtp_offset: 700,
            audio_rtp_offset: 900,
            video_transit_ns: 250_000,
            audio_transit_ns: 3_250_000,
            ..Bench::default()
        };
        let mut with_reports = AvSync::new(config());
        with_reports.note_report(Essence::Video, bench.video_report(0));
        with_reports.note_report(Essence::Audio, bench.audio_report(0));

        let mut with_mediaclk = AvSync::new(AvSyncConfig {
            mediaclk: Some(MediaClkPair {
                video_offset: 700,
                audio_offset: 900,
            }),
            ..config()
        });

        bench.observe(&mut with_reports, 4_000_000_000);
        bench.observe(&mut with_mediaclk, 4_000_000_000);

        assert_eq!(
            with_reports.snapshot().basis,
            Some(PairingBasis::SenderReports)
        );
        assert_eq!(with_mediaclk.snapshot().basis, Some(PairingBasis::MediaClk));
        assert_near(with_reports.snapshot().skew_ns, 3_000_000, "reports");
        assert_near(with_mediaclk.snapshot().skew_ns, 3_000_000, "mediaclk");
    }

    /// A Sender Report for one essence and none for the other is not half
    /// an answer: mixing a report-derived instant with a mediaclk-derived
    /// one compares two epochs and calls the difference a skew.
    #[test]
    fn one_sender_report_is_not_a_basis() {
        let bench = Bench::default();
        let mut sync = AvSync::new(AvSyncConfig {
            mediaclk: Some(MediaClkPair {
                video_offset: 0,
                audio_offset: 0,
            }),
            ..config()
        });
        bench.observe(&mut sync, 1_000_000);
        assert_eq!(sync.snapshot().basis, Some(PairingBasis::MediaClk));

        // One report arrives. The basis must stay `MediaClk` — not become
        // a half-and-half comparison.
        sync.note_report(Essence::Video, bench.video_report(1_000_000));
        bench.observe(&mut sync, 2_000_000);
        assert_eq!(sync.snapshot().basis, Some(PairingBasis::MediaClk));
        assert_near(sync.snapshot().skew_ns, 0, "still consistent");

        // And with no fallback, one report is no basis at all.
        let mut strict = AvSync::new(config());
        bench.observe(&mut strict, 1_000_000);
        strict.note_report(Essence::Video, bench.video_report(1_000_000));
        let s = strict.snapshot();
        assert_eq!(s.basis, None);
        assert_eq!(
            s.refusal,
            Some(PairingRefusal::AwaitingSenderReports {
                video: false,
                audio: true
            })
        );
    }

    /// The `mediaclk` fallback's stated limit: a wrap it cannot resolve
    /// must be refused, not reported as a six-hour skew.
    #[test]
    fn an_unresolvable_mediaclk_wrap_is_refused_not_reported() {
        let mut sync = AvSync::new(AvSyncConfig {
            mediaclk: Some(MediaClkPair {
                video_offset: 0,
                audio_offset: 0,
            }),
            ..config()
        });
        // A sender an hour into its run, both timelines still inside 32
        // bits: ordinary, and pairable.
        let hour_ns = 3_600_000_000_000i64;
        sync.note(Essence::Video, 3_600 * 90_000, MediaTime(hour_ns));
        sync.note(Essence::Audio, 3_600 * 48_000, MediaTime(hour_ns));
        assert_eq!(sync.snapshot().basis, Some(PairingBasis::MediaClk));
        assert_near(sync.snapshot().skew_ns, 0, "an hour in");

        // The same sender at 60 000 s (16 h 40 m). The video timeline has
        // wrapped — 90 kHz runs out of 32 bits after 13.25 h — and the
        // audio timeline has not. Nothing in the description distinguishes
        // that from a stream whose audio is thirteen hours late.
        let at_ns = 60_000_000_000_000i64;
        let video_ticks = (60_000u64 * 90_000) % (1u64 << 32);
        assert!(video_ticks < 60_000 * 90_000, "the video timeline wrapped");
        sync.note(Essence::Video, video_ticks as u32, MediaTime(at_ns));
        sync.note(Essence::Audio, 60_000 * 48_000, MediaTime(at_ns));
        let s = sync.snapshot();
        assert_eq!(s.basis, None);
        assert!(
            matches!(
                s.refusal,
                Some(PairingRefusal::MediaClkWrapAmbiguous { .. })
            ),
            "{:?}",
            s.refusal
        );
        assert!(
            s.summary().contains("unresolved RTP wrap"),
            "{}",
            s.summary()
        );
    }

    /// Before anything has arrived, and after only one essence has, the
    /// answer is a named reason rather than a zero.
    #[test]
    fn an_absent_measurement_always_says_why() {
        let mut sync = AvSync::new(config());
        let s = sync.snapshot();
        assert_eq!(s.skew_ns, None);
        assert_eq!(s.within_tolerance(), None, "not looked is not fine");
        assert_eq!(
            s.refusal,
            Some(PairingRefusal::AwaitingMedia {
                video: true,
                audio: true
            })
        );

        sync.note(Essence::Video, 0, MediaTime(0));
        assert_eq!(
            sync.snapshot().refusal,
            Some(PairingRefusal::AwaitingMedia {
                video: false,
                audio: true
            })
        );
        assert!(
            sync.snapshot().summary().contains("audio essence"),
            "{}",
            sync.snapshot().summary()
        );
    }

    /// Extremes are kept for the life of the measurement, because a
    /// wallclock step between the two essences' reports (ADR 0014's
    /// accepted exposure) is exactly the thing a mean would swallow.
    #[test]
    fn an_outlier_stays_visible_in_the_extremes() {
        let bench = Bench {
            video_transit_ns: 100_000,
            audio_transit_ns: 100_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        for ms in 0..200 {
            bench.observe(&mut sync, ms * 1_000_000);
        }
        // One report taken from a clock that had just stepped 10 ms.
        let stepped = SenderReport {
            ntp_time: ntp_from_media_time(MediaTime(210_000_000 + 10_000_000)),
            ..bench.audio_report(210_000_000)
        };
        sync.note_report(Essence::Audio, stepped);
        bench.observe(&mut sync, 210_000_000);

        let s = sync.snapshot();
        assert_near(s.min_ns, -10_000_000, "the step is in the minimum");
        assert!(
            s.mean_ns.unwrap().abs() < 200_000,
            "one outlier in 200 barely moves the mean: {:?}",
            s.mean_ns
        );

        sync.reset_statistics();
        assert_eq!(sync.snapshot().samples, 0);
        assert_eq!(sync.snapshot().min_ns, None);
    }

    /// Reading the pair out of a real description — the one our own sender
    /// generates, both essences, `mediaclk:direct=0` against one `localmac`.
    #[test]
    fn a_two_essence_description_configures_itself() {
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=fmtp:96 sampling=YCbCr-4:2:2; width=1920; height=1080; \
             exactframerate=60; depth=10; TCS=SDR; colorimetry=BT709; PM=2110GPM; \
             SSN=ST2110-20:2017; TP=2110TPW\r\n\
             a=ts-refclk:localmac=64-4B-F0-14-1F-50\r\na=mediaclk:direct=0\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
             a=ts-refclk:localmac=64-4B-F0-14-1F-50\r\na=mediaclk:direct=0\r\n",
        )
        .expect("parses");

        let sync = AvSync::from_stream_description(&sdp.description).expect("both essences");
        assert_eq!(sync.config().video_clock_rate, 90_000);
        assert_eq!(sync.config().audio_clock_rate, 48_000);
        assert_eq!(
            sync.config().mediaclk,
            Some(MediaClkPair {
                video_offset: 0,
                audio_offset: 0
            })
        );
        assert_eq!(sync.config().tolerance_ns, DEFAULT_TOLERANCE_NS);
        // `a=ptime:1` and no TROFF: the sender has declared one packet
        // time of audio lead-in and nothing on the video side.
        assert_eq!(sync.config().expected_skew_ns, 1_000_000);
    }

    /// The declared packetization is subtracted from the *verdict* and from
    /// nothing else: the measurement itself is always the raw number.
    #[test]
    fn the_declared_packetization_moves_the_verdict_not_the_measurement() {
        let bench = Bench {
            video_transit_ns: 100_000,
            audio_transit_ns: 1_100_000, // exactly one packet time behind
            ..Bench::default()
        };
        let declared = AvSyncConfig {
            expected_skew_ns: 1_000_000,
            ..config()
        };
        let mut sync = AvSync::new(declared);
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        bench.observe(&mut sync, 1_000_000_000);

        let s = sync.snapshot();
        assert_near(s.skew_ns, 1_000_000, "the raw measurement is unchanged");
        assert_near(s.departure_ns(), 0, "and nothing is left unexplained");
        assert_eq!(s.within_tolerance(), Some(true));
        assert!(
            s.summary().contains("declared packetization"),
            "{}",
            s.summary()
        );

        // The same stream buffering 3 ms more than it declared is skew, and
        // must read as skew.
        let worse = Bench {
            audio_transit_ns: 4_100_000,
            ..bench
        };
        let mut sync = AvSync::new(AvSyncConfig {
            expected_skew_ns: 1_000_000,
            ..config()
        });
        sync.note_report(Essence::Video, worse.video_report(0));
        sync.note_report(Essence::Audio, worse.audio_report(0));
        worse.observe(&mut sync, 1_000_000_000);
        let s = sync.snapshot();
        assert_near(s.skew_ns, 4_000_000, "raw");
        assert_near(s.departure_ns(), 3_000_000, "unexplained");
        assert_eq!(s.within_tolerance(), Some(false));
    }

    /// `TROFF` is the video essence's half of the same story: a sender that
    /// declares it is saying its video is late too, which cancels.
    #[test]
    fn a_declared_troff_offsets_the_audio_packetization() {
        // TROFF in 90 kHz ticks: 90 ticks is exactly 1 ms.
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=fmtp:96 sampling=YCbCr-4:2:2; width=1920; height=1080; \
             exactframerate=60; depth=10; colorimetry=BT709; TP=2110TPN; TROFF=90\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n",
        )
        .expect("parses");
        let config =
            AvSyncConfig::from_stream_description(&sdp.description).expect("both essences");
        assert_eq!(
            config.expected_skew_ns, 0,
            "1 ms of audio packetization against 1 ms of declared TROFF"
        );
        assert_eq!(
            config.without_declared_offset().expected_skew_ns,
            0,
            "and opting out of the accounting is still zero here"
        );
    }

    /// A longer packet time is a longer declared lead-in, taken from the
    /// description rather than assumed to be a millisecond.
    #[test]
    fn a_longer_ptime_declares_a_longer_lead_in() {
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:0.125\r\n",
        )
        .expect("parses");
        let config =
            AvSyncConfig::from_stream_description(&sdp.description).expect("both essences");
        assert_eq!(config.expected_skew_ns, 125_000, "125 µs, as declared");
    }

    /// A video-only description has no pair to sync, and says so by not
    /// existing rather than by measuring nothing.
    #[test]
    fn a_single_essence_description_has_no_pair() {
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n",
        )
        .expect("parses");
        assert!(AvSync::from_stream_description(&sdp.description).is_none());
    }

    /// Two essences locked to different clocks cannot be paired by their
    /// `direct=` offsets, and the refusal is available before any media
    /// arrives because it is a fact about the file.
    #[test]
    fn essences_on_different_reference_clocks_are_refused_up_front() {
        let sdp = lunalux_sdp::parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=ts-refclk:ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:0\r\n\
             a=mediaclk:direct=0\r\n\
             m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
             a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
             a=ts-refclk:localmac=64-4B-F0-14-1F-50\r\na=mediaclk:direct=0\r\n",
        )
        .expect("parses");

        let mut sync = AvSync::from_stream_description(&sdp.description).expect("both essences");
        assert_eq!(sync.config().mediaclk, None, "no shared clock, no fallback");
        assert_eq!(
            sync.snapshot().refusal,
            Some(PairingRefusal::MediaClkReferenceClocksDiffer)
        );

        // Media alone does not change that; Sender Reports do, because a
        // report states a clock reading rather than assuming one.
        sync.note(Essence::Video, 0, MediaTime(0));
        sync.note(Essence::Audio, 0, MediaTime(0));
        assert_eq!(sync.snapshot().basis, None);
        sync.note_report(
            Essence::Video,
            SenderReport {
                ssrc: 1,
                ntp_time: 0,
                rtp_time: 0,
                packet_count: 0,
                octet_count: 0,
            },
        );
        sync.note_report(
            Essence::Audio,
            SenderReport {
                ssrc: 2,
                ntp_time: 0,
                rtp_time: 0,
                packet_count: 0,
                octet_count: 0,
            },
        );
        sync.note(Essence::Audio, 48, MediaTime(1_000_000));
        assert_eq!(
            sync.snapshot().basis,
            Some(PairingBasis::SenderReports),
            "reports are evidence the description could not provide"
        );
    }

    /// The overlay line, which is what an operator actually reads.
    #[test]
    fn the_summary_says_the_number_the_verdict_and_the_basis() {
        let bench = Bench {
            video_transit_ns: 100_000,
            audio_transit_ns: 700_000,
            ..Bench::default()
        };
        let mut sync = AvSync::new(config());
        sync.note_report(Essence::Video, bench.video_report(0));
        sync.note_report(Essence::Audio, bench.audio_report(0));
        bench.observe(&mut sync, 1_000_000_000);

        let line = sync.snapshot().summary();
        assert!(line.starts_with("A/V skew +0.6"), "{line}");
        assert!(line.contains("in tolerance ±1.0 ms"), "{line}");
        assert!(line.contains("via RTCP sender reports"), "{line}");
    }
}
