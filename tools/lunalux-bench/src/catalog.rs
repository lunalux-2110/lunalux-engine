//! The tests this bench knows how to run, as data.
//!
//! A test is a question an operator wants answered, plus what the tool must
//! arrange before it can be answered honestly. Adding a test should be
//! adding an entry here, not writing a new program — which is the whole
//! reason the bench exists as a tool instead of another shell script.

use std::time::Duration;

/// What kind of run a test performs. The run engine matches on this; the
/// catalog stays a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Measure one channel for a while and report loss.
    FormatLoss,
    /// Turn every video output on and measure them all at once.
    MultiStream,
    /// A short run reported as arrival-to-delivery latency rather than loss.
    Latency,
    /// Prepare kernel-setting changes for the operator to apply, measuring
    /// between each. Never applies anything itself.
    SysctlSweep,
    /// Sends its own test pattern and receives it back on this machine —
    /// the R-18 test that needs no converter: the run engine starts
    /// `lunalux-pattern` itself instead of asking a device for a channel.
    Loopback,
}

/// A geometry a test insists on before it will measure.
#[derive(Debug, Clone, PartialEq)]
pub enum Requirement {
    /// Measure whatever the device is sending. Most tests: the question is
    /// "does *this* work", and the operator chose the format upstream.
    WhateverIsPresent,
    /// The test needs this exact geometry. The run tells the operator to
    /// set the generator to it and then polls the device's own stream
    /// description until it agrees — no test ever measures an unverified
    /// setup.
    Format {
        width: u32,
        height: u32,
        fps: f64,
        /// How to say it to a person: `720p60`.
        label: &'static str,
    },
}

impl Requirement {
    /// The formats the UI offers for a test that accepts any of them. These
    /// are the three research/04 predicted results for, so the bench can
    /// walk the prediction: below the ceiling, at it, and over it.
    pub const OFFERED: &'static [Requirement] = &[
        Requirement::Format {
            width: 1280,
            height: 720,
            fps: 60.0,
            label: "720p60",
        },
        Requirement::Format {
            width: 1920,
            height: 1080,
            fps: 30.0,
            label: "1080p30",
        },
        Requirement::Format {
            width: 1920,
            height: 1080,
            fps: 60.0,
            label: "1080p60",
        },
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Requirement::WhateverIsPresent => "whatever is playing",
            Requirement::Format { label, .. } => label,
        }
    }

    /// Looks a requirement up by the label the UI sent back.
    pub fn from_label(label: &str) -> Option<Requirement> {
        if label.is_empty() || label == "any" || label == "whatever is playing" {
            return Some(Requirement::WhateverIsPresent);
        }
        Requirement::OFFERED
            .iter()
            .find(|r| r.label() == label)
            .cloned()
    }
}

/// One kernel setting a sweep steps through.
#[derive(Debug, Clone, Copy)]
pub struct SweepStep {
    pub setting: &'static str,
    pub value: &'static str,
}

/// Whether a test opens a viewer window on this machine while it measures
/// (M4-04: "a picture convinces everyone else").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchPolicy {
    /// This test never opens a viewer.
    Never,
    /// This test always opens one for the run's duration — the visual
    /// check's whole point.
    Always,
    /// The operator may ask for one when starting the run — the soak's
    /// "optionally with the Watch window open".
    Optional,
}

impl WatchPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchPolicy::Never => "never",
            WatchPolicy::Always => "always",
            WatchPolicy::Optional => "optional",
        }
    }
}

/// A duration choice offered instead of a free-typed number of seconds —
/// the soak's "10 min / 1 hr / until stopped".
#[derive(Debug, Clone, Copy)]
pub struct DurationPreset {
    pub label: &'static str,
    pub seconds: u64,
}

/// A test in the catalog.
#[derive(Debug, Clone)]
pub struct TestDefinition {
    pub id: &'static str,
    /// What it is called on screen.
    pub name: &'static str,
    /// The question it answers, in the operator's words.
    pub question: &'static str,
    /// What the tool will do, so nothing that happens is a surprise.
    pub detail: &'static str,
    pub shape: Shape,
    pub requirement: Requirement,
    /// How long it measures for, by default.
    pub default_duration: Duration,
    /// The longest an override may ask for. 600 s for every test that
    /// characterises a failure the way the M2-08 acceptance run did; the
    /// soak's is a human-and-bench-manager activity with no agent ever in
    /// the loop while it runs, so it alone gets a much longer ceiling
    /// (M4-04 brief) — an operator can watch a picture for an hour at no
    /// cost to anyone; an agent waiting on one is the thing the 45 s rule
    /// exists to prevent, and this tool starting a run does not put an
    /// agent in that loop.
    pub max_duration: Duration,
    /// Can the operator choose which channel? (False for tests that use
    /// every channel.)
    pub picks_channel: bool,
    /// Can the operator ask for a specific format? (Guided steps.)
    pub picks_format: bool,
    /// Whether this test opens a viewer window while it measures.
    pub watch: WatchPolicy,
    /// The settings a sweep walks, empty for every other shape.
    pub sweep: &'static [SweepStep],
    /// Named duration choices offered instead of a free-typed number of
    /// seconds. Empty for every test except the soak.
    pub duration_presets: &'static [DurationPreset],
    /// Does this test need a video device at all? R-18: everything except
    /// the loopback check asks a device for a channel, so the list can say
    /// so up front rather than letting an unconfigured operator find out by
    /// pressing Run and watching it fail.
    pub requires_device: bool,
}

impl TestDefinition {
    /// How long a run of this test measures for, honouring an override.
    pub fn duration(&self, seconds: Option<u64>) -> Duration {
        match seconds {
            Some(secs) if secs > 0 => {
                Duration::from_secs(secs.clamp(1, self.max_duration.as_secs()))
            }
            _ => self.default_duration,
        }
    }
}

/// Everything this bench can run today.
pub fn catalog() -> &'static [TestDefinition] {
    &CATALOG
}

/// The longest an override may ask for on every test except the soak —
/// the M2-08 acceptance run's ceiling, unchanged by M4-04.
const STANDARD_MAX_DURATION: Duration = Duration::from_secs(600);

/// The table itself. A `static` rather than a value built on each call:
/// the run engine holds a `&'static TestDefinition` for the life of a run.
static CATALOG: [TestDefinition; 7] = [
    TestDefinition {
        id: "loopback",
        name: "Loopback check",
        question: "Can this machine send and receive its own video, with nothing else plugged in?",
        detail: "Generates a test pattern on this machine, sends it out over the network this \
                     machine is configured to use, opens a window showing it, and counts every \
                     packet for 45 seconds — the same measurement every other test makes, with \
                     no converter and no cables involved.",
        shape: Shape::Loopback,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(45),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: false,
        picks_format: false,
        watch: WatchPolicy::Always,
        sweep: &[],
        duration_presets: &[],
        requires_device: false,
    },
    TestDefinition {
        id: "format-loss",
        name: "Format loss check",
        question: "Does this video format arrive here without losing packets?",
        detail: "Turns the channel on if it is off, checks video is really arriving, then \
                     counts every packet for 45 seconds and says where any missing ones went.",
        shape: Shape::FormatLoss,
        requirement: Requirement::WhateverIsPresent,
        // 45 s characterises every failure this bench has ever had, and
        // a longer run costs the operator's time for nothing.
        default_duration: Duration::from_secs(45),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: true,
        picks_format: true,
        watch: WatchPolicy::Never,
        sweep: &[],
        duration_presets: &[],
        requires_device: true,
    },
    TestDefinition {
        id: "multi-stream",
        name: "Multi-stream check",
        question: "How many channels can this machine take in at once?",
        detail: "Turns on every video output the device has, joins them all at the same \
                     time, and reports each one separately as well as the total.",
        shape: Shape::MultiStream,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(45),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: false,
        picks_format: false,
        watch: WatchPolicy::Never,
        sweep: &[],
        duration_presets: &[],
        requires_device: true,
    },
    TestDefinition {
        id: "latency",
        name: "Latency snapshot",
        question: "How long does a frame take to get from the wire to the application?",
        detail: "A short run that reports how long frames took to arrive and be assembled \
                     — typical, worst, and the slow tail.",
        shape: Shape::Latency,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(15),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: true,
        picks_format: false,
        watch: WatchPolicy::Never,
        sweep: &[],
        duration_presets: &[],
        requires_device: true,
    },
    TestDefinition {
        id: "sysctl-sweep",
        name: "Kernel setting sweep",
        question: "Does changing a kernel network setting change how much video gets through?",
        detail: "Prepares the exact command to paste into a terminal for each setting, waits \
                     for you to apply it, measures, and finishes by giving you the command that \
                     puts everything back. This tool never changes a system setting itself.",
        shape: Shape::SysctlSweep,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(45),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: true,
        picks_format: false,
        watch: WatchPolicy::Never,
        // Round 1 in research/04: queue depth. Measured to have no
        // effect at 1080p60 (41.1 / 40.7 / 41.5 %), and kept here
        // because a sweep whose answer is known is how a new hypothesis
        // gets checked against a known-flat baseline.
        sweep: &[
            SweepStep {
                setting: "net.link.generic.system.rcvq_maxlen",
                value: "256",
            },
            SweepStep {
                setting: "net.link.generic.system.rcvq_maxlen",
                value: "1024",
            },
            SweepStep {
                setting: "net.link.generic.system.rcvq_maxlen",
                value: "4096",
            },
        ],
        duration_presets: &[],
        requires_device: true,
    },
    TestDefinition {
        id: "visual-check",
        name: "Visual check",
        question: "Does this look right while the numbers are being counted?",
        detail: "Opens a window on this machine showing the picture live, then runs the standard \
                     45-second loss measurement while you watch — closes the window when it is \
                     done and keeps what it looked like.",
        shape: Shape::FormatLoss,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(45),
        max_duration: STANDARD_MAX_DURATION,
        picks_channel: true,
        picks_format: false,
        watch: WatchPolicy::Always,
        sweep: &[],
        duration_presets: &[],
        requires_device: true,
    },
    TestDefinition {
        id: "soak",
        name: "Soak",
        question: "Does this format keep running clean over a long stretch?",
        detail: "A long measurement you start and walk away from: pick how long, optionally \
                     with a window open to watch, and come back to the result whenever it \
                     finishes or you stop it yourself. Nobody has to sit and wait for this one.",
        shape: Shape::FormatLoss,
        requirement: Requirement::WhateverIsPresent,
        default_duration: Duration::from_secs(600),
        // The one test allowed past the standard ceiling (see the field's
        // doc comment): a human starts this and walks away, so there is no
        // agent burning tokens while it runs.
        max_duration: Duration::from_secs(24 * 3600),
        picks_channel: true,
        picks_format: false,
        watch: WatchPolicy::Optional,
        sweep: &[],
        duration_presets: &[
            DurationPreset {
                label: "10 minutes",
                seconds: 600,
            },
            DurationPreset {
                label: "1 hour",
                seconds: 3600,
            },
            DurationPreset {
                label: "Until stopped",
                seconds: 24 * 3600,
            },
        ],
        requires_device: true,
    },
];

/// Looks a test up by id.
pub fn find(id: &str) -> Option<&'static TestDefinition> {
    catalog().iter().find(|t| t.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_test_the_briefs_ask_for_is_here() {
        let ids: Vec<&str> = catalog().iter().map(|t| t.id).collect();
        assert_eq!(
            ids,
            [
                "loopback",
                "format-loss",
                "multi-stream",
                "latency",
                "sysctl-sweep",
                "visual-check",
                "soak"
            ]
        );
        assert!(find("format-loss").is_some());
        assert!(find("nothing-like-this").is_none());
    }

    #[test]
    fn every_test_says_what_it_answers_and_what_it_will_do() {
        for test in catalog() {
            assert!(
                test.question.ends_with('?'),
                "{}: {}",
                test.id,
                test.question
            );
            assert!(test.detail.len() > 40, "{} has no explanation", test.id);
            // Jargon check, same rule as the NMOS errors: this text is read
            // by someone who does not know what an SDP is.
            for word in ["SDP", "IS-05", "master_enable", "multicast", "NMOS"] {
                let text = format!("{} {} {}", test.name, test.question, test.detail);
                assert!(!text.contains(word), "{} leaks {word:?}", test.id);
            }
        }
    }

    #[test]
    fn the_default_run_is_forty_five_seconds() {
        // The project's standing rule: 45 s characterises any failure this
        // bench has had, and longer runs cost real time.
        let format_loss = find("format-loss").unwrap();
        assert_eq!(format_loss.default_duration, Duration::from_secs(45));
        assert_eq!(format_loss.duration(None), Duration::from_secs(45));
        assert_eq!(format_loss.duration(Some(0)), Duration::from_secs(45));
        assert_eq!(format_loss.duration(Some(20)), Duration::from_secs(20));
        // An override is clamped, so no UI slip can start an hour-long run.
        assert_eq!(format_loss.duration(Some(99_999)), Duration::from_secs(600));
    }

    #[test]
    fn a_format_requirement_round_trips_through_its_label() {
        assert_eq!(
            Requirement::from_label("720p60"),
            Some(Requirement::Format {
                width: 1280,
                height: 720,
                fps: 60.0,
                label: "720p60"
            })
        );
        assert_eq!(
            Requirement::from_label(""),
            Some(Requirement::WhateverIsPresent)
        );
        assert_eq!(Requirement::from_label("8K120"), None);
    }

    #[test]
    fn the_sweep_walks_settings_and_belongs_only_to_the_sweep() {
        for test in catalog() {
            if test.shape == Shape::SysctlSweep {
                assert!(!test.sweep.is_empty());
                assert!(test
                    .detail
                    .contains("never changes a system setting itself"));
            } else {
                assert!(test.sweep.is_empty(), "{} carries sweep steps", test.id);
            }
        }
    }

    #[test]
    fn only_the_visual_check_and_loopback_always_open_a_window() {
        for test in catalog() {
            let expected = match test.id {
                "visual-check" | "loopback" => WatchPolicy::Always,
                "soak" => WatchPolicy::Optional,
                _ => WatchPolicy::Never,
            };
            assert_eq!(test.watch, expected, "{}", test.id);
        }
    }

    #[test]
    fn only_the_loopback_check_needs_no_device() {
        // R-18: every other test asks a device for a channel; the loopback
        // check is the one entry a fresh machine with no `device.address`
        // can actually run.
        for test in catalog() {
            let expected = test.id != "loopback";
            assert_eq!(test.requires_device, expected, "{}", test.id);
        }
    }

    #[test]
    fn only_the_soak_is_allowed_past_the_standard_ceiling() {
        for test in catalog() {
            if test.id == "soak" {
                assert!(test.max_duration > STANDARD_MAX_DURATION);
                assert_eq!(test.duration(Some(999_999)), test.max_duration);
                assert!(!test.duration_presets.is_empty());
                assert!(test.duration_presets.iter().any(
                    |p| p.label == "Until stopped" && p.seconds == test.max_duration.as_secs()
                ));
            } else {
                assert_eq!(test.max_duration, STANDARD_MAX_DURATION, "{}", test.id);
                assert!(test.duration_presets.is_empty(), "{}", test.id);
            }
        }
    }
}
