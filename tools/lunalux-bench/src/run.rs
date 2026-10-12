//! Running a test: the tool does the protocol, the operator does the
//! physical world, and nothing is measured until the setup has been
//! verified.
//!
//! Every run is the same shape, whatever the test:
//!
//! 1. **Prepare** — find the channel, switch it on if it is off, read what
//!    it is sending. All of it invisible to the operator.
//! 2. **Ask, if something physical is needed** — "set the generator to
//!    720p60", "switch the picture source on", "paste this command". The
//!    run then *polls until it can see the change itself*: the device's own
//!    stream description for a format, the wire for arriving video, the
//!    system for a setting. A test never measures a setup it has not
//!    verified (goal doc), because a run against the wrong setup is worse
//!    than no run — it looks like evidence.
//! 3. **Measure** — with live loss on screen.
//! 4. **Explain and record** — verdict in words, layered counters, and a
//!    folder of evidence that outlives the browser tab.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunalux_nmos::{NmosClient, Sender, StreamFormat, TcpTransport};
use serde_json::{json, Value};

use crate::arrival;
use crate::catalog::{Requirement, Shape, TestDefinition, WatchPolicy};
use crate::counters::{self, CounterDelta, SystemCounters};
use crate::demo::ArrivalBudget;
use crate::launcher::{self, Binary, LaunchedProcess, ProcessLauncher, ProcessState};
use crate::measure::{self, MeasurePlan, Measurement, StreamPlan, Tick};
use crate::receiving::Receiving;
use crate::results::{ResultsStore, RunFolder};
use crate::verdict::{self, Verdict};
use crate::watch::{self, ViewerArgs};

/// How often a guided step re-checks whether the operator's change has
/// landed. Fast enough to feel immediate, slow enough not to hammer the
/// device.
const GUIDED_POLL: Duration = Duration::from_millis(1500);

/// How long to sample the wire when a run checks video is really arriving.
/// Longer than the status panel's sample: this one gates a measurement.
const ARRIVAL_SAMPLE: Duration = Duration::from_secs(2);

/// What the UI asked for.
#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    pub test_id: String,
    /// Which channel, for tests that use one.
    pub channel: Option<String>,
    /// A format the operator asked for, by label (`720p60`). Absent means
    /// "measure whatever is playing".
    pub format_label: Option<String>,
    pub seconds: Option<u64>,
    /// The operator asked for a viewer window too — only meaningful for a
    /// test whose [`WatchPolicy`] is `Optional`; `Always` and `Never` tests
    /// ignore this.
    pub watch: bool,
}

/// Where a run has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Preparing,
    /// Waiting for a person to do something physical.
    NeedsYou,
    Measuring,
    Done,
    Failed,
    /// Stopped by the operator.
    Stopped,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Preparing => "preparing",
            Phase::NeedsYou => "needs-you",
            Phase::Measuring => "measuring",
            Phase::Done => "done",
            Phase::Failed => "failed",
            Phase::Stopped => "stopped",
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Stopped)
    }
}

/// What the run is waiting for a person to do.
#[derive(Debug, Clone)]
pub struct Waiting {
    /// The instruction, e.g. "Set the picture generator to 720p60".
    pub instruction: String,
    /// A command to paste, when the step needs one (the sweep). The tool
    /// never runs these itself.
    pub command: Option<String>,
    /// True when the run is watching for the change itself and will
    /// continue on its own; false when it needs the button pressed.
    pub self_verifying: bool,
}

/// Live progress during a measurement.
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub seconds_done: f64,
    pub seconds_total: f64,
    pub loss_percent: f64,
    pub packets_received: u64,
    pub packets_lost: u64,
}

/// One point on the loss-over-time line.
#[derive(Debug, Clone, Copy)]
pub struct TickPoint {
    pub seconds: f64,
    pub loss_percent: f64,
}

/// Everything the UI shows about a run.
#[derive(Debug, Clone)]
pub struct RunState {
    pub test_id: String,
    pub test_name: String,
    pub channels: Vec<String>,
    /// The format actually measured, once known.
    pub format: Option<String>,
    /// What the operator asked for.
    pub requested_format: String,
    pub phase: Phase,
    /// What is happening, or what went wrong — one sentence.
    pub message: String,
    /// What to do about it, when there is something to do.
    pub advice: Option<String>,
    /// Developer detail, for the log line under the message.
    pub detail: Option<String>,
    pub waiting: Option<Waiting>,
    pub progress: Option<Progress>,
    pub ticks: Vec<TickPoint>,
    pub log: Vec<String>,
    pub verdict: Option<Verdict>,
    /// Extra figures a test wants shown (latency, per-stream loss).
    pub highlights: Vec<(String, String)>,
    /// Folders this run wrote, in order.
    pub folders: Vec<String>,
    /// The stream description of a signal this run generated itself —
    /// today only the loopback check's own `lunalux-pattern` sender (R-20:
    /// shown copyable on the page, so a run that proves this machine can send
    /// also hands the operator the file a receiver needs). Device-backed
    /// runs measure someone else's stream and leave this `None`.
    pub sdp: Option<String>,
    pub started_unix_ms: u64,
}

impl RunState {
    fn new(test: &TestDefinition, requested_format: String) -> Self {
        Self {
            test_id: test.id.to_string(),
            test_name: test.name.to_string(),
            channels: Vec::new(),
            format: None,
            requested_format,
            phase: Phase::Preparing,
            message: "Getting the bench ready…".to_string(),
            advice: None,
            detail: None,
            waiting: None,
            progress: None,
            ticks: Vec::new(),
            log: Vec::new(),
            verdict: None,
            highlights: Vec::new(),
            folders: Vec::new(),
            sdp: None,
            started_unix_ms: crate::clock::unix_ms(),
        }
    }
}

/// A run in flight: shared state plus the two flags the UI can set.
#[derive(Debug)]
pub struct RunHandle {
    state: Mutex<RunState>,
    stop: AtomicBool,
    /// Set when the operator presses Continue on a guided step.
    confirmed: AtomicBool,
}

impl RunHandle {
    pub fn snapshot(&self) -> RunState {
        self.state.lock().unwrap().clone()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn confirm(&self) {
        self.confirmed.store(true, Ordering::Relaxed);
    }

    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().phase.is_finished()
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn take_confirmation(&self) -> bool {
        self.confirmed.swap(false, Ordering::Relaxed)
    }

    fn update(&self, edit: impl FnOnce(&mut RunState)) {
        edit(&mut self.state.lock().unwrap());
    }

    fn log(&self, line: impl Into<String>) {
        let line = line.into();
        self.update(|state| state.log.push(line));
    }
}

/// What a run needs from the rest of the tool.
#[derive(Clone)]
pub struct RunContext {
    pub device: NmosClient<TcpTransport>,
    pub interface: String,
    pub interface_address: Option<Ipv4Addr>,
    pub results: ResultsStore,
    /// Registers this run's measurement while it is actually receiving, so
    /// the status poller stops joining the same groups from a second
    /// socket (`crate::receiving`).
    pub receiving: Receiving,
    /// Spawns the viewer window for a visual check or a soak that asked
    /// for one — the same launcher a standalone Watch (and a Demo sender)
    /// uses.
    pub launcher: Arc<dyn ProcessLauncher>,
    /// Where the loopback check sends its own generated signal: this
    /// machine's first configured send group, the same address the
    /// no-device status advice names (`status::poll`). Every other shape
    /// ignores this — it exists so `Shape::Loopback` has somewhere to send
    /// to without asking a device for one.
    pub send_destination: SocketAddrV4,
    /// How patient the loopback check's wait for its own sender to reach
    /// the wire is. Production's own budget unless overridden — the seam a
    /// smoke test uses so a fake launcher's already-there traffic does not
    /// cost real seconds of waiting (R-09, the same reason `DemoContext`
    /// carries one).
    pub loopback_arrival_budget: ArrivalBudget,
}

/// Starts a run on its own thread and hands back its handle.
pub fn spawn(
    context: RunContext,
    test: &'static TestDefinition,
    request: RunRequest,
) -> Arc<RunHandle> {
    // What the operator asked for, or failing that what the test itself
    // declares it needs — a test that says "needs 720p60" guides the
    // operator there whether or not the UI offered a choice.
    let requirement = request
        .format_label
        .as_deref()
        .and_then(Requirement::from_label)
        .unwrap_or_else(|| test.requirement.clone());
    let handle = Arc::new(RunHandle {
        state: Mutex::new(RunState::new(test, requirement.label().to_string())),
        stop: AtomicBool::new(false),
        confirmed: AtomicBool::new(false),
    });

    let thread_handle = Arc::clone(&handle);
    std::thread::Builder::new()
        .name("bench-run".into())
        .spawn(move || {
            let outcome = execute(&context, &thread_handle, test, &request, &requirement);
            if let Err(halt) = outcome {
                thread_handle.update(|state| match halt {
                    Halt::Stopped => {
                        state.phase = Phase::Stopped;
                        state.waiting = None;
                        state.message = "Stopped.".to_string();
                        state.advice = None;
                    }
                    Halt::Failed {
                        message,
                        advice,
                        detail,
                    } => {
                        state.phase = Phase::Failed;
                        state.waiting = None;
                        state.message = message;
                        state.advice = advice;
                        state.detail = detail;
                    }
                });
            }
        })
        .expect("a thread for the run");
    handle
}

/// A run that ended early: the operator stopped it, or it could not go on.
enum Halt {
    Stopped,
    Failed {
        message: String,
        advice: Option<String>,
        detail: Option<String>,
    },
}

impl Halt {
    fn failed(message: impl Into<String>, advice: impl Into<String>) -> Self {
        Halt::Failed {
            message: message.into(),
            advice: Some(advice.into()),
            detail: None,
        }
    }
}

type Step<T> = Result<T, Halt>;

fn execute(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    test: &'static TestDefinition,
    request: &RunRequest,
    requirement: &Requirement,
) -> Step<()> {
    let open_viewer = match test.watch {
        WatchPolicy::Never => false,
        WatchPolicy::Always => true,
        WatchPolicy::Optional => request.watch,
    };
    match test.shape {
        Shape::FormatLoss | Shape::Latency => {
            let channel = request
                .channel
                .clone()
                .unwrap_or_else(|| "SDI 1".to_string());
            let prepared = prepare(context, handle, &channel, requirement)?;
            let duration = test.duration(request.seconds);
            let measurement = measure_and_record(
                context,
                handle,
                test,
                std::slice::from_ref(&prepared),
                duration,
                &json!({}),
                open_viewer,
            )?;
            if test.shape == Shape::Latency {
                add_latency_highlights(handle, &measurement);
            }
            Ok(())
        }
        Shape::MultiStream => {
            let mut prepared = Vec::new();
            for sender in list_channels(context, handle)? {
                prepared.push(prepare(context, handle, &sender, requirement)?);
            }
            let duration = test.duration(request.seconds);
            let measurement = measure_and_record(
                context,
                handle,
                test,
                &prepared,
                duration,
                &json!({}),
                open_viewer,
            )?;
            add_per_stream_highlights(handle, &measurement);
            Ok(())
        }
        Shape::SysctlSweep => sweep(context, handle, test, request, requirement),
        Shape::Loopback => {
            // The whole check happens on this machine's loopback interface,
            // whatever Settings says (R-20): `network.interface` is where
            // real tests reach the wire, and making a self-contained check
            // share it forced the operator to flip one global setting back
            // and forth between tests — the exact failure that sent
            // 1,840,472 perfect packets out lo0 at a Blackmagic that never
            // saw one.
            let context = &loopback_context(context)?;
            let (prepared, sender) = prepare_loopback(context, handle)?;
            // Kept alive for the whole measurement, on every exit path:
            // this shape is the only one that owns the sender it measures,
            // so nothing else stops it once the run is done, fails, or is
            // stopped by the operator.
            let _sender_guard = SenderGuard(Some(sender));
            let duration = test.duration(request.seconds);
            measure_and_record(
                context,
                handle,
                test,
                std::slice::from_ref(&prepared),
                duration,
                &json!({}),
                open_viewer,
            )?;
            Ok(())
        }
    }
}

/// A channel, ready to measure: something is sending it, the format has
/// been verified, and video is arriving here. `channel` is the device's
/// name for a device-backed test, or [`LOOPBACK_CHANNEL`] for the one shape
/// that has no device.
#[derive(Clone)]
struct Prepared {
    channel: String,
    format: StreamFormat,
}

fn prepare(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    channel: &str,
    requirement: &Requirement,
) -> Step<Prepared> {
    check_stop(handle)?;
    handle.update(|state| {
        state.phase = Phase::Preparing;
        state.waiting = None;
        state.message = format!("Getting {channel} ready…");
        if !state.channels.iter().any(|c| c == channel) {
            state.channels.push(channel.to_string());
        }
    });

    let sender = context
        .device
        .find_video_sender(channel)
        .map_err(|e| Halt::Failed {
            message: capitalize(&e.to_string()),
            advice: Some(e.what_to_do()),
            detail: Some(e.detail()),
        })?;

    // The tool does the protocol, always. An operator should never be told
    // to "enable the sender".
    let state = context.device.active(&sender).map_err(|e| Halt::Failed {
        message: capitalize(&e.to_string()),
        advice: Some(e.what_to_do()),
        detail: Some(e.detail()),
    })?;
    if !state.transmitting {
        context
            .device
            .set_transmitting(&sender, true)
            .map_err(|e| Halt::Failed {
                message: capitalize(&e.to_string()),
                advice: Some(e.what_to_do()),
                detail: Some(e.detail()),
            })?;
        handle.log(format!("Switched {channel} on."));
        // The device needs a moment to actually start sending.
        std::thread::sleep(Duration::from_millis(500));
    }

    let format = await_format(context, handle, &sender, channel, requirement)?;
    handle.update(|state| state.format = Some(format.label()));
    handle.log(format!("{channel} is sending {}.", format.label()));

    await_arrival(context, handle, channel, &format)?;
    Ok(Prepared {
        channel: channel.to_string(),
        format,
    })
}

/// Reads the channel's format, and — when the test needs a particular one —
/// asks the operator to set it and waits until the *device* says it has.
fn await_format(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    sender: &Sender,
    channel: &str,
    requirement: &Requirement,
) -> Step<StreamFormat> {
    let mut asked = false;
    loop {
        check_stop(handle)?;
        let format = context.device.stream_format(sender);
        match (&format, requirement) {
            (Ok(format), Requirement::WhateverIsPresent) => return Ok(format.clone()),
            (
                Ok(format),
                Requirement::Format {
                    width, height, fps, ..
                },
            ) if format.matches(*width, *height, *fps) => {
                if asked {
                    handle.log(format!("{channel} is now {}, as asked.", format.label()));
                }
                return Ok(format.clone());
            }
            _ => {}
        }

        // Either there is no picture, or it is the wrong format. Both are
        // things only a person standing at the bench can fix.
        let (instruction, detail) = match (&format, requirement) {
            (Err(error), _) => (
                format!("{} {}", capitalize(&error.to_string()), error.what_to_do()),
                Some(error.detail()),
            ),
            (Ok(current), Requirement::Format { label, .. }) => (
                format!(
                    "Set the picture generator feeding {channel} to {label}. It is sending {} \
                     at the moment.",
                    current.label()
                ),
                None,
            ),
            (Ok(_), Requirement::WhateverIsPresent) => unreachable!("handled above"),
        };
        if !asked {
            handle.log(format!("Waiting for {channel}: {instruction}"));
            asked = true;
        }
        handle.update(|state| {
            state.phase = Phase::NeedsYou;
            state.message = instruction.clone();
            state.detail = detail.clone();
            state.waiting = Some(Waiting {
                instruction: instruction.clone(),
                command: None,
                self_verifying: true,
            });
        });
        wait(handle, GUIDED_POLL)?;
    }
}

/// Waits until video is actually arriving on this machine.
fn await_arrival(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    channel: &str,
    format: &StreamFormat,
) -> Step<()> {
    let Some(destination) = format.destination.clone() else {
        return Err(Halt::failed(
            format!("{channel} is not saying where it is sending."),
            "Switch the channel off and on again from the panel; if it persists, restart the \
             video device.",
        ));
    };
    let group: Ipv4Addr = destination.ip.parse().map_err(|_| {
        Halt::failed(
            format!(
                "{channel} gave an address this tool cannot use ({}).",
                destination.ip
            ),
            "Report this — it is a fault in what the device is saying, not something you did.",
        )
    })?;
    let Some(local) = context.interface_address else {
        return Err(Halt::failed(
            format!(
                "This machine has no network address on {}.",
                context.interface
            ),
            "Plug the bench network cable in, or restart the tool with the interface the video \
             is on.",
        ));
    };

    let mut asked = false;
    loop {
        check_stop(handle)?;
        handle.update(|state| {
            if !asked {
                state.phase = Phase::Preparing;
                state.message = format!("Checking video is really arriving from {channel}…");
            }
        });
        match arrival::sample(group, destination.port, local, ARRIVAL_SAMPLE) {
            Ok(sample) if sample.is_arriving() => {
                handle.log(format!(
                    "Video is arriving from {channel} ({} packets a second while sampling).",
                    sample.packets_per_second
                ));
                return Ok(());
            }
            Ok(_) => {
                let instruction = format!(
                    "{channel} is switched on, but no video is arriving here via {}. Switch on \
                     the picture source feeding it and check its cable — and if the picture is \
                     on, check that {} is the interface the video is on.",
                    context.interface, context.interface
                );
                if !asked {
                    handle.log(instruction.clone());
                    asked = true;
                }
                handle.update(|state| {
                    state.phase = Phase::NeedsYou;
                    state.message = instruction.clone();
                    state.waiting = Some(Waiting {
                        instruction: instruction.clone(),
                        command: None,
                        self_verifying: true,
                    });
                });
            }
            Err(detail) => {
                return Err(Halt::Failed {
                    message: format!("This machine could not listen for {channel}."),
                    advice: Some(
                        "Check that nothing else is already using that port, and that the bench \
                         interface is the one the video is on."
                            .to_string(),
                    ),
                    detail: Some(detail),
                })
            }
        }
        wait(handle, GUIDED_POLL)?;
    }
}

/// The name a loopback run's own generated stream is shown under — there is
/// no device channel to name, so this stands in the same slot
/// [`Prepared::channel`] fills for every other shape.
const LOOPBACK_CHANNEL: &str = "This machine";

/// The run context with this machine's loopback interface in place of the
/// configured one — sender, arrival check, measurement and viewer all
/// included, since every one of them reads the same two fields.
///
/// Resolved fresh from the machine rather than from Settings: the loopback
/// check is self-contained by definition (R-18), so it must pass on a
/// fresh install with no interface chosen and must not require the media
/// NIC setting every real test needs to be flipped to `lo0` first (R-20).
fn loopback_context(context: &RunContext) -> Step<RunContext> {
    let loopback = lunalux_net::list_interfaces()
        .unwrap_or_default()
        .into_iter()
        .find(|interface| interface.flags.is_loopback)
        .ok_or_else(|| {
            Halt::failed(
                "This machine reports no loopback interface.",
                "Report this — the loopback check cannot run without one, and every macOS and \
                 Linux machine is expected to have one.",
            )
        })?;
    let mut context = context.clone();
    context.interface_address = loopback.primary_ipv4();
    context.interface = loopback.name;
    Ok(context)
}

/// Starts this machine's own `lunalux-pattern` sender and waits until its
/// signal is really on the wire — the loopback check's `prepare`, with a
/// process to start instead of a device to ask.
///
/// Hands back the running sender alongside the `Prepared` stream: unlike
/// every other shape, this one owns the thing it measures, so the caller
/// must keep it alive (a [`SenderGuard`]) for exactly as long as the
/// measurement that follows.
fn prepare_loopback(
    context: &RunContext,
    handle: &Arc<RunHandle>,
) -> Step<(Prepared, Box<dyn LaunchedProcess>)> {
    check_stop(handle)?;
    handle.update(|state| {
        state.phase = Phase::Preparing;
        state.channels = vec![LOOPBACK_CHANNEL.to_string()];
        state.message = "Starting a test signal on this machine…".to_string();
    });

    let destination = context.send_destination;
    let sdp_path = std::env::temp_dir().join(format!(
        "lunalux-bench-loopback-{}-{}.sdp",
        std::process::id(),
        crate::clock::unix_ms()
    ));
    let mut process = context
        .launcher
        .spawn(
            Binary::Pattern,
            &loopback_pattern_args(destination, &sdp_path, &context.interface),
            launcher::ignore(),
            launcher::ignore(),
        )
        .map_err(|message| {
            Halt::failed(
                message,
                format!(
                    "Install LunaLux from its {}, then try again, or run `cargo build --release \
                     -p lunalux-pattern` by hand to see why.",
                    launcher::operator_package()
                ),
            )
        })?;
    handle.log("Started a test signal on this machine — no device needed.".to_string());

    if let Err(halt) = await_test_signal(context, handle, destination, process.as_mut()) {
        process.kill();
        return Err(halt);
    }

    let sdp_text = match std::fs::read_to_string(&sdp_path) {
        Ok(text) => text,
        Err(e) => {
            process.kill();
            return Err(Halt::Failed {
                message: "The test signal did not leave a stream description behind.".to_string(),
                advice: Some(
                    "Try the test again; if it keeps happening, run `lunalux-pattern` by hand to \
                     see what it writes."
                        .to_string(),
                ),
                detail: Some(e.to_string()),
            });
        }
    };
    let _ = std::fs::remove_file(&sdp_path);

    let parsed = match lunalux_sdp::parse(&sdp_text) {
        Ok(parsed) => parsed,
        Err(e) => {
            process.kill();
            return Err(Halt::Failed {
                message: "The test signal's own stream description could not be read.".to_string(),
                advice: Some(
                    "Report this — it is a fault in what lunalux-pattern wrote, not something \
                     you did."
                        .to_string(),
                ),
                detail: Some(e.to_string()),
            });
        }
    };
    let Some(format) = StreamFormat::from_sdp(&sdp_text, &parsed.description) else {
        process.kill();
        return Err(Halt::failed(
            "The test signal's stream description has no video in it.",
            "Report this — it is a fault in what lunalux-pattern wrote, not something you did.",
        ));
    };
    handle.update(|state| {
        state.format = Some(format.label());
        // Shown copyable on the page (R-20): the run that proves this machine
        // can send is also where an operator gets the SDP a third-party
        // receiver needs.
        state.sdp = Some(format.sdp.clone());
    });
    handle.log(format!(
        "Sending and receiving {} on this machine.",
        format.label()
    ));

    Ok((
        Prepared {
            channel: LOOPBACK_CHANNEL.to_string(),
            format,
        },
        process,
    ))
}

/// Waits until the loopback check's own sender is actually arriving here.
///
/// `arrival::sample` is a plain joined socket, not the BPF tap the
/// measurement itself may end up using — so this depends on
/// `loopback_pattern_args`'s `--multicast-loop` the same way `status.rs`'s
/// poll depends on a real, separate sender: without it, a socket on this
/// host never sees a multicast datagram this same host sent (off by default
/// in `lunalux-net`, deliberately, for every other sender this project has).
fn await_test_signal(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    destination: SocketAddrV4,
    process: &mut dyn LaunchedProcess,
) -> Step<()> {
    handle.update(|state| {
        state.message = format!("Checking that the test signal is arriving on {destination}…");
    });
    let Some(local) = context.interface_address else {
        return Err(Halt::failed(
            format!(
                "This machine has no network address on {}.",
                context.interface
            ),
            "Plug the bench network cable in, or choose the interface the video is on in \
             Settings.",
        ));
    };

    for _ in 0..context.loopback_arrival_budget.attempts {
        check_stop(handle)?;
        if let ProcessState::Exited { code } = process.poll() {
            return Err(Halt::failed(
                format!(
                    "The test signal stopped on its own before it arrived ({}).",
                    exit_description(code)
                ),
                "Try the test again; if it keeps happening, run `lunalux-pattern` by hand to see \
                 what it says.",
            ));
        }
        match arrival::sample(
            *destination.ip(),
            destination.port(),
            local,
            context.loopback_arrival_budget.sample,
        ) {
            Ok(sample) if sample.is_arriving() => {
                handle.log(format!(
                    "The test signal is arriving ({} packets a second while sampling).",
                    sample.packets_per_second
                ));
                return Ok(());
            }
            Ok(_) => {}
            Err(detail) => {
                return Err(Halt::Failed {
                    message: "This machine could not listen for its own test signal.".to_string(),
                    advice: Some(
                        "Check that nothing else is already using that port, and that the bench \
                         interface is the right one."
                            .to_string(),
                    ),
                    detail: Some(detail),
                });
            }
        }
    }
    // Naming what this machine listened on is the difference between "true
    // and useless" and a lead (R-20): the one real failure of this shape
    // was a measurement pointed at the wrong wire, not a broken sender.
    Err(Halt::failed(
        format!(
            "No test signal ever arrived on {destination} via {}.",
            context.interface
        ),
        format!(
            "The signal was sent and listened for on {} — if that is not where the send group \
             {destination} can be reached, check the multicast groups in Settings.",
            context.interface
        ),
    ))
}

/// `lunalux-pattern`'s command-line spelling for the loopback check: a
/// moving pattern (so the window this test opens is obviously live), at a
/// size this bench has always run clean at (research/04), and
/// `--multicast-loop` so this host can see its own transmission — off by
/// default for every other sender this project runs, because a receiver
/// that quietly picked up its own sender's packets used to be a source of
/// confusing measurements (`lunalux-net`'s `TxSocketConfig::multicast_loop`
/// docs). No `--duration`: [`SenderGuard`] stops this sender once the
/// measurement it exists for is done, not a timer of its own.
fn loopback_pattern_args(destination: SocketAddrV4, sdp_path: &Path, iface: &str) -> Vec<String> {
    vec![
        "bars".to_string(),
        "--size".to_string(),
        "1280x720".to_string(),
        "--rate".to_string(),
        "60".to_string(),
        "--dest".to_string(),
        destination.to_string(),
        "--sdp-out".to_string(),
        sdp_path.display().to_string(),
        "--iface".to_string(),
        iface.to_string(),
        "--moving".to_string(),
        "--multicast-loop".to_string(),
    ]
}

/// Kills the loopback check's own sender on every exit path — a clean
/// finish, a failure, or the operator pressing Stop. The same RAII shape
/// [`ViewerGuard`] uses, for the process this shape spawns instead of the
/// device it does not have.
struct SenderGuard(Option<Box<dyn LaunchedProcess>>);

impl Drop for SenderGuard {
    fn drop(&mut self) {
        if let Some(mut process) = self.0.take() {
            process.kill();
        }
    }
}

fn exit_description(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit code {code}"),
        None => "no exit code".to_string(),
    }
}

/// The measurement, its evidence folder, and its verdict.
#[allow(clippy::too_many_arguments)]
fn measure_and_record(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    test: &TestDefinition,
    prepared: &[Prepared],
    duration: Duration,
    extra: &Value,
    open_viewer: bool,
) -> Step<Measurement> {
    check_stop(handle)?;
    let folder = context.results.create_run().map_err(|e| Halt::Failed {
        message: "This run could not be saved.".to_string(),
        advice: Some(format!(
            "Check that {} exists and can be written to.",
            context.results.root().display()
        )),
        detail: Some(e.to_string()),
    })?;
    handle.update(|state| {
        state.folders.push(folder.path.display().to_string());
        state.phase = Phase::Measuring;
        state.waiting = None;
        state.message = format!("Measuring for {} seconds…", duration.as_secs());
        state.progress = Some(Progress {
            seconds_done: 0.0,
            seconds_total: duration.as_secs_f64(),
            loss_percent: 0.0,
            packets_received: 0,
            packets_lost: 0,
        });
        state.ticks.clear();
    });

    for stream in prepared {
        let _ = folder.write(&stream_sdp_filename(stream), &stream.format.sdp);
    }

    // Kept alive for the rest of this function — including every early
    // return below — so the window closes the moment the measurement stops
    // being watched, whatever ends it: a clean finish, a failure, or the
    // operator pressing Stop.
    let mut viewer_guard = ViewerGuard(
        open_viewer
            .then(|| open_run_viewer(context, handle, &folder, prepared))
            .flatten(),
    );

    let sysctl = counters::sysctl_state();
    let before = SystemCounters::read(&context.interface);
    let _ = folder.write("before.interface.txt", &before.raw_interface);
    let _ = folder.write("before.ip.txt", &before.raw_ip);
    let _ = folder.write("before.udp.txt", &before.raw_udp);

    let plan = MeasurePlan {
        streams: prepared
            .iter()
            .map(|p| StreamPlan {
                channel: p.channel.clone(),
                sdp: p.format.sdp.clone(),
            })
            .collect(),
        interface: Some(context.interface.clone()),
        duration,
        // Five seconds: the cadence every archived run in
        // fixtures/validation/ uses, so tick logs stay comparable.
        tick_interval: Duration::from_secs(5),
    };

    let mut log = folder.tick_log().ok();
    let total = duration.as_secs_f64();
    let measurement = {
        // Held for exactly the receive: released the moment `measure::run`
        // returns, by the guard's own `Drop`, whichever way it returns.
        let _receiving = context.receiving.begin();
        measure::run(
            &plan,
            |tick| {
                if let Some(file) = log.as_mut() {
                    use std::io::Write;
                    let _ = writeln!(file, "{}", tick_json(tick));
                }
                handle.update(|state| {
                    state.progress = Some(Progress {
                        seconds_done: tick.elapsed.as_secs_f64(),
                        seconds_total: total,
                        loss_percent: tick.loss_percent(),
                        packets_received: tick.packets_placed(),
                        packets_lost: tick.packets_lost(),
                    });
                    state.ticks.push(TickPoint {
                        seconds: tick.elapsed.as_secs_f64(),
                        loss_percent: tick.loss_percent(),
                    });
                });
            },
            || handle.stopping(),
        )
    };

    // Failure honesty for the viewer, same as everything else in this
    // module: a window that died mid-run is worth one sentence, never a
    // silent dead button — but it does not fail a measurement whose own
    // numbers are unaffected by it.
    if let Some(process) = viewer_guard.0.as_mut() {
        if let ProcessState::Exited { code } = process.poll() {
            handle.log(format!(
                "The viewer window closed on its own during the measurement ({}) — the numbers \
                 above are unaffected.",
                match code {
                    Some(code) => format!("exit code {code}"),
                    None => "no exit code".to_string(),
                }
            ));
        }
    }

    let measurement = measurement.map_err(|e| Halt::Failed {
        message: capitalize(&e.to_string()),
        advice: Some(e.what_to_do()),
        detail: Some(e.detail()),
    })?;

    let after = SystemCounters::read(&context.interface);
    let _ = folder.write("after.interface.txt", &after.raw_interface);
    let _ = folder.write("after.ip.txt", &after.raw_ip);
    let _ = folder.write("after.udp.txt", &after.raw_udp);
    let delta = CounterDelta::between(&before, &after);

    let format_label = prepared
        .first()
        .map(|p| p.format.label())
        .unwrap_or_else(|| "this format".to_string());
    let verdict = verdict::decide(&format_label, &measurement, &delta);
    write_manifest(
        context,
        &folder,
        test,
        prepared,
        &measurement,
        &verdict,
        &sysctl,
        extra,
    );

    let stopped = handle.stopping();
    handle.update(|state| {
        state.phase = if stopped { Phase::Stopped } else { Phase::Done };
        state.message = verdict.headline.clone();
        state.advice = None;
        state.verdict = Some(verdict.clone());
        state.progress = Some(Progress {
            seconds_done: measurement.elapsed.as_secs_f64(),
            seconds_total: total,
            loss_percent: measurement.loss_percent(),
            packets_received: verdict.packets_received,
            packets_lost: verdict.packets_lost,
        });
    });
    handle.log(format!(
        "Saved to {} — {}",
        folder.path.display(),
        verdict.headline
    ));
    if stopped {
        return Err(Halt::Stopped);
    }
    Ok(measurement)
}

/// The name a stream's SDP is saved under inside its run folder — one
/// place this is spelled out, so the file [`measure_and_record`] writes and
/// the file [`open_run_viewer`] points the viewer at can never drift apart.
/// The spelling itself lives in `watch.rs`, alongside the launcher, so a
/// run and a standalone watch cannot disagree about it either.
fn stream_sdp_filename(stream: &Prepared) -> String {
    crate::watch::stream_sdp_filename(&stream.channel)
}

/// Opens a viewer window on the run's streams, pointed at the SDPs
/// [`measure_and_record`] already wrote next to the run's other evidence —
/// the same folder the measurement's own files land in, so the snapshot
/// `viewer-dev --snapshot` writes there is what a browser later serves for
/// this run (M4-04: "serve it inline in the run view and history").
///
/// One process however many streams the run has (M4-14): a run that opened
/// a viewer per stream would add a capture tap per stream to the very
/// measurement it is illustrating.
///
/// A viewer that fails to open does not fail the run: the numeric
/// measurement still answers the question the operator asked, so this logs
/// one sentence and hands back `None` rather than a [`Halt`].
fn open_run_viewer(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    folder: &RunFolder,
    prepared: &[Prepared],
) -> Option<Box<dyn LaunchedProcess>> {
    if prepared.is_empty() {
        return None;
    }
    let args = ViewerArgs {
        sdp_paths: prepared
            .iter()
            .map(|stream| folder.path.join(stream_sdp_filename(stream)))
            .collect(),
        iface: context.interface.clone(),
        snapshot_path: folder.path.join("snapshot.png"),
        identity: None,
    };
    let progress_handle = Arc::clone(handle);
    match watch::spawn_viewer(context.launcher.as_ref(), &args, move |line| {
        progress_handle.log(format!("viewer: {line}"))
    }) {
        Ok(process) => {
            handle.log(format!(
                "Opened a viewer window for {}.",
                prepared
                    .iter()
                    .map(|stream| stream.channel.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            Some(process)
        }
        Err(message) => {
            handle.log(format!(
                "Could not open a viewer window: {message} — measuring anyway."
            ));
            None
        }
    }
}

/// Keeps a run's viewer process alive for exactly as long as
/// [`measure_and_record`]'s local scope, on every exit path — a clean
/// finish, a `Halt::Failed`, or a stop the operator asked for. Plain RAII:
/// nothing here needs a signal or a callback to know when to stop
/// watching, only for the guard to go out of scope.
struct ViewerGuard(Option<Box<dyn LaunchedProcess>>);

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        if let Some(mut process) = self.0.take() {
            process.kill();
        }
    }
}

/// The kernel-setting sweep: prepare, wait, verify, measure, repeat — and
/// always finish by handing back the command that restores the machine.
fn sweep(
    context: &RunContext,
    handle: &Arc<RunHandle>,
    test: &'static TestDefinition,
    request: &RunRequest,
    requirement: &Requirement,
) -> Step<()> {
    let channel = request
        .channel
        .clone()
        .unwrap_or_else(|| "SDI 1".to_string());
    let prepared = prepare(context, handle, &channel, requirement)?;
    let duration = test.duration(request.seconds);

    // Read every original *before* anything is changed, so the restore
    // command is the machine as we found it, not as some earlier sweep
    // left it.
    let mut originals: Vec<(String, String)> = Vec::new();
    for step in test.sweep {
        if originals.iter().any(|(name, _)| name == step.setting) {
            continue;
        }
        match counters::sysctl_get(step.setting) {
            Some(value) => originals.push((step.setting.to_string(), value)),
            None => {
                return Err(Halt::failed(
                    format!("This machine does not have the setting {}.", step.setting),
                    "This sweep is written for macOS on Apple silicon; there is nothing to \
                     change here.",
                ))
            }
        }
    }
    let restore = sudo_command(&originals);
    handle.log(format!("Settings as found: {}", describe(&originals)));

    for (index, step) in test.sweep.iter().enumerate() {
        let apply = sudo_command(&[(step.setting.to_string(), step.value.to_string())]);
        let instruction = format!(
            "Step {} of {}: paste this into a terminal, then press Continue.",
            index + 1,
            test.sweep.len()
        );
        handle.update(|state| {
            state.phase = Phase::NeedsYou;
            state.message = instruction.clone();
            state.advice = Some(format!(
                "This tool never changes a system setting itself. When the sweep finishes, it \
                 gives you this to put everything back: {restore}"
            ));
            state.waiting = Some(Waiting {
                instruction: instruction.clone(),
                command: Some(apply.clone()),
                self_verifying: false,
            });
        });
        wait_for_confirmation(handle)?;

        // Trust, then verify: the operator may have pasted it into the
        // wrong window, or `sudo` may have refused.
        let seen = counters::sysctl_get(step.setting).unwrap_or_default();
        if seen.trim() != step.value {
            handle.update(|state| {
                state.phase = Phase::NeedsYou;
                state.message = format!(
                    "That setting has not changed — it is still {}. Run the command again and \
                     press Continue.",
                    if seen.is_empty() {
                        "unreadable"
                    } else {
                        seen.trim()
                    }
                );
                state.waiting = Some(Waiting {
                    instruction: state.message.clone(),
                    command: Some(apply.clone()),
                    self_verifying: false,
                });
            });
            wait_for_confirmation(handle)?;
            let seen = counters::sysctl_get(step.setting).unwrap_or_default();
            if seen.trim() != step.value {
                return Err(Halt::failed(
                    format!("{} could not be set to {}.", step.setting, step.value),
                    "The sweep cannot continue without it. Nothing has been left changed that \
                     you did not change yourself.",
                ));
            }
        }
        handle.log(format!("{} is now {}.", step.setting, step.value));

        let extra = json!({
            "sysctl_step": {
                "setting": step.setting,
                "value": step.value,
                "step": index + 1,
                "of": test.sweep.len(),
                "originals": crate::results::settings_object(&originals),
            }
        });
        measure_and_record(
            context,
            handle,
            test,
            std::slice::from_ref(&prepared),
            duration,
            &extra,
            // The sweep never opens a viewer: `WatchPolicy` is not offered
            // on a `SysctlSweep` test, and a window opening and closing on
            // every one of the sweep's steps would be more distracting
            // than useful for what this test is actually measuring.
            false,
        )?;
        let verdict = handle.snapshot().verdict;
        if let Some(verdict) = verdict {
            handle.update(|state| {
                state.highlights.push((
                    format!("{} = {}", step.setting, step.value),
                    format!(
                        "{:.2}% loss — {}",
                        verdict.loss_percent,
                        verdict.outcome.as_str()
                    ),
                ));
            });
        }
    }

    handle.update(|state| {
        state.phase = Phase::NeedsYou;
        state.message = "Sweep finished. Paste this to put the machine back as it was.".to_string();
        state.advice = Some(
            "Nothing was changed by this tool; these are the values you set by hand.".to_string(),
        );
        state.waiting = Some(Waiting {
            instruction: "Restore the settings, then press Continue.".to_string(),
            command: Some(restore.clone()),
            self_verifying: false,
        });
    });
    wait_for_confirmation(handle)?;
    handle.update(|state| {
        state.phase = Phase::Done;
        state.waiting = None;
        state.message = "Sweep finished, and the settings are back as they were.".to_string();
    });
    Ok(())
}

fn sudo_command(settings: &[(String, String)]) -> String {
    let args: Vec<String> = settings
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    format!("sudo sysctl -w {}", args.join(" "))
}

fn describe(settings: &[(String, String)]) -> String {
    settings
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn list_channels(context: &RunContext, handle: &Arc<RunHandle>) -> Step<Vec<String>> {
    let senders = context.device.video_senders().map_err(|e| Halt::Failed {
        message: capitalize(&e.to_string()),
        advice: Some(e.what_to_do()),
        detail: Some(e.detail()),
    })?;
    let names: Vec<String> = senders
        .iter()
        .map(|s| s.display_name().to_string())
        .collect();
    handle.log(format!("Using every video output: {}.", names.join(", ")));
    Ok(names)
}

fn add_latency_highlights(handle: &Arc<RunHandle>, measurement: &Measurement) {
    let Some(stream) = measurement.streams.first() else {
        return;
    };
    let ms = |ns: Option<u64>| match ns {
        Some(ns) => format!("{:.2} ms", ns as f64 / 1e6),
        None => "not measured".to_string(),
    };
    handle.update(|state| {
        state
            .highlights
            .push(("Typical frame delay".into(), ms(stream.latency_p50_ns)));
        state
            .highlights
            .push(("Slowest 1 in 100 frames".into(), ms(stream.latency_p99_ns)));
        state
            .highlights
            .push(("Worst frame".into(), ms(stream.latency_max_ns)));
    });
}

fn add_per_stream_highlights(handle: &Arc<RunHandle>, measurement: &Measurement) {
    handle.update(|state| {
        for stream in &measurement.streams {
            state.highlights.push((
                stream.channel.clone(),
                format!(
                    "{:.2}% loss · {} frames whole",
                    stream.loss_percent(),
                    stream.frames_completed
                ),
            ));
        }
    });
}

/// One tick as a JSONL line.
///
/// The top-level names are `probe live --json`'s, because every archived
/// run in `fixtures/validation/` uses them and the sessions that read those
/// runs should not need a second reader. Per-stream detail is added
/// alongside for the multi-stream test.
fn tick_json(tick: &Tick) -> String {
    json!({
        "elapsed_ms": tick.elapsed.as_millis() as u64,
        "packets_placed": tick.packets_placed(),
        "packets_lost": tick.packets_lost(),
        "frames_completed": tick.frames_completed(),
        "frames_damaged": tick.frames_damaged(),
        "loss_percent": round2(tick.loss_percent()),
        "streams": tick.streams.iter().map(|s| json!({
            "name": s.channel,
            "packets_placed": s.packets_placed,
            "packets_lost": s.packets_lost,
            "loss_events": s.loss_events,
            "frames_completed": s.frames_completed,
            "frames_damaged": s.frames_damaged,
            "rx_received": s.rx_received,
            "rx_drops": s.rx_drops,
            "drops_bpf_kernel": s.rx_drops_bpf_kernel,
            "latency_p50_ns": s.latency_p50_ns,
            "latency_p99_ns": s.latency_p99_ns,
            "latency_max_ns": s.latency_max_ns,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    context: &RunContext,
    folder: &RunFolder,
    test: &TestDefinition,
    prepared: &[Prepared],
    measurement: &Measurement,
    verdict: &Verdict,
    sysctl: &[(String, String)],
    extra: &Value,
) {
    let mut manifest = json!({
        "schema": crate::results::MANIFEST_SCHEMA,
        "id": folder.id,
        "test": { "id": test.id, "name": test.name, "question": test.question },
        "channels": prepared.iter().map(|p| p.channel.clone()).collect::<Vec<_>>(),
        "format": prepared.first().map(|p| p.format.label()),
        "expected_packet_rate": prepared.first().map(|p| p.format.expected_packet_rate()),
        "started": crate::clock::iso8601(),
        "duration_seconds": round2(measurement.elapsed.as_secs_f64()),
        "receive_path": measurement.receive_path,
        "receive_path_note": measurement.receive_path_note,
        "rx_thread": rx_thread_json(measurement),
        "environment": crate::results::environment(&context.interface, sysctl),
        "verdict": {
            "outcome": verdict.outcome.as_str(),
            "headline": verdict.headline,
            "explanation": verdict.explanation,
            "loss_percent": round2(verdict.loss_percent),
            "packets_received": verdict.packets_received,
            "packets_lost": verdict.packets_lost,
            "frames_completed": verdict.frames_completed,
            "frames_assembled": verdict.frames_assembled,
            "layers": verdict.layers.iter().map(|l| json!({
                "name": l.name, "value": l.value, "note": l.note,
            })).collect::<Vec<_>>(),
        },
        "streams": measurement.streams.iter().map(|s| json!({
            "channel": s.channel,
            "packets_placed": s.packets_placed,
            "packets_lost": s.packets_lost,
            "loss_events": s.loss_events,
            "loss_percent": round2(s.loss_percent()),
            "frames_completed": s.frames_completed,
            "frames_damaged": s.frames_damaged,
            "rx_received": s.rx_received,
            "rx_drops": s.rx_drops,
            "drops_bpf_kernel": s.rx_drops_bpf_kernel,
            "latency_p50_ns": s.latency_p50_ns,
            "latency_p99_ns": s.latency_p99_ns,
            "latency_max_ns": s.latency_max_ns,
        })).collect::<Vec<_>>(),
    });
    if let (Some(manifest), Some(extra)) = (manifest.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            manifest.insert(key.clone(), value.clone());
        }
    }
    let _ = folder.write_manifest(&manifest);
}

/// What the RX thread did with its time, for the artifact.
///
/// M4-08 had to read this from `ps` and could not put it in a run folder;
/// a reservation is sized from it (ADR 0009 clause 2), so a run that does
/// not record it cannot be used as the evidence for one. `null` when the
/// run had no single shared RX thread to describe.
fn rx_thread_json(measurement: &Measurement) -> Value {
    let Some(l) = measurement.rx_loop else {
        return Value::Null;
    };
    let elapsed = measurement.elapsed;
    json!({
        "reservation": measurement.rx_thread_policy.map(|p| json!({
            "period_ns": p.period_ns,
            "computation_ns": p.computation_ns,
            "constraint_ns": p.constraint_ns,
        })),
        "cpu_duty_cycle": l.cpu_duty_cycle(elapsed).map(round4),
        "system_share": l.system_share().map(round4),
        "cpu_user_ns": l.cpu_user_ns,
        "cpu_system_ns": l.cpu_system_ns,
        "busy_duty_cycle": l.duty_cycle(elapsed).map(round4),
        "busy_ns": l.busy_ns,
        "wait_ns": l.wait_ns,
        "off_cpu_ns": l.off_cpu_ns(elapsed),
        "polls": l.waits,
        "reads": l.reads,
        "packets_read": l.packets_read,
        "syscalls_per_packet": l.syscalls_per_packet().map(round4),
        "read_batch_mean": l.mean_batch().map(round2),
        "read_batch_max": l.batch_max,
        "batch_age_mean_ns": l.mean_batch_age_ns(),
        "batch_age_max_ns": l.batch_age_ns_max,
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Sleeps, unless the run is being stopped.
fn wait(handle: &Arc<RunHandle>, how_long: Duration) -> Step<()> {
    let deadline = std::time::Instant::now() + how_long;
    while std::time::Instant::now() < deadline {
        check_stop(handle)?;
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn wait_for_confirmation(handle: &Arc<RunHandle>) -> Step<()> {
    loop {
        check_stop(handle)?;
        if handle.take_confirmation() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn check_stop(handle: &Arc<RunHandle>) -> Step<()> {
    if handle.stopping() {
        Err(Halt::Stopped)
    } else {
        Ok(())
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars.collect();
            let mut out = first.to_uppercase().to_string();
            out.push_str(&rest);
            if !out.ends_with('.') {
                out.push('.');
            }
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measure::StreamTally;

    fn tick(elapsed_ms: u64, placed: u64, lost: u64) -> Tick {
        Tick {
            elapsed: Duration::from_millis(elapsed_ms),
            streams: vec![StreamTally {
                channel: "SDI 1".into(),
                packets_placed: placed,
                packets_lost: lost,
                loss_events: 1,
                frames_completed: 300,
                frames_damaged: 0,
                rx_received: placed,
                rx_drops: 0,
                rx_drops_bpf_kernel: 0,
                latency_p50_ns: Some(8_000_000),
                latency_p99_ns: Some(19_100_000),
                latency_max_ns: Some(21_000_000),
            }],
        }
    }

    #[test]
    fn a_tick_line_keeps_the_field_names_the_archives_use() {
        let line = tick_json(&tick(5000, 99_000, 1_000));
        let value: Value = serde_json::from_str(&line).unwrap();
        // The names probe live --json wrote, which every run under
        // fixtures/validation/ is stored with.
        assert_eq!(value["elapsed_ms"], 5000);
        assert_eq!(value["packets_placed"], 99_000);
        assert_eq!(value["packets_lost"], 1_000);
        assert_eq!(value["frames_completed"], 300);
        assert_eq!(value["loss_percent"], 1.0);
        // Per-stream detail alongside, for the multi-stream test.
        assert_eq!(value["streams"][0]["name"], "SDI 1");
        assert_eq!(value["streams"][0]["latency_p99_ns"], 19_100_000);
    }

    #[test]
    fn the_sweep_writes_commands_a_person_can_paste_and_undo() {
        let apply = sudo_command(&[("net.link.generic.system.rcvq_maxlen".into(), "4096".into())]);
        assert_eq!(
            apply,
            "sudo sysctl -w net.link.generic.system.rcvq_maxlen=4096"
        );
        let restore = sudo_command(&[
            ("net.link.generic.system.rcvq_maxlen".into(), "256".into()),
            ("net.link.generic.system.rxpoll".into(), "1".into()),
        ]);
        assert_eq!(
            restore,
            "sudo sysctl -w net.link.generic.system.rcvq_maxlen=256 net.link.generic.system.rxpoll=1"
        );
    }

    #[test]
    fn a_stopped_run_never_gets_stuck_waiting_for_a_person() {
        let handle = Arc::new(RunHandle {
            state: Mutex::new(RunState::new(
                &crate::catalog::catalog()[0],
                "whatever is playing".into(),
            )),
            stop: AtomicBool::new(false),
            confirmed: AtomicBool::new(false),
        });
        let waiting = Arc::clone(&handle);
        let waiter = std::thread::spawn(move || wait_for_confirmation(&waiting).is_err());
        std::thread::sleep(Duration::from_millis(50));
        handle.stop();
        assert!(waiter.join().unwrap(), "stopping must break the wait");
    }

    #[test]
    fn confirming_a_step_is_consumed_once_not_forever() {
        let handle = Arc::new(RunHandle {
            state: Mutex::new(RunState::new(
                &crate::catalog::catalog()[3],
                "whatever is playing".into(),
            )),
            stop: AtomicBool::new(false),
            confirmed: AtomicBool::new(false),
        });
        handle.confirm();
        assert!(handle.take_confirmation());
        assert!(
            !handle.take_confirmation(),
            "one press must not satisfy the next step too"
        );
    }

    #[test]
    fn messages_from_errors_are_sentences() {
        assert_eq!(
            capitalize("cannot reach the device"),
            "Cannot reach the device."
        );
        assert_eq!(capitalize("already a sentence."), "Already a sentence.");
        assert_eq!(capitalize(""), "");
    }
}
