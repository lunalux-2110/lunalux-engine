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
    /// Can the operator choose which channel? (False for tests that use
    /// every channel.)
    pub picks_channel: bool,
    /// Can the operator ask for a specific format? (Guided steps.)
    pub picks_format: bool,
    /// The settings a sweep walks, empty for every other shape.
    pub sweep: &'static [SweepStep],
}

impl TestDefinition {
    /// How long a run of this test measures for, honouring an override.
    pub fn duration(&self, seconds: Option<u64>) -> Duration {
        match seconds {
            Some(secs) if secs > 0 => Duration::from_secs(secs.clamp(1, 600)),
            _ => self.default_duration,
        }
    }
}

/// Everything this bench can run today.
pub fn catalog() -> &'static [TestDefinition] {
    &CATALOG
}

/// The table itself. A `static` rather than a value built on each call:
/// the run engine holds a `&'static TestDefinition` for the life of a run.
static CATALOG: [TestDefinition; 4] = [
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
        picks_channel: true,
        picks_format: true,
        sweep: &[],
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
        picks_channel: false,
        picks_format: false,
        sweep: &[],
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
        picks_channel: true,
        picks_format: false,
        sweep: &[],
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
        picks_channel: true,
        picks_format: false,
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
    fn the_four_tests_the_brief_asks_for_are_all_here() {
        let ids: Vec<&str> = catalog().iter().map(|t| t.id).collect();
        assert_eq!(
            ids,
            ["format-loss", "multi-stream", "latency", "sysctl-sweep"]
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
}
