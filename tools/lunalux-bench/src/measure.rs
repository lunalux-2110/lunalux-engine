//! The measurement itself: join one or more streams with real
//! `lunalux-stream` receiver sessions and count what arrives.
//!
//! This is the same receive path Probe uses and the same one a LunaLux
//! product would use — the bench measures the engine, so it must never
//! become a second implementation of it. What the bench adds on top of
//! `probe live` is that it runs in-process (no `cargo build`, no child
//! process, live numbers for the UI) and that it can hold several sessions
//! at once for the multi-stream test.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::InterfaceSelector;
use lunalux_stream::{
    Engine, ReceiverConfig, RxLoopSnapshot, SessionId, SessionStatsSnapshot, ThreadReservation,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// Poll the frame queues at least this often. The delivery queue is
/// bounded and newest-wins, so a consumer that never drains it turns every
/// frame into a `frames_dropped_consumer` — true, but it buries the
/// counters that matter. The bench has no use for the pixels; it drains
/// them to keep the counters honest.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Whether `LUNALUX_BENCH_RX_WIRING=per-session` asked for the pre-M4-08
/// wiring: one RX thread and one BPF tap per channel.
///
/// A **diagnostic** facility rather than product surface — the same
/// standing `LUNALUX_RX_PATH` has (ADR 0012). It exists so the before and
/// after of M4-08 can be measured on one binary against one piece of
/// hardware, which is the only way that comparison is worth anything.
/// Nothing in the UI offers it, and it should retire when nothing needs
/// the old wiring.
///
/// Anything unrecognised is ignored loudly rather than silently: a typo
/// that quietly measured the default would be worse than no override at
/// all.
fn per_session_wiring_requested() -> bool {
    let Ok(raw) = std::env::var("LUNALUX_BENCH_RX_WIRING") else {
        return false;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "per-session" => true,
        "shared" => false,
        other => {
            eprintln!(
                "LUNALUX_BENCH_RX_WIRING: {other:?} is not one of shared/per-session — \
                 keeping the shared RX thread"
            );
            false
        }
    }
}

/// One stream to measure.
#[derive(Debug, Clone)]
pub struct StreamPlan {
    /// The channel's name on the device, e.g. `SDI 1` — what the operator
    /// sees on every number that comes back.
    pub channel: String,
    /// The device's transport file, verbatim.
    pub sdp: String,
}

/// What to measure, and for how long.
#[derive(Debug, Clone)]
pub struct MeasurePlan {
    pub streams: Vec<StreamPlan>,
    /// Bench interface, by kernel name (`en7`), as the settings file
    /// names it. Never `None` in practice:
    /// a Mac with a default route over Wi-Fi joins the group on the wrong
    /// interface and receives nothing (research/04).
    pub interface: Option<String>,
    pub duration: Duration,
    /// How often to publish a tick.
    pub tick_interval: Duration,
}

/// One stream's counters at a moment in time.
#[derive(Debug, Clone)]
pub struct StreamTally {
    pub channel: String,
    pub packets_placed: u64,
    pub packets_lost: u64,
    pub loss_events: u64,
    pub frames_completed: u64,
    pub frames_damaged: u64,
    /// Datagrams the RX thread took off the socket or tap.
    pub rx_received: u64,
    /// Datagrams the RX thread took but could not deliver — *our* loss.
    pub rx_drops: u64,
    /// Frames the kernel's BPF buffer overran before we read them — loss
    /// above us, on the tap.
    pub rx_drops_bpf_kernel: u64,
    pub latency_p50_ns: Option<u64>,
    pub latency_p99_ns: Option<u64>,
    pub latency_max_ns: Option<u64>,
}

impl StreamTally {
    fn from_stats(channel: &str, stats: &SessionStatsSnapshot) -> Self {
        Self {
            channel: channel.to_string(),
            packets_placed: stats.packets_placed,
            packets_lost: stats.packets_lost,
            loss_events: stats.loss_events,
            frames_completed: stats.frames_completed,
            frames_damaged: stats.frames_damaged,
            rx_received: stats.rx.received(),
            rx_drops: stats.rx.drops(),
            rx_drops_bpf_kernel: stats.rx.drops_bpf_kernel,
            latency_p50_ns: stats.latency.p50_ns,
            latency_p99_ns: stats.latency.p99_ns,
            latency_max_ns: stats.latency.max_ns,
        }
    }

    /// Packets that should have arrived: what we placed plus what we know
    /// went missing.
    pub fn expected(&self) -> u64 {
        self.packets_placed + self.packets_lost
    }

    /// Loss as a percentage of what should have arrived. Zero when nothing
    /// arrived at all — that case is a *failed measurement*, never "0%",
    /// and [`Measurement::received_nothing`] is what says so.
    pub fn loss_percent(&self) -> f64 {
        let expected = self.expected();
        if expected == 0 {
            0.0
        } else {
            100.0 * self.packets_lost as f64 / expected as f64
        }
    }
}

/// Every stream's counters at one moment.
#[derive(Debug, Clone)]
pub struct Tick {
    pub elapsed: Duration,
    pub streams: Vec<StreamTally>,
}

impl Tick {
    /// Loss across all streams — the headline number while a run is going.
    pub fn loss_percent(&self) -> f64 {
        let expected: u64 = self.streams.iter().map(StreamTally::expected).sum();
        let lost: u64 = self.streams.iter().map(|s| s.packets_lost).sum();
        if expected == 0 {
            0.0
        } else {
            100.0 * lost as f64 / expected as f64
        }
    }

    pub fn packets_placed(&self) -> u64 {
        self.streams.iter().map(|s| s.packets_placed).sum()
    }

    pub fn packets_lost(&self) -> u64 {
        self.streams.iter().map(|s| s.packets_lost).sum()
    }

    pub fn frames_completed(&self) -> u64 {
        self.streams.iter().map(|s| s.frames_completed).sum()
    }

    pub fn frames_damaged(&self) -> u64 {
        self.streams.iter().map(|s| s.frames_damaged).sum()
    }
}

/// A finished measurement.
#[derive(Debug, Clone)]
pub struct Measurement {
    pub elapsed: Duration,
    pub streams: Vec<StreamTally>,
    /// Which receive path the packets came over — on Darwin the difference
    /// between a clean 1080p60 and half of it (ADR 0012). A result without
    /// this cannot be interpreted afterwards.
    pub receive_path: Option<String>,
    pub receive_path_note: Option<String>,
    /// What the shared RX thread's receive loop did **during this run**:
    /// duty cycle, syscalls per packet, batch sizes, and how long the
    /// oldest packet in a read had waited.
    ///
    /// The instrument M4-08 wanted and did not have — that session had to
    /// read the RX thread's CPU from `ps`, which cannot separate working
    /// from waiting and cannot go in an artifact. A difference of two
    /// snapshots, so it describes the measurement and not the startup.
    ///
    /// `None` when the run used per-session wiring
    /// (`LUNALUX_BENCH_RX_WIRING=per-session`), where each session owns a
    /// thread the engine does not.
    pub rx_loop: Option<RxLoopSnapshot>,
    /// The real-time reservation the shared RX thread is running under,
    /// read back from the kernel (ADR 0009: a granted reservation is not
    /// necessarily the one that was asked for, so a run that recorded the
    /// request recorded a wish). `None` at ordinary priority, or with
    /// per-session wiring.
    pub rx_thread_policy: Option<ThreadReservation>,
}

impl Measurement {
    /// No packets at all: the stream was not where we were listening.
    /// Reported as a failed measurement, never as "0% loss" — the
    /// distinction research/04 insists on.
    pub fn received_nothing(&self) -> bool {
        self.streams.iter().all(|s| s.expected() == 0)
    }

    pub fn loss_percent(&self) -> f64 {
        let expected: u64 = self.streams.iter().map(StreamTally::expected).sum();
        let lost: u64 = self.streams.iter().map(|s| s.packets_lost).sum();
        if expected == 0 {
            0.0
        } else {
            100.0 * lost as f64 / expected as f64
        }
    }

    /// Did loss happen inside our own receive code (pool exhausted, queue
    /// full)? The layer question a verdict has to answer.
    pub fn our_own_drops(&self) -> u64 {
        self.streams.iter().map(|s| s.rx_drops).sum()
    }

    /// Frames the kernel's BPF tap dropped before we read them.
    pub fn tap_drops(&self) -> u64 {
        self.streams.iter().map(|s| s.rx_drops_bpf_kernel).sum()
    }
}

/// Why a measurement could not start.
#[derive(Debug, Clone, thiserror::Error)]
pub enum MeasureError {
    #[error("the stream description for {channel} could not be read")]
    BadSdp { channel: String, detail: String },
    #[error("{channel} could not be joined on this machine")]
    CannotJoin { channel: String, detail: String },
    #[error("there is nothing to measure")]
    NothingToMeasure,
}

impl MeasureError {
    /// The operator's next move, in one sentence.
    pub fn what_to_do(&self) -> String {
        match self {
            MeasureError::BadSdp { .. } => {
                "The device described its stream in a way this tool does not understand — \
                 report it with the detail next to this message."
                    .to_string()
            }
            MeasureError::CannotJoin { .. } => {
                "Check that the bench network interface is the one the video is on, and that \
                 nothing else is already listening on that port."
                    .to_string()
            }
            MeasureError::NothingToMeasure => {
                "Pick a channel that is transmitting video and start the test again.".to_string()
            }
        }
    }

    pub fn detail(&self) -> String {
        match self {
            MeasureError::BadSdp { detail, .. } | MeasureError::CannotJoin { detail, .. } => {
                detail.clone()
            }
            MeasureError::NothingToMeasure => String::new(),
        }
    }
}

/// Runs a measurement to completion, calling `on_tick` every
/// `tick_interval` and once more at the end.
///
/// `should_stop` is polled between ticks so the UI's Stop button does not
/// have to wait out a 45-second run.
pub fn run(
    plan: &MeasurePlan,
    mut on_tick: impl FnMut(&Tick),
    should_stop: impl Fn() -> bool,
) -> Result<Measurement, MeasureError> {
    if plan.streams.is_empty() {
        return Err(MeasureError::NothingToMeasure);
    }

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(timebase);
    let mut joined: Vec<(SessionId, String)> = Vec::with_capacity(plan.streams.len());
    let mut receivers = Vec::with_capacity(plan.streams.len());
    let mut receive_path = None;
    let mut receive_path_note = None;

    let mut configs = Vec::with_capacity(plan.streams.len());
    for stream in &plan.streams {
        let parsed = lunalux_sdp::parse(&stream.sdp).map_err(|e| MeasureError::BadSdp {
            channel: stream.channel.clone(),
            detail: e.to_string(),
        })?;
        let mut config =
            ReceiverConfig::from_stream_description(&parsed.description).map_err(|e| {
                MeasureError::BadSdp {
                    channel: stream.channel.clone(),
                    detail: e.to_string(),
                }
            })?;
        if let Some(name) = &plan.interface {
            config.interface = InterfaceSelector::Name(name.clone());
        }
        configs.push(config);
    }

    // One RX thread and one BPF tap for the whole plan, not one per
    // channel (M4-08). This is the measurement that made the difference
    // matter: a tap is a cost the kernel pays on every packet the
    // interface carries, so a multi-stream run wired one-tap-per-channel
    // measures the tooling as much as the receiver.
    let channels: Vec<String> = plan.streams.iter().map(|s| s.channel.clone()).collect();
    let added =
        if per_session_wiring_requested() {
            // The A/B arm, and a **diagnostic** facility rather than product
            // surface — the same standing `LUNALUX_RX_PATH` has (ADR 0012).
            // It exists so the before-and-after of M4-08 can be measured on
            // the same binary against the same hardware, which is the only
            // way that comparison is worth anything. Nothing in the UI offers
            // it, and it should retire when nothing needs the old wiring.
            let mut receivers = Vec::with_capacity(configs.len());
            for (config, channel) in configs.into_iter().zip(&channels) {
                receivers.push(engine.add_receiver(config).map_err(|e| {
                    MeasureError::CannotJoin {
                        channel: channel.clone(),
                        detail: e.to_string(),
                    }
                })?);
            }
            receivers
        } else {
            engine
                .add_receivers(configs)
                .map_err(|e| MeasureError::CannotJoin {
                    channel: channels.first().cloned().unwrap_or_default(),
                    detail: e.to_string(),
                })?
        };
    for (receiver, channel) in added.into_iter().zip(channels) {
        if receive_path.is_none() {
            receive_path = receiver.receive_path().map(|p| p.to_string());
            receive_path_note = receiver.receive_path_note().map(str::to_string);
        }
        joined.push((receiver.id(), channel));
        receivers.push(receiver);
    }

    let started = Instant::now();
    // Baseline before the clock starts: the RX thread has been up since
    // `add_receivers` returned, and its counters are cumulative.
    let rx_loop_before = engine.rx_loop_snapshots();
    let rx_thread_policy = match engine.rx_thread_policies().as_slice() {
        [policy] => *policy,
        _ => None,
    };
    let deadline = started + plan.duration;
    let mut next_tick = started + plan.tick_interval;

    while Instant::now() < deadline && !should_stop() {
        for receiver in &receivers {
            // Drain and drop: see POLL_INTERVAL.
            while receiver.frames().try_recv_latest().is_some() {}
        }
        let now = Instant::now();
        if now >= next_tick {
            let tick = Tick {
                elapsed: now.duration_since(started),
                streams: joined
                    .iter()
                    .zip(&receivers)
                    .map(|((_, channel), receiver)| {
                        StreamTally::from_stats(channel, &receiver.stats())
                    })
                    .collect(),
            };
            on_tick(&tick);
            next_tick = now + plan.tick_interval;
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let elapsed = started.elapsed();
    // Read before anything is stopped: shutting a thread down is not a
    // reason to lose the account of what it did.
    let rx_loop = rx_loop_delta(&engine.rx_loop_snapshots(), &rx_loop_before);
    drop(receivers);
    let streams = joined
        .iter()
        .map(|(id, channel)| {
            let stats = engine.stop_session(*id).unwrap_or_default();
            StreamTally::from_stats(channel, &stats)
        })
        .collect::<Vec<_>>();
    engine.shutdown();

    let final_tick = Tick {
        elapsed,
        streams: streams.clone(),
    };
    on_tick(&final_tick);

    Ok(Measurement {
        elapsed,
        streams,
        receive_path,
        receive_path_note,
        rx_loop,
        rx_thread_policy,
    })
}

/// The one shared RX thread's loop counters over the measurement window.
///
/// Only the shared wiring produces exactly one thread, which is the only
/// case where a single figure is meaningful: with per-session wiring there
/// are N threads and no honest way to add their duty cycles into one
/// number, so this reports nothing rather than a fiction.
fn rx_loop_delta(after: &[RxLoopSnapshot], before: &[RxLoopSnapshot]) -> Option<RxLoopSnapshot> {
    let (after, before) = match (after, before) {
        ([after], [before]) => (after, before),
        _ => return None,
    };
    Some(RxLoopSnapshot {
        passes: after.passes.saturating_sub(before.passes),
        busy_ns: after.busy_ns.saturating_sub(before.busy_ns),
        waits: after.waits.saturating_sub(before.waits),
        wait_ns: after.wait_ns.saturating_sub(before.wait_ns),
        reads: after.reads.saturating_sub(before.reads),
        packets_read: after.packets_read.saturating_sub(before.packets_read),
        // High-water marks cannot be differenced; the run's own is what
        // the baseline would have been anyway, since nothing has been
        // read before the clock starts.
        batch_max: after.batch_max,
        batch_age_ns_max: after.batch_age_ns_max,
        batch_age_ns_total: after
            .batch_age_ns_total
            .saturating_sub(before.batch_age_ns_total),
        batch_ages: after.batch_ages.saturating_sub(before.batch_ages),
        cpu_user_ns: after.cpu_user_ns.saturating_sub(before.cpu_user_ns),
        cpu_system_ns: after.cpu_system_ns.saturating_sub(before.cpu_system_ns),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tally(placed: u64, lost: u64) -> StreamTally {
        StreamTally {
            channel: "SDI 1".into(),
            packets_placed: placed,
            packets_lost: lost,
            loss_events: 0,
            frames_completed: 0,
            frames_damaged: 0,
            rx_received: placed,
            rx_drops: 0,
            rx_drops_bpf_kernel: 0,
            latency_p50_ns: None,
            latency_p99_ns: None,
            latency_max_ns: None,
        }
    }

    #[test]
    fn loss_is_a_share_of_what_should_have_arrived() {
        let tally = tally(99, 1);
        assert_eq!(tally.expected(), 100);
        assert!((tally.loss_percent() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn receiving_nothing_is_a_failed_measurement_not_zero_loss() {
        let measurement = Measurement {
            elapsed: Duration::from_secs(45),
            streams: vec![tally(0, 0)],
            receive_path: None,
            receive_path_note: None,
            rx_loop: None,
            rx_thread_policy: None,
        };
        assert!(measurement.received_nothing());
        assert_eq!(
            measurement.loss_percent(),
            0.0,
            "the number is meaningless…"
        );
        // …which is precisely why the verdict asks received_nothing() first.
    }

    #[test]
    fn several_streams_add_up_into_one_headline() {
        let tick = Tick {
            elapsed: Duration::from_secs(5),
            streams: vec![tally(90, 10), tally(180, 20)],
        };
        assert_eq!(tick.packets_placed(), 270);
        assert_eq!(tick.packets_lost(), 30);
        assert!((tick.loss_percent() - 10.0).abs() < 1e-9);
    }

    #[test]
    fn measuring_nothing_is_refused_rather_than_reported_as_clean() {
        let plan = MeasurePlan {
            streams: vec![],
            interface: None,
            duration: Duration::from_millis(10),
            tick_interval: Duration::from_millis(5),
        };
        let error = run(&plan, |_| {}, || false).unwrap_err();
        assert!(matches!(error, MeasureError::NothingToMeasure), "{error:?}");
    }

    #[test]
    fn an_unusable_stream_description_names_the_channel() {
        let plan = MeasurePlan {
            streams: vec![StreamPlan {
                channel: "SDI 1".into(),
                sdp: "this is not an SDP".into(),
            }],
            interface: None,
            duration: Duration::from_millis(10),
            tick_interval: Duration::from_millis(5),
        };
        let error = run(&plan, |_| {}, || false).unwrap_err();
        let MeasureError::BadSdp { channel, .. } = &error else {
            panic!("wrong error: {error:?}");
        };
        assert_eq!(channel, "SDI 1");
    }
}
