//! Turning what the user asked for on the command line into running
//! receiver sessions.
//!
//! All three sources — a pcap fixture, a live stream, the built-in
//! synthetic generator — end at the same place: an `Engine` with one
//! session per stream, delivering `VideoFrame`s. The viewer above this
//! module cannot tell them apart, which is the point. A replayed fixture
//! that displayed through a different path than a live stream would prove
//! nothing about the live stream.
//!
//! **One engine, however many streams.** [`start`] takes a *set* of specs
//! and gives back one [`RunningSources`]: the live ones are joined in a
//! single [`Engine::add_receivers`] call, so N streams ride one RX thread
//! and one BPF tap rather than N of each. On Darwin a tap is a cost the
//! kernel pays on every packet the interface carries, not only the ones
//! that tap wants (M4-08), so a viewer wired one-tap-per-stream measures
//! its own plumbing as much as the streams. Several *processes* still pay
//! per tap — see this tool's README section in `main.rs`.
//!
//! **The same stream twice is one stream, twice shown.** Passing the same
//! SDP for two windows is a normal thing to want — it is the multiviewer's
//! core operation — and it reaches `add_receivers` as two identical
//! configs, which binds one socket and gives each window its own consumer
//! of that one flow (V-05). Nothing here has to special-case it.
//!
//! The live-mode resolution rules here mirror `probe live`'s deliberately
//! (SDP file, or `--addr/--port/--width/--height` for the field case with
//! no SDP at hand), so the two tools take the same flags and mean the same
//! thing by them. They are a second copy rather than a shared one because
//! `probe`'s lives inside a binary crate; see this task's SESSION-NOTES.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lunalux_net::{FlowId, InterfaceSelector};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioReceiverConfig, AvSync, Engine, Receiver, ReceiverConfig, RtcpReceiverConfig,
    SessionStatsSnapshot, DEFAULT_FRAME_POOL_FRAMES, DEFAULT_FRAME_QUEUE_CAPACITY,
    DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS, DEFAULT_PACKET_QUEUE_CAPACITY,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use lunalux_pcap as pcap;
use lunalux_pcap::{Pacing, PcapReplaySource};

use crate::audio::AudioMonitor;
use crate::synthetic::{self, SyntheticSender};

/// An SDP the viewer was given, and what to call it in a message.
///
/// The *text*, not a path: an SDP reaches an operator as a file a tool
/// wrote, as a stream this machine has saved, or as something pasted out
/// of an email, and none of those should be a different code path (R-03).
/// `what` is how a refusal names it — `stream.sdp`, `the SDP on standard
/// input`, `the saved stream "Camera 1"`.
#[derive(Debug, Clone)]
pub struct SdpInput {
    pub what: String,
    pub text: String,
}

impl SdpInput {
    /// An SDP read from a file, named by its path.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Ok(Self {
            what: path.display().to_string(),
            text,
        })
    }
}

/// Where the viewer should get one stream's frames.
#[derive(Debug, Clone)]
pub enum SourceSpec {
    /// Replay a capture file.
    Pcap {
        path: PathBuf,
        /// SDP describing the captured stream. Defaults to the sidecar
        /// `.sdp` next to the capture, which is how the repo's fixtures are
        /// laid out (`fixtures/README.md`).
        sdp: Option<PathBuf>,
        /// Which stream in the capture, when there is more than one and no
        /// SDP says.
        addr: Option<Ipv4Addr>,
        port: Option<u16>,
        width: Option<u32>,
        height: Option<u32>,
        looping: bool,
    },
    /// Join a stream on the network.
    Live {
        sdp: Option<SdpInput>,
        addr: Option<Ipv4Addr>,
        port: Option<u16>,
        width: Option<u32>,
        height: Option<u32>,
        payload_type: Option<u8>,
        iface: Option<String>,
    },
    /// Generate a stream on loopback and receive it — live path, no
    /// hardware.
    Synthetic {
        width: u32,
        height: u32,
        fps: u32,
        /// How far the generator's clock runs from the rate it declares.
        /// Non-zero is `--drift-test`: a deliberately mismatched sender,
        /// so the clock adaptation has something real to adapt to.
        drift_ppm: f64,
    },
}

impl SourceSpec {
    /// One line naming what this source is, for a run log's header (L-01).
    ///
    /// Deliberately the *resolved* spec rather than the flags that were
    /// typed: a reader on another machine needs to know it was a live join
    /// on `en5` at 1920x1080, not that somebody wrote `--sdp cam1.sdp`.
    /// The SDP is named by where it came from, never quoted whole — the
    /// header is one line, and a paste of an SDP would swamp it.
    pub fn describe(&self) -> String {
        match self {
            SourceSpec::Pcap {
                path,
                width,
                height,
                looping,
                ..
            } => format!(
                "capture {}{}{}",
                path.display(),
                geometry(*width, *height),
                if *looping { " (looping)" } else { "" }
            ),
            SourceSpec::Live {
                sdp,
                addr,
                port,
                width,
                height,
                iface,
                ..
            } => {
                let what = match sdp {
                    Some(sdp) => sdp.what.clone(),
                    None => match (addr, port) {
                        (Some(addr), Some(port)) => format!("{addr}:{port}"),
                        (Some(addr), None) => addr.to_string(),
                        _ => "the settings file's receive location".to_string(),
                    },
                };
                format!(
                    "live {what}{}{}",
                    geometry(*width, *height),
                    match iface {
                        Some(name) => format!(" on {name}"),
                        None => String::new(),
                    }
                )
            }
            SourceSpec::Synthetic {
                width,
                height,
                fps,
                drift_ppm,
            } => format!(
                "synthetic {width}x{height}@{fps}{}",
                if *drift_ppm == 0.0 {
                    String::new()
                } else {
                    format!(" drifting {drift_ppm:+} ppm")
                }
            ),
        }
    }
}

fn geometry(width: Option<u32>, height: Option<u32>) -> String {
    match (width, height) {
        (Some(w), Some(h)) => format!(" {w}x{h}"),
        _ => String::new(),
    }
}

/// One stream that is running: the session delivering its frames, and what
/// a window needs to label it.
pub struct RunningSource {
    receiver: Receiver,
    /// The stream's declared frame rate, for the pacer's schedule until
    /// the estimator has measured a real one. `0/1` when nothing declared
    /// it (a manually-configured live stream or a capture with no SDP).
    frame_rate: Rational,
    /// One line naming what is being watched.
    description: String,
    /// The short form of the same thing, for a window title or a tile
    /// caption where a whole line does not fit.
    label: String,
    /// The engine's clock, cloned per stream so a window can reach it
    /// without reaching back through the set.
    timebase: Arc<dyn TimeBase>,
}

impl RunningSource {
    pub fn receiver(&self) -> &Receiver {
        &self.receiver
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// A short name for this stream — the SDP's session name, the capture's
    /// file name, or the address it is being received on.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn stats(&self) -> SessionStatsSnapshot {
        self.receiver.stats()
    }

    /// The rate the stream's description declared.
    pub fn frame_rate(&self) -> Rational {
        self.frame_rate
    }

    /// The engine's clock — the same one frame arrivals are stamped with,
    /// which is what makes it the only clock a display pacer may schedule
    /// against. Every stream in a set shares it, which is what makes
    /// frames from different streams comparable.
    pub fn timebase(&self) -> &Arc<dyn TimeBase> {
        &self.timebase
    }
}

/// Every stream the viewer is showing, and the one engine behind them.
///
/// The engine is owned here rather than per stream because that is the
/// whole point: one engine, one shared RX thread, one tap. Dropping the
/// set stops everything.
pub struct RunningSources {
    engine: Engine,
    streams: Vec<RunningSource>,
    /// The one stream whose audio is going to the speakers, if any.
    ///
    /// **One, not all.** A machine has one pair of speakers, and a
    /// multiviewer showing four streams cannot play four soundtracks at
    /// once without a mixer this tool has no business growing. The first
    /// stream whose description declares an `m=audio` section is the one
    /// that is heard, and the overlay names it so the choice is visible
    /// rather than mysterious.
    audio: Option<Arc<AudioMonitor>>,
    /// Kept alive: dropping these stops the generator threads. Empty
    /// unless [`SourceSpec::Synthetic`] was asked for.
    _generators: Vec<SyntheticSender>,
}

impl RunningSources {
    pub fn streams(&self) -> &[RunningSource] {
        &self.streams
    }

    /// The audio side, if any stream had one. See [`RunningSources::audio`]
    /// on why there is at most one.
    pub fn audio(&self) -> Option<&Arc<AudioMonitor>> {
        self.audio.as_ref()
    }

    pub fn len(&self) -> usize {
        self.streams.len()
    }

    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    /// One line naming everything being watched, for a window title.
    pub fn description(&self) -> String {
        match self.streams.as_slice() {
            [only] => only.description().to_string(),
            many => format!(
                "{} streams — {}",
                many.len(),
                many.iter()
                    .map(RunningSource::label)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Stop every session and wait for their threads, returning each
    /// stream's final counters in the order the streams were given.
    pub fn shutdown(mut self) -> Vec<SessionStatsSnapshot> {
        let finals: Vec<SessionStatsSnapshot> = self
            .streams
            .iter()
            .map(|stream| {
                self.engine
                    .stop_session(stream.receiver.id())
                    .unwrap_or_else(|| stream.receiver.stats())
            })
            .collect();
        self.engine.shutdown();
        finals
    }
}

/// Everything one spec needs before any thread is started, so that every
/// failure a human can fix is reported before the first socket is bound.
enum Prepared {
    /// A live or synthetic stream: a config wanting a socket, which is
    /// what [`Engine::add_receivers`] takes a whole set of.
    Socket { config: ReceiverConfig },
    /// A replayed capture: no socket, so it cannot share a tap with
    /// anything and is added on its own.
    Replay {
        config: ReceiverConfig,
        packets: Vec<pcap::CapturedPacket>,
        looping: bool,
    },
}

/// Start every session `specs` describes, sharing one engine — and, for
/// the live ones, one RX thread and one tap.
///
/// Every failure a human can fix (no such file, unreadable capture,
/// geometry nobody declared, a group the interface refuses) comes back
/// here as a message naming what to do about it, before any thread is
/// spawned.
pub fn start(specs: &[SourceSpec]) -> Result<RunningSources, String> {
    if specs.is_empty() {
        return Err("nothing to show: no source was given".to_string());
    }

    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock));
    let mut generators = Vec::new();
    let mut prepared = Vec::with_capacity(specs.len());
    let mut labels = Vec::with_capacity(specs.len());
    let mut descriptions = Vec::with_capacity(specs.len());

    // At most one stream's audio reaches the speakers — see
    // `RunningSources::audio` — so this holds the first that offers any.
    let mut audio_side: Option<(usize, AudioSide)> = None;

    for spec in specs {
        let (one, label, description) = match spec {
            SourceSpec::Pcap {
                path,
                sdp,
                addr,
                port,
                width,
                height,
                looping,
            } => prepare_pcap(
                path,
                sdp.as_deref(),
                *addr,
                *port,
                *width,
                *height,
                *looping,
            )?,
            SourceSpec::Live {
                sdp,
                addr,
                port,
                width,
                height,
                payload_type,
                iface,
            } => {
                let (one, label, description, audio) = prepare_live(
                    sdp.as_ref(),
                    *addr,
                    *port,
                    *width,
                    *height,
                    *payload_type,
                    iface.as_deref(),
                )?;
                if let Some(audio) = audio {
                    if audio_side.is_none() {
                        audio_side = Some((prepared.len(), audio));
                    } else {
                        lunalux_log::say!(
                            "viewer-dev: {label} also carries audio; only the first stream's \
                             audio is played"
                        );
                    }
                }
                (one, label, description)
            }
            SourceSpec::Synthetic {
                width,
                height,
                fps,
                drift_ppm,
            } => {
                let (generator, one, label, description) =
                    prepare_synthetic(*width, *height, *fps, *drift_ppm)?;
                generators.push(generator);
                (one, label, description)
            }
        };
        prepared.push(one);
        labels.push(label);
        descriptions.push(description);
    }

    // Every socket-backed stream in one `add_receivers` call: one RX
    // thread, one tap, N flows demuxed in userspace. Doing this in a loop
    // instead would be the very shape M4-08 measured at 37.6% loss.
    let socket_indices: Vec<usize> = prepared
        .iter()
        .enumerate()
        .filter(|(_, one)| matches!(one, Prepared::Socket { .. }))
        .map(|(index, _)| index)
        .collect();

    let mut streams: Vec<Option<RunningSource>> = (0..prepared.len()).map(|_| None).collect();

    if !socket_indices.is_empty() {
        let configs: Vec<ReceiverConfig> = socket_indices
            .iter()
            .map(|index| match &prepared[*index] {
                Prepared::Socket { config } => config.clone(),
                Prepared::Replay { .. } => unreachable!("filtered to socket-backed streams"),
            })
            .collect();
        let frame_rates: Vec<Rational> = configs.iter().map(|c| c.frame_rate).collect();
        let joined = engine.add_receivers(configs).map_err(|e| {
            format!(
                "joining {}: {e}",
                socket_indices
                    .iter()
                    .map(|index| labels[*index].as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        for ((index, receiver), frame_rate) in socket_indices.iter().zip(joined).zip(frame_rates) {
            streams[*index] = Some(RunningSource {
                receiver,
                frame_rate,
                description: descriptions[*index].clone(),
                label: labels[*index].clone(),
                timebase: Arc::clone(&clock),
            });
        }
    }

    for (index, one) in prepared.into_iter().enumerate() {
        let Prepared::Replay {
            config,
            packets,
            looping,
        } = one
        else {
            continue;
        };
        let frame_rate = config.frame_rate;
        let source = PcapReplaySource::new(
            Arc::new(packets),
            Arc::clone(&clock),
            Pacing::Captured,
            looping,
            FlowId(0),
        );
        let receiver = engine
            .add_receiver_with_source(config, source, FlowId(0))
            .map_err(|e| format!("{}: {e}", labels[index]))?;
        streams[index] = Some(RunningSource {
            receiver,
            frame_rate,
            description: descriptions[index].clone(),
            label: labels[index].clone(),
            timebase: Arc::clone(&clock),
        });
    }

    let streams: Vec<RunningSource> = streams
        .into_iter()
        .map(|stream| stream.expect("every spec was either socket-backed or a replay"))
        .collect();

    // Started last, after every picture is running: a sound device that
    // will not open must not be the reason a viewer shows nothing.
    let audio = audio_side.and_then(|(index, side)| {
        start_audio(&mut engine, index, streams[index].label().to_string(), side)
    });

    Ok(RunningSources {
        engine,
        streams,
        audio,
        _generators: generators,
    })
}

/// Open the audio session (and the RTCP reader, if the description named
/// control ports) and hand them to an [`AudioMonitor`].
///
/// Every failure here is reported and swallowed. The viewer's job is the
/// picture; audio that cannot be received is a line in the log and a
/// missing readout, never a refusal to start.
fn start_audio(
    engine: &mut Engine,
    index: usize,
    label: String,
    side: AudioSide,
) -> Option<Arc<AudioMonitor>> {
    let audio = match engine.add_audio_receiver(side.config) {
        Ok(audio) => audio,
        Err(e) => {
            lunalux_log::say!("viewer-dev: {label}: the audio essence would not start: {e}");
            return None;
        }
    };
    let rtcp = side.rtcp.and_then(|config| {
        match engine.add_rtcp_receiver(config) {
            Ok(rtcp) => Some(rtcp),
            Err(e) => {
                // Without Sender Reports the skew measurement falls back to
                // the declared `mediaclk`, or says why it cannot — which is
                // `AvSync`'s business, not a reason to stop.
                lunalux_log::say!("viewer-dev: {label}: the RTCP ports would not open: {e}");
                None
            }
        }
    });
    lunalux_log::say!("viewer-dev: {label}: playing {}", audio.format());
    Some(AudioMonitor::start(index, label, audio, rtcp, side.sync))
}

#[allow(clippy::too_many_arguments)]
fn prepare_pcap(
    path: &Path,
    sdp: Option<&Path>,
    addr: Option<Ipv4Addr>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    looping: bool,
) -> Result<(Prepared, String, String), String> {
    let data = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;

    // A fixture's geometry and address are in its sidecar SDP; using it by
    // default is what makes `viewer-dev fixtures/<name>.pcap` work with no
    // other flags.
    let sidecar = path.with_extension("sdp");
    let sdp_path = sdp.or_else(|| sidecar.exists().then_some(sidecar.as_path()));

    let mut config = match sdp_path {
        Some(sdp_path) => config_from_sdp(&SdpInput::from_file(sdp_path)?)?,
        None => {
            let (addr, port) = match (addr, port) {
                (Some(addr), Some(port)) => (addr, port),
                _ => busiest_stream(&data, path)?,
            };
            let (width, height) = match (width, height) {
                (Some(w), Some(h)) => (w, h),
                _ => {
                    return Err(format!(
                        "{}: no sidecar {} and no --sdp, so the geometry is unknown — pass \
                         --width and --height",
                        path.display(),
                        sidecar
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| ".sdp".into())
                    ))
                }
            };
            manual_config(addr, port, width, height)
        }
    };
    // Explicit flags override the SDP, so an SDP with the wrong geometry is
    // a nuisance rather than a wall.
    if let (Some(addr), Some(port)) = (addr, port) {
        config.bind = SocketAddrV4::new(addr, port);
    }
    if let Some(width) = width {
        config.width = width;
    }
    if let Some(height) = height {
        config.height = height;
    }

    let packets = pcap::read_udp_stream(&data, *config.bind.ip(), config.bind.port())
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    if packets.is_empty() {
        let others = pcap::destinations(&data)
            .map(|d| {
                d.iter()
                    .take(5)
                    .map(|((ip, port), n)| format!("{ip}:{port} ({n} packets)"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        return Err(format!(
            "{}: no packets addressed to {} in this capture{}",
            path.display(),
            config.bind,
            if others.is_empty() {
                String::new()
            } else {
                format!(" — it carries {others}")
            }
        ));
    }

    let label = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let description = format!(
        "{label} — {} packets, {}x{}{}",
        packets.len(),
        config.width,
        config.height,
        if looping { ", looping" } else { "" }
    );

    Ok((
        Prepared::Replay {
            config,
            packets,
            looping,
        },
        label,
        description,
    ))
}

/// The second essence of one live stream, when its description declares
/// one: what to receive, where its control ports are, and the measurement
/// that pairs it with the picture.
struct AudioSide {
    config: AudioReceiverConfig,
    rtcp: Option<RtcpReceiverConfig>,
    sync: AvSync,
}

/// Read the audio essence out of a description, or find there is none.
///
/// A description with one `m=` section, or one this engine cannot receive
/// the audio of, is not an error here: the picture is what the viewer is
/// for, and a refusal to show it because the *sound* was undescribable
/// would be the wrong trade. What goes wrong is said and then set aside.
fn audio_side_of(
    sdp: &lunalux_sdp::model::StreamDescription,
    iface: Option<&str>,
) -> Option<AudioSide> {
    let has_audio = sdp
        .media
        .iter()
        .any(|m| m.media_type == lunalux_sdp::model::MediaType::Audio && m.port != 0);
    if !has_audio {
        return None;
    }
    let mut config = match AudioReceiverConfig::from_stream_description(sdp) {
        Ok(config) => config,
        Err(e) => {
            lunalux_log::say!("viewer-dev: the audio essence is not receivable: {e}");
            return None;
        }
    };
    let mut rtcp = match RtcpReceiverConfig::from_stream_description(sdp) {
        Ok(rtcp) => rtcp,
        Err(e) => {
            lunalux_log::say!("viewer-dev: the RTCP ports are not readable: {e}");
            None
        }
    };
    if let Some(name) = iface {
        config = config.with_interface(InterfaceSelector::Name(name.to_string()));
        rtcp = rtcp.map(|c| c.with_interface(InterfaceSelector::Name(name.to_string())));
    }
    let sync = AvSync::from_stream_description(sdp)?;
    Some(AudioSide { config, rtcp, sync })
}

fn prepare_live(
    sdp: Option<&SdpInput>,
    addr: Option<Ipv4Addr>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    payload_type: Option<u8>,
    iface: Option<&str>,
) -> Result<(Prepared, String, String, Option<AudioSide>), String> {
    let mut audio = None;
    let mut config = match sdp {
        Some(sdp) => {
            let parsed =
                lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
            audio = audio_side_of(&parsed.description, iface);
            config_from_sdp(sdp)?
        }
        None => {
            // These read as `viewer-dev: <message>` once `main` prefixes
            // them, so they carry no prefix of their own.
            let addr = addr.ok_or(
                "give an SDP file, a pcap, or --addr/--port/--width/--height for manual live \
                 mode",
            )?;
            let port = port.ok_or("--addr needs --port")?;
            let width = width.ok_or("manual live mode needs --width")?;
            let height = height.ok_or("manual live mode needs --height")?;
            manual_config(addr, port, width, height)
        }
    };
    if let Some(name) = iface {
        config = config.with_interface(InterfaceSelector::Name(name.to_string()));
    }
    if payload_type.is_some() {
        config = config.with_payload_type(payload_type);
    }
    if let Some(width) = width {
        config.width = width;
    }
    if let Some(height) = height {
        config.height = height;
    }

    let label = config.name.clone();
    let description = format!(
        "{label} — live {} {}x{}",
        config.bind, config.width, config.height
    );
    Ok((Prepared::Socket { config }, label, description, audio))
}

fn prepare_synthetic(
    width: u32,
    height: u32,
    fps: u32,
    drift_ppm: f64,
) -> Result<(SyntheticSender, Prepared, String, String), String> {
    // The receiving port has to be free *before* the generator starts
    // aiming at it, and the session is what binds it.
    let port = synthetic::free_port().map_err(|e| format!("finding a free UDP port: {e}"))?;
    let generator = SyntheticSender::spawn(port, width, height, fps, drift_ppm)
        .map_err(|e| format!("starting the synthetic sender: {e}"))?;

    let parsed = lunalux_sdp::parse(&generator.sdp())
        .map_err(|e| format!("the generated SDP did not parse: {e}"))?;
    let config = ReceiverConfig::from_stream_description(&parsed.description)
        .map_err(|e| format!("the generated stream is not receivable: {e}"))?;

    let drift = if drift_ppm == 0.0 {
        String::new()
    } else {
        format!(" — sender clock {drift_ppm:+.0} ppm (drift test)")
    };
    let label = format!("synthetic :{port}");
    let description =
        format!("synthetic {width}x{height}@{fps} — loopback 127.0.0.1:{port}{drift}");

    Ok((generator, Prepared::Socket { config }, label, description))
}

fn config_from_sdp(sdp: &SdpInput) -> Result<ReceiverConfig, String> {
    let outcome =
        lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
    // The parser has produced these since M1-03 and nothing has ever put
    // one in front of a person (R-03): they are what explains a stream
    // that "should work" and does not.
    for warning in &outcome.warnings {
        lunalux_log::say!("viewer-dev: {}: {warning}", sdp.what);
    }
    ReceiverConfig::from_stream_description(&outcome.description)
        .map_err(|e| format!("{}: {e}", sdp.what))
}

/// The stream that most of the capture's packets went to — the right guess
/// when a capture holds one essence plus some PTP and ARP chatter.
fn busiest_stream(data: &[u8], path: &Path) -> Result<(Ipv4Addr, u16), String> {
    let found = pcap::destinations(data).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let (busiest, _) = found
        .first()
        .ok_or_else(|| format!("{}: no IPv4/UDP packets at all", path.display()))?;
    Ok(*busiest)
}

/// A `ReceiverConfig` built from address and geometry alone, for a capture
/// or a field case with no SDP.
///
/// Colorimetry and frame rate are unknowable without one, and this does not
/// guess: colorimetry is [`Colorimetry::Unspecified`] (per frame-model.md
/// it never changes a transported byte, and the display path treats
/// unspecified as BT.709 with that stated on the overlay) and the frame
/// rate stays 0/1, which is reporting-only anyway — the wire's timestamps
/// are the authority.
fn manual_config(addr: Ipv4Addr, port: u16, width: u32, height: u32) -> ReceiverConfig {
    ReceiverConfig {
        name: format!("{addr}:{port}"),
        bind: SocketAddrV4::new(addr, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        payload_type: None,
        format: VideoFormat::ycbcr422_10(Colorimetry::Unspecified),
        width,
        height,
        frame_rate: Rational::new(0, 1),
        frame_pool_frames: DEFAULT_FRAME_POOL_FRAMES,
        frame_queue_capacity: DEFAULT_FRAME_QUEUE_CAPACITY,
        packet_pool_buffers: DEFAULT_PACKET_POOL_BUFFERS,
        packet_buffer_bytes: DEFAULT_PACKET_BUFFER_BYTES,
        packet_queue_capacity: DEFAULT_PACKET_QUEUE_CAPACITY,
    }
}
