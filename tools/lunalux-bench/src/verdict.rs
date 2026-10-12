//! Turning counters into an answer: did this format run clean, and if not,
//! which layer lost the packets?
//!
//! A direct port of `scripts/bench-run.sh`'s verdict logic, extended for
//! the BPF receive path M2-09 added (ADR 0012). The order of the questions
//! is the whole point — each one rules out a layer, from ours outward:
//!
//! 1. Did we receive anything at all? If not the measurement failed; a run
//!    that receives zero packets is never "0% loss" (research/04).
//! 2. Is loss below the noise floor? Then it ran clean.
//! 3. Did *our* receive code drop them (pool exhausted, queue full)?
//! 4. Did the kernel's capture buffer or socket buffer overrun — i.e. we
//!    were too slow to drain it?
//! 5. None of the above: the packets went missing inside the kernel before
//!    anything we run could see them. That is research/04's dispatch
//!    ceiling, and it is not something this code can fix.

use crate::counters::CounterDelta;
use crate::measure::Measurement;

/// Loss under this counts as clean. One in a hundred packets is below what
/// a 45-second bench run distinguishes from a single scheduling hiccup,
/// and it is the threshold every result in `fixtures/validation/` was
/// judged against — moving it would make old and new runs incomparable.
pub const CLEAN_THRESHOLD_PERCENT: f64 = 1.0;

/// The three things a run can turn out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The format works end to end on this machine.
    Clean,
    /// Packets went missing.
    Lossy,
    /// The measurement itself did not work — nothing was measured.
    Failed,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Clean => "clean",
            Outcome::Lossy => "lossy",
            Outcome::Failed => "failed",
        }
    }
}

/// One layer's figure, for the "where did they go?" table.
#[derive(Debug, Clone)]
pub struct Layer {
    /// Where in the path, in the operator's terms.
    pub name: String,
    /// The number, already formatted. `None` when it could not be read —
    /// shown as "not readable", never as zero.
    pub value: Option<u64>,
    /// What this figure means, one line.
    pub note: String,
}

/// The answer, in words and in numbers.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub outcome: Outcome,
    /// One sentence, the first thing on the screen.
    pub headline: String,
    /// What it means and what to do about it.
    pub explanation: String,
    pub loss_percent: f64,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub frames_completed: u64,
    pub frames_assembled: u64,
    /// The layered counters, outermost (the wire) first.
    pub layers: Vec<Layer>,
}

/// Decides a run's verdict. `format` is the format label to name in the
/// headline, e.g. `1920x1080p60`.
pub fn decide(format: &str, measurement: &Measurement, counters: &CounterDelta) -> Verdict {
    let loss = measurement.loss_percent();
    let received: u64 = measurement.streams.iter().map(|s| s.packets_placed).sum();
    let lost: u64 = measurement.streams.iter().map(|s| s.packets_lost).sum();
    let completed: u64 = measurement.streams.iter().map(|s| s.frames_completed).sum();
    let damaged: u64 = measurement.streams.iter().map(|s| s.frames_damaged).sum();

    let (outcome, headline, explanation) = if measurement.received_nothing() {
        (
            Outcome::Failed,
            "This test did not measure anything — no video reached us at all.".to_string(),
            "The stream is on the network but nothing arrived here. Almost always this is the \
             wrong network interface: check that the interface the test used is the one the \
             video cable is plugged into."
                .to_string(),
        )
    } else if loss < CLEAN_THRESHOLD_PERCENT {
        (
            Outcome::Clean,
            format!("{format} runs clean on this machine."),
            format!(
                "Every frame arrived whole, or near enough: {loss:.2}% of packets went missing \
                 over the whole run. This format works end to end today."
            ),
        )
    } else if measurement.our_own_drops() > 0 {
        (
            Outcome::Lossy,
            format!("{format} loses packets, and the loss is in LunaLux's own receive code."),
            format!(
                "{loss:.1}% of packets went missing, and {} of them were dropped after we had \
                 already taken them off the network — our own buffers filled up. This is ours \
                 to fix, not the machine's.",
                measurement.our_own_drops()
            ),
        )
    } else if measurement.tap_drops() > 0 {
        (
            Outcome::Lossy,
            format!("{format} loses packets: this machine's capture buffer overran."),
            format!(
                "{loss:.1}% of packets went missing and the kernel reported {} frames dropped \
                 from the capture buffer before we could read them — we were not draining it \
                 fast enough.",
                measurement.tap_drops()
            ),
        )
    } else if counters.udp_socket_drops.is_some_and(|drops| drops > 0) {
        (
            Outcome::Lossy,
            format!("{format} loses packets: the receive buffer filled up."),
            format!(
                "{loss:.1}% of packets went missing and the system counted {} dropped because \
                 our receive buffer was full.",
                counters.udp_socket_drops.unwrap_or(0)
            ),
        )
    } else {
        (
            Outcome::Lossy,
            format!("{format} loses packets, and they vanish before LunaLux ever sees them."),
            format!(
                "{loss:.1}% of packets went missing inside this machine's networking, above \
                 anything LunaLux runs: nothing we drained overflowed. This is the packet-rate \
                 ceiling on this machine (research/04) — the format is beyond what this machine \
                 can take in, and no setting we have found changes it."
            ),
        )
    };

    Verdict {
        outcome,
        headline,
        explanation,
        loss_percent: loss,
        packets_received: received,
        packets_lost: lost,
        frames_completed: completed,
        frames_assembled: completed + damaged,
        layers: layers(measurement, counters),
    }
}

fn layers(measurement: &Measurement, counters: &CounterDelta) -> Vec<Layer> {
    let mut layers = vec![
        Layer {
            name: "arrived on the network card".into(),
            value: counters.interface_packets,
            note: "everything the cable delivered during the run".into(),
        },
        Layer {
            name: "network card errors".into(),
            value: counters.interface_errors,
            note: "anything but zero is a cable or hardware fault".into(),
        },
        Layer {
            name: "reached this machine's networking".into(),
            value: counters.ip_received,
            note: "well below the line above means the machine could not take them in".into(),
        },
        Layer {
            name: "dropped by a full receive buffer".into(),
            value: counters.udp_socket_drops,
            // This is the machine's whole-system figure, not ours: on the
            // capture path our video never passes through a socket buffer
            // at all, so a number here with zero loss below is some other
            // program's, not this run's.
            note: "everything on this machine, not only this test".into(),
        },
    ];
    let received: u64 = measurement.streams.iter().map(|s| s.rx_received).sum();
    layers.push(Layer {
        name: "taken in by LunaLux".into(),
        value: Some(received),
        note: "datagrams our receive thread actually held".into(),
    });
    layers.push(Layer {
        name: "dropped by the capture buffer".into(),
        value: Some(measurement.tap_drops()),
        note: "loss on the capture tap, before our thread read it".into(),
    });
    layers.push(Layer {
        name: "dropped inside LunaLux".into(),
        value: Some(measurement.our_own_drops()),
        note: "our own buffers overflowing — always our bug".into(),
    });
    layers.push(Layer {
        name: "placed into frames".into(),
        value: Some(measurement.streams.iter().map(|s| s.packets_placed).sum()),
        note: "packets that became picture".into(),
    });
    layers.push(Layer {
        name: "missing from frames".into(),
        value: Some(measurement.streams.iter().map(|s| s.packets_lost).sum()),
        note: "gaps in the sequence numbers — the loss this test reports".into(),
    });
    layers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::StreamTally;
    use std::time::Duration;

    fn measurement(placed: u64, lost: u64) -> Measurement {
        Measurement {
            elapsed: Duration::from_secs(45),
            streams: vec![StreamTally {
                channel: "SDI 1".into(),
                packets_placed: placed,
                packets_lost: lost,
                loss_events: 0,
                frames_completed: 2696,
                frames_damaged: 1,
                rx_received: placed,
                rx_drops: 0,
                rx_drops_bpf_kernel: 0,
                latency_p50_ns: None,
                latency_p99_ns: None,
                latency_max_ns: None,
            }],
            receive_path: Some("BPF tap".into()),
            receive_path_note: None,
            rx_loop: None,
            rx_thread_policy: None,
        }
    }

    #[test]
    fn a_run_that_received_nothing_is_a_failure_not_a_clean_pass() {
        let verdict = decide("1280x720p60", &measurement(0, 0), &CounterDelta::default());
        assert_eq!(verdict.outcome, Outcome::Failed);
        assert!(verdict.explanation.contains("network interface"));
        assert!(!verdict.headline.contains("clean"));
    }

    #[test]
    fn the_720p60_result_from_research_04_reads_as_clean() {
        // 0.2% loss, one event, the run that made 720p60 the project's
        // first capability statement.
        let verdict = decide(
            "1280x720p60",
            &measurement(5_170_000, 10_360),
            &CounterDelta::default(),
        );
        assert_eq!(verdict.outcome, Outcome::Clean);
        assert!(verdict.headline.contains("1280x720p60 runs clean"));
        assert!(verdict.loss_percent < CLEAN_THRESHOLD_PERCENT);
    }

    #[test]
    fn loss_with_our_own_buffers_overflowing_is_named_as_ours() {
        let mut m = measurement(1_000_000, 500_000);
        m.streams[0].rx_drops = 400_000;
        let verdict = decide("1920x1080p60", &m, &CounterDelta::default());
        assert_eq!(verdict.outcome, Outcome::Lossy);
        assert!(verdict.headline.contains("LunaLux's own receive code"));
        assert!(
            verdict.explanation.contains("ours to fix"),
            "{}",
            verdict.explanation
        );
    }

    #[test]
    fn a_capture_buffer_overrun_is_named_before_the_kernel_ceiling() {
        let mut m = measurement(1_000_000, 500_000);
        m.streams[0].rx_drops_bpf_kernel = 1234;
        let verdict = decide("1920x1080p60", &m, &CounterDelta::default());
        assert!(
            verdict.headline.contains("capture buffer overran"),
            "{}",
            verdict.headline
        );
    }

    #[test]
    fn loss_with_every_buffer_we_can_see_intact_is_the_dispatch_ceiling() {
        // The 1080p60 case: ~41% loss, socket drops zero, our drops zero.
        let counters = CounterDelta {
            interface_packets: Some(11_750_000),
            interface_errors: Some(0),
            ip_received: Some(5_728_000),
            udp_socket_drops: Some(0),
        };
        let verdict = decide(
            "1920x1080p60",
            &measurement(3_400_000, 2_380_000),
            &counters,
        );
        assert_eq!(verdict.outcome, Outcome::Lossy);
        assert!(verdict.headline.contains("before LunaLux ever sees them"));
        assert!(verdict.explanation.contains("research/04"));

        // The layer table has to show the wire and the machine side by side
        // — that contrast is the whole diagnosis.
        let wire = verdict
            .layers
            .iter()
            .find(|l| l.name.contains("network card"))
            .unwrap();
        assert_eq!(wire.value, Some(11_750_000));
        let ip = verdict
            .layers
            .iter()
            .find(|l| l.name.contains("this machine's networking"))
            .unwrap();
        assert_eq!(ip.value, Some(5_728_000));
    }

    #[test]
    fn an_unreadable_system_counter_is_shown_as_unknown_not_zero() {
        let verdict = decide(
            "1920x1080p60",
            &measurement(100, 0),
            &CounterDelta::default(),
        );
        let wire = verdict
            .layers
            .iter()
            .find(|l| l.name.contains("network card"))
            .unwrap();
        assert_eq!(wire.value, None);
    }
}
