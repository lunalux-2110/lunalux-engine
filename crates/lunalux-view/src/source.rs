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
//! **A compressed stream is one of the live ones** (MV-05). A -22 tile
//! joins that same thread as a flow, so a mixed wall — raw tiles and
//! compressed tiles side by side — is still one RX thread and one tap, and
//! a compressed tile can be patched onto a running wall like any other.
//! MV-02 gave a compressed session its own socket and wrote down the cost;
//! [`RunningSource::flow`] and [`RunningSources::rx_thread_count`] are how a
//! test says it is no longer paid.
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
use std::sync::{Arc, Mutex};

use lunalux_net::{FlowId, InterfaceSelector};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioReceiverConfig, AvSync, CodedReceiver, CodedReceiverConfig, ConsumerFrames, Engine,
    FrameReceiver, GpuVideoFrame, Receiver, ReceiverConfig, RtcpReceiverConfig, RxGroup, SessionId,
    SessionStatsSnapshot, StreamError, DEFAULT_FRAME_POOL_FRAMES, DEFAULT_FRAME_QUEUE_CAPACITY,
    DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS, DEFAULT_PACKET_QUEUE_CAPACITY,
    MAX_DECLARED_PACKET_BUFFER_BYTES,
};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use lunalux_pcap as pcap;
use lunalux_pcap::{Pacing, PcapReplaySource};

use crate::audio::AudioMonitor;
use crate::synthetic::{self, SyntheticSender};
use crate::viewstats::PictureLedger;

/// An SDP the viewer was given, and what to call it in a message.
///
/// The *text*, not a path: an SDP reaches an operator as a file a tool
/// wrote, as a stream this machine has saved, or as something pasted out
/// of an email, and none of those should be a different code path (R-03).
/// `what` is how a refusal names it — `stream.sdp`, `the SDP on standard
/// input`, `the saved stream "Camera 1"`.
#[derive(Debug, Clone, PartialEq)]
pub struct SdpInput {
    pub what: String,
    pub text: String,
    /// What the network calls the stream, when whoever routed it knew:
    /// the sender's node and label as NMOS discovery names them
    /// (`BMD Unit A · SDI 1`), which is what a tile's UMD says in place of
    /// a third-party sender's bare `s=` (MV-18). `None` for an SDP handed
    /// over by itself.
    pub name: Option<String>,
}

impl SdpInput {
    /// An SDP read from a file, named by its path.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Ok(Self {
            what: path.display().to_string(),
            text,
            name: None,
        })
    }
}

/// Where the viewer should get one stream's frames.
///
/// `PartialEq` since MV-03: a patch compares what a tile is showing with
/// what it should show, and equal specs mean the running session can stay
/// exactly as it is rather than being torn down and rebuilt identically.
#[derive(Debug, Clone, PartialEq)]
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
        /// Where to find codec plugins, for a **compressed** stream
        /// (MV-02). `None` is the operator's own codec directory.
        ///
        /// Nothing here chooses compression: the *stream* says what it
        /// is. An SDP whose `a=rtpmap` names an encoding that needs a
        /// codec (`video/pyrowave`) gets a compressed session; `raw` gets
        /// the uncompressed one this viewer has always opened. A window
        /// that had to be told which kind of stream it was about to
        /// receive would be a window an operator could point at the wrong
        /// thing.
        codec_dir: Option<PathBuf>,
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
/// Where one stream's frames come from.
///
/// **What comes out of either is the same `VideoFrame`**, and that is
/// C-05's interpretation 1 paying off here: the coded session decodes into
/// planar samples and packs at its own edge, so `VideoFrame` keeps meaning
/// exactly what it means on the uncompressed path. Everything downstream
/// of this enum — the pacer, the upload, the unpack shader, the window —
/// is untouched by compression and does not know which arm it is looking
/// at.
enum Feed {
    Raw(Box<Receiver>),
    Coded(Box<CodedReceiver>),
}

pub struct RunningSource {
    feed: Feed,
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
    /// What this tile was asked for, so a patch can tell "the same stream
    /// is still wanted here" from "a different one is" without comparing
    /// pictures (MV-03). Two tiles showing the same source have equal
    /// specs and are two consumers of one flow, which is V-05's shape and
    /// is why this is a *match* rather than an identity.
    spec: SourceSpec,
    /// A synthetic tile's generator, kept alive exactly as long as the
    /// tile is. Per stream rather than per set since MV-03: a patch that
    /// removes a synthetic tile must stop its generator, and a set-wide
    /// list would have kept it running until the whole wall closed.
    _generator: Option<SyntheticSender>,
    /// Whether this stream joined the set's **large-packet group** rather
    /// than its first one (TR-10), so a patch gives its slot back to the
    /// group it took it from.
    on_large_group: bool,
    /// What this stream's picture did on screen (TOOL-09): written by the
    /// render thread, read for the receiver's report.
    picture: PictureLedger,
}

impl RunningSource {
    /// Each time this stream's picture went black, as the screen judged
    /// it (MV-23) — what the receiver's report carries to Events.
    pub fn picture(&self) -> &PictureLedger {
        &self.picture
    }

    /// The uncompressed receiver, or `None` for a compressed stream.
    ///
    /// Narrower than it looks: everything the window needs is on
    /// [`frames`](Self::frames), [`drain`](Self::drain) and
    /// [`link`](Self::link), which answer for both kinds. This is for a
    /// caller that genuinely wants the -20 session itself.
    /// What this tile was asked to show.
    pub fn spec(&self) -> &SourceSpec {
        &self.spec
    }

    /// Whether this stream can run out on its own: a capture replayed
    /// once. Nothing else ever ends by itself — a live join waits for its
    /// sender however long it is gone, and a synthetic generator runs
    /// until it is stopped — so a live stream that stops delivering is a
    /// picture to show NO SIGNAL for, never a run that is over (V-05).
    pub(crate) fn ends_on_its_own(&self) -> bool {
        matches!(self.spec, SourceSpec::Pcap { looping: false, .. })
    }

    pub fn receiver(&self) -> Option<&Receiver> {
        match &self.feed {
            Feed::Raw(receiver) => Some(receiver),
            Feed::Coded(_) => None,
        }
    }

    /// The frames this stream is delivering. The same queue and the same
    /// `VideoFrame` either way.
    ///
    /// Empty for a compressed stream whose frames arrive on the GPU instead
    /// — see [`gpu_frames`](Self::gpu_frames).
    pub fn frames(&self) -> &lunalux_stream::FrameReceiver {
        match &self.feed {
            Feed::Raw(receiver) => receiver.frames(),
            Feed::Coded(receiver) => receiver.frames(),
        }
    }

    /// The decoded frames as GPU planes, for a compressed stream this
    /// window took that way (LX-09 on Linux, V-06 on macOS); `None`
    /// otherwise, when [`frames`](Self::frames) carries everything.
    pub fn gpu_frames(&self) -> Option<&FrameReceiver<GpuVideoFrame>> {
        match &self.feed {
            Feed::Raw(_) => None,
            Feed::Coded(receiver) => receiver.gpu_frames(),
        }
    }

    /// Whether this stream arrives compressed.
    pub fn is_coded(&self) -> bool {
        matches!(self.feed, Feed::Coded(_))
    }

    /// How long since a packet arrived, for the no-signal card.
    ///
    /// `None` on a compressed stream: the coded session keeps no drain
    /// meter, and inventing one from its frame counter would be a
    /// different measurement wearing the same name. A compressed tile
    /// therefore shows no "last packet" line rather than a made-up one.
    pub fn drain(&self) -> Option<lunalux_stream::DrainSnapshot> {
        match &self.feed {
            Feed::Raw(receiver) => Some(receiver.drain()),
            Feed::Coded(_) => None,
        }
    }

    /// What has happened to the interface this stream arrives on (V-03).
    ///
    /// **Both kinds answer since C-07.** A compressed session used to
    /// return `None` here — the `RxFlow` its join returned carried the
    /// link exactly as a raw one does, and `join_coded_receiver` simply
    /// dropped it — so on a mixed wall one tile could say "cable gone"
    /// while its neighbour on the same cable said nothing, which reads as
    /// a bug in the tool rather than as news about the cable.
    ///
    /// Still `None` for a stream that named no interface and for a
    /// replayed capture, on either path: neither has an interface whose
    /// return could be noticed.
    pub fn link(&self) -> Option<lunalux_net::RxLinkSnapshot> {
        match &self.feed {
            Feed::Raw(receiver) => receiver.link(),
            Feed::Coded(receiver) => receiver.link(),
        }
    }

    /// A compressed stream's own counters — decode and pack milliseconds,
    /// coded units, the numbers [`stats`](Self::stats) has no field for.
    pub fn coded_stats(&self) -> Option<lunalux_stream::CodedSessionStatsSnapshot> {
        match &self.feed {
            Feed::Raw(_) => None,
            Feed::Coded(receiver) => Some(receiver.stats()),
        }
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// A short name for this stream — the SDP's session name, the capture's
    /// file name, or the address it is being received on.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The session counters, in the one shape every consumer of this crate
    /// already reads.
    ///
    /// A compressed session's counters are **mapped**, not invented — see
    /// [`mapped_coded_stats`], which is also what the final counters at
    /// teardown go through, so a tile reads the same either way.
    pub fn stats(&self) -> SessionStatsSnapshot {
        match &self.feed {
            Feed::Raw(receiver) => receiver.stats(),
            Feed::Coded(receiver) => mapped_coded_stats(&receiver.stats()),
        }
    }

    /// Which flow of the wall's one shared RX thread this tile reads, or
    /// `None` for a tile that is not on it — a replayed capture, or a
    /// session opened before there was a group to join.
    ///
    /// **The proof that a mixed wall is one tap** (MV-05): every tile,
    /// compressed or raw, naming a flow of the same group is what that
    /// claim means. A session count would read the same whether the
    /// compressed tile shared the tap or had opened one of its own, so it
    /// cannot say this on its own.
    pub fn flow(&self) -> Option<FlowId> {
        match &self.feed {
            Feed::Raw(receiver) => receiver.flow(),
            Feed::Coded(receiver) => receiver.flow(),
        }
    }

    /// Keep one frame in `stride` (MV-20): 2 is a wall's half rate, 1
    /// every frame. The session drops the others before placement or
    /// decode, from its next frame on, with no restart.
    pub fn set_frame_stride(&self, stride: u32) {
        match &self.feed {
            Feed::Raw(receiver) => receiver.set_frame_stride(stride),
            Feed::Coded(receiver) => receiver.set_frame_stride(stride),
        }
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
/// Cloning one names the **same wall**, not a copy of it: the engine is
/// shared and so is every running session. That is what lets the patch
/// thread hold the current snapshot while the window draws from it, and
/// what makes `patch` able to hand the tiles that did not change straight
/// through.
#[derive(Clone)]
pub struct RunningSources {
    /// The engine, the growable RX thread on it, and everything whose
    /// lifetime is the *run's* rather than any one tile's — shared by
    /// every snapshot of the wall (MV-03).
    ///
    /// Before MV-03 a patch replaced this whole struct, engine and all,
    /// which is why every tile went dark for a moment and why two taps
    /// existed while it happened. Now a patch produces a new snapshot
    /// over the same `Shared`: the tiles that did not change are the same
    /// sessions, still delivering, and only the tile that was patched
    /// joins or leaves.
    shared: Arc<Shared>,
    /// **`Arc` per stream, and that is the mechanism.** A patch builds a
    /// new snapshot by cloning the handles of the tiles that stayed, so
    /// "this tile did not change" is expressed as the very same session
    /// rather than as a new one configured identically. A session ends
    /// when [`Engine::leave_receiver`] is told to end it, never merely
    /// because a snapshot was dropped.
    streams: Vec<Arc<RunningSource>>,
    /// The one stream whose audio is going to the speakers, if any.
    ///
    /// **One, not all.** A machine has one pair of speakers, and a
    /// multiviewer showing four streams cannot play four soundtracks at
    /// once without a mixer this tool has no business growing. The first
    /// stream whose description declares an `m=audio` section is the one
    /// that is heard, and the overlay names it so the choice is visible
    /// rather than mysterious.
    audio: Option<Arc<AudioMonitor>>,
    /// The engine sessions `audio` is fed by — its audio session and its
    /// RTCP reader, if any — so a window's sound can be stopped on an
    /// engine other windows share (V-06) rather than only with the whole
    /// engine.
    audio_sessions: Vec<SessionId>,
    /// The description `audio` was started from, when it came separately
    /// from the picture's — a window's routed sound (V-06) — so asking for
    /// the same sound again changes nothing.
    sound: Option<String>,
}

/// What belongs to the run rather than to any one tile.
struct Shared {
    /// Behind a mutex because a patch mutates it and a patch arrives on
    /// whatever thread the node service answered a controller on. **Never
    /// taken by the render thread**, which touches only `streams` — the
    /// hot path's no-lock rule is untouched by this, because this lock is
    /// on the control plane and is taken once per patch.
    engine: Mutex<Engine>,
    /// The shared RX thread flows join and leave, when the set was opened
    /// growable. `None` for a replay-only or single-shot set, where a
    /// patch has nothing to join.
    group: Option<RxGroup>,
    /// The second group, for streams whose packets are too large for the
    /// first (TR-10). Opened the first time one needs it.
    large: LargeFlows,
    /// The codec directories this wall has loaded, and the plugins in
    /// them.
    ///
    /// Behind a mutex and shared across snapshots because **a patch can be
    /// the first thing that needs a decoder** (MV-05): a wall opens with
    /// three raw tiles and a controller routes a compressed stream to the
    /// fourth. Loading a registry per patch would `dlopen` the same dylib
    /// again on every route of an afternoon, so a directory is loaded once
    /// and its notes are said once.
    ///
    /// It is also what keeps a decoder's library alive for as long as any
    /// tile is decoding through it — see [`CodecCache`].
    codecs: CodecCache,
}

/// Where a stream whose datagrams do not fit the set's first group goes
/// (TR-10).
///
/// A wall or a Viewer opens its group before anything is routed to it,
/// sized for standard packets, and the engine refuses a flow whose
/// datagrams would not fit its buffers rather than truncate them. So a
/// large-packet stream (ADR 0035) routed there — the uncompressed kind or
/// the compressed — used to be refused at the join, and before TR-10 a
/// compressed one was truncated instead. It joins a second group, opened
/// the first time one needs it: buffers for the largest datagram a
/// description may declare, and each slot's pool scaled to hold about
/// what a standard slot does (decision 8). One more tap on the interface,
/// not one per stream (M4-08's 37.6 %), and the standard tiles are not
/// touched.
struct LargeFlows {
    group: Mutex<Option<RxGroup>>,
    /// The interface the first group taps, which this one taps too.
    tap_interface: Option<String>,
    /// The first group's slot count: this one takes as many.
    headroom: usize,
}

impl LargeFlows {
    fn new(tap_interface: Option<String>, headroom: usize) -> LargeFlows {
        LargeFlows {
            group: Mutex::new(None),
            tap_interface,
            headroom,
        }
    }

    /// The group a flow of `buffer_bytes` joins, and whether it is this
    /// one: `first` when its buffers fit, else the large group, opened
    /// now if it is not open yet.
    fn group_for(
        &self,
        engine: &mut Engine,
        first: &RxGroup,
        buffer_bytes: usize,
    ) -> Result<(RxGroup, bool), String> {
        if buffer_bytes <= first.buffer_bytes() {
            return Ok((first.clone(), false));
        }
        let mut slot = self.group.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = slot.as_ref() {
            return Ok((group.clone(), true));
        }
        let tap = self.tap_interface.as_deref().ok_or_else(|| {
            "this stream's packets are larger than this window's shared capture takes, and no \
             network interface is set to open a second one on"
                .to_string()
        })?;
        let group = engine
            .add_rx_group_sized(MAX_DECLARED_PACKET_BUFFER_BYTES, self.headroom.max(1), tap)
            .map_err(|e| format!("opening a capture for large packets: {e}"))?;
        *slot = Some(group.clone());
        Ok((group, true))
    }

    /// The large group, if one was opened.
    fn opened(&self) -> Option<RxGroup> {
        self.group.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Codec plugin directories, loaded at most once each.
///
/// Registries rather than plugins because a directory is what an operator
/// points at (`--codec-dir`) and a *stream* chooses the plugin out of it, by
/// the media subtype it declares. Which plugin a tile wants is therefore
/// only knowable once that tile has a stream, which on a patched wall is
/// after the window is already open.
#[derive(Default)]
struct CodecCache {
    /// One entry per directory asked for, keyed by exactly what was asked
    /// for: `None` — the operator's own codec directory — is a key like any
    /// other, and is the one the multiviewer uses unless told otherwise.
    loaded: Mutex<Vec<(Option<PathBuf>, lunalux_codec_host::CodecRegistry)>>,
}

impl CodecCache {
    /// The plugin that decodes `subtype`, loading `codec_dir` if this is
    /// the first tile to ask for it.
    ///
    /// A stream nothing here can decode is refused **by name**, listing
    /// what was loaded — before a session is started, rather than as a tile
    /// that never gets a picture. `label` is the tile the message is about.
    ///
    /// The returned plugin is an owned handle sharing the one loaded
    /// library, so the session it is given to keeps that library mapped for
    /// as long as it is decoding: the lifetime does not depend on this
    /// cache outliving it.
    fn plugin_for(
        &self,
        codec_dir: Option<&Path>,
        subtype: &str,
        label: &str,
    ) -> Result<lunalux_codec_host::CodecPlugin, String> {
        let mut loaded = self
            .loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = codec_dir.map(Path::to_path_buf);
        let index = match loaded.iter().position(|(dir, _)| *dir == key) {
            Some(index) => index,
            None => {
                let registry = lunalux_codec_host::CodecRegistry::load(codec_dir)
                    .map_err(|e| format!("{label}: looking for codec plugins: {e}"))?;
                // Said once per directory, not once per tile: nine tiles
                // out of one directory used to be nine copies of the same
                // note.
                for note in registry.notes() {
                    lunalux_log::say!("viewer-dev: {note}");
                }
                loaded.push((key, registry));
                loaded.len() - 1
            }
        };
        let registry = &loaded[index].1;
        registry
            .find_by_subtype(subtype)
            .ok_or_else(|| {
                format!(
                    "{label}: this stream is `video/{subtype}` and no plugin here decodes it. \
                     Loaded: {}. A plugin is a dylib in the codec directory; \
                     --codec-dir points at another one.",
                    match registry.plugins().len() {
                        0 => "nothing".to_string(),
                        _ => registry
                            .plugins()
                            .iter()
                            .map(|p| p.info().media_subtype.clone())
                            .collect::<Vec<_>>()
                            .join(", "),
                    }
                )
            })
            .cloned()
    }
}

impl RunningSources {
    /// Every stream this snapshot of the wall is showing.
    ///
    /// `Arc` per stream since MV-03 — see the field's docs. Callers read
    /// through it exactly as before; what changed is that two snapshots
    /// can name the same running session.
    pub fn streams(&self) -> &[Arc<RunningSource>] {
        &self.streams
    }

    /// How many more tiles may still join this wall's RX thread, or
    /// `None` if it was not opened growable (MV-03).
    ///
    /// The number a "ten patches leak nothing" check watches: a wall
    /// routed all afternoon must come back to where it started, because a
    /// patch that consumed a slot every time would run out during a show.
    pub fn join_headroom(&self) -> Option<usize> {
        let group = self.shared.group.as_ref()?;
        self.lock_engine().join_headroom(group)
    }

    /// How many receiver sessions this wall's engine is running,
    /// compressed and uncompressed together.
    ///
    /// The other half of the same check: ten patches of one tile must
    /// leave three sessions, not thirteen. A session that was left running
    /// after its tile went away would keep a socket, a thread and a queue,
    /// and would keep counting packets nobody reads.
    ///
    /// The sum since MV-05, because a mixed wall's tiles are of both kinds
    /// and a count that saw only the raw ones could not notice a
    /// compressed tile's session being left behind. The engine keeps them
    /// apart (`Engine::session_count` and `Engine::coded_session_count`) so
    /// that every pre-MV-05 assertion still says what it said; a wall is
    /// where they belong together, because to a wall they are both tiles.
    pub fn session_count(&self) -> usize {
        let engine = self.lock_engine();
        engine.session_count() + engine.coded_session_count()
    }

    /// How many shared RX threads — and therefore taps — this wall is
    /// receiving on.
    ///
    /// **One, for a wall**, and that is the number M4-08 is about: a tap is
    /// a cost the Darwin kernel pays on every packet the interface carries,
    /// not only the ones the tap wants, and a tap per tile measured 37.6%
    /// loss. Zero for a replay-only set, which has no tap at all.
    ///
    /// Paired with [`RunningSource::flow`] this is the whole of "all live
    /// on one tap": one thread here, and every tile naming a flow of it.
    pub fn rx_thread_count(&self) -> usize {
        self.lock_engine().rx_loop_snapshots().len()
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
                    .map(|stream| stream.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Stop every session and wait for their threads, returning each
    /// stream's final counters in the order the streams were given.
    ///
    /// **Ends the run**, not a patch: it shuts the engine down. A patch
    /// uses [`RunningSources::patch`], which stops only the sessions whose
    /// tiles changed and leaves the engine — and therefore every other
    /// tile — running.
    ///
    /// Takes `&self` rather than consuming, because since MV-03 a
    /// `RunningSources` is a *snapshot* and several can name one wall: the
    /// patch thread holds one while the window draws from another. Waiting
    /// to be the sole owner before shutting down would mean never shutting
    /// down at all, and the sessions would be left to the process exit.
    /// Shutting an engine down twice is harmless — the second call finds
    /// nothing left to stop.
    /// Stop this set's compressed tiles receiving and decoding, without
    /// destroying their decoders yet (MV-26): what a window does before it
    /// lets its own GPU state go, since that tear-down stalls every decode
    /// still working (LX-15 found one slow decode per tile at every
    /// wall's close). Only this set's tiles: another window of a desk
    /// sharing the engine (V-06) keeps receiving. The decoders go when
    /// the sessions are stopped — [`RunningSources::shutdown`], or a desk
    /// window leaving.
    ///
    /// Waits for each tile's current pass and its decoder's last frame,
    /// a few milliseconds; nothing it waits for waits on the window or
    /// render thread.
    pub fn stop_receiving(&self) {
        let coded: Vec<SessionId> = self
            .streams
            .iter()
            .filter_map(|stream| match &stream.feed {
                Feed::Coded(receiver) => Some(receiver.id()),
                Feed::Raw(_) => None,
            })
            .collect();
        if !coded.is_empty() {
            self.lock_engine().stop_receiving(&coded);
        }
    }

    pub fn shutdown(&self) -> Vec<SessionStatsSnapshot> {
        let mut engine = self.lock_engine();
        // Stopped by id so its counters are final rather than a snapshot
        // of a session still running.
        let raw: Vec<Option<SessionStatsSnapshot>> = self
            .streams
            .iter()
            .map(|stream| match &stream.feed {
                Feed::Raw(receiver) => Some(
                    engine
                        .stop_session(receiver.id())
                        .unwrap_or_else(|| receiver.stats()),
                ),
                Feed::Coded(_) => None,
            })
            .collect();
        // **The compressed tiles stop together, in the engine's shutdown**
        // (MV-26): every one told, every one joined, and only then every
        // decoder destroyed. Stopped here by id, one at a time, each tile
        // went on receiving through the teardown of the decoders before it
        // — and a decoder's teardown stalls every other one's GPU work
        // (LX-15). Their counters are read afterwards, from the handle
        // that outlives the session, so they are as final as before.
        engine.shutdown();
        raw.into_iter()
            .zip(&self.streams)
            .map(|(raw, stream)| raw.unwrap_or_else(|| stream.stats()))
            .collect()
    }

    /// Whether `other` is a snapshot of this same wall — the same engine
    /// and RX thread — rather than a set that was started on its own.
    ///
    /// A window patched by [`RunningSources::patch`] only ever sees
    /// snapshots of one engine, and retiring one must not stop anything.
    /// A window handed a set from a fresh [`start`] (V-05's viewer window,
    /// which starts a new engine per route) has an engine left over, and
    /// that one has to be shut down or its tap outlives the route.
    pub(crate) fn shares_engine_with(&self, other: &RunningSources) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// The engine, for the control plane only.
    ///
    /// Poisoning is ignored for the reason the frame queue's is: what is
    /// behind the lock is an engine handle, and a patch thread that
    /// panicked mid-patch has left no invariant half-applied that another
    /// patch could not correct.
    fn lock_engine(&self) -> std::sync::MutexGuard<'_, Engine> {
        self.shared
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// **The patch** (MV-03): show `wanted` from now on, changing only the
    /// tiles that actually changed.
    ///
    /// Returns a new snapshot over the *same* engine and the same RX
    /// thread. A tile whose spec is unchanged keeps its running session —
    /// the very same one, cloned by handle — so its delivery is not
    /// interrupted, its counters do not restart, and its pacer does not
    /// resynchronise. Only the tiles that changed join or leave, and both
    /// happen on the caller's thread.
    ///
    /// This is what replaced MV-01's engine-for-an-engine swap. That path
    /// is gone rather than kept beside this one: there is one way to patch
    /// a wall, and a second way would be a second set of behaviour under
    /// load that nobody measures.
    ///
    /// Never called from the window or render thread — stopping a session
    /// joins its thread, and V-02 is the rule that neither of those may
    /// wait for anything.
    pub fn patch(&self, wanted: &[SourceSpec]) -> Result<RunningSources, String> {
        let Some(group) = self.shared.group.clone() else {
            return Err(
                "this stream set cannot be patched: it was not opened with room for \
                 flows to join.\n\
                 A replayed capture is its own packet source, and a window opened \
                 before MV-03's live join has no shared thread to join."
                    .to_string(),
            );
        };

        // Match what is running against what is wanted, by spec — **the
        // stream already in this slot first**.
        //
        // Position matters even though spec equality does not distinguish
        // the candidates: two tiles showing the same source are two
        // consumers of one flow (V-05) and are interchangeable as
        // pictures, but they are not interchangeable as *sessions*. Taking
        // whichever equal spec came first would retire a session belonging
        // to a tile nobody patched, and the counters of the tile that did
        // not change would restart — which is precisely the disturbance
        // this brief exists to remove, reintroduced by the matcher rather
        // than by the receive path.
        //
        // So: a positional pass, then a fallback pass for the slots it
        // could not fill. The fallback is what keeps a *reordered* wall
        // cheap — moving a camera from tile 3 to tile 1 rejoins nothing.
        let mut kept: Vec<Option<Arc<RunningSource>>> = vec![None; wanted.len()];
        let mut reused = vec![false; self.streams.len()];
        for (slot, spec) in wanted.iter().enumerate() {
            if self
                .streams
                .get(slot)
                .is_some_and(|stream| !reused[slot] && stream.spec() == spec)
            {
                reused[slot] = true;
                kept[slot] = Some(Arc::clone(&self.streams[slot]));
            }
        }
        for (slot, spec) in wanted.iter().enumerate() {
            if kept[slot].is_some() {
                continue;
            }
            if let Some(index) = self
                .streams
                .iter()
                .enumerate()
                .position(|(index, stream)| !reused[index] && stream.spec() == spec)
            {
                reused[index] = true;
                kept[slot] = Some(Arc::clone(&self.streams[index]));
            }
        }

        let mut engine = self.lock_engine();

        // Leave first, then join: a wall at its headroom has to give a
        // slot back before it can take one, and a patch that swapped one
        // tile for another would otherwise be refused for want of a slot
        // it was about to free.
        let mut retired = Vec::new();
        for (index, stream) in self.streams.iter().enumerate() {
            if reused[index] {
                continue;
            }
            // Both kinds give their flow slot back (MV-05). A compressed
            // tile that was merely dropped would leave its session
            // decoding a stream nobody is watching *and* its slot spent,
            // so a wall routed all afternoon would run out mid-show —
            // which is the bug MV-03 found on the raw path, and it would
            // have arrived on this one the moment a compressed tile could
            // be patched at all.
            let from = match stream.on_large_group {
                true => self.shared.large.opened().unwrap_or_else(|| group.clone()),
                false => group.clone(),
            };
            let left = match &stream.feed {
                Feed::Raw(receiver) => engine.leave_receiver(&from, receiver).map(|_| ()),
                Feed::Coded(receiver) => engine.leave_coded_receiver(&from, receiver).map(|_| ()),
            };
            match left {
                Ok(()) => retired.push(stream.label().to_string()),
                Err(e) => {
                    lunalux_log::say!("multiview: {}: {e}", stream.label());
                }
            }
        }

        let mut streams: Vec<Arc<RunningSource>> = Vec::with_capacity(wanted.len());
        for (slot, spec) in wanted.iter().enumerate() {
            if let Some(existing) = kept[slot].take() {
                streams.push(existing);
                continue;
            }
            streams.push(Arc::new(join_one(
                &mut engine,
                &group,
                &self.shared.large,
                &self.shared.codecs,
                spec,
            )?));
        }
        drop(engine);

        if !retired.is_empty() {
            lunalux_log::say!("multiview: took off the wall — {}", retired.join(", "));
        }

        Ok(RunningSources {
            shared: Arc::clone(&self.shared),
            streams,
            // The audio monitor follows the stream it was opened for; a
            // patch that removed that stream leaves the wall silent until
            // one is opened again, which is the honest behaviour while
            // "what does a wall sound like" is still undecided (MV-01).
            // A window's routed sound (V-06) is its own route, and stays
            // until `with_sound` says otherwise.
            audio: self.audio.clone(),
            audio_sessions: self.audio_sessions.clone(),
            sound: self.sound.clone(),
        })
    }
}

impl RunningSources {
    /// **This set's sound** (V-06): receive `sound` — a description of an
    /// audio flow, routed on its own — with the first stream's picture,
    /// or receive nothing. `audible` is whether it starts on the machine's
    /// output; [`AudioMonitor::set_audible`] changes that later without
    /// touching the session.
    ///
    /// A LunaLux Viewer window has an audio receiver beside its video one
    /// (N-10's pattern), and a controller routes the two separately; so the
    /// sound is started and stopped on the engine the pictures share
    /// without touching them. The returned snapshot has the same streams,
    /// the very same sessions, and only its sound changed — patched into a
    /// window, the picture does not blink.
    ///
    /// The picture's own description is read beside the sound's, so the
    /// A/V skew is measured between the two (`AvSync` pairs essences of one
    /// description) and a routed sound wins over any `m=audio` the
    /// picture's description carried. Asking for the sound already playing
    /// changes nothing. Like [`RunningSources::patch`], never called from
    /// the window or render thread: stopping a session joins its thread.
    pub fn with_sound(
        &self,
        sound: Option<&str>,
        audible: bool,
        iface: Option<&str>,
    ) -> Result<RunningSources, String> {
        if self.sound.as_deref() == sound && (sound.is_some() || self.audio.is_none()) {
            return Ok(self.clone());
        }
        let mut engine = self.lock_engine();
        if let Some(audio) = &self.audio {
            audio.stop();
        }
        for id in &self.audio_sessions {
            engine.stop_audio_session(*id);
            engine.stop_rtcp_session(*id);
        }
        let mut next = RunningSources {
            shared: Arc::clone(&self.shared),
            streams: self.streams.clone(),
            audio: None,
            audio_sessions: Vec::new(),
            sound: None,
        };
        let Some(text) = sound else {
            return Ok(next);
        };
        let audio = lunalux_sdp::parse(text)
            .map_err(|e| format!("parsing the sound routed here: {e}"))?
            .description;
        let picture = self.streams.first().and_then(|stream| match stream.spec() {
            SourceSpec::Live { sdp: Some(sdp), .. } => lunalux_sdp::parse(&sdp.text)
                .ok()
                .map(|parsed| parsed.description),
            _ => None,
        });
        let paired = with_audio_of(picture.as_ref(), &audio);
        let Some(side) = audio_side_of(&paired, iface) else {
            return Err(
                "what was routed here as sound describes no audio this machine can receive"
                    .to_string(),
            );
        };
        let label = if audio.session_name.trim().is_empty() {
            "sound".to_string()
        } else {
            audio.session_name.clone()
        };
        if let Some((monitor, sessions)) = start_audio(&mut engine, 0, label, side, audible) {
            next.audio = Some(monitor);
            next.audio_sessions = sessions;
        }
        next.sound = Some(text.to_string());
        Ok(next)
    }
}

/// One sound received on a wall's engine beside its pictures, for as long
/// as this is held (MV-11): each tile's routed sound is one of these.
///
/// Held apart from [`RunningSources`] because a tile's sound is routed on
/// its own — before its picture, after it, or with no picture at all — and
/// follows the tile, not a stream's position in a snapshot. Dropping it
/// stops its sessions on the engine the pictures share, which joins a
/// thread: drop it where [`RunningSources::patch`] may run, never on the
/// window or render thread.
pub struct Sound {
    shared: Arc<Shared>,
    monitor: Arc<AudioMonitor>,
    sessions: Vec<SessionId>,
    /// The description it was opened from, so asking again for the same
    /// sound can be told apart from a new one.
    text: String,
}

impl Sound {
    /// Its meter, its speakers switch, its pair and its tap.
    pub fn monitor(&self) -> &Arc<AudioMonitor> {
        &self.monitor
    }

    /// The description this sound was opened from.
    pub fn text(&self) -> &str {
        &self.text
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.monitor.stop();
        let mut engine = self
            .shared
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in &self.sessions {
            engine.stop_audio_session(*id);
            engine.stop_rtcp_session(*id);
        }
    }
}

impl RunningSources {
    /// Receive `sound` — a description of an audio flow — on this set's
    /// engine, as a [`Sound`] of its own (MV-11). `picture`, when there is
    /// one, is the description of the picture it goes with, read beside it
    /// so the two can be paired; a sound with no picture is received all
    /// the same. `audible` is whether it starts on the machine's output.
    ///
    /// Never from the window or render thread, for [`Sound`]'s reason.
    pub fn open_sound(
        &self,
        sound: &str,
        picture: Option<&str>,
        label: String,
        audible: bool,
        iface: Option<&str>,
    ) -> Result<Sound, String> {
        let audio = lunalux_sdp::parse(sound)
            .map_err(|e| format!("parsing the sound routed here: {e}"))?
            .description;
        let picture = picture
            .and_then(|text| lunalux_sdp::parse(text).ok())
            .map(|parsed| parsed.description)
            .filter(|description| {
                description
                    .media
                    .iter()
                    .any(|m| m.media_type == lunalux_sdp::model::MediaType::Video)
            });
        let paired = with_audio_of(picture.as_ref(), &audio);
        let Some(side) = audio_side_of(&paired, iface) else {
            return Err(
                "what was routed here as sound describes no audio this machine can receive"
                    .to_string(),
            );
        };
        let mut engine = self.lock_engine();
        let Some((monitor, sessions)) = start_audio(&mut engine, 0, label, side, audible) else {
            return Err("the sound would not start; the log says why".to_string());
        };
        Ok(Sound {
            shared: Arc::clone(&self.shared),
            monitor,
            sessions,
            text: sound.to_string(),
        })
    }
}

/// `picture`'s description with `sound`'s audio in place of any of its
/// own: one description with both essences, which is what `AvSync` pairs
/// (V-06). A sound whose connection is stated at its session level keeps
/// it, moved onto its media sections, since the picture's session level
/// says where the picture is. With no picture, the sound alone.
fn with_audio_of(
    picture: Option<&lunalux_sdp::model::StreamDescription>,
    sound: &lunalux_sdp::model::StreamDescription,
) -> lunalux_sdp::model::StreamDescription {
    use lunalux_sdp::model::MediaType;
    let Some(picture) = picture else {
        return sound.clone();
    };
    let mut paired = picture.clone();
    paired.media.retain(|m| m.media_type != MediaType::Audio);
    for media in sound
        .media
        .iter()
        .filter(|m| m.media_type == MediaType::Audio)
    {
        let mut media = media.clone();
        if media.connection.is_none() {
            media.connection = sound.connection.clone();
        }
        paired.media.push(media);
    }
    paired
}

/// A compressed session's counters in the one shape every consumer of this
/// crate reads.
///
/// **Mapped, not invented**: every field set below means the same thing on
/// both paths, and the ones a coded session genuinely does not have
/// (duplicates, reordering, SRD parse errors — all properties of RFC 4175
/// scan-line placement, which a compressed essence has none of) keep their
/// defaults rather than being filled with something that looks like a
/// measurement. [`RunningSource::coded_stats`] is where the numbers only a
/// compressed stream has live.
fn mapped_coded_stats(coded: &lunalux_stream::CodedSessionStatsSnapshot) -> SessionStatsSnapshot {
    SessionStatsSnapshot {
        packets_placed: coded.packets_placed,
        packets_lost: coded.packets_lost,
        packets_ignored_flow: coded.packets_ignored_flow,
        packets_wrong_payload_type: coded.packets_wrong_payload_type,
        parse_errors_rtp: coded.parse_errors_rtp,
        frames_completed: coded.frames_delivered,
        frames_damaged: coded.frames_damaged,
        frames_dropped_consumer: coded.frames_dropped_consumer,
        frames_dropped_no_buffer: coded.frames_dropped_no_buffer,
        // MV-20: the same fact on both paths, so a tile's half rate reads
        // the same whatever its stream is.
        frames_skipped_rate: coded.frames_skipped_rate,
        packets_skipped_rate: coded.packets_skipped_rate,
        frame_stride: coded.frame_stride,
        // The two lifecycle artifacts share a name across the paths
        // because they are the same fact (C-07), so a tile's health check
        // reads them here exactly as it does for a raw neighbour. The
        // *unit* counters have no -20 equivalent — a unit is a -22 idea —
        // and stay in `coded_stats`.
        packets_lost_at_join: coded.packets_lost_at_join,
        frames_damaged_at_teardown: coded.frames_damaged_at_teardown,
        // The receive thread's own counters are the same type on both
        // paths; R-50's re-join count lives there.
        rx: coded.rx,
        two_senders: coded.two_senders,
        ..Default::default()
    }
}

/// Everything one spec needs before any thread is started, so that every
/// failure a human can fix is reported before the first socket is bound.
enum Prepared {
    /// A live or synthetic stream: a config wanting a socket, which is
    /// what [`Engine::add_receivers`] takes a whole set of.
    Socket { config: ReceiverConfig },
    /// A **compressed** live stream (MV-02): a config wanting a socket and
    /// a decoder.
    ///
    /// Kept apart from [`Prepared::Socket`] not because it goes anywhere
    /// else — since MV-05 it joins the same shared tap, which is what makes
    /// a mixed wall one thread and a compressed tile patchable — but
    /// because it needs a *plugin* resolved before a session can start, and
    /// `add_receivers_growable` takes a set of uncompressed configs.
    ///
    /// MV-02 gave one of these its own socket and its own session, and
    /// wrote down what that cost: a wall of nine compressed tiles would be
    /// nine taps, the shape M4-08 measured at 37.6% loss. That is closed.
    /// The own-socket path still exists on the engine
    /// (`Engine::add_coded_receiver`) for a standalone compressed receiver,
    /// which is not what a wall is.
    Coded {
        config: Box<CodedReceiverConfig>,
        codec_dir: Option<PathBuf>,
    },
    /// Already started. The slot is left rather than removed so that every
    /// index below still names the stream it named above.
    Done,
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
    // No room to grow: the shape every caller before MV-03 has. A window
    // that means to be patched opens with `start_growable`.
    start_growable(specs, 0, None)
}

/// [`start`], with room for `headroom` more tiles to be routed onto the
/// same RX thread while the window is open (MV-03).
///
/// A multiviewer passes its layout's tile count. That is what makes a
/// patch a *join* rather than a new engine — one thread, one tap, and the
/// tiles that did not change never notice.
///
/// `iface` is the interface the caller means this wall to receive on —
/// the multiviewer's `--iface`, after the settings file has had its say.
/// It matters when there is **no socket-backed tile to open the tap
/// from** (RX-01): an all-empty wall, or a wall of only compressed
/// tiles. With it, such a wall opens one flow-less tap and every tile
/// routed to it afterwards joins that tap; without it, there is nothing
/// to name the tap's interface and each stream falls back to a tap of its
/// own — right for a standalone compressed viewer, the M4-08 shape for a
/// wall. When a tile *is* socket-backed the sockets name their own
/// interfaces and this is not consulted.
pub fn start_growable(
    specs: &[SourceSpec],
    headroom: usize,
    iface: Option<&str>,
) -> Result<RunningSources, String> {
    grow(specs, headroom, iface, true)
}

/// [`start_growable`], without the one sound a set of streams plays of
/// itself (the first stream's own `m=audio`): for a wall whose tiles each
/// have a sound of their own ([`RunningSources::open_sound`], MV-11), where
/// starting it only to stop it would open the machine's sound device for
/// nothing.
pub fn start_growable_without_sound(
    specs: &[SourceSpec],
    headroom: usize,
    iface: Option<&str>,
) -> Result<RunningSources, String> {
    grow(specs, headroom, iface, false)
}

fn grow(
    specs: &[SourceSpec],
    headroom: usize,
    iface: Option<&str>,
    first_sound: bool,
) -> Result<RunningSources, String> {
    // **An empty set is legal.** It used to be refused, on the reasonable
    // ground that nothing in this project ever wanted one — until MV-01
    // found the case that does: a multiviewer with every tile empty is a
    // wall waiting to be routed to, and MV-02 makes it a wall that is
    // *re-sending* an honest empty picture, which is a legal program
    // output. Authorised in MV-01's architect review ("the empty-wall case
    // runs the window with no sources instead of refusing").
    //
    // The engine is still built, so a patch can fill it later without the
    // window having to restart.

    let clock: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock));
    // One slot per spec, so a stream's generator can be moved into the
    // stream itself — since MV-03 a generator's life is its tile's, not
    // the whole set's, and unpatching a synthetic tile must stop it.
    let mut generators: Vec<Option<SyntheticSender>> = (0..specs.len()).map(|_| None).collect();
    let mut group: Option<RxGroup> = None;
    let mut prepared: Vec<Prepared> = Vec::with_capacity(specs.len());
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
                codec_dir,
            } => {
                let (one, label, description, audio) = prepare_live(
                    sdp.as_ref(),
                    *addr,
                    *port,
                    *width,
                    *height,
                    *payload_type,
                    iface.as_deref(),
                    codec_dir.as_deref(),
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
                generators[prepared.len()] = Some(generator);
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
    // The compressed streams, which since MV-05 go onto the very same
    // thread. Their slots come out of the group's headroom, so the group is
    // opened with room for them *on top of* what the caller asked for — a
    // wall that says "nine tiles may be routed to me" means nine patches,
    // not nine minus however many of today's tiles happen to be compressed.
    let coded_indices: Vec<usize> = prepared
        .iter()
        .enumerate()
        .filter(|(_, one)| matches!(one, Prepared::Coded { .. }))
        .map(|(index, _)| index)
        .collect();

    let mut streams: Vec<Option<RunningSource>> = (0..prepared.len()).map(|_| None).collect();
    let codecs = CodecCache::default();

    // **Which interface a flow-less tap would belong to** (RX-01).
    //
    // Only consulted when no tile is socket-backed, because then nothing
    // else can say. The caller's answer first — an empty wall knows its
    // own `--iface` and nothing else about itself — then the first
    // compressed tile's, which carries the interface its own spec named.
    // `None` means nobody named one, and the fallback below is taken
    // rather than a tap opened on a guess.
    let tap_interface: Option<String> = iface.map(str::to_string).or_else(|| {
        prepared.iter().find_map(|one| match one {
            Prepared::Coded { config, .. } => match &config.interface {
                InterfaceSelector::Name(name) => Some(name.clone()),
                _ => None,
            },
            _ => None,
        })
    });

    // **The group is opened from the uncompressed configs when there are
    // any, and from an interface alone when there are not** (RX-01).
    //
    // The second half is what MV-05 could not close. A growable RX thread
    // used to need a socket set to open at all — a tap belongs to an
    // interface, and a thread with no flows had never been told one — so
    // an all-*compressed* set fell back to a session and a tap per
    // stream, and an all-*empty* wall opened no thread and refused the
    // first stream routed to it. `RxConfig::tap_interface` is the missing
    // fact, and a wall that names its interface now gets one tap in both
    // cases.
    //
    // A wall that names no interface keeps the old fallback, and that is
    // deliberate rather than a leftover: for a *standalone* compressed
    // viewer a tap of its own is correct (MV-05), and a tap opened on a
    // guessed interface would be worse than the fallback it replaced.
    // `headroom > 0` rather than "there is anything to receive": a
    // flow-less tap is opened for a **wall**, and headroom is what makes
    // something a wall. `start` passes zero, so a standalone viewer of a
    // single compressed stream keeps the own-socket path MV-05 recorded
    // as correct for it — one tap either way, and not a behaviour this
    // brief has any reason to change.
    let flow_slots = headroom + coded_indices.len();
    let large = LargeFlows::new(tap_interface.clone(), flow_slots);
    if !socket_indices.is_empty() || (headroom > 0 && tap_interface.is_some()) {
        let configs: Vec<ReceiverConfig> = socket_indices
            .iter()
            .map(|index| match &prepared[*index] {
                Prepared::Socket { config } => config.clone(),
                Prepared::Replay { .. } | Prepared::Coded { .. } | Prepared::Done => {
                    unreachable!("filtered to uncompressed socket-backed streams")
                }
            })
            .collect();
        let frame_rates: Vec<Rational> = configs.iter().map(|c| c.frame_rate).collect();
        // **Growable** (MV-03): the wall's tiles join and leave this one
        // thread for the rest of the run, so the headroom it is opened
        // with is what a patch later spends. `headroom` is the caller's
        // ceiling rather than the number of tiles filled today, because a
        // wall opens on two tiles and gets routed to on nine.
        let (rx_group, joined) = engine
            .add_receivers_growable(configs, flow_slots, tap_interface.as_deref())
            .map_err(|e| {
                // An empty wall has no label to name, so it names itself.
                let what = match socket_indices.is_empty() {
                    true => "opening a tap for a wall with no tiles yet".to_string(),
                    false => format!(
                        "joining {}",
                        socket_indices
                            .iter()
                            .map(|index| labels[*index].as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                };
                format!("{what}: {e}")
            })?;
        group = Some(rx_group);
        for ((index, receiver), frame_rate) in socket_indices.iter().zip(joined).zip(frame_rates) {
            streams[*index] = Some(RunningSource {
                feed: Feed::Raw(Box::new(receiver)),
                frame_rate,
                description: descriptions[*index].clone(),
                label: labels[*index].clone(),
                timebase: Arc::clone(&clock),
                spec: specs[*index].clone(),
                _generator: generators[*index].take(),
                on_large_group: false,
                picture: PictureLedger::default(),
            });
        }
    }

    // **The compressed streams, on the same thread as the raw ones**
    // (MV-05). Each is a flow joining the group opened above, which is what
    // makes a mixed wall one tap — and what makes a compressed tile
    // patchable, since a patch has been a join since MV-03. MV-02 put each
    // on a session of its own and wrote down the cost: nine compressed
    // tiles would be nine taps, the shape M4-08 measured at 37.6% loss.
    for index in coded_indices {
        let Prepared::Coded { config, codec_dir } = &prepared[index] else {
            unreachable!("filtered to the compressed streams")
        };
        // Resolved by the **media subtype the stream declares**, not by a
        // codec id someone typed: the wire carries a media type, and a
        // plugin answers for one. A stream nothing can decode is refused
        // by name here, before a window opens, rather than showing as a
        // tile that never gets a picture.
        let plugin =
            codecs.plugin_for(codec_dir.as_deref(), &config.media_subtype, &labels[index])?;
        let frame_rate = config.frame_rate;
        let mut on_large_group = false;
        let receiver = match &group {
            // Its packets decide the group, as a patch's do (TR-10).
            Some(group) => {
                let (group, on_large) = large
                    .group_for(&mut engine, group, config.packet_buffer_bytes)
                    .map_err(|e| format!("{}: {e}", labels[index]))?;
                on_large_group = on_large;
                start_coded(
                    &mut engine,
                    Some(&group),
                    (**config).clone(),
                    &plugin,
                    &labels[index],
                )?
            }
            // No shared thread to join, because this set has no
            // uncompressed stream to have opened one: a standalone
            // compressed viewer (MV-02's case, and unchanged by MV-05), or a
            // set whose every stream is compressed — the gap named above.
            // Its own socket then, and **said out loud** when there is more
            // than one, because that is the tap-per-stream shape M4-08
            // measured at 37.6% loss and a silent fallback is the worst way
            // to find out.
            None => {
                if specs.len() > 1 {
                    lunalux_log::say!(
                        "viewer-dev: {}: nothing here is uncompressed, so every stream gets a tap \
                         of its own — {} taps on one interface.\n\
                         M4-08 measured a tap per stream at 37.6% loss. One \
                         uncompressed stream in the set would share its tap with \
                         all of them.",
                        labels[index],
                        specs.len()
                    );
                }
                start_coded(
                    &mut engine,
                    None,
                    (**config).clone(),
                    &plugin,
                    &labels[index],
                )?
            }
        };
        streams[index] = Some(RunningSource {
            feed: Feed::Coded(Box::new(receiver)),
            frame_rate,
            description: descriptions[index].clone(),
            label: labels[index].clone(),
            timebase: Arc::clone(&clock),
            spec: specs[index].clone(),
            _generator: generators[index].take(),
            on_large_group,
            picture: PictureLedger::default(),
        });
        prepared[index] = Prepared::Done;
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
            feed: Feed::Raw(Box::new(receiver)),
            frame_rate,
            description: descriptions[index].clone(),
            label: labels[index].clone(),
            timebase: Arc::clone(&clock),
            spec: specs[index].clone(),
            _generator: generators[index].take(),
            on_large_group: false,
            picture: PictureLedger::default(),
        });
    }

    let streams: Vec<RunningSource> = streams
        .into_iter()
        .map(|stream| stream.expect("every spec was socket-backed, compressed, or a replay"))
        .collect();

    // Started last, after every picture is running: a sound device that
    // will not open must not be the reason a viewer shows nothing.
    let audio_side = audio_side.filter(|_| first_sound);
    let (audio, audio_sessions) = match audio_side.and_then(|(index, side)| {
        start_audio(
            &mut engine,
            index,
            streams[index].label().to_string(),
            side,
            true,
        )
    }) {
        Some((monitor, sessions)) => (Some(monitor), sessions),
        None => (None, Vec::new()),
    };

    Ok(RunningSources {
        shared: Arc::new(Shared {
            engine: Mutex::new(engine),
            group,
            large,
            codecs,
        }),
        streams: streams.into_iter().map(Arc::new).collect(),
        audio,
        audio_sessions,
        sound: None,
    })
}

/// Start one tile's stream on a thread that is already running (MV-03),
/// compressed or not (MV-05).
///
/// A replayed capture is the one kind that still cannot join: it is its own
/// packet source, with no flow to put on a shared tap. That is refused by
/// name rather than silently producing an empty tile — which is what MV-03
/// had to do with a compressed stream too, and no longer does.
fn join_one(
    engine: &mut Engine,
    group: &RxGroup,
    large: &LargeFlows,
    codecs: &CodecCache,
    spec: &SourceSpec,
) -> Result<RunningSource, String> {
    let timebase = Arc::clone(engine.timebase());
    match spec {
        SourceSpec::Live {
            sdp,
            addr,
            port,
            width,
            height,
            payload_type,
            iface,
            codec_dir,
        } => {
            let (prepared, label, description, _audio) = prepare_live(
                sdp.as_ref(),
                *addr,
                *port,
                *width,
                *height,
                *payload_type,
                iface.as_deref(),
                codec_dir.as_deref(),
            )?;
            // **The stream says what it is**, here exactly as at startup:
            // `prepare_live` read the description's encoding and a patch
            // does not get a second opinion about it. A controller routing
            // a compressed flow to a tile is not telling this wall
            // anything; the SDP is.
            // A stream whose packets do not fit this group's buffers
            // joins the large-packet one (TR-10).
            let feed = match prepared {
                Prepared::Socket { config } => {
                    let frame_rate = config.frame_rate;
                    let (group, on_large) = large
                        .group_for(engine, group, config.packet_buffer_bytes)
                        .map_err(|e| format!("{label}: {e}"))?;
                    let receiver = engine
                        .join_receiver(&group, config)
                        .map_err(|e| format!("{label}: {e}"))?;
                    (Feed::Raw(Box::new(receiver)), frame_rate, on_large)
                }
                Prepared::Coded { config, codec_dir } => {
                    let plugin =
                        codecs.plugin_for(codec_dir.as_deref(), &config.media_subtype, &label)?;
                    let frame_rate = config.frame_rate;
                    let (group, on_large) = large
                        .group_for(engine, group, config.packet_buffer_bytes)
                        .map_err(|e| format!("{label}: {e}"))?;
                    let receiver = start_coded(engine, Some(&group), *config, &plugin, &label)?;
                    (Feed::Coded(Box::new(receiver)), frame_rate, on_large)
                }
                Prepared::Replay { .. } | Prepared::Done => {
                    unreachable!("a live stream is socket-backed or compressed")
                }
            };
            Ok(RunningSource {
                feed: feed.0,
                frame_rate: feed.1,
                description,
                label,
                timebase,
                spec: spec.clone(),
                _generator: None,
                on_large_group: feed.2,
                picture: PictureLedger::default(),
            })
        }
        SourceSpec::Synthetic {
            width,
            height,
            fps,
            drift_ppm,
        } => {
            let (generator, prepared, label, description) =
                prepare_synthetic(*width, *height, *fps, *drift_ppm)?;
            let Prepared::Socket { config } = prepared else {
                return Err(format!(
                    "{label}: a synthetic source is always socket-backed"
                ));
            };
            let frame_rate = config.frame_rate;
            let receiver = engine
                .join_receiver(group, config)
                .map_err(|e| format!("{label}: {e}"))?;
            Ok(RunningSource {
                feed: Feed::Raw(Box::new(receiver)),
                frame_rate,
                description,
                label,
                timebase,
                spec: spec.clone(),
                // Held by the tile, so unpatching it stops the generator.
                _generator: Some(generator),
                on_large_group: false,
                picture: PictureLedger::default(),
            })
        }
        SourceSpec::Pcap { path, .. } => Err(format!(
            "{}: a replayed capture cannot be patched onto a live wall — it is its own packet \
             source, with no flow to join a tap with",
            path.display()
        )),
    }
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
    audible: bool,
) -> Option<(Arc<AudioMonitor>, Vec<SessionId>)> {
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
    let mut sessions = vec![audio.id()];
    sessions.extend(rtcp.as_ref().map(|rtcp| rtcp.id()));
    Some((
        AudioMonitor::start_with(index, label, audio, rtcp, side.sync, audible),
        sessions,
    ))
}

#[allow(clippy::too_many_arguments)]
/// How this platform's window takes a compressed stream's frames (LX-09,
/// V-06).
///
/// **As GPU planes**: the decoder writes dma-bufs (Linux) or `IOSurface`s
/// (macOS) and the window imports them, so nothing is packed on the CPU,
/// read back or uploaded again — the-brain measured that round trip at
/// more than a frame interval at 1080p60, and on a unified-memory Mac it
/// was CPU work for nothing. `LUNALUX_CODED_CONSUMER=packed` takes the
/// packed path instead, for an A/B against the path this replaces.
fn preferred_consumer() -> ConsumerFrames {
    let forced_packed = std::env::var("LUNALUX_CODED_CONSUMER").is_ok_and(|v| v == "packed");
    if cfg!(any(target_os = "linux", target_os = "macos")) && !forced_packed {
        ConsumerFrames::Gpu
    } else {
        ConsumerFrames::Packed
    }
}

/// Start a compressed receiver the way this window takes its frames — and
/// packed after all, said out loud, if the session refuses GPU frames
/// (no GPU the plugin can share, or a plugin that does not take them).
fn start_coded(
    engine: &mut Engine,
    group: Option<&RxGroup>,
    mut config: CodedReceiverConfig,
    plugin: &lunalux_codec_host::CodecPlugin,
    label: &str,
) -> Result<CodedReceiver, String> {
    let attempt = |engine: &mut Engine, config: CodedReceiverConfig| match group {
        Some(group) => engine.join_coded_receiver(group, config, plugin),
        None => engine.add_coded_receiver(config, plugin),
    };
    config.consumer = preferred_consumer();
    let packed_pool = config.frame_pool_frames;
    if config.consumer == ConsumerFrames::Gpu {
        // A window holds each frame until the GPU pass reading it has
        // finished, on top of the queue and the pacer's one in hand — two
        // more than a packed frame, which is released once uploaded.
        config.frame_pool_frames = config.frame_pool_frames.max(8);
    }
    match attempt(engine, config.clone()) {
        Ok(receiver) => Ok(receiver),
        Err(StreamError::GpuFrames { reason }) => {
            lunalux_log::say!(
                "viewer-dev: {label}: decoding into host memory — GPU frames are unavailable ({reason})"
            );
            config.consumer = ConsumerFrames::Packed;
            config.frame_pool_frames = packed_pool;
            attempt(engine, config).map_err(|e| format!("{label}: {e}"))
        }
        Err(e) => Err(format!("{label}: {e}")),
    }
}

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
    // A sound with no picture beside it (MV-11: a tile's sound routed
    // before its picture, or on its own) has nothing to measure skew
    // against, and is received all the same: an `AvSync` judged against
    // nothing, which never sees a video frame and so never gives a verdict.
    let sync = AvSync::from_stream_description(sdp).unwrap_or_else(|| {
        AvSync::new(lunalux_stream::AvSyncConfig {
            video_clock_rate: 90_000,
            audio_clock_rate: config.format.sample_rate,
            mediaclk: None,
            expected_skew_ns: 0,
            tolerance_ns: lunalux_stream::DEFAULT_TOLERANCE_NS,
        })
    });
    Some(AudioSide { config, rtcp, sync })
}

#[allow(clippy::too_many_arguments)]
fn prepare_live(
    sdp: Option<&SdpInput>,
    addr: Option<Ipv4Addr>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    payload_type: Option<u8>,
    iface: Option<&str>,
    codec_dir: Option<&Path>,
) -> Result<(Prepared, String, String, Option<AudioSide>), String> {
    let mut audio = None;
    let mut config = match sdp {
        Some(sdp) => {
            let parsed =
                lunalux_sdp::parse(&sdp.text).map_err(|e| format!("parsing {}: {e}", sdp.what))?;
            audio = audio_side_of(&parsed.description, iface);
            // **The stream says what it is** (MV-02). A description whose
            // video encoding needs a codec is a compressed flow and gets a
            // compressed session; anything else takes the path this viewer
            // has always taken. Nothing a person typed decides it, which is
            // what stops a window from being pointed at the wrong kind of
            // stream and showing nothing without saying why.
            if let Ok(mut coded) = CodedReceiverConfig::from_stream_description(&parsed.description)
            {
                if let Some(name) = iface {
                    coded.interface = InterfaceSelector::Name(name.to_string());
                }
                // ADR 0035 decision 5's receiver half, for a compressed
                // stream as for a raw one (TR-10): refused before anything
                // is joined.
                coded
                    .declined_for_cap(media_interface_cap(iface))
                    .map_err(|e| e.to_string())?;
                let label = coded.name.clone();
                let description = format!(
                    "{label} — live {} {}x{} compressed ({})",
                    coded.group, coded.width, coded.height, coded.media_subtype
                );
                return Ok((
                    Prepared::Coded {
                        config: Box::new(coded),
                        codec_dir: codec_dir.map(Path::to_path_buf),
                    },
                    label,
                    description,
                    audio,
                ));
            }
            let config = config_from_sdp(sdp)?;
            // ADR 0035 decision 5's receiver half: refuse before anything
            // is joined, rather than let a jumbo stream truncate on a
            // machine that never said it takes one.
            config
                .declined_for_cap(media_interface_cap(iface))
                .map_err(|e| e.to_string())?;
            config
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
    Ok((
        Prepared::Socket {
            config: held_by_the_window(config),
        },
        label,
        description,
        audio,
    ))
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

    Ok((
        generator,
        Prepared::Socket {
            config: held_by_the_window(config),
        },
        label,
        description,
    ))
}

/// Frames a window's raw receiver needs beyond the session's default
/// (MV-19): on a Mac the GPU copies a raw frame out of the pool buffer
/// reassembly wrote it into (`render.rs`), so a shown frame stays out of
/// the pool until that copy has run — a pass or so, one or two frames on
/// top of the one being filled, the queue and the one in hand.
const HELD_BY_THE_WINDOW: usize = 2;

/// A raw receiver's config with its pool deepened for the frames the
/// window holds.
fn held_by_the_window(mut config: ReceiverConfig) -> ReceiverConfig {
    if cfg!(target_os = "macos") {
        config.frame_pool_frames = config
            .frame_pool_frames
            .max(DEFAULT_FRAME_POOL_FRAMES + HELD_BY_THE_WINDOW);
    }
    config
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

/// This machine's own receiver cap (ADR 0035 decision 4): the Extended
/// UDP Size Limit when `iface`'s link MTU allows it, else the standard
/// default taken by advertising nothing. `None` when no interface was
/// named at all — a live session's own kernel default, whose MTU cannot
/// be read from here, so it is judged by the same standard default any
/// other unknown case is.
fn media_interface_cap(iface: Option<&str>) -> Option<u32> {
    let name = iface?;
    let mtu = lunalux_net::list_interfaces()
        .ok()?
        .into_iter()
        .find(|i| i.name == name)?
        .mtu;
    lunalux_net::max_udp_cap(mtu)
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
        declared_max_udp: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jumbo_sdp() -> SdpInput {
        SdpInput {
            what: "test".to_string(),
            text: "v=0\r\n\
                   o=- 1 1 IN IP4 127.0.0.1\r\n\
                   s=jumbo\r\n\
                   t=0 0\r\n\
                   m=video 6004 RTP/AVP 96\r\n\
                   c=IN IP4 127.0.0.1\r\n\
                   a=rtpmap:96 raw/90000\r\n\
                   a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
                   exactframerate=60; MAXUDP=8020\r\n"
                .to_string(),
            name: None,
        }
    }

    /// ADR 0035 decision 5's receiver half, exercised through the same
    /// door every tile and Viewer window opens a live stream by
    /// (`prepare_live`): a jumbo stream is refused, by name, on an
    /// interface this machine never said takes one — including "no
    /// interface named at all", which is judged the same way (the
    /// standard default) rather than assumed to be jumbo-capable.
    #[test]
    fn a_jumbo_stream_is_refused_without_a_jumbo_capable_interface() {
        let err = match prepare_live(
            Some(&jumbo_sdp()),
            None,
            None,
            None,
            None,
            None,
            Some("definitely-not-a-real-lunalux-test-interface"),
            None,
        ) {
            Err(err) => err,
            Ok(_) => {
                panic!("a machine that named no jumbo-capable interface must refuse a jumbo stream")
            }
        };
        assert!(err.contains("MAXUDP"), "{err}");
        assert!(err.contains("8020"), "{err}");
    }

    /// The same gate lets a standard-size stream through regardless — it
    /// never had anything to refuse.
    #[test]
    fn a_standard_stream_is_never_refused_for_its_size() {
        let standard = SdpInput {
            what: "test".to_string(),
            text: jumbo_sdp().text.replace("MAXUDP=8020", "").to_string(),
            name: None,
        };
        let (_, _, description, _) = prepare_live(
            Some(&standard),
            None,
            None,
            None,
            None,
            None,
            Some("definitely-not-a-real-lunalux-test-interface"),
            None,
        )
        .expect("a standard-size stream is never refused for its size");
        assert!(description.contains("1920x1080"), "{description}");
    }
}
