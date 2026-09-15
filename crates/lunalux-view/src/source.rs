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
use std::sync::{Arc, Mutex};

use lunalux_net::{FlowId, InterfaceSelector};
use lunalux_sdp::model::Rational;
use lunalux_stream::{
    AudioReceiverConfig, AvSync, CodedReceiver, CodedReceiverConfig, Engine, Receiver,
    ReceiverConfig, RtcpReceiverConfig, RxGroup, SessionStatsSnapshot, DEFAULT_FRAME_POOL_FRAMES,
    DEFAULT_FRAME_QUEUE_CAPACITY, DEFAULT_PACKET_BUFFER_BYTES, DEFAULT_PACKET_POOL_BUFFERS,
    DEFAULT_PACKET_QUEUE_CAPACITY,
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
#[derive(Debug, Clone, PartialEq)]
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
}

impl RunningSource {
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

    pub fn receiver(&self) -> Option<&Receiver> {
        match &self.feed {
            Feed::Raw(receiver) => Some(receiver),
            Feed::Coded(_) => None,
        }
    }

    /// The frames this stream is delivering. The same queue and the same
    /// `VideoFrame` either way.
    pub fn frames(&self) -> &lunalux_stream::FrameReceiver {
        match &self.feed {
            Feed::Raw(receiver) => receiver.frames(),
            Feed::Coded(receiver) => receiver.frames(),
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
    /// `None` on a compressed stream: the coded session keeps no link
    /// watcher. Worth a line in SESSION-NOTES rather than a shrug — a
    /// compressed tile losing its cable would say less than an
    /// uncompressed one does — but it is the -22 session's to grow, not
    /// this crate's to fake.
    pub fn link(&self) -> Option<lunalux_net::RxLinkSnapshot> {
        match &self.feed {
            Feed::Raw(receiver) => receiver.link(),
            Feed::Coded(_) => None,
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
    /// A compressed session's counters are **mapped**, not invented: every
    /// field below has the same meaning on both paths, and the ones a
    /// coded session genuinely does not have (duplicates, reordering, SRD
    /// parse errors — all properties of RFC 4175 scan-line placement,
    /// which a compressed essence has none of) stay at their defaults
    /// rather than being filled with something that looks like a
    /// measurement. [`coded_stats`](Self::coded_stats) is where the
    /// numbers only a compressed stream has live.
    pub fn stats(&self) -> SessionStatsSnapshot {
        match &self.feed {
            Feed::Raw(receiver) => receiver.stats(),
            Feed::Coded(receiver) => {
                let coded = receiver.stats();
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
                    ..Default::default()
                }
            }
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
    /// Kept alive: a decoder plugin lives in a dylib the registry owns,
    /// and unloading one while a session is still decoding through it
    /// would be a crash with no message. Empty unless a compressed stream
    /// was opened.
    _codecs: Vec<lunalux_codec_host::CodecRegistry>,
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

    /// How many receiver sessions this wall's engine is running.
    ///
    /// The other half of the same check: ten patches of one tile must
    /// leave three sessions, not thirteen. A session that was left running
    /// after its tile went away would keep a socket, a thread and a queue,
    /// and would keep counting packets nobody reads.
    pub fn session_count(&self) -> usize {
        self.lock_engine().session_count()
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
    pub fn shutdown(&self) -> Vec<SessionStatsSnapshot> {
        let mut engine = self.lock_engine();
        let finals: Vec<SessionStatsSnapshot> = self
            .streams
            .iter()
            .map(|stream| match &stream.feed {
                // Stopped by id so its counters are final rather than a
                // snapshot of a session still running.
                Feed::Raw(receiver) => engine
                    .stop_session(receiver.id())
                    .unwrap_or_else(|| receiver.stats()),
                // A coded session has no `stop_session` of its own; it
                // stops with the engine below, and its counters are read
                // here in the shape every consumer expects.
                Feed::Coded(_) => stream.stats(),
            })
            .collect();
        engine.shutdown();
        finals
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
                "this stream set cannot be patched: it was not opened with room for flows to                  join (a replayed capture, or a window opened before MV-03's live join)"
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
            if let Some(receiver) = stream.receiver() {
                match engine.leave_receiver(&group, receiver) {
                    Ok(_) => retired.push(stream.label().to_string()),
                    Err(e) => {
                        lunalux_log::say!("multiview: {}: {e}", stream.label());
                    }
                }
            }
        }

        let mut streams: Vec<Arc<RunningSource>> = Vec::with_capacity(wanted.len());
        for (slot, spec) in wanted.iter().enumerate() {
            if let Some(existing) = kept[slot].take() {
                streams.push(existing);
                continue;
            }
            streams.push(Arc::new(join_one(&mut engine, &group, spec)?));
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
            audio: self.audio.clone(),
        })
    }
}

/// Everything one spec needs before any thread is started, so that every
/// failure a human can fix is reported before the first socket is bound.
enum Prepared {
    /// A live or synthetic stream: a config wanting a socket, which is
    /// what [`Engine::add_receivers`] takes a whole set of.
    Socket { config: ReceiverConfig },
    /// A **compressed** live stream (MV-02): its own socket and its own
    /// session, because `add_receivers` is the uncompressed path's
    /// shared-tap call and a coded session is not one of those.
    ///
    /// Not sharing the tap is a real cost and is worth naming: a wall of
    /// nine compressed tiles would be nine taps, which is the shape M4-08
    /// measured at 37.6% loss. It does not bite yet — the caller this
    /// arrives for receives *one* compressed stream, the re-send, to
    /// prove the round trip — and joining a coded flow onto the shared
    /// tap is the same `lunalux-net` contract change MV-01's review
    /// already queued for the patch path. Said here so that whoever
    /// builds the compressed multiviewer finds it written down rather
    /// than measured.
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
    start_growable(specs, 0)
}

/// [`start`], with room for `headroom` more tiles to be routed onto the
/// same RX thread while the window is open (MV-03).
///
/// A multiviewer passes its layout's tile count. That is what makes a
/// patch a *join* rather than a new engine — one thread, one tap, and the
/// tiles that did not change never notice.
pub fn start_growable(specs: &[SourceSpec], headroom: usize) -> Result<RunningSources, String> {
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

    let mut streams: Vec<Option<RunningSource>> = (0..prepared.len()).map(|_| None).collect();
    // Held for as long as the sessions are: a `CodecPlugin` borrows its
    // dylib's lifetime from the registry that loaded it, so dropping one
    // here would unload a decoder mid-stream.
    let mut registries = Vec::new();

    if !socket_indices.is_empty() {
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
            .add_receivers_growable(configs, headroom)
            .map_err(|e| {
                format!(
                    "joining {}: {e}",
                    socket_indices
                        .iter()
                        .map(|index| labels[*index].as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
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
            });
        }
    }

    // The compressed streams, each on its own session. See
    // `Prepared::Coded` for why they do not share the tap and what it
    // will take for them to.
    for index in 0..prepared.len() {
        let Prepared::Coded { config, codec_dir } = &prepared[index] else {
            continue;
        };
        let registry = lunalux_codec_host::CodecRegistry::load(codec_dir.as_deref())
            .map_err(|e| format!("{}: looking for codec plugins: {e}", labels[index]))?;
        for note in registry.notes() {
            lunalux_log::say!("viewer-dev: {note}");
        }
        // Resolved by the **media subtype the stream declares**, not by a
        // codec id someone typed: the wire carries a media type, and a
        // plugin answers for one. A stream nothing can decode is refused
        // by name here, before a window opens, rather than showing as a
        // tile that never gets a picture.
        let plugin = registry
            .find_by_subtype(&config.media_subtype)
            .ok_or_else(|| {
                format!(
                    "{}: this stream is `video/{}` and no plugin here decodes it. Loaded: {}. \
                     A plugin is a dylib in the codec directory; --codec-dir points at another \
                     one.",
                    labels[index],
                    config.media_subtype,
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
            })?
            .clone();
        let frame_rate = config.frame_rate;
        let receiver = engine
            .add_coded_receiver((**config).clone(), &plugin)
            .map_err(|e| format!("{}: {e}", labels[index]))?;
        streams[index] = Some(RunningSource {
            feed: Feed::Coded(Box::new(receiver)),
            frame_rate,
            description: descriptions[index].clone(),
            label: labels[index].clone(),
            timebase: Arc::clone(&clock),
            spec: specs[index].clone(),
            _generator: generators[index].take(),
        });
        registries.push(registry);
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
        });
    }

    let streams: Vec<RunningSource> = streams
        .into_iter()
        .map(|stream| stream.expect("every spec was socket-backed, compressed, or a replay"))
        .collect();

    // Started last, after every picture is running: a sound device that
    // will not open must not be the reason a viewer shows nothing.
    let audio = audio_side.and_then(|(index, side)| {
        start_audio(&mut engine, index, streams[index].label().to_string(), side)
    });

    Ok(RunningSources {
        shared: Arc::new(Shared {
            engine: Mutex::new(engine),
            group,
            _codecs: registries,
        }),
        streams: streams.into_iter().map(Arc::new).collect(),
        audio,
    })
}

/// Start one tile's stream on a thread that is already running (MV-03).
///
/// Only the live kinds can join: a replayed capture is its own packet
/// source and has no flow to put on a shared tap, and a synthetic tile
/// starts a generator of its own. Both are refused by name rather than
/// silently producing an empty tile.
fn join_one(
    engine: &mut Engine,
    group: &RxGroup,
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
            let Prepared::Socket { config } = prepared else {
                return Err(format!(
                    "{label}: a compressed stream cannot join a live tap yet — it needs a \
                     session of its own, which is the follow-up MV-03's notes name"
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
                _generator: None,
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
