//! Turning what the user asked for on the command line into a running
//! receiver session.
//!
//! All three sources — a pcap fixture, a live stream, the built-in
//! synthetic generator — end at the same place: an `Engine` with one
//! session, delivering `VideoFrame`s. The viewer above this module cannot
//! tell them apart, which is the point. A replayed fixture that displayed
//! through a different path than a live stream would prove nothing about
//! the live stream.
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
    Engine, Receiver, ReceiverConfig, SessionStatsSnapshot, DEFAULT_FRAME_POOL_FRAMES,
    DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS,
    DEFAULT_PACKET_QUEUE_CAPACITY,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use lunalux_pcap as pcap;
use lunalux_pcap::{Pacing, PcapReplaySource};

use crate::synthetic::{self, SyntheticSender};

/// Where the viewer should get its frames.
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
        sdp: Option<PathBuf>,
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

/// A session that is running, plus whatever has to stay alive for it to
/// keep running.
pub struct RunningSource {
    engine: Engine,
    receiver: Receiver,
    /// The stream's declared frame rate, for the pacer's schedule until
    /// the estimator has measured a real one. `0/1` when nothing declared
    /// it (a manually-configured live stream or a capture with no SDP).
    frame_rate: Rational,
    /// One line naming what is being watched, for the window title.
    description: String,
    /// Kept alive: dropping it stops the generator thread. Only `Some` for
    /// [`SourceSpec::Synthetic`].
    _generator: Option<SyntheticSender>,
}

impl RunningSource {
    pub fn receiver(&self) -> &Receiver {
        &self.receiver
    }

    pub fn description(&self) -> &str {
        &self.description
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
    /// against.
    pub fn timebase(&self) -> &Arc<dyn TimeBase> {
        self.engine.timebase()
    }

    /// Stop the session and wait for its thread, returning its final
    /// counters — the numbers worth printing when the window closes.
    pub fn shutdown(mut self) -> SessionStatsSnapshot {
        let final_stats = self
            .engine
            .stop_session(self.receiver.id())
            .unwrap_or_else(|| self.receiver.stats());
        self.engine.shutdown();
        final_stats
    }
}

/// Start the session `spec` describes. Every failure a human can fix (no
/// such file, unreadable capture, geometry nobody declared, a group the
/// interface refuses) comes back here as a message naming what to do about
/// it.
pub fn start(spec: &SourceSpec) -> Result<RunningSource, String> {
    match spec {
        SourceSpec::Pcap {
            path,
            sdp,
            addr,
            port,
            width,
            height,
            looping,
        } => start_pcap(
            path,
            sdp.as_deref(),
            *addr,
            *port,
            *width,
            *height,
            *looping,
        ),
        SourceSpec::Live {
            sdp,
            addr,
            port,
            width,
            height,
            payload_type,
            iface,
        } => start_live(
            sdp.as_deref(),
            *addr,
            *port,
            *width,
            *height,
            *payload_type,
            iface.as_deref(),
        ),
        SourceSpec::Synthetic {
            width,
            height,
            fps,
            drift_ppm,
        } => start_synthetic(*width, *height, *fps, *drift_ppm),
    }
}

#[allow(clippy::too_many_arguments)]
fn start_pcap(
    path: &Path,
    sdp: Option<&Path>,
    addr: Option<Ipv4Addr>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    looping: bool,
) -> Result<RunningSource, String> {
    let data = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;

    // A fixture's geometry and address are in its sidecar SDP; using it by
    // default is what makes `viewer-dev fixtures/<name>.pcap` work with no
    // other flags.
    let sidecar = path.with_extension("sdp");
    let sdp_path = sdp.or_else(|| sidecar.exists().then_some(sidecar.as_path()));

    let mut config = match sdp_path {
        Some(sdp_path) => config_from_sdp(sdp_path)?,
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

    let description = format!(
        "{} — {} packets, {}x{}{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        packets.len(),
        config.width,
        config.height,
        if looping { ", looping" } else { "" }
    );

    let frame_rate = config.frame_rate;
    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock));
    let source = PcapReplaySource::new(
        Arc::new(packets),
        clock,
        Pacing::Captured,
        looping,
        FlowId(0),
    );
    let receiver = engine
        .add_receiver_with_source(config, source, FlowId(0))
        .map_err(|e| e.to_string())?;

    Ok(RunningSource {
        engine,
        receiver,
        frame_rate,
        description,
        _generator: None,
    })
}

fn start_live(
    sdp: Option<&Path>,
    addr: Option<Ipv4Addr>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    payload_type: Option<u8>,
    iface: Option<&str>,
) -> Result<RunningSource, String> {
    let mut config = match sdp {
        Some(path) => config_from_sdp(path)?,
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

    let description = format!(
        "{} — live {} {}x{}",
        config.name, config.bind, config.width, config.height
    );

    let frame_rate = config.frame_rate;
    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(clock);
    let receiver = engine.add_receiver(config).map_err(|e| e.to_string())?;

    Ok(RunningSource {
        engine,
        receiver,
        frame_rate,
        description,
        _generator: None,
    })
}

fn start_synthetic(
    width: u32,
    height: u32,
    fps: u32,
    drift_ppm: f64,
) -> Result<RunningSource, String> {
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
    let description =
        format!("synthetic {width}x{height}@{fps} — loopback 127.0.0.1:{port}{drift}");

    let frame_rate = config.frame_rate;
    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(clock);
    let receiver = engine.add_receiver(config).map_err(|e| e.to_string())?;

    Ok(RunningSource {
        engine,
        receiver,
        frame_rate,
        description,
        _generator: Some(generator),
    })
}

fn config_from_sdp(path: &Path) -> Result<ReceiverConfig, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let outcome =
        lunalux_sdp::parse(&text).map_err(|e| format!("parsing {}: {e}", path.display()))?;
    ReceiverConfig::from_stream_description(&outcome.description)
        .map_err(|e| format!("{}: {e}", path.display()))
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
