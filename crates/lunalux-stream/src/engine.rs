//! The engine container: N sessions, one clock, clean startup and teardown.
//!
//! An [`Engine`] owns sessions and hands out [`Receiver`] handles. It is
//! deliberately thin — a session needs nothing from its engine once it is
//! running, which is exactly why sessions are isolated from each other. What
//! the engine adds is the shared timebase, identity, and a teardown that
//! actually joins threads instead of hoping.

use std::fmt;
use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lunalux_net::{
    list_interfaces, spawn_rx, spawn_rx_fanout, BufferPool, ConsumerId, FlowId, InterfaceSelector,
    ReceivePath, RxConfig, RxLink, RxLinkSnapshot, RxLoopSnapshot, RxSocket, RxSocketConfig,
    RxThread, SendPath, ThreadReservation, TxPacerSnapshot,
};
use lunalux_sdp::StreamDescription;
use lunalux_timebase::{MediaTime, TimeBase};

use crate::audio_config::AudioReceiverConfig;
use crate::audio_frame::AudioFrame;
use crate::audio_session::AudioReceiverSession;
use crate::audio_stats::{AudioSessionStats, AudioSessionStatsSnapshot};
use crate::coded_config::{CodedReceiverConfig, CodedSenderConfig};
use crate::coded_sender::{CodedSenderSession, ProducerSide};
use crate::coded_session::CodedReceiverSession;
use crate::coded_stats::{
    CodedSenderStats, CodedSenderStatsSnapshot, CodedSessionStats, CodedSessionStatsSnapshot,
};
use crate::config::ReceiverConfig;
use crate::drain::DrainSnapshot;
use crate::error::StreamError;
use crate::frame::{FrameBuf, FrameIntegrity, FramePool, VideoFrame};
use crate::planar_frame::{PlanarFrame, PlanarFramePool};
use crate::queue::{Delivery, FrameReceiver, FrameSender};
use crate::rtcp_session::{self, RtcpReceiver, RtcpReceiverConfig, RtcpReceiverSession};
use crate::sender::SenderSession;
use crate::sender_config::SenderConfig;
use crate::sender_stats::{SenderStats, SenderStatsSnapshot};
use crate::session::{ReceiverSession, SessionId};
use crate::source::PacketSource;
use crate::stats::{SessionStats, SessionStatsSnapshot};

/// A consumer's handle on one receiver session: where its frames come out,
/// and what its counters say.
///
/// Dropping it does *not* stop the session (that is the engine's job); it
/// only tells the session nobody is listening, which the session records as
/// `frames_dropped_consumer` and otherwise survives.
#[derive(Debug)]
pub struct Receiver {
    id: SessionId,
    name: String,
    frames: FrameReceiver,
    stats: Arc<SessionStats>,
    receive_path: Option<ReceivePath>,
    receive_path_note: Option<String>,
    thread_policy: Option<ThreadReservation>,
    /// The interface watch for this session's flow, captured while the
    /// packet source was still in the engine's hands — the same moment,
    /// and for the same reason, as `receive_path`.
    link: Option<RxLink>,
    /// Which flow slot this session occupies on its shared RX thread
    /// (MV-03), for every receiver on a **growable** thread — whether it
    /// was there at startup or joined later.
    ///
    /// Both kinds have a slot and both slots are reusable. Retiring one
    /// does not renumber anything: `leave_flow` marks it free and the next
    /// join takes it, which is what makes a wall routed all afternoon come
    /// back to the headroom it started with.
    ///
    /// `None` on a thread that was not opened growable, where there is no
    /// slot machinery to take part in.
    flow: Option<FlowId>,
    /// Which consumer of that flow this session is (MV-28). One source on
    /// two tiles is one flow with two consumers, and a tile leaving takes
    /// only its own off — the flow's slot goes back only with its last.
    consumer: Option<ConsumerId>,
}

impl Receiver {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The frame queue: `try_recv`, `recv`, `recv_timeout`, `try_recv_latest`.
    pub fn frames(&self) -> &FrameReceiver {
        &self.frames
    }

    /// Counters as of now. Keeps working after the session is torn down.
    pub fn stats(&self) -> SessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// What this session's thread has been doing between packets, per
    /// [`SessionStats::drain`]. Also keeps working after teardown.
    pub fn drain(&self) -> DrainSnapshot {
        self.stats.drain()
    }

    /// Keep one frame in `stride` (MV-20): 2 is a wall's half rate, 1
    /// every frame. Takes effect at the next frame boundary, with no
    /// restart; the frames in between are counted and dropped before
    /// placement, and their loss is still counted.
    pub fn set_frame_stride(&self, stride: u32) {
        self.stats.set_frame_stride(stride);
    }

    /// Which receive backend this session's packets are arriving over, or
    /// `None` for a session fed by something other than the network (a
    /// replayed capture, a test harness).
    ///
    /// Worth surfacing this far up because it is not a detail: on Darwin
    /// the difference between the BPF path and the socket path is the
    /// difference between a clean 1080p60 and half of it (ADR 0012), so
    /// any measurement that did not record which one it used cannot be
    /// interpreted. `probe live` prints it at session start.
    ///
    /// It is also the resolution of every `rx_time` this session's packets
    /// carry, and therefore of `stats().latency`'s arrival side (M3-04):
    /// [`ReceivePath::Bpf`] means `rx_time` is anchored once per receive
    /// batch, not stamped per packet by the kernel — see `crate::latency`'s
    /// module docs.
    pub fn receive_path(&self) -> Option<ReceivePath> {
        self.receive_path
    }

    /// Why the preferred receive backend is not the one in use, if it is
    /// not — usually a host that has not been granted packet capture.
    pub fn receive_path_note(&self) -> Option<&str> {
        self.receive_path_note.as_deref()
    }

    /// The real-time reservation in force on this session's thread, or
    /// `None` at ordinary priority.
    ///
    /// Surfaced here for the same reason as `receive_path`: it is the
    /// difference between a session that keeps draining its queue on a busy
    /// machine and one that does not (M2-10), so a measurement that did not
    /// record it cannot be interpreted.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// What has happened to the interface this session's stream arrives
    /// on: whether it is still there, and whether it went away and has
    /// been rejoined (V-03).
    ///
    /// `None` for a session that named no interface, and for one fed by a
    /// replayed capture — neither has an interface whose return could be
    /// noticed. Cheap enough to call on every redraw: it reads a handful
    /// of relaxed atomics.
    pub fn link(&self) -> Option<RxLinkSnapshot> {
        self.link.as_ref().map(RxLink::snapshot)
    }

    /// Which flow of a growable shared RX thread this session reads, or
    /// `None` for a session that is not on one (its own socket, a replayed
    /// capture, a test harness).
    ///
    /// Exposed by MV-05 so a *mixed* wall can prove the property that brief
    /// is about: every tile — compressed or not — naming a flow on the one
    /// group is what "all live on one tap" means, and it is checkable
    /// rather than inferred from a session count that would read the same
    /// either way.
    pub fn flow(&self) -> Option<FlowId> {
        self.flow
    }

    /// Drop the handle but keep the frame queue.
    pub fn into_frames(self) -> FrameReceiver {
        self.frames
    }
}

/// A consumer's handle on one audio receiver session: where its audio comes
/// out, and what its counters say.
///
/// The audio twin of [`Receiver`], and deliberately the same shape — the
/// difference between the two essences belongs in the session, not in how a
/// consumer holds one. Dropping it does not stop the session; it only tells
/// the session nobody is listening, which it records as
/// `packets_dropped_consumer` and otherwise survives.
#[derive(Debug)]
pub struct AudioReceiver {
    id: SessionId,
    name: String,
    audio: FrameReceiver<AudioFrame>,
    stats: Arc<AudioSessionStats>,
    format: st2110_core::audio::AudioFormat,
    receive_path: Option<ReceivePath>,
    receive_path_note: Option<String>,
    thread_policy: Option<ThreadReservation>,
    link: Option<RxLink>,
}

impl AudioReceiver {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The audio queue: `try_recv`, `recv`, `recv_timeout`,
    /// `try_recv_latest`. One [`AudioFrame`] per ST 2110-30 packet.
    pub fn audio(&self) -> &FrameReceiver<AudioFrame> {
        &self.audio
    }

    /// What the samples are — the same format every frame this session
    /// delivers carries.
    pub fn format(&self) -> st2110_core::audio::AudioFormat {
        self.format
    }

    /// Counters as of now. Keeps working after the session is torn down.
    pub fn stats(&self) -> AudioSessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// Which receive backend this session's packets are arriving over, or
    /// `None` for a session fed by something other than the network. Worth
    /// surfacing for the same reason as [`Receiver::receive_path`]: it is
    /// also the resolution of every `arrival` stamp this session reports.
    pub fn receive_path(&self) -> Option<ReceivePath> {
        self.receive_path
    }

    /// Why the preferred receive backend is not the one in use, if it is
    /// not.
    pub fn receive_path_note(&self) -> Option<&str> {
        self.receive_path_note.as_deref()
    }

    /// The real-time reservation in force on this session's thread, or
    /// `None` at ordinary priority.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// What has happened to the interface this session's stream arrives
    /// on (V-03).
    pub fn link(&self) -> Option<RxLinkSnapshot> {
        self.link.as_ref().map(RxLink::snapshot)
    }

    /// Drop the handle but keep the audio queue.
    pub fn into_audio(self) -> FrameReceiver<AudioFrame> {
        self.audio
    }
}

/// A producer's handle on one sender session: where its frames go in, what
/// it is telling the world it is, and what its counters say.
///
/// Dropping it stops nothing directly (that is the engine's job), but a
/// sender with no producer runs out of frames, which it reports as
/// [`SenderStatsSnapshot::slots_skipped`] rather than as a fault.
#[derive(Debug)]
pub struct Sender {
    id: SessionId,
    name: String,
    frames: FrameSender,
    pool: FramePool,
    stats: Arc<SenderStats>,
    description: StreamDescription,
    destination: SocketAddrV4,
    local_addr: SocketAddrV4,
    /// The audio flow's own source address, when there is one (OBS-22).
    audio_local_addr: Option<SocketAddrV4>,
    /// Whether the video essence is sent (`SenderConfig::send_video`).
    sends_video: bool,
    rtcp_port: Option<u16>,
    audio: Option<crate::AudioConfig>,
    send_path: SendPath,
    thread_policy: Option<ThreadReservation>,
    tx_thread_policy: Option<ThreadReservation>,
    format: st2110_core::format::VideoFormat,
    width: u32,
    height: u32,
    submitted: AtomicU64,
}

impl Sender {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, which is also its SDP session name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Take a frame buffer to fill, or `None` if every one is still in
    /// flight.
    ///
    /// The frame-pool mirror of the receive path's: `None` is
    /// backpressure, not loss — nothing has been dropped, the producer is
    /// simply ahead of the media clock and should wait. The buffer's
    /// contents are whatever the last frame left in it, so fill all of it.
    pub fn acquire(&self) -> Option<FrameBuf> {
        self.pool.acquire()
    }

    /// Hand a filled frame buffer to the sender.
    ///
    /// Never blocks and never fails. [`Delivery::EvictedOldest`] means the
    /// producer is outrunning the media clock and the *oldest* queued
    /// frame was dropped to make room — newest-wins, because a live source
    /// that falls behind should send the current picture rather than crawl
    /// through a backlog. [`Delivery::NoConsumer`] means the session has
    /// stopped. Both are counted.
    pub fn submit(&self, data: FrameBuf) -> Delivery {
        let index = self.submitted.fetch_add(1, Ordering::Relaxed);
        self.submit_frame(VideoFrame {
            format: self.format,
            width: self.width,
            height: self.height,
            data,
            // Assigned by the session from its own media clock — a
            // producer does not get to choose when a frame happens. See
            // `submit_frame` for the whole list.
            rtp_time: 0,
            arrival: MediaTime(0),
            integrity: FrameIntegrity::Complete,
            index,
        })
    }

    /// Submit a whole [`VideoFrame`] — for a producer that already has
    /// one, such as a receiver session's output being relayed.
    ///
    /// Only [`VideoFrame::data`] is transmitted. `rtp_time`, `arrival`,
    /// `integrity` and `index` describe a frame that was *received*, and a
    /// sender assigns its own: its RTP timestamps come from its own
    /// free-running media clock (see [`crate::sender`]), which is what
    /// makes `a=mediaclk:direct` true of the stream it emits.
    pub fn submit_frame(&self, frame: VideoFrame) -> Delivery {
        let delivery = self.frames.send(frame);
        match delivery {
            Delivery::Queued => self.stats.frames_submitted(1),
            Delivery::EvictedOldest => {
                self.stats.frames_submitted(1);
                self.stats.frames_dropped_queue_full(1);
            }
            Delivery::NoConsumer => self.stats.frames_dropped_no_session(1),
        }
        delivery
    }

    /// Frames the sender has accepted and not yet packetized.
    pub fn queued(&self) -> usize {
        self.frames.queued()
    }

    /// Bytes in one frame of this sender's format and geometry — the
    /// length of every buffer [`acquire`](Self::acquire) hands out.
    pub fn frame_bytes(&self) -> usize {
        self.pool.frame_bytes()
    }

    /// Counters as of now. Keeps working after the session is torn down.
    pub fn stats(&self) -> SenderStatsSnapshot {
        self.stats.snapshot()
    }

    /// How well the TX thread held its burst boundaries, and what that
    /// cost — a function of the machine, not of the stream, which is why
    /// it is read separately from [`stats`](Self::stats). See
    /// [`SenderStats::pacer`].
    pub fn pacer(&self) -> TxPacerSnapshot {
        self.stats.pacer()
    }

    /// When the producer's frames reached the session thread, against the
    /// slots they went out in (MV-22). Read beside [`pacer`](Self::pacer):
    /// together they say whether a late packet was handed over late or
    /// left late.
    pub fn handover(&self) -> crate::HandOverSnapshot {
        self.stats.handover()
    }

    /// The SDP describing what this sender is emitting: the description a
    /// receiver needs, and the one NMOS will publish at M6.
    ///
    /// Generated from the running configuration and the session timebase's
    /// own account of itself, so it declares what we honestly are — see
    /// [`crate::sender_config`].
    pub fn stream_description(&self) -> &StreamDescription {
        &self.description
    }

    /// The same description as SDP text.
    pub fn sdp(&self) -> String {
        self.description.to_sdp_string()
    }

    /// Where this sender's RTP is going.
    pub fn destination(&self) -> SocketAddrV4 {
        self.destination
    }

    /// The local address the flow leaves from — the `o=` line's address
    /// and the source a receiver's source-specific join will filter on.
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Where the video flow has got to — once the session has stopped,
    /// where it left off — for a new sender of the same stream to go on
    /// from ([`SenderConfig::continues`], OBS-22). `None` for an
    /// audio-only sender.
    pub fn video_continuity(&self) -> Option<crate::Continuity> {
        self.sends_video.then(|| crate::Continuity {
            next_sequence: self.stats.next_sequence(),
            source_port: self.local_addr.port(),
        })
    }

    /// The audio flow's half of [`Self::video_continuity`]
    /// ([`crate::AudioConfig::continues`]). `None` with no audio essence.
    pub fn audio_continuity(&self) -> Option<crate::Continuity> {
        self.audio_local_addr.map(|addr| crate::Continuity {
            next_sequence: u32::from(self.stats.audio_next_sequence()),
            source_port: addr.port(),
        })
    }

    /// Where this sender's RTCP Sender Reports are going, or `None` if it
    /// is emitting none.
    pub fn rtcp_port(&self) -> Option<u16> {
        self.rtcp_port
    }

    /// The audio essence this sender is also emitting, or `None` for a
    /// video-only sender. Its destination, format, packet time and RTCP
    /// port are the ones the `m=audio` section declares.
    pub fn audio(&self) -> Option<&crate::AudioConfig> {
        self.audio.as_ref()
    }

    /// Which syscall the TX thread is putting bytes on the wire with.
    pub fn send_path(&self) -> SendPath {
        self.send_path
    }

    /// The real-time reservation in force on this session's own thread,
    /// or `None` at ordinary priority.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// The reservation in force on the TX thread underneath it — the one
    /// that actually holds the burst boundaries (ADR 0009). Read back
    /// from the kernel, not echoed from the request.
    pub fn tx_thread_policy(&self) -> Option<ThreadReservation> {
        self.tx_thread_policy
    }
}

/// A shared RX thread that can take flows while it runs (MV-03).
///
/// Handed out by [`Engine::add_receivers_growable`] and given back to
/// [`Engine::join_receiver`], so a patch lands on *this* tap rather than
/// opening another — a tap per flow being the configuration M4-08
/// measured at 37.6% loss.
///
/// It carries the thread's own settings rather than letting a later caller
/// choose them, because a tile patched at noon must behave exactly like
/// one that was there at startup: same queue depth, same buffers, same
/// backend. A patch is a change of picture, never a change of receive
/// configuration.
#[derive(Debug, Clone)]
pub struct RxGroup {
    thread: usize,
    queue_capacity: usize,
    buffer_bytes: usize,
    receive_path: Option<ReceivePath>,
    receive_path_note: Option<String>,
}

impl RxGroup {
    /// The receive queue depth every flow on this thread has.
    pub fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    /// The packet buffer size every flow on this thread has.
    pub fn buffer_bytes(&self) -> usize {
        self.buffer_bytes
    }

    /// Which backend this thread is taking packets off the network with.
    pub fn receive_path(&self) -> Option<ReceivePath> {
        self.receive_path
    }
}

/// A producer's handle on one **compressed** sender session.
///
/// The same shape as [`Sender`], deliberately: a producer that fills
/// frames does not learn anything new because the essence is compressed,
/// which is app-family invariant 2 surviving ADR 0026 intact.
#[derive(Debug)]
pub struct CodedSender {
    id: SessionId,
    name: String,
    /// Whichever producer door this session was configured with. Exactly
    /// one is ever built, and the other's methods say so rather than
    /// failing silently.
    frames: crate::coded_sender::ProducerSide,
    stats: Arc<CodedSenderStats>,
    description: StreamDescription,
    destination: SocketAddrV4,
    local_addr: SocketAddrV4,
    thread_policy: Option<ThreadReservation>,
    format: st2110_core::format::VideoFormat,
    width: u32,
    height: u32,
    submitted: AtomicU64,
}

impl CodedSender {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, which is also its SDP session name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Take a frame buffer to fill, or `None` if every one is in flight.
    ///
    /// Identical to [`Sender::acquire`] — including that the buffer's
    /// storage may be host bytes or a surface (ADR 0025) without the
    /// producer being told which.
    ///
    /// `None` also on a sender configured for planar frames, whose
    /// producer door is [`Self::acquire_planar`]: the two shapes are not
    /// interchangeable, and handing back a packed buffer a planar session
    /// would never read would be worse than saying nothing.
    pub fn acquire(&self) -> Option<FrameBuf> {
        match &self.frames {
            ProducerSide::Packed { pool, .. } => pool.acquire(),
            ProducerSide::Planar { .. } => None,
        }
    }

    /// Hand a filled frame buffer to the sender. Never blocks, never
    /// fails; newest-wins, and both outcomes are counted.
    pub fn submit(&self, data: FrameBuf) -> Delivery {
        let ProducerSide::Packed { frames, .. } = &self.frames else {
            return Delivery::NoConsumer;
        };
        let index = self.submitted.fetch_add(1, Ordering::Relaxed);
        let delivery = frames.send(VideoFrame {
            format: self.format,
            width: self.width,
            height: self.height,
            data,
            // Assigned by the session from its own media clock: a producer
            // does not get to choose when a frame happens.
            rtp_time: 0,
            arrival: MediaTime(0),
            integrity: FrameIntegrity::Complete,
            index,
        });
        if delivery == Delivery::EvictedOldest {
            self.stats.frames_dropped_queue_full(1);
        }
        delivery
    }

    /// Take a **planar** frame to fill, or `None` if every one is out.
    ///
    /// The producer entry of `ProducerFrames::Planar`, and the same
    /// contract as [`Self::acquire`] one shape along: never blocks, and a
    /// producer that gets `None` is ahead of the encoder and should skip
    /// this frame rather than wait.
    ///
    /// `None` on a packed sender, for the reason [`Self::acquire`] gives.
    pub fn acquire_planar(&self) -> Option<PlanarFrame> {
        match &self.frames {
            ProducerSide::Planar { pool, .. } => pool.acquire(),
            ProducerSide::Packed { .. } => None,
        }
    }

    /// Hand a filled planar frame to the sender. Never blocks, never
    /// fails; newest-wins, and both outcomes are counted.
    ///
    /// The frame goes to `encode_begin` as it is — no conversion, no
    /// staging, and when its planes are platform surfaces no copy of any
    /// kind. That is the whole point of this door.
    pub fn submit_planar(&self, frame: PlanarFrame) -> Delivery {
        let ProducerSide::Planar { frames, .. } = &self.frames else {
            return Delivery::NoConsumer;
        };
        self.submitted.fetch_add(1, Ordering::Relaxed);
        let delivery = frames.send(frame);
        if delivery == Delivery::EvictedOldest {
            self.stats.frames_dropped_queue_full(1);
        }
        delivery
    }

    /// The planar frame pool this sender hands out of, or `None` on a
    /// packed one.
    ///
    /// A GPU producer needs it for one thing the frames themselves cannot
    /// answer: how many distinct [`PlanarFrame::slot`] values exist, so it
    /// can size the table of textures it wraps them in once rather than
    /// growing one per frame.
    pub fn planar_pool(&self) -> Option<&PlanarFramePool> {
        match &self.frames {
            ProducerSide::Planar { pool, .. } => Some(pool),
            ProducerSide::Packed { .. } => None,
        }
    }

    /// Whether the frames this sender hands the codec are platform
    /// surfaces — **the surface path, asserted rather than assumed**.
    ///
    /// `codec-plugin.md`'s surface rule engages only when the frames'
    /// chroma matches the codec's configuration, and a machine can refuse
    /// a surface allocation besides. A caller for which host planes would
    /// be a failure rather than a slower success (MV-02: a wall that
    /// staged is a wall that did not do the thing) asks here and refuses
    /// for itself.
    pub fn surface_path(&self) -> bool {
        self.stats.snapshot().stage_is_surface
    }

    /// What this sender is telling the world it is: the SDP a receiver is
    /// handed, carrying `a=rtpmap:<pt> <subtype>/90000` — ADR 0026
    /// decision 3's private mapping, said plainly.
    pub fn sdp(&self) -> String {
        self.description.to_sdp_string()
    }

    /// The typed twin of [`sdp`](Self::sdp).
    pub fn description(&self) -> &StreamDescription {
        &self.description
    }

    /// Where this flow is going.
    pub fn destination(&self) -> SocketAddrV4 {
        self.destination
    }

    /// The address the flow actually leaves from.
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Where the flow has got to — once the session has stopped, where it
    /// left off — for a new sender of the same stream to go on from
    /// ([`CodedSenderConfig::continues`](crate::CodedSenderConfig::continues),
    /// OBS-22).
    pub fn continuity(&self) -> crate::Continuity {
        crate::Continuity {
            next_sequence: self.stats.next_sequence(),
            source_port: self.local_addr.port(),
        }
    }

    /// Counters as of now — including the three a compressed essence owes
    /// the panel: bits, packets and encode milliseconds.
    pub fn stats(&self) -> CodedSenderStatsSnapshot {
        self.stats.snapshot()
    }

    /// What this sender did **since the last time this was called**, and
    /// resetting that window (C-08).
    ///
    /// For a periodic tick, and for one caller only: two would each see
    /// part of an interval and neither would see it whole. See
    /// [`CodedSenderInterval`] for why a cumulative mean is not enough —
    /// the short version is that a 45-minute average cannot show the
    /// minute the machine got hot.
    pub fn take_interval(&self) -> crate::CodedSenderInterval {
        self.stats.take_interval()
    }

    /// How well the TX thread held its burst boundaries — the machine's
    /// figures, read apart from [`stats`](Self::stats) as
    /// [`Sender::pacer`] is.
    pub fn pacer(&self) -> TxPacerSnapshot {
        self.stats.pacer()
    }

    /// When the producer's frames reached the session thread, against the
    /// slots they went out in (MV-22). See [`Sender::handover`].
    pub fn handover(&self) -> crate::HandOverSnapshot {
        self.stats.handover()
    }

    /// Frames waiting in the submit queue. A producer watches this to
    /// keep from evicting its own older frames.
    pub fn queued(&self) -> usize {
        match &self.frames {
            ProducerSide::Packed { frames, .. } => frames.queued(),
            ProducerSide::Planar { frames, .. } => frames.queued(),
        }
    }

    /// The real-time reservation in force on the session thread.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }
}

/// A consumer's handle on one **compressed** receiver session.
#[derive(Debug)]
pub struct CodedReceiver {
    id: SessionId,
    name: String,
    frames: FrameReceiver,
    /// The GPU-resident frames, for a receiver started in
    /// [`ConsumerFrames::Gpu`](crate::ConsumerFrames::Gpu) mode (LX-09).
    gpu_frames: Option<FrameReceiver<crate::GpuVideoFrame>>,
    stats: Arc<CodedSessionStats>,
    receive_path: Option<ReceivePath>,
    thread_policy: Option<ThreadReservation>,
    /// What the RX loop feeding this session is running under (LX-09).
    rx_thread_policy: Option<ThreadReservation>,
    /// What the decode thread is running under (LX-15).
    decode_thread_policy: Option<ThreadReservation>,
    /// The flow slot this session holds on a growable shared RX thread,
    /// for [`Engine::leave_coded_receiver`] to give back (MV-05).
    ///
    /// `None` for a session on its own socket, where there is no slot
    /// machinery to take part in — exactly as [`Receiver::flow`] means it.
    flow: Option<FlowId>,
    /// Which consumer of that flow this session is (MV-28), as
    /// `Receiver`'s.
    consumer: Option<ConsumerId>,
    /// The interface watch for this session's stream (C-07).
    ///
    /// The `RxFlow` a coded join returns has carried this since MV-03,
    /// exactly as the raw one does; `join_coded_receiver` simply dropped
    /// it. MV-02 had flagged the accessor as "the -22 session's to grow"
    /// and MV-05 noted it had become cheap.
    link: Option<RxLink>,
}

impl CodedReceiver {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Keep one frame in `stride` (MV-20), exactly as
    /// [`Receiver::set_frame_stride`] does: a skipped frame is never
    /// decoded.
    pub fn set_frame_stride(&self, stride: u32) {
        self.stats.set_frame_stride(stride);
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The decoded frames: `try_recv`, `recv`, `recv_timeout`,
    /// `try_recv_latest`. The same delivery contract every other video
    /// session in this engine has — a consumer cannot tell from this
    /// queue that the stream was compressed, which is the point.
    pub fn frames(&self) -> &FrameReceiver {
        &self.frames
    }

    /// The decoded frames as GPU-resident planes, for a receiver whose
    /// config asked for [`ConsumerFrames::Gpu`](crate::ConsumerFrames::Gpu)
    /// (LX-09); `None` for a packed one. In that mode
    /// [`frames`](Self::frames) stays connected and empty for the session's
    /// life — every frame arrives here instead, and nothing is packed.
    pub fn gpu_frames(&self) -> Option<&FrameReceiver<crate::GpuVideoFrame>> {
        self.gpu_frames.as_ref()
    }

    /// Counters as of now — including decode milliseconds and the
    /// separate accounts of what the network lost and what the codec
    /// refused.
    pub fn stats(&self) -> CodedSessionStatsSnapshot {
        self.stats.snapshot()
    }

    /// A handle on the counters that keeps working after this handle is
    /// consumed by [`into_frames`](Self::into_frames) — which a consumer
    /// running on its own thread needs, since the queue goes with it.
    pub fn stats_handle(&self) -> Arc<CodedSessionStats> {
        Arc::clone(&self.stats)
    }

    /// Which receive backend this session's packets arrive over.
    pub fn receive_path(&self) -> Option<ReceivePath> {
        self.receive_path
    }

    /// The real-time reservation in force on the session thread.
    pub fn thread_policy(&self) -> Option<ThreadReservation> {
        self.thread_policy
    }

    /// The real-time class in force on the RX loop that feeds this session
    /// (LX-09) — a Mach reservation on Darwin, `SCHED_FIFO` on Linux, or
    /// `None` at ordinary priority. Read back, never the request.
    pub fn rx_thread_policy(&self) -> Option<ThreadReservation> {
        self.rx_thread_policy
    }

    /// The real-time class in force on this session's decode thread
    /// (LX-15) — `SCHED_FIFO` 22 on Linux, below the session thread and
    /// above the pacers; a Mach reservation sized from the measured decode
    /// time on Darwin; `None` at ordinary priority. Read back, never the
    /// request.
    pub fn decode_thread_policy(&self) -> Option<ThreadReservation> {
        self.decode_thread_policy
    }

    /// Which flow of a growable shared RX thread this session reads, or
    /// `None` for one on its own socket. See [`Receiver::flow`].
    pub fn flow(&self) -> Option<FlowId> {
        self.flow
    }

    /// What has happened to the interface this session's stream arrives
    /// on (V-03), exactly as [`Receiver::link`] reports it.
    ///
    /// It matters more on a mixed wall than it ever did on a standalone
    /// compressed viewer: one tile saying "cable gone" while its
    /// neighbour on the same cable says nothing reads as a bug in the
    /// tool rather than as news about the cable.
    ///
    /// `None` for a session on its own socket or one that named no
    /// interface — neither has an interface whose return could be
    /// noticed.
    pub fn link(&self) -> Option<RxLinkSnapshot> {
        self.link.as_ref().map(RxLink::snapshot)
    }

    /// Drop the handle but keep the frame queue.
    pub fn into_frames(self) -> FrameReceiver {
        self.frames
    }
}

/// Owns the running sessions and the clock they share.
///
/// ```no_run
/// use std::sync::Arc;
/// use lunalux_stream::{Engine, ReceiverConfig};
/// use lunalux_timebase::{SystemTimeBase, TimeBase};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let sdp = lunalux_sdp::parse(&std::fs::read_to_string("stream.sdp")?)?;
/// let config = ReceiverConfig::from_stream_description(&sdp.description)?;
///
/// let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
/// let mut engine = Engine::new(timebase);
/// let receiver = engine.add_receiver(config)?;
///
/// while let Some(frame) = receiver.frames().recv() {
///     println!("frame {} {} {}", frame.index, frame.rtp_time, frame.integrity);
/// }                                  // frame dropped -> buffer recycled
/// eprintln!("{:?}", receiver.stats());
/// # Ok(())
/// # }
/// ```
pub struct Engine {
    timebase: Arc<dyn TimeBase>,
    sessions: Vec<ReceiverSession>,
    audio_sessions: Vec<AudioReceiverSession>,
    rtcp_sessions: Vec<RtcpReceiverSession>,
    senders: Vec<SenderSession>,
    /// ST 2110-22's sessions. Separate vectors rather than a common trait
    /// object: a compressed session is a different kind of thing with
    /// different counters, and flattening the two would cost every reader
    /// of `stats()` a match it does not want.
    coded_senders: Vec<CodedSenderSession>,
    coded_sessions: Vec<CodedReceiverSession>,
    /// The shared RX threads [`Engine::add_receivers`] started, held for
    /// as long as the sessions reading them. Dropping one stops its
    /// thread, so the engine owns them rather than any single session —
    /// no session on a shared thread can end the others' stream by going
    /// away.
    rx_threads: Vec<RxThread>,
    next_id: u64,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `dyn TimeBase` is not Debug (a clock is not data); report what it
        // says about itself instead.
        f.debug_struct("Engine")
            .field("clock", &self.timebase.quality().source)
            .field("sessions", &self.sessions.len())
            .field("audio_sessions", &self.audio_sessions.len())
            .field("rtcp_sessions", &self.rtcp_sessions.len())
            .field("senders", &self.senders.len())
            .field("coded_senders", &self.coded_senders.len())
            .field("coded_sessions", &self.coded_sessions.len())
            .field("rx_threads", &self.rx_threads.len())
            .finish()
    }
}

impl Engine {
    /// A new, empty engine on `timebase`.
    ///
    /// Every session it starts stamps its packets from this clock, so frames
    /// from different sessions are directly comparable — which is what A/V
    /// sync (M5) will need.
    pub fn new(timebase: Arc<dyn TimeBase>) -> Self {
        Self {
            timebase,
            sessions: Vec::new(),
            audio_sessions: Vec::new(),
            rtcp_sessions: Vec::new(),
            senders: Vec::new(),
            coded_senders: Vec::new(),
            coded_sessions: Vec::new(),
            rx_threads: Vec::new(),
            next_id: 0,
        }
    }

    /// The clock every session in this engine shares.
    pub fn timebase(&self) -> &Arc<dyn TimeBase> {
        &self.timebase
    }

    /// Open the sockets `config` describes and start a receiver session on
    /// them.
    ///
    /// The session gets its own RX thread, packet pool and frame pool, which
    /// is what makes it independent of every other session. Failures a human
    /// can fix (no such interface, group refused, permission denied) come back
    /// here, synchronously, before any thread is spawned.
    pub fn add_receiver(&mut self, config: ReceiverConfig) -> Result<Receiver, StreamError> {
        let socket = RxSocket::bind(&socket_config_for(&config))?;

        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let source = spawn_rx(
            vec![socket],
            pool,
            Arc::clone(&self.timebase),
            config.packet_queue_capacity,
        )?;

        // Captured before the source is moved into the session: this is
        // the only moment the engine can see which backend was selected,
        // and the only one at which the interface watch is reachable.
        let receive_path = Some(source.receive_path());
        let receive_path_note = source.receive_path_note().map(str::to_string);
        let link = source.link(FlowId(0));

        // One socket in the set, so this session's packets are flow 0.
        let mut receiver = self.add_receiver_with_source(config, source, FlowId(0))?;
        receiver.receive_path = receive_path;
        receiver.receive_path_note = receive_path_note;
        receiver.link = link;
        Ok(receiver)
    }

    /// Open the sockets `configs` describe and start one receiver session
    /// per config, **all reading one RX thread**.
    ///
    /// # Why this is not just `add_receiver` in a loop
    ///
    /// It is the difference between a receiver that scales to several
    /// signals and one that does not. On Darwin each `add_receiver` opens
    /// its own BPF tap, and a tap is a cost the kernel pays on *every*
    /// packet the interface receives, not only the ones that tap wants:
    /// N taps means N filter evaluations and N tap-point traversals for
    /// all of them. M4-08 measured it on `lo0` with the offered load held
    /// at three 1080p60 flows and only the tap count varied — 190k, 110k
    /// and 61k packets per second per sender for one, two and three taps.
    /// This wiring opens one tap, filtered to every configured flow, and
    /// demuxes in userspace by [`FlowId`] — the arrangement
    /// `packet-model.md` had in mind when it ratified `FlowId` *"so one RX
    /// thread can serve multiple streams"*.
    ///
    /// Everything else is unchanged: each session still owns its own
    /// thread, frame pool, delivery queue and counters, and a slow
    /// consumer on one still cannot stall another. What they now share is
    /// the packet pool and the RX thread, so the packet pool is sized as
    /// the sum of what the configs asked for.
    ///
    /// # One source, several destinations (V-05)
    ///
    /// Two configs naming the same group, port and interface are **two
    /// destinations for one arriving stream** — one camera in two viewer
    /// windows, which is the multiviewer's core operation and the reason
    /// ST 2110 uses multicast at all. This binds one socket for them and
    /// asks the RX thread for two consumers of that flow
    /// ([`lunalux_net::spawn_rx_fanout`]); both sessions then see every
    /// packet, and stopping one leaves the other receiving. Binding a
    /// second socket instead was the V-05 bug: on the BPF path the tap's
    /// flow table is keyed by `(interface, group, port)` and the second
    /// window received nothing, and for a unicast stream the second bind
    /// is refused outright.
    ///
    /// # When to use which
    ///
    /// Prefer this whenever more than one stream is being received.
    /// [`add_receiver`](Self::add_receiver) remains right for a single
    /// stream, and for a stream that must be isolated from the others down
    /// to the RX thread.
    ///
    /// Failures a human can fix (no such interface, group refused,
    /// permission denied) come back here, synchronously, before any thread
    /// is spawned. An empty `configs` is one of them: a shared RX thread
    /// with no flows would receive nothing.
    pub fn add_receivers(
        &mut self,
        configs: Vec<ReceiverConfig>,
    ) -> Result<Vec<Receiver>, StreamError> {
        self.add_receivers_growable(configs, 0, None)
            .map(|(_, r)| r)
    }

    /// [`add_receivers`](Self::add_receivers), with room for more flows to
    /// **join the same thread while it runs** (MV-03).
    ///
    /// The returned [`RxGroup`] names the thread, so a later
    /// [`join_receiver`](Self::join_receiver) lands on *this* tap rather
    /// than opening another — which is the whole point, because a tap per
    /// flow is the configuration M4-08 measured at 37.6% loss.
    ///
    /// `headroom` is how many more flows may ever join. A multiviewer
    /// passes its layout's tile count: the wall can then be routed all
    /// afternoon without the receive path allocating, because everything a
    /// join needs is reserved now.
    ///
    /// Since MV-05 a **compressed** flow spends that headroom too
    /// ([`join_coded_receiver`](Self::join_coded_receiver)), which is what
    /// makes a mixed wall one tap. It costs the same as a raw one: a -22
    /// receiver's packet pool and queue defaults are the -20 receiver's
    /// defaults, so the per-flow share reserved below covers either kind.
    ///
    /// An **empty** config set is allowed here and refused by
    /// `add_receivers`, and the difference is MV-03's: a wall whose tiles
    /// are all empty is a real thing to open, and it needs a thread ready
    /// for the first tile to be routed to. What it cannot do is open with
    /// no flows *and* no headroom, which would be a thread that can never
    /// receive anything.
    ///
    /// **`tap_interface` is what makes the empty set real** (RX-01).
    /// Until then this paragraph was aspirational: the layer below
    /// refused an empty socket set outright, because a BPF tap belongs to
    /// an interface and the sockets are what ordinarily name it. So the
    /// one wall whose entire purpose is to be routed to — a multiviewer
    /// with a layout and no `--sdp`, waiting for a controller — opened no
    /// thread, and the *first* stream patched into it was refused. The
    /// caller passes the interface it already knows (the multiviewer's
    /// `--iface`, the viewer's `iface`); it is consulted **only** when
    /// `configs` is empty, since otherwise the configs name their own.
    /// An empty set with headroom and no interface is refused by name.
    pub fn add_receivers_growable(
        &mut self,
        configs: Vec<ReceiverConfig>,
        headroom: usize,
        tap_interface: Option<&str>,
    ) -> Result<(RxGroup, Vec<Receiver>), StreamError> {
        self.add_receivers_growable_sized(configs, headroom, tap_interface, None)
    }

    /// An **empty** growable group whose packet buffers are
    /// `buffer_bytes` — for flows too large for the group a wall opened
    /// with (TR-10).
    ///
    /// A wall or a Viewer opens its group before it knows what will be
    /// routed to it, at the standard size, and
    /// [`join_receiver`](Self::join_receiver) refuses a flow whose
    /// datagrams would not fit rather than truncate them. A large-packet
    /// stream (ADR 0035) routed there later needs a group of its own
    /// size; this is it. Each slot's share of the pool is scaled to the
    /// buffer size, so the group holds about the bytes a standard one
    /// does in fewer, bigger buffers (decision 8) — and the standard group
    /// beside it is untouched, where sizing *it* for the largest datagram
    /// would have multiplied every standard tile's memory by six.
    pub fn add_rx_group_sized(
        &mut self,
        buffer_bytes: usize,
        headroom: usize,
        tap_interface: &str,
    ) -> Result<RxGroup, StreamError> {
        let (group, _) = self.add_receivers_growable_sized(
            Vec::new(),
            headroom,
            Some(tap_interface),
            Some(buffer_bytes),
        )?;
        Ok(group)
    }

    fn add_receivers_growable_sized(
        &mut self,
        configs: Vec<ReceiverConfig>,
        headroom: usize,
        tap_interface: Option<&str>,
        buffer_bytes_at_least: Option<usize>,
    ) -> Result<(RxGroup, Vec<Receiver>), StreamError> {
        if configs.is_empty() && headroom == 0 {
            return Err(StreamError::NoReceivers);
        }

        // Which distinct socket each config wants, and how many sessions
        // want that same one. Sessions asking for the same stream share a
        // socket and are separate consumers of its flow; the order is the
        // configs' own, so a flow's consumers come out in the order they
        // were asked for and can be handed back the same way.
        //
        // **A config asking for the very picture an earlier one does is not
        // a consumer at all** (MV-29): it is one more output of that
        // config's session — its `lead` — so the packets are read off the
        // flow once and reassembled once, however many tiles show them.
        let mut socket_configs: Vec<RxSocketConfig> = Vec::new();
        let mut consumers: Vec<usize> = Vec::new();
        let mut flow_of_config: Vec<usize> = Vec::with_capacity(configs.len());
        let mut lead_of_config: Vec<Option<usize>> = Vec::with_capacity(configs.len());
        for (index, config) in configs.iter().enumerate() {
            let wanted = socket_config_for(config);
            let flow = match socket_configs.iter().position(|open| *open == wanted) {
                Some(existing) => existing,
                None => {
                    socket_configs.push(wanted);
                    consumers.push(0);
                    socket_configs.len() - 1
                }
            };
            let lead = (0..index).find(|&earlier| {
                lead_of_config[earlier].is_none()
                    && flow_of_config[earlier] == flow
                    && configs[earlier].shares_reassembly_with(config)
            });
            if lead.is_none() {
                consumers[flow] += 1;
            }
            flow_of_config.push(flow);
            lead_of_config.push(lead);
        }

        let mut sockets = Vec::with_capacity(socket_configs.len());
        for socket_config in &socket_configs {
            sockets.push(RxSocket::bind(socket_config)?);
        }

        // One pool for the thread, sized as the sum of what the configs
        // asked for: the buffers are held by whichever flow's packets are
        // in flight, so a per-session share would leave a bursty stream
        // starved while its neighbour's share sat idle. The queue depth
        // stays per-flow — each session gets its own queue of the depth it
        // asked for — so the largest request wins rather than the sum.
        // Summing over *configs* rather than sockets is deliberate: a
        // fanned-out flow copies into a buffer per extra consumer, so the
        // pool has to cover the consumers, not the sockets.
        // Sized for what may *ever* be on this thread, not for what is on
        // it today: a flow that joins at noon draws from the same pool,
        // and a pool sized only for the tiles that happened to be filled
        // at startup would starve the wall as it was routed. `defaults`
        // stands in when the set is empty — an all-empty wall still needs
        // a thread with somewhere to put the first packet.
        let buffer_bytes = configs
            .iter()
            .map(|c| c.packet_buffer_bytes)
            .chain(buffer_bytes_at_least)
            .max()
            .unwrap_or(crate::config::DEFAULT_PACKET_BUFFER_BYTES);
        let per_flow_buffers = configs
            .iter()
            .map(|c| c.packet_pool_buffers)
            .max()
            .unwrap_or(match buffer_bytes_at_least {
                // An empty group sized for large flows: each slot's share
                // holds what a standard one does, in fewer buffers (TR-10).
                Some(_) => crate::config::scaled_packet_pool_buffers(buffer_bytes),
                None => crate::config::DEFAULT_PACKET_POOL_BUFFERS,
            });
        let pool_buffers: usize = configs.iter().map(|c| c.packet_pool_buffers).sum::<usize>()
            + per_flow_buffers * headroom;
        let queue_capacity = configs
            .iter()
            .map(|c| c.packet_queue_capacity)
            .max()
            .unwrap_or(crate::config::DEFAULT_PACKET_QUEUE_CAPACITY);

        let pool = BufferPool::new(pool_buffers, buffer_bytes)?;
        // The BPF kernel buffer scales itself with the flows on the tap —
        // see `RxConfig::bpf_buffer_bytes`, which is per flow rather than
        // per tap for exactly this reason.
        let (rx_thread, flows) = spawn_rx_fanout(
            sockets,
            &consumers,
            pool,
            Arc::clone(&self.timebase),
            &RxConfig::new(queue_capacity)
                .with_flow_headroom(headroom)
                .with_tap_interface(tap_interface.map(str::to_string)),
        )?;

        // Captured before the thread is moved into the engine: every
        // session on it shares one backend, so they all report the same
        // answer, and it is the same answer `add_receiver` would give.
        let receive_path = Some(rx_thread.receive_path());
        let receive_path_note = rx_thread.receive_path_note().map(str::to_string);
        let group = RxGroup {
            thread: self.rx_threads.len(),
            // Kept so a joining flow is configured exactly like the ones
            // that were there at startup, rather than like whatever the
            // caller happens to pass later.
            queue_capacity,
            buffer_bytes,
            receive_path,
            receive_path_note: receive_path_note.clone(),
        };
        self.rx_threads.push(rx_thread);

        // A flow's consumers come back in the order they were asked for,
        // so taking the next one for each config in turn gives every
        // session the consumer that was created for it.
        let mut unclaimed: Vec<_> = flows.into_iter().map(Vec::into_iter).collect();
        let mut receivers: Vec<Receiver> = Vec::with_capacity(configs.len());
        for ((config, flow_index), lead) in
            configs.into_iter().zip(flow_of_config).zip(lead_of_config)
        {
            if let Some(lead) = lead {
                let lead = &receivers[lead];
                let (lead_id, flow, consumer, link) =
                    (lead.id, lead.flow, lead.consumer, lead.link.clone());
                let mut receiver = self
                    .add_output_to(lead_id, config)?
                    .expect("a session started a moment ago is running");
                receiver.receive_path = receive_path;
                receiver.receive_path_note = receive_path_note.clone();
                receiver.link = link;
                receiver.flow = flow;
                receiver.consumer = consumer;
                receivers.push(receiver);
                continue;
            }
            let flow = unclaimed[flow_index]
                .next()
                .expect("one consumer was requested per config");
            let id = flow.flow();
            let consumer = flow.consumer();
            let link = flow.link();
            let feed = Feed::new(group.thread, &config);
            let mut receiver = self.add_receiver_with_source(config, flow, id)?;
            receiver.receive_path = receive_path;
            receiver.receive_path_note = receive_path_note.clone();
            receiver.link = link;
            // Recorded only for a growable thread: elsewhere there is no
            // slot to give back and claiming one would be a lie a later
            // `leave_receiver` would act on.
            receiver.flow = (headroom > 0).then_some(id);
            receiver.consumer = (headroom > 0).then_some(consumer);
            if headroom > 0 {
                self.note_feed(receiver.id, feed, &receiver);
            }
            receivers.push(receiver);
        }
        Ok((group, receivers))
    }

    /// Feed another receiver for `config` from the running session that
    /// feeds receiver `lead` (MV-29), or `Ok(None)` if that session has
    /// ended. The receiver's queue, pool and counters are its own; only
    /// the reassembly is shared.
    fn add_output_to(
        &mut self,
        lead: SessionId,
        config: ReceiverConfig,
    ) -> Result<Option<Receiver>, StreamError> {
        let id = SessionId(self.next_id);
        let Some(session) = self.sessions.iter_mut().find(|s| s.feeds(lead)) else {
            return Ok(None);
        };
        let Some((frames, stats)) = session.add_output(id, &config)? else {
            return Ok(None);
        };
        self.next_id += 1;
        Ok(Some(Receiver {
            id,
            name: config.name,
            frames,
            stats,
            receive_path: None,
            receive_path_note: None,
            thread_policy: session.thread_policy(),
            link: None,
            flow: None,
            consumer: None,
        }))
    }

    /// Remember where the session feeding `receiver` gets its packets, so
    /// the same source patched to another tile of the group finds it.
    fn note_feed(&mut self, id: SessionId, mut feed: Feed, receiver: &Receiver) {
        feed.flow = receiver.flow;
        feed.consumer = receiver.consumer;
        feed.link = receiver.link.clone();
        if let Some(session) = self.sessions.iter_mut().find(|s| s.feeds(id)) {
            session.feed = Some(feed);
        }
    }

    /// A running session of `group` reassembling the picture `config`
    /// describes, from the same socket — the source another tile already
    /// shows (MV-29).
    fn shared_session_for(&self, group: &RxGroup, config: &ReceiverConfig) -> Option<SessionId> {
        self.sessions
            .iter()
            .find(|session| {
                session.is_running()
                    && session.feed.as_ref().is_some_and(|feed| {
                        feed.thread == group.thread && feed.config.shares_reassembly_with(config)
                    })
            })
            .map(ReceiverSession::id)
    }

    /// **Put another receiver on a thread that is already running**
    /// (MV-03) — the patch, at the engine's layer.
    ///
    /// The flow joins the group's existing tap and the session starts on
    /// it; every other session on that thread keeps delivering, which is
    /// the property `lunalux-net`'s `live_join` tests measure and the one
    /// this whole brief exists for.
    ///
    /// Fails without starting anything if the group has no room, has
    /// stopped, or names an interface the thread has no tap on — all by
    /// name, so a patch that cannot land says why rather than leaving a
    /// tile dark for a reason nobody can see.
    pub fn join_receiver(
        &mut self,
        group: &RxGroup,
        config: ReceiverConfig,
    ) -> Result<Receiver, StreamError> {
        // The pool is the thread's and was sized when the group was
        // opened; a datagram that does not fit would be truncated and
        // would read as a damaged picture with nothing saying the buffer
        // was the reason. Refused by name instead — the twin of the guard
        // `join_coded_receiver` has had since MV-05, which left this one
        // for C-07 rather than straying into the raw path mid-brief. A
        // jumbo stream (`MAXUDP`) patched onto a wall opened for ordinary
        // MTU is exactly the case.
        if config.packet_buffer_bytes > group.buffer_bytes {
            return Err(StreamError::PacketBufferTooSmallForGroup {
                wanted: config.packet_buffer_bytes,
                available: group.buffer_bytes,
            });
        }
        // MV-29: a source another tile of this group already shows is one
        // more output of that tile's session — the packets are read and
        // reassembled once, whatever the tile count. Nothing on the RX
        // thread changes, and the tiles already showing it see nothing.
        if let Some(lead) = self.shared_session_for(group, &config) {
            let feed = self
                .sessions
                .iter()
                .find(|s| s.feeds(lead))
                .and_then(|s| s.feed.clone());
            if let Some(mut receiver) = self.add_output_to(lead, config.clone())? {
                receiver.receive_path = group.receive_path;
                receiver.receive_path_note = group.receive_path_note.clone();
                if let Some(feed) = feed {
                    receiver.link = feed.link;
                    receiver.flow = feed.flow;
                    receiver.consumer = feed.consumer;
                }
                return Ok(receiver);
            }
        }
        let socket = socket_config_for(&config);
        let rx_thread = self
            .rx_threads
            .get_mut(group.thread)
            .ok_or(StreamError::NoSuchRxGroup)?;
        let flow = rx_thread.join_flow(&lunalux_net::FlowJoin {
            bind: socket.bind,
            interface: socket.interface,
            sources: socket.sources,
        })?;
        let id = flow.flow();
        let consumer = flow.consumer();
        let link = flow.link();
        let feed = Feed::new(group.thread, &config);
        let mut receiver = self.add_receiver_with_source(config, flow, id)?;
        receiver.receive_path = group.receive_path;
        receiver.receive_path_note = group.receive_path_note.clone();
        receiver.link = link;
        receiver.flow = Some(id);
        receiver.consumer = Some(consumer);
        self.note_feed(receiver.id, feed, &receiver);
        Ok(receiver)
    }

    /// **Take a receiver off a running thread** (MV-03): stop its session
    /// and give its flow slot back.
    ///
    /// Both halves matter. Dropping the [`Receiver`] alone stops the
    /// consumer reading, and the thread carries on filtering, copying and
    /// counting a stream nobody wants; this is what makes the tile stop
    /// costing anything, and what returns the slot so the next patch
    /// reuses it.
    ///
    /// Returns the session's final counters, which is what a caller wants
    /// for the before/after a patch is judged by.
    pub fn leave_receiver(
        &mut self,
        group: &RxGroup,
        receiver: &Receiver,
    ) -> Result<Option<SessionStatsSnapshot>, StreamError> {
        // MV-29: a tile whose session feeds other tiles too takes only its
        // own output off. The session, its consumer of the flow and the
        // flow's slot stay for the others; the last tile out takes them.
        let shared = self
            .sessions
            .iter()
            .any(|s| s.feeds(receiver.id()) && s.output_count() > 1);
        let final_stats = self.stop_session(receiver.id());
        if shared {
            return Ok(final_stats);
        }
        let Some(flow) = receiver.flow else {
            // Not on a growable thread, so there is no slot machinery to
            // take part in. Stopping the session is the whole of it.
            return Ok(final_stats);
        };
        let rx_thread = self
            .rx_threads
            .get_mut(group.thread)
            .ok_or(StreamError::NoSuchRxGroup)?;
        leave(rx_thread, flow, receiver.consumer)?;
        Ok(final_stats)
    }

    /// How many more flows this group can take, or `None` if it was not
    /// opened growable.
    ///
    /// A tile on a source another tile already shows spends none of it
    /// (MV-28): it is one more consumer of that flow.
    pub fn join_headroom(&self, group: &RxGroup) -> Option<usize> {
        self.rx_threads
            .get(group.thread)
            .and_then(RxThread::join_headroom)
    }

    /// Start a receiver session fed by a packet source you already have — a
    /// shared RX thread, a replayed capture, a test harness.
    ///
    /// `flow` says which of that source's flows is this session's
    /// ([`FlowId`] is the index of the socket in the set given to `spawn_rx`);
    /// packets from other flows are counted as `packets_ignored_flow` and
    /// ignored.
    pub fn add_receiver_with_source<S: PacketSource + 'static>(
        &mut self,
        config: ReceiverConfig,
        source: S,
        flow: FlowId,
    ) -> Result<Receiver, StreamError> {
        let id = SessionId(self.next_id);
        let name = config.name.clone();
        let (session, frames) =
            ReceiverSession::spawn(id, config, source, flow, Arc::clone(&self.timebase))?;
        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        self.next_id += 1;
        self.sessions.push(session);
        Ok(Receiver {
            id,
            name,
            frames,
            stats,
            receive_path: None,
            receive_path_note: None,
            thread_policy,
            link: None,
            flow: None,
            consumer: None,
        })
    }

    /// Open the socket `config` describes and start an ST 2110-30 audio
    /// receiver session on it.
    ///
    /// The audio twin of [`add_receiver`](Self::add_receiver), with the
    /// same isolation story: its own RX thread, its own buffer pool, its
    /// own counters. A description carrying both essences is received by
    /// calling this *and* `add_receiver` with configurations taken from
    /// the same file — two independent sessions on one shared timebase,
    /// which is exactly what M5-01b's A/V pairing needs to compare them.
    ///
    /// Failures a human can fix (no such interface, group refused,
    /// permission denied) come back here, synchronously, before any thread
    /// is spawned.
    pub fn add_audio_receiver(
        &mut self,
        config: AudioReceiverConfig,
    ) -> Result<AudioReceiver, StreamError> {
        let socket = RxSocket::bind(&audio_socket_config_for(&config))?;

        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let source = spawn_rx(
            vec![socket],
            pool,
            Arc::clone(&self.timebase),
            config.packet_queue_capacity,
        )?;

        // Captured before the source is moved into the session, for the
        // same reason `add_receiver` captures them there.
        let receive_path = Some(source.receive_path());
        let receive_path_note = source.receive_path_note().map(str::to_string);
        let link = source.link(FlowId(0));

        let mut receiver = self.add_audio_receiver_with_source(config, source, FlowId(0))?;
        receiver.receive_path = receive_path;
        receiver.receive_path_note = receive_path_note;
        receiver.link = link;
        Ok(receiver)
    }

    /// Start an audio receiver session fed by a packet source you already
    /// have — a shared RX thread, a replayed capture, a test harness.
    pub fn add_audio_receiver_with_source<S: PacketSource + 'static>(
        &mut self,
        config: AudioReceiverConfig,
        source: S,
        flow: FlowId,
    ) -> Result<AudioReceiver, StreamError> {
        let id = SessionId(self.next_id);
        let name = config.name.clone();
        let format = config.format;
        let (session, audio) =
            AudioReceiverSession::spawn(id, config, source, flow, Arc::clone(&self.timebase))?;
        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        self.next_id += 1;
        self.audio_sessions.push(session);
        Ok(AudioReceiver {
            id,
            name,
            audio,
            stats,
            format,
            receive_path: None,
            receive_path_note: None,
            thread_policy,
            link: None,
        })
    }

    /// Audio receiver sessions currently running.
    pub fn audio_sessions(&self) -> &[AudioReceiverSession] {
        &self.audio_sessions
    }

    /// How many audio receiver sessions this engine holds.
    pub fn audio_session_count(&self) -> usize {
        self.audio_sessions.len()
    }

    /// Stop one audio session and wait for its thread, returning its final
    /// counters.
    pub fn stop_audio_session(&mut self, id: SessionId) -> Option<AudioSessionStatsSnapshot> {
        let index = self.audio_sessions.iter().position(|s| s.id() == id)?;
        Some(self.audio_sessions.remove(index).stop())
    }

    /// Open the control ports `config` describes and start listening for
    /// RTCP Sender Reports on them — the input [`AvSync`](crate::AvSync)
    /// needs to put a sender's two essences on one axis.
    ///
    /// One session watches every essence in the config, on one RX thread
    /// with a socket per control port. That is the one place in this engine
    /// where flows are deliberately *not* isolated from each other, and the
    /// reason is in `crate::rtcp_session`'s module docs: the only purpose of
    /// these packets is to compare two essences, and each contributes one
    /// datagram a second.
    ///
    /// Nothing here is required for media. A sender that emits no RTCP
    /// produces no reports, the session says so in its counters, and A/V
    /// sync falls back to `mediaclk` or explains why it cannot.
    pub fn add_rtcp_receiver(
        &mut self,
        config: RtcpReceiverConfig,
    ) -> Result<RtcpReceiver, StreamError> {
        if config.streams.is_empty() {
            return Err(StreamError::NoReceivers);
        }
        let mut sockets = Vec::with_capacity(config.streams.len());
        for stream in &config.streams {
            sockets.push(RxSocket::bind(&socket_config_of(
                stream.bind,
                &config.interface,
                &config.sources,
            ))?);
        }
        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let source = spawn_rx(
            sockets,
            pool,
            Arc::clone(&self.timebase),
            config.packet_queue_capacity,
        )?;
        self.add_rtcp_receiver_with_source(config, source)
    }

    /// Start an RTCP session fed by a packet source you already have — a
    /// replayed capture, a test harness.
    ///
    /// Flow `n` of the source must carry `config.streams[n]`'s essence,
    /// which is the same contract [`Engine::add_rtcp_receiver`] satisfies
    /// by opening the sockets in order.
    pub fn add_rtcp_receiver_with_source<S: PacketSource + 'static>(
        &mut self,
        config: RtcpReceiverConfig,
        source: S,
    ) -> Result<RtcpReceiver, StreamError> {
        let id = SessionId(self.next_id);
        let session = RtcpReceiverSession::spawn(id, config, source)?;
        let receiver = rtcp_session::receiver_for(&session);
        self.next_id += 1;
        self.rtcp_sessions.push(session);
        Ok(receiver)
    }

    /// RTCP sessions currently running.
    pub fn rtcp_sessions(&self) -> &[RtcpReceiverSession] {
        &self.rtcp_sessions
    }

    /// Stop one RTCP session and wait for its thread, returning its final
    /// counters.
    pub fn stop_rtcp_session(&mut self, id: SessionId) -> Option<crate::RtcpStatsSnapshot> {
        let index = self.rtcp_sessions.iter().position(|s| s.id() == id)?;
        Some(self.rtcp_sessions.remove(index).stop())
    }

    /// Open the socket `config` describes and start an **ST 2110-22
    /// compressed sender** on it, encoding with `plugin`.
    ///
    /// The engine ships no codec (ADR 0015), so the plugin is an argument
    /// rather than a setting: a caller resolves one out of a
    /// [`CodecRegistry`](lunalux_codec_host::CodecRegistry) by the media
    /// subtype it wants to send, and a machine with no codecs installed
    /// simply cannot call this — which is the boundary working, not a
    /// failure.
    ///
    /// Everything a human can fix comes back here, synchronously: a bad
    /// configuration, a socket that will not open, and a codec that
    /// refuses this geometry, reported in the codec's own words.
    pub fn add_coded_sender(
        &mut self,
        config: CodedSenderConfig,
        plugin: &lunalux_codec_host::CodecPlugin,
    ) -> Result<CodedSender, StreamError> {
        let mut config = config;
        if config.local_mac.is_none() {
            config.local_mac = host_clock_identity(&config.interface);
        }

        let id = SessionId(self.next_id);
        let name = config.name.clone();
        // One reading of the clock, used twice — what the SDP declares and
        // whether the session anchors its RTP timeline — for the reason
        // `add_sender_with_audio` gives.
        let clock_at_start = self.timebase.quality();
        let (session, handles) = crate::coded_sender::CodedSenderSession::spawn(
            id,
            config.clone(),
            plugin,
            Arc::clone(&self.timebase),
            &clock_at_start,
        )?;
        // Generated once the socket is open, because the address the flow
        // actually leaves from is only knowable then.
        let description = config.to_stream_description(*handles.local_addr.ip(), &clock_at_start);

        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        self.next_id += 1;
        self.coded_senders.push(session);

        Ok(CodedSender {
            id,
            name,
            frames: handles.frames,
            stats,
            description,
            destination: config.destination,
            local_addr: handles.local_addr,
            thread_policy,
            format: config.format,
            width: config.width,
            height: config.height,
            submitted: AtomicU64::new(0),
        })
    }

    /// Open the socket `config` describes and start an **ST 2110-22
    /// compressed receiver** on it, decoding with `plugin`.
    ///
    /// The compressed twin of [`add_receiver`](Self::add_receiver), with
    /// the same isolation story: its own RX thread, its own buffer pool,
    /// its own counters.
    pub fn add_coded_receiver(
        &mut self,
        config: CodedReceiverConfig,
        plugin: &lunalux_codec_host::CodecPlugin,
    ) -> Result<CodedReceiver, StreamError> {
        // The decoder and every frame first, the socket after (LX-09): see
        // `PreparedCodedReceiver` for the startup loss the other order cost.
        let prepared = crate::coded_session::PreparedCodedReceiver::new(config, plugin)?;
        let config = prepared.config();
        let socket = RxSocket::bind(&coded_socket_config_for(config))?;
        let pool = BufferPool::new(config.packet_pool_buffers, config.packet_buffer_bytes)?;
        let source = spawn_rx(
            vec![socket],
            pool,
            Arc::clone(&self.timebase),
            config.packet_queue_capacity,
        )?;
        let receive_path = Some(source.receive_path());
        let rx_thread_policy = source.thread_policy();
        let mut receiver = self.start_coded_receiver(prepared, source, FlowId(0))?;
        receiver.receive_path = receive_path;
        receiver.rx_thread_policy = rx_thread_policy;
        Ok(receiver)
    }

    /// The same, reading `source` instead of a socket this engine opened.
    ///
    /// The seam the acceptance tests drive: a compressed stream replayed
    /// through the real session code with no network involved at all.
    pub fn add_coded_receiver_with_source<S: PacketSource + 'static>(
        &mut self,
        config: CodedReceiverConfig,
        source: S,
        flow: FlowId,
        plugin: &lunalux_codec_host::CodecPlugin,
    ) -> Result<CodedReceiver, StreamError> {
        let prepared = crate::coded_session::PreparedCodedReceiver::new(config, plugin)?;
        self.start_coded_receiver(prepared, source, flow)
    }

    fn start_coded_receiver<S: PacketSource + 'static>(
        &mut self,
        prepared: crate::coded_session::PreparedCodedReceiver,
        source: S,
        flow: FlowId,
    ) -> Result<CodedReceiver, StreamError> {
        let id = SessionId(self.next_id);
        let name = prepared.config().name.clone();
        let (session, frames, gpu_frames) = crate::coded_session::CodedReceiverSession::start(
            id,
            prepared,
            source,
            flow,
            Arc::clone(&self.timebase),
        )?;
        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        let decode_thread_policy = session.decode_thread_policy();
        self.next_id += 1;
        self.coded_sessions.push(session);
        Ok(CodedReceiver {
            id,
            name,
            frames,
            gpu_frames,
            stats,
            receive_path: None,
            thread_policy,
            rx_thread_policy: None,
            decode_thread_policy,
            flow: None,
            consumer: None,
            // Filled in by `join_coded_receiver` for a session on a shared
            // thread; a session on its own socket has no flow to read a
            // link off, the same as `flow` above.
            link: None,
        })
    }

    /// **Put a compressed receiver on a thread that is already running**
    /// (MV-05) — the coded twin of
    /// [`join_receiver`](Self::join_receiver).
    ///
    /// This is what makes a *mixed* wall one tap: a compressed tile joins
    /// the same shared RX thread its raw neighbours are on, rather than
    /// opening a tap of its own. MV-02 left a compressed session on its own
    /// socket and wrote down the cost — nine compressed tiles would be nine
    /// taps, which is the configuration M4-08 measured at 37.6% loss — and
    /// MV-03 had to refuse a compressed tile from a live wall by name
    /// because of it. Both of those close here.
    ///
    /// Nothing below the transport knows the difference, which is why there
    /// is so little to this: a -22 flow binds a socket exactly as a -20 one
    /// does ([`coded_socket_config_for`] and `socket_config_for` hand the
    /// same function their fields), and
    /// [`add_coded_receiver_with_source`](Self::add_coded_receiver_with_source)
    /// has taken a [`PacketSource`] since C-02. The flow slot, the filter
    /// recompile and the undisturbed neighbours are all MV-03's machinery,
    /// used rather than duplicated.
    ///
    /// The group's packet queue depth and buffer size are used, not the
    /// config's — as on the raw join, because those belong to the thread
    /// and the pool it was opened with. Everything above the transport
    /// (the frame pool, the frame queue, `max_coded_unit_bytes`, the
    /// decoder's geometry) still comes from `config`.
    ///
    /// Fails without starting anything if the group has no room, has
    /// stopped, names an interface the thread has no tap on, or the codec
    /// refuses the geometry — all by name.
    pub fn join_coded_receiver(
        &mut self,
        group: &RxGroup,
        config: CodedReceiverConfig,
        plugin: &lunalux_codec_host::CodecPlugin,
    ) -> Result<CodedReceiver, StreamError> {
        // The pool is the thread's and was sized when the group was
        // opened; a datagram that does not fit would be truncated and
        // would read as a damaged picture. Refused by name instead.
        if config.packet_buffer_bytes > group.buffer_bytes {
            return Err(StreamError::PacketBufferTooSmallForGroup {
                wanted: config.packet_buffer_bytes,
                available: group.buffer_bytes,
            });
        }
        if group.thread >= self.rx_threads.len() {
            return Err(StreamError::NoSuchRxGroup);
        }
        // Decoder and frames before the flow joins (LX-09), so a live wall
        // is not queueing a new tile's packets while its Vulkan decoder
        // compiles — and a refusal leaves the shared thread untouched.
        let prepared = crate::coded_session::PreparedCodedReceiver::new(config, plugin)?;
        let socket = coded_socket_config_for(prepared.config());
        let rx_thread = self
            .rx_threads
            .get_mut(group.thread)
            .ok_or(StreamError::NoSuchRxGroup)?;
        let flow = rx_thread.join_flow(&lunalux_net::FlowJoin {
            bind: socket.bind,
            interface: socket.interface,
            sources: socket.sources,
        })?;
        let id = flow.flow();
        let consumer = flow.consumer();
        let link = flow.link();
        let rx_thread_policy = self.rx_threads[group.thread].thread_policy();
        let mut receiver = self.start_coded_receiver(prepared, flow, id)?;
        receiver.receive_path = group.receive_path;
        receiver.rx_thread_policy = rx_thread_policy;
        receiver.link = link;
        receiver.flow = Some(id);
        receiver.consumer = Some(consumer);
        Ok(receiver)
    }

    /// **Take a compressed receiver off a running thread** (MV-05): stop
    /// its session and give its flow slot back.
    ///
    /// The coded twin of [`leave_receiver`](Self::leave_receiver), and both
    /// halves matter for the same reason: dropping the [`CodedReceiver`]
    /// alone stops the consumer reading while the thread carries on
    /// filtering, copying and counting a stream nobody wants, and the slot
    /// is what the next patch reuses.
    ///
    /// Returns the session's final counters — the before/after a patch is
    /// judged by.
    pub fn leave_coded_receiver(
        &mut self,
        group: &RxGroup,
        receiver: &CodedReceiver,
    ) -> Result<Option<CodedSessionStatsSnapshot>, StreamError> {
        let final_stats = self.stop_coded_session(receiver.id());
        let Some(flow) = receiver.flow else {
            // Its own socket, so there is no slot machinery to take part
            // in. Stopping the session is the whole of it.
            return Ok(final_stats);
        };
        let rx_thread = self
            .rx_threads
            .get_mut(group.thread)
            .ok_or(StreamError::NoSuchRxGroup)?;
        leave(rx_thread, flow, receiver.consumer)?;
        Ok(final_stats)
    }

    /// Stop one compressed session and wait for its thread, returning its
    /// final counters.
    ///
    /// The coded twin of [`stop_session`](Self::stop_session). Its own
    /// method rather than a branch inside that one because the two report
    /// different counters, which is the same reason the engine holds them
    /// in separate vectors.
    pub fn stop_coded_session(&mut self, id: SessionId) -> Option<CodedSessionStatsSnapshot> {
        let index = self.coded_sessions.iter().position(|s| s.id() == id)?;
        Some(self.coded_sessions.remove(index).stop())
    }

    /// Stop one **compressed sender** and wait for its thread, returning
    /// its final counters.
    ///
    /// The coded twin of [`stop_sender`](Self::stop_sender), with the same
    /// teardown: the frame in flight is finished rather than truncated.
    /// Dropping the session drops its encoder instance, which is what
    /// returns the plugin's per-instance resources.
    ///
    /// Before OBS-10 the only way to stop one was to stop the engine: every
    /// caller so far owned an engine per compressed sender (the wall's
    /// re-send, the pattern tool). A host holding one engine for all of its
    /// sessions — the C ABI — needs to stop one and keep the others.
    pub fn stop_coded_sender(&mut self, id: SessionId) -> Option<CodedSenderStatsSnapshot> {
        let index = self.coded_senders.iter().position(|s| s.id() == id)?;
        Some(self.coded_senders.remove(index).stop())
    }

    /// How many **compressed** receiver sessions this engine is running.
    ///
    /// Separate from [`session_count`](Self::session_count) rather than
    /// folded into it, because that number is what every pre-MV-05 caller
    /// already means by "sessions" and quietly widening it would change
    /// what their assertions say. A mixed wall's leak check wants the sum
    /// — see `RunningSources::session_count`, which adds them.
    pub fn coded_session_count(&self) -> usize {
        self.coded_sessions.len()
    }

    /// Open the sockets `config` describes and start a sender session on
    /// them: frames in, a paced ST 2110-20 flow out, RTCP Sender Reports
    /// on the paired port, and an SDP saying honestly what all of that is.
    ///
    /// The session gets its own thread, frame pool, packet pool and TX
    /// thread, which is what makes it independent of every other session.
    /// Failures a human can fix (no such interface, a destination that
    /// will not open, a payload budget that cannot carry the geometry)
    /// come back here, synchronously, before any thread is spawned.
    ///
    /// When `config.local_mac` is unset this fills it in, because RFC
    /// 7273's `localmac` wants an identifier for *this host's* clock and
    /// the engine is where the host is visible. See
    /// [`host_clock_identity`].
    pub fn add_sender(&mut self, config: SenderConfig) -> Result<Sender, StreamError> {
        self.add_sender_with_audio(config, Box::new(crate::Silence))
    }

    /// The same, with the samples for the configured audio essence coming
    /// from `audio`.
    ///
    /// Separate from [`add_sender`](Self::add_sender) because a generator
    /// is not a value a `SenderConfig` could hold: it has state, it is not
    /// comparable, and it is called on the session thread. A sender with an
    /// audio essence and no source emits digital silence — a real stream,
    /// deliberately, because a description with an `m=audio` section and
    /// nothing on the port looks from the far end exactly like a sender
    /// that failed. `audio` is ignored by a sender configured with no audio
    /// essence.
    pub fn add_sender_with_audio(
        &mut self,
        config: SenderConfig,
        audio: Box<dyn crate::AudioSource>,
    ) -> Result<Sender, StreamError> {
        let mut config = config;
        if config.local_mac.is_none() {
            config.local_mac = host_clock_identity(&config.interface);
        }

        let id = SessionId(self.next_id);
        let name = config.name.clone();
        // One reading of the clock, used twice: it decides what the SDP
        // declares *and* whether the session anchors its RTP timeline to
        // the reference clock. Reading it twice is how a file comes to
        // claim `ts-refclk:ptp` over a free-running grid — the OBS-FIX-03
        // shape of bug, where a prediction and an authority derive one
        // fact from two inputs.
        let clock_at_start = self.timebase.quality();
        let (session, handles) = SenderSession::spawn(
            id,
            config.clone(),
            audio,
            Arc::clone(&self.timebase),
            clock_at_start.clone(),
        )?;

        // Generated once the sockets are open, because the address the
        // flow actually leaves from is only knowable then.
        let description = config.to_stream_description(*handles.local_addr.ip(), &clock_at_start);

        let stats = session.stats_handle();
        let thread_policy = session.thread_policy();
        self.next_id += 1;
        self.senders.push(session);

        Ok(Sender {
            id,
            name,
            frames: handles.frames,
            pool: handles.pool,
            stats,
            description,
            destination: config.destination,
            local_addr: handles.local_addr,
            audio_local_addr: handles.audio_local_addr,
            sends_video: config.send_video,
            rtcp_port: config.rtcp_port,
            audio: config.audio.clone(),
            send_path: handles.send_path,
            thread_policy,
            tx_thread_policy: handles.tx_reservation,
            format: config.format,
            width: config.width,
            height: config.height,
            submitted: AtomicU64::new(0),
        })
    }

    /// Sender sessions currently running (or finished but not yet
    /// removed).
    pub fn senders(&self) -> &[SenderSession] {
        &self.senders
    }

    /// How many sender sessions this engine holds.
    pub fn sender_count(&self) -> usize {
        self.senders.len()
    }

    /// One sender session by id.
    pub fn sender(&self, id: SessionId) -> Option<&SenderSession> {
        self.senders.iter().find(|s| s.id() == id)
    }

    /// Stop one sender and wait for its thread, returning its final
    /// counters.
    ///
    /// The frame in flight is finished rather than truncated and the
    /// packets already queued are given time to depart, so this takes up
    /// to a frame period longer than it might — see [`crate::sender`] on
    /// teardown.
    pub fn stop_sender(&mut self, id: SessionId) -> Option<SenderStatsSnapshot> {
        let index = self.senders.iter().position(|s| s.id() == id)?;
        Some(self.senders.remove(index).stop())
    }

    /// Sessions currently running (or finished but not yet removed).
    pub fn sessions(&self) -> &[ReceiverSession] {
        &self.sessions
    }

    /// How many receivers this engine's sessions feed: one for every
    /// [`Receiver`] it has handed out and not taken back.
    ///
    /// Since MV-29 that can be more than [`sessions`](Self::sessions)
    /// holds: tiles showing one source are one session with an output
    /// each, so the packets are reassembled once however many tiles show
    /// them.
    pub fn session_count(&self) -> usize {
        self.sessions
            .iter()
            .map(ReceiverSession::output_count)
            .sum()
    }

    /// The session feeding receiver `id`.
    pub fn session(&self, id: SessionId) -> Option<&ReceiverSession> {
        self.sessions.iter().find(|s| s.feeds(id))
    }

    /// What each shared RX thread's receive loop has done: duty cycle,
    /// syscalls per packet, and how long a read batch waited.
    ///
    /// One entry per thread [`Engine::add_receivers`] started, in the order
    /// they were started. Empty for an engine whose sessions each got their
    /// own thread ([`Engine::add_receiver`]) or whose packets come from
    /// somewhere other than the network — the loop belongs to the thread,
    /// and a thread the engine does not own has no answer to give here.
    ///
    /// The RX-thread counterpart of [`Receiver::drain`], and separate from
    /// [`SessionStatsSnapshot`] for the same reason: it is a fact about the
    /// machine, not about a stream, and several streams on one thread share
    /// exactly one of them. Cumulative over the thread's life — subtract two
    /// to describe a measurement window rather than a startup.
    pub fn rx_loop_snapshots(&self) -> Vec<RxLoopSnapshot> {
        self.rx_threads
            .iter()
            .map(|thread| thread.loop_snapshot())
            .collect()
    }

    /// The real-time reservation actually in force on each shared RX
    /// thread, read back from the kernel rather than assumed.
    ///
    /// ADR 0009: `KERN_SUCCESS` does not mean "what you asked for", so a
    /// measurement that recorded the request has recorded a wish. One
    /// entry per thread [`Engine::add_receivers`] started, `None` where
    /// the kernel refused the band or the platform has none — which is not
    /// an error, just a thread that is easier for a busy machine to
    /// starve.
    pub fn rx_thread_policies(&self) -> Vec<Option<ThreadReservation>> {
        self.rx_threads
            .iter()
            .map(|thread| thread.thread_policy())
            .collect()
    }

    /// Stop one session and wait for its thread, returning its final
    /// counters.
    ///
    /// For a receiver whose session feeds others too (MV-29), only its own
    /// output stops: the session and every other receiver it feeds go on
    /// exactly as they were.
    pub fn stop_session(&mut self, id: SessionId) -> Option<SessionStatsSnapshot> {
        let index = self.sessions.iter().position(|s| s.feeds(id))?;
        if let Some(stats) = self.sessions[index].remove_output(id) {
            return Some(stats);
        }
        Some(self.sessions.remove(index).stop())
    }

    /// Stop these compressed receivers receiving and decoding, and keep
    /// their decoders, idle, until the sessions are stopped or the engine
    /// shuts down (MV-26). Ids that are not compressed receivers of this
    /// engine are ignored.
    ///
    /// For a window about to tear down its own GPU state: that tear-down
    /// stalls every decode still working (LX-15), so the tiles stop first.
    /// Every one is told before any is joined, and joining waits only for
    /// a session's current pass and its decode thread's last frame.
    /// Nothing is destroyed here — a decoder's destruction stalls other
    /// decodes too, which is [`Engine::shutdown`]'s to order.
    pub fn stop_receiving(&mut self, sessions: &[SessionId]) {
        let ours = |session: &CodedReceiverSession| sessions.contains(&session.id());
        for session in self.coded_sessions.iter().filter(|s| ours(s)) {
            session.signal_stop();
        }
        for session in self.coded_sessions.iter_mut().filter(|s| ours(s)) {
            session.stop_receiving();
        }
    }

    /// Stop every session this engine owns, receivers and senders alike,
    /// and wait for their threads.
    ///
    /// Returns each *receiver's* final counters, in the order they were
    /// added. Senders are stopped too — nothing is left running — but
    /// their counters have a different shape, so read them with
    /// [`stop_sender`](Self::stop_sender) beforehand if you want them.
    ///
    /// # Senders stop together, not one after another
    ///
    /// Every sender is told to stop **before any of them is waited for**.
    /// Dropping a [`SenderSession`] raises its flag and then joins its
    /// thread, so a plain `clear()` charged each session's ~35 ms teardown
    /// (P-04, 2026-08-31) in turn: four senders cost ~140 ms to stop
    /// instead of ~35. It cost nothing while Bench ran one process per
    /// sender, and `goals/app-family.md` recorded it against the day one
    /// process holds several — *"several senders at once, started and
    /// stopped during a show"*, which is G-02. That day is here, so the
    /// flags go up first and the waits overlap.
    ///
    /// What overlaps is the *waiting*, not the work: each teardown still
    /// finishes its frame, drains its pacer and shuts down its TX thread,
    /// so N senders cost more than one, just not N times one. Measured at
    /// four senders on the dev M2 (release, idle): **13.7–16.2 ms one at a
    /// time against 4.7–7.1 ms together** —
    /// `senders_stop_together_rather_than_one_after_another` in
    /// `tests/sender_loopback.rs`.
    pub fn shutdown(&mut self) -> Vec<(SessionId, SessionStatsSnapshot)> {
        // Senders first: a sender still emitting into a receiver this
        // engine is about to stop would be teardown noise on the receive
        // side, which frame-model.md's lifecycle rule asks us not to
        // manufacture.
        for sender in &self.senders {
            sender.signal_stop();
        }
        self.senders.clear();
        // The compressed sender is a sender: stopped first, for the reason
        // above. Each drops its encoder instance as it goes, which is what
        // returns the plugin's per-instance resources.
        self.coded_senders.clear();
        // **Every compressed receiver stops before any decoder is
        // destroyed** (MV-26). Destroying a GPU decoder takes the process's
        // GPU lock and stalls every decoder still working: stopped one at a
        // time, each tile went on receiving and counting through the
        // teardown of the ones before it (LX-15: 23 decodes over 20 ms in
        // a 12-tile wall's last 0.1 s). So: all told, all joined — each
        // decode thread finishing its last frames — and only then all
        // destroyed, with nothing left to stall.
        for session in &self.coded_sessions {
            session.signal_stop();
        }
        let decoders: Vec<_> = self
            .coded_sessions
            .iter_mut()
            .filter_map(CodedReceiverSession::stop_and_join)
            .collect();
        self.coded_sessions.clear();
        drop(decoders);
        let mut stopped: Vec<(SessionId, SessionStatsSnapshot)> = self
            .sessions
            .drain(..)
            .flat_map(ReceiverSession::stop_all)
            .collect();
        // In the order the receivers were added: ids are handed out in that
        // order, and a receiver fed by an earlier receiver's session
        // (MV-29) would otherwise come out beside it.
        stopped.sort_by_key(|(id, _)| *id);
        // Audio sessions stop with the video ones and before the shared RX
        // threads, for the same reason: an RX thread going away first
        // would read, in its sessions' counters, as a stream that ended.
        self.audio_sessions.clear();
        // RTCP last of the sessions: its reports describe the media flows,
        // so a reader outliving them by a moment is the right order.
        self.rtcp_sessions.clear();
        // After the sessions, never before: a shared RX thread stopping
        // first would show up in its sessions' counters as a stream that
        // ended, which is teardown noise frame-model.md's lifecycle rule
        // asks us not to manufacture.
        self.rx_threads.clear();
        stopped
    }
}

/// Where a session on a growable shared RX thread gets its packets (MV-29):
/// what a patch of the same source onto another tile is matched against,
/// and what that tile's [`Receiver`] reports about its flow.
#[derive(Debug, Clone)]
pub(crate) struct Feed {
    /// Which of the engine's RX threads.
    thread: usize,
    /// The config the session was started with: its socket, and the
    /// picture it reassembles.
    config: ReceiverConfig,
    flow: Option<FlowId>,
    consumer: Option<ConsumerId>,
    link: Option<RxLink>,
}

impl Feed {
    fn new(thread: usize, config: &ReceiverConfig) -> Self {
        Self {
            thread,
            config: config.clone(),
            flow: None,
            consumer: None,
            link: None,
        }
    }
}

/// The socket one receiver config wants opened.
///
/// Shared by [`Engine::add_receiver`] and [`Engine::add_receivers`] so the
/// two wirings can never disagree about what a config means.
fn socket_config_for(config: &ReceiverConfig) -> RxSocketConfig {
    socket_config_of(config.bind, &config.interface, &config.sources)
}

/// The same, for an audio config. Both essences bind a socket the same way
/// — a group or a unicast address, an interface, and the sources a
/// source-specific join filters on — so the deciding is in one function and
/// the two configs merely hand it their fields.
fn audio_socket_config_for(config: &AudioReceiverConfig) -> RxSocketConfig {
    socket_config_of(config.bind, &config.interface, &config.sources)
}

/// The same, for a compressed receiver. A compressed essence binds a
/// socket exactly the way an uncompressed one does — the difference
/// between the two is entirely above the transport.
fn coded_socket_config_for(config: &CodedReceiverConfig) -> RxSocketConfig {
    socket_config_of(config.group, &config.interface, config.source.as_slice())
}

fn socket_config_of(
    bind: SocketAddrV4,
    interface: &InterfaceSelector,
    sources: &[std::net::Ipv4Addr],
) -> RxSocketConfig {
    let group = *bind.ip();
    let mut socket_config = if group.is_multicast() {
        RxSocketConfig::multicast(group, bind.port())
    } else {
        RxSocketConfig::unicast(bind)
    };
    socket_config.interface = interface.clone();
    socket_config.sources = sources.to_vec();
    socket_config
}

/// The hardware address that identifies *this host's* free-running clock,
/// for RFC 7273's `a=ts-refclk:localmac`.
///
/// `None` when nothing on this host has one, in which case the SDP
/// declares no reference clock rather than a false one.
pub fn host_clock_identity(selector: &InterfaceSelector) -> Option<[u8; 6]> {
    clock_identity_of(&list_interfaces().ok()?, selector)
}

/// The choosing half of [`host_clock_identity`], over a list rather than
/// the live host, so the preference order can be tested.
///
/// `selector`'s own interface first. After that the fallback is not a
/// compromise: the clock a LunaLux sender free-runs on belongs to the
/// *machine*, not to the NIC the flow happens to leave by, so borrowing
/// another interface's address as the machine's name is exactly right —
/// and it is what lets a sender on loopback, which has no hardware
/// address at all, still say whose clock it is.
///
/// Which one it borrows still matters, because the point of the
/// identifier is that a human can recognise it. An ordinary host has a
/// dozen interfaces and most of them are virtual or asleep, so the order
/// is: a NIC that is up, running and addressed; then one that is merely
/// up and running; then anything at all.
fn clock_identity_of(
    interfaces: &[lunalux_net::Interface],
    selector: &InterfaceSelector,
) -> Option<[u8; 6]> {
    // An all-zero address is what a tunnel or a placeholder reports. It
    // identifies nothing, so it is no better than saying nothing.
    fn identifies(mac: &[u8; 6]) -> bool {
        mac.iter().any(|b| *b != 0)
    }

    let named = match selector {
        InterfaceSelector::Default => None,
        InterfaceSelector::Name(name) => interfaces.iter().find(|i| &i.name == name),
        InterfaceSelector::Index(index) => interfaces.iter().find(|i| i.index == *index),
        InterfaceSelector::Address(addr) => interfaces.iter().find(|i| i.ipv4.contains(addr)),
    };
    if let Some(mac) = named.and_then(|i| i.mac).filter(identifies) {
        return Some(mac);
    }

    let candidates = || interfaces.iter().filter(|i| !i.flags.is_loopback);
    let live_and_addressed = candidates()
        .filter(|i| i.flags.is_up && i.flags.is_running && !i.ipv4.is_empty())
        .find_map(|i| i.mac.filter(identifies));
    live_and_addressed
        .or_else(|| {
            candidates()
                .filter(|i| i.flags.is_up && i.flags.is_running)
                .find_map(|i| i.mac.filter(identifies))
        })
        .or_else(|| candidates().find_map(|i| i.mac.filter(identifies)))
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Sessions stop themselves on drop; being explicit keeps teardown
        // order obvious to a reader.
        self.shutdown();
    }
}

/// Take one tile's consumer off its flow (MV-28): the flow, its slot and
/// every other tile on the same source stay unless this was the last.
/// A receiver from before consumers were named leaves the whole flow, as
/// it always did.
fn leave(
    rx_thread: &mut RxThread,
    flow: FlowId,
    consumer: Option<ConsumerId>,
) -> Result<(), lunalux_net::NetError> {
    match consumer {
        Some(consumer) => rx_thread.leave_consumer(flow, consumer),
        None => rx_thread.leave_flow(flow),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use lunalux_net::{Interface, InterfaceFlags};
    use lunalux_timebase::MockTimeBase;

    fn iface(name: &str, mac: Option<[u8; 6]>, ipv4: &[Ipv4Addr], up: bool) -> Interface {
        Interface {
            name: name.to_string(),
            index: 1,
            ipv4: ipv4.to_vec(),
            netmask: Vec::new(),
            flags: InterfaceFlags {
                is_up: up,
                is_running: up,
                is_loopback: name.starts_with("lo"),
                supports_multicast: !name.starts_with("lo"),
            },
            mtu: Some(1500),
            mac,
        }
    }

    const NPU: [u8; 6] = [0xDE, 0xA2, 0xBA, 0x6B, 0x31, 0x5D];
    const NIC: [u8; 6] = [0x64, 0x4B, 0xF0, 0x14, 0x1F, 0x50];
    const SLEEPING: [u8; 6] = [0x1C, 0x57, 0xDC, 0x3F, 0xE6, 0xF6];

    /// The identifier is meant to be recognisable, so an ordinary host
    /// full of virtual and sleeping interfaces must still name the NIC a
    /// human would call the machine's.
    #[test]
    fn the_clock_identity_prefers_a_live_addressed_nic() {
        let host = vec![
            iface("lo0", None, &[Ipv4Addr::LOCALHOST], true),
            iface("anpi1", Some(NPU), &[], true),
            iface("utun3", Some([0; 6]), &[], true),
            iface("en0", Some(SLEEPING), &[], false),
            iface("en5", Some(NIC), &[Ipv4Addr::new(10, 0, 0, 100)], true),
        ];
        assert_eq!(
            clock_identity_of(&host, &InterfaceSelector::Default),
            Some(NIC)
        );

        // Naming an interface names its clock, live or not.
        assert_eq!(
            clock_identity_of(&host, &InterfaceSelector::Name("en0".into())),
            Some(SLEEPING)
        );
        // Loopback has no address of its own, so the host's stands in.
        assert_eq!(
            clock_identity_of(&host, &InterfaceSelector::Name("lo0".into())),
            Some(NIC)
        );
    }

    /// With nothing addressed, a live interface still beats a sleeping
    /// one — and an all-zero address is never an identity.
    #[test]
    fn the_clock_identity_falls_back_in_order_and_declines_a_null_address() {
        let host = vec![
            iface("lo0", None, &[Ipv4Addr::LOCALHOST], true),
            iface("utun3", Some([0; 6]), &[], true),
            iface("en0", Some(SLEEPING), &[], false),
            iface("anpi1", Some(NPU), &[], true),
        ];
        assert_eq!(
            clock_identity_of(&host, &InterfaceSelector::Default),
            Some(NPU)
        );

        let nothing = vec![
            iface("lo0", None, &[Ipv4Addr::LOCALHOST], true),
            iface("utun3", Some([0; 6]), &[], true),
        ];
        assert_eq!(
            clock_identity_of(&nothing, &InterfaceSelector::Default),
            None,
            "a host that cannot name its clock says nothing"
        );
    }

    #[test]
    fn a_new_engine_holds_no_sessions_and_reports_its_clock() {
        let engine = Engine::new(Arc::new(MockTimeBase::new()));
        assert_eq!(engine.session_count(), 0);
        assert!(engine.sessions().is_empty());
        assert_eq!(engine.timebase().quality().source, "mock");
        assert!(engine.session(SessionId(0)).is_none());
    }
}
