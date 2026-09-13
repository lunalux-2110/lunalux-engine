//! One session that listens for RTCP Sender Reports on a sender's control
//! ports — the receive half of ADR 0010 decision 2, and what feeds
//! [`crate::avsync`].
//!
//! ```text
//!   PacketSource ─▶ session thread ─▶ latest report per essence
//!  (one socket per        │              │
//!   essence's RTCP port)  │              └─ RtcpReceiver::drain_into(&mut AvSync)
//!                         ├─ rtcp::parse_sender_report
//!                         └─ RtcpStats  (counters, no silent drops)
//! ```
//!
//! # Why one session watches both essences, when every other session
//! watches one
//!
//! Media sessions are independent because isolation is what keeps one
//! failing stream from touching another (`lunalux-stream` goals). RTCP is
//! the opposite case: the *only* reason to read these packets is to compare
//! two essences with each other, and each essence contributes one datagram
//! a second. Two threads and two receive paths for two packets a second, to
//! isolate flows whose whole purpose is to be compared, would be ceremony.
//!
//! So this is one thread over one packet source, with a flow per essence,
//! and it stays honest about the thing isolation was protecting: it holds
//! no reference to any media session, and a media session neither knows nor
//! cares whether it exists. A stream whose RTCP never arrives loses its
//! skew figure and nothing else.
//!
//! # What it does not do
//!
//! No Receiver Reports, no RTCP bandwidth or interval rules, no SDES
//! interpretation beyond stepping over it. This engine is not an RTCP
//! participant; it is a reader of the one field in the protocol that
//! answers the question M5 asked.

use std::net::Ipv4Addr;
use std::net::SocketAddrV4;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lunalux_net::InterfaceSelector;
use lunalux_net::{FlowId, RxPacket, RxStatsSnapshot};
use lunalux_sdp::model::{
    ConnectionData, FilterMode, MediaDescription, MediaType, StreamDescription,
};

use crate::avsync::{AvSync, Essence};
use crate::error::{ConfigError, StreamError};
use crate::rtcp::{parse_sender_report, RtcpParseError, SenderReport};
use crate::session::SessionId;
use crate::source::PacketSource;
use crate::stats::RxMirror;

/// Buffers for the RTCP packet pool, and how long each one is.
///
/// A compound Sender Report from our own sender is 56 bytes; the largest
/// this project has seen from anything is under 200. 1500 is one ordinary
/// datagram, which costs 48 kB for the whole pool and means a chatty
/// third-party sender's compound packet is read rather than truncated.
pub const DEFAULT_RTCP_PACKET_BYTES: usize = 1500;
/// Packet buffers for an RTCP session: 32, against a flow that delivers
/// one packet per essence per second.
pub const DEFAULT_RTCP_PACKET_POOL_BUFFERS: usize = 32;
/// RX → session queue depth for RTCP.
pub const DEFAULT_RTCP_PACKET_QUEUE_CAPACITY: usize = 16;

/// How long the thread sleeps when its source has nothing.
///
/// Two orders of magnitude longer than a media session's, because the
/// traffic is two orders of magnitude thinner: a report a second per
/// essence, against a packet a millisecond. Latency here is not a media
/// property — a report read 20 ms late describes the same instant it always
/// did.
const IDLE_SLEEP: Duration = Duration::from_millis(20);

/// Packets processed before the loop comes up for air.
const DRAIN_BURST: usize = 64;

/// Which RTCP port belongs to which essence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpStreamConfig {
    /// The essence whose reports arrive here.
    pub essence: Essence,
    /// Address and port to receive on — the `a=rtcp:` port of that
    /// essence's media section, or its media port plus one.
    pub bind: SocketAddrV4,
}

/// Everything an RTCP session needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpReceiverConfig {
    /// A name for logs and diagnostics.
    pub name: String,
    /// Which interface to join the groups on.
    pub interface: InterfaceSelector,
    /// Sources for a source-specific join. Empty means any-source.
    pub sources: Vec<Ipv4Addr>,
    /// One entry per essence. Order is the flow order.
    pub streams: Vec<RtcpStreamConfig>,
    pub packet_pool_buffers: usize,
    pub packet_buffer_bytes: usize,
    pub packet_queue_capacity: usize,
}

impl RtcpReceiverConfig {
    /// Read both essences' control ports out of one description.
    ///
    /// `Ok(None)` when the description names no RTCP port this engine can
    /// use — which is not an error: a sender that emits no RTCP is a legal
    /// ST 2110 sender, and the consequence is that A/V sync falls back to
    /// `mediaclk` or says why it cannot.
    ///
    /// The port comes from `a=rtcp:` when the description carries it
    /// (frame-model.md ratified the typed field at M4-02) and otherwise
    /// from RFC 3550's convention: the media port plus one. That fallback
    /// is a *convention*, not a guess, and it is the one every ST 2110
    /// device in this project's fixtures follows — but it is only applied
    /// to an even media port, because RFC 3550 §11 pairs an even RTP port
    /// with the odd one above it, and applying it to an odd port would
    /// point us at somebody else's media.
    pub fn from_stream_description(sdp: &StreamDescription) -> Result<Option<Self>, ConfigError> {
        let mut streams = Vec::new();
        let mut sources = Vec::new();
        for (index, media) in sdp.media.iter().enumerate() {
            let essence = match media.media_type {
                MediaType::Video => Essence::Video,
                MediaType::Audio => Essence::Audio,
                _ => continue,
            };
            if streams
                .iter()
                .any(|s: &RtcpStreamConfig| s.essence == essence)
            {
                // ST 2022-7 `group:DUP` puts two `m=` sections of one
                // essence in a description. The first leg's reports are
                // the essence's reports; a second socket on the redundant
                // leg would deliver the same numbers twice.
                continue;
            }
            let Some(port) = rtcp_port_of(media) else {
                continue;
            };
            let address = address_of(index, media, sdp.connection.as_ref())?;
            collect_sources(media, &mut sources)?;
            streams.push(RtcpStreamConfig {
                essence,
                bind: SocketAddrV4::new(address, port),
            });
        }
        if streams.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            name: format!("rtcp:{}", sdp.session_name),
            interface: InterfaceSelector::Default,
            sources,
            streams,
            packet_pool_buffers: DEFAULT_RTCP_PACKET_POOL_BUFFERS,
            packet_buffer_bytes: DEFAULT_RTCP_PACKET_BYTES,
            packet_queue_capacity: DEFAULT_RTCP_PACKET_QUEUE_CAPACITY,
        }))
    }

    /// Join on a specific interface. Effectively mandatory on a multi-homed
    /// host, exactly as for a media session.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Override the name used in diagnostics.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Which flow carries `essence`'s reports, if any.
    pub fn flow_of(&self, essence: Essence) -> Option<FlowId> {
        self.streams
            .iter()
            .position(|s| s.essence == essence)
            .map(|i| FlowId(i as u16))
    }
}

/// The `a=rtcp:` port, or RFC 3550's even/odd convention, or nothing.
fn rtcp_port_of(media: &MediaDescription) -> Option<u16> {
    if let Some(rtcp) = media.rtcp.as_ref() {
        return Some(rtcp.port);
    }
    if media.port == 0 || !media.port.is_multiple_of(2) {
        return None;
    }
    media.port.checked_add(1)
}

fn address_of(
    index: usize,
    media: &MediaDescription,
    session_connection: Option<&ConnectionData>,
) -> Result<Ipv4Addr, ConfigError> {
    let connection = media
        .connection
        .as_ref()
        .or(session_connection)
        .ok_or(ConfigError::MissingConnection { index })?;
    Ipv4Addr::from_str(&connection.address).map_err(|e| ConfigError::InvalidConnectionAddress {
        address: connection.address.clone(),
        reason: e.to_string(),
    })
}

fn collect_sources(media: &MediaDescription, out: &mut Vec<Ipv4Addr>) -> Result<(), ConfigError> {
    let Some(filter) = &media.source_filter else {
        return Ok(());
    };
    if filter.mode != FilterMode::Incl {
        return Err(ConfigError::ExclusiveSourceFilter);
    }
    for src in &filter.src_addresses {
        if src == "*" {
            continue;
        }
        let addr = Ipv4Addr::from_str(src).map_err(|e| ConfigError::InvalidSourceAddress {
            address: src.clone(),
            reason: e.to_string(),
        })?;
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    Ok(())
}

/// The most recent Sender Report from each essence, plus a generation
/// counter so a consumer can tell a *new* report from the same one again.
///
/// A `Mutex` rather than the atomics the media paths use, and deliberately:
/// a Sender Report is 24 bytes that must be read as one value, this is
/// written twice a second, and the read side is a consumer polling between
/// frames. conventions.md bars locks from the *hot path*; two packets a
/// second is as far from one as this crate gets.
#[derive(Debug, Default)]
struct Latest {
    slots: Mutex<[Slot; 2]>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Slot {
    report: Option<SenderReport>,
    generation: u64,
}

fn slot_index(essence: Essence) -> usize {
    match essence {
        Essence::Video => 0,
        Essence::Audio => 1,
    }
}

impl Latest {
    fn store(&self, essence: Essence, report: SenderReport) {
        if let Ok(mut slots) = self.slots.lock() {
            let slot = &mut slots[slot_index(essence)];
            slot.report = Some(report);
            slot.generation += 1;
        }
    }

    fn read(&self, essence: Essence) -> Slot {
        self.slots
            .lock()
            .map(|slots| slots[slot_index(essence)])
            .unwrap_or_default()
    }
}

/// Counters for one RTCP session, in the same discipline as every other
/// session's: nothing is discarded silently.
#[derive(Debug, Default)]
pub struct RtcpStats {
    reports_video: AtomicU64,
    reports_audio: AtomicU64,
    packets_received: AtomicU64,
    packets_without_report: AtomicU64,
    packets_ignored_flow: AtomicU64,
    parse_errors: AtomicU64,
    rx: RxMirror,
}

impl RtcpStats {
    fn report(&self, essence: Essence) {
        match essence {
            Essence::Video => &self.reports_video,
            Essence::Audio => &self.reports_audio,
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    /// Refresh the mirrored packet-source counters.
    pub fn set_rx(&self, snapshot: RxStatsSnapshot) {
        self.rx.store(snapshot);
    }

    /// A read of these counters at one moment.
    pub fn snapshot(&self) -> RtcpStatsSnapshot {
        RtcpStatsSnapshot {
            reports_video: self.reports_video.load(Ordering::Relaxed),
            reports_audio: self.reports_audio.load(Ordering::Relaxed),
            packets_received: self.packets_received.load(Ordering::Relaxed),
            packets_without_report: self.packets_without_report.load(Ordering::Relaxed),
            packets_ignored_flow: self.packets_ignored_flow.load(Ordering::Relaxed),
            parse_errors: self.parse_errors.load(Ordering::Relaxed),
            rx: self.rx.load(),
        }
    }
}

/// A read of [`RtcpStats`] at one moment.
///
/// Field names are API under the same rule as every other snapshot in this
/// crate: renaming one is a breaking change that updates Probe's schema in
/// the same commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtcpStatsSnapshot {
    /// Sender Reports read for the video essence.
    pub reports_video: u64,
    /// Sender Reports read for the audio essence.
    pub reports_audio: u64,
    /// Datagrams taken off the source for a flow this session serves.
    pub packets_received: u64,
    /// Valid RTCP with no Sender Report in it — a Receiver Report, a BYE, a
    /// bare SDES. Not an error; the sender had something else to say.
    pub packets_without_report: u64,
    /// Datagrams for a flow this session does not serve.
    pub packets_ignored_flow: u64,
    /// Datagrams that were not parseable RTCP at all. This is the counter
    /// that catches a wrong port: media arriving where control should.
    pub parse_errors: u64,
    /// The packet source's own counters, as of the last refresh.
    pub rx: RxStatsSnapshot,
}

impl RtcpStatsSnapshot {
    /// Reports read for either essence.
    pub fn reports(&self) -> u64 {
        self.reports_video + self.reports_audio
    }

    /// Whether anything arrived here that this session could not explain.
    ///
    /// Deliberately *not* "no reports yet": a sender that emits no RTCP is
    /// legal, and a session that has heard nothing has found nothing wrong.
    /// What is wrong is a datagram that would not parse — almost always a
    /// port pointing at media rather than control.
    pub fn has_unexplained_drops(&self) -> bool {
        self.parse_errors > 0 || self.rx.drops() > 0
    }
}

/// A running RTCP session. Dropping it stops the session and joins its
/// thread.
#[derive(Debug)]
pub struct RtcpReceiverSession {
    id: SessionId,
    name: String,
    stats: Arc<RtcpStats>,
    latest: Arc<Latest>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RtcpReceiverSession {
    /// Start a session reading `source`.
    ///
    /// Flow `n` carries `config.streams[n]`'s essence, which is how one
    /// source with several sockets is demultiplexed without this thread
    /// knowing anything about addresses.
    pub fn spawn<S: PacketSource + 'static>(
        id: SessionId,
        config: RtcpReceiverConfig,
        source: S,
    ) -> Result<Self, StreamError> {
        let stats = Arc::new(RtcpStats::default());
        let latest = Arc::new(Latest::default());
        let stop = Arc::new(AtomicBool::new(false));
        let name = config.name.clone();

        let core = Core {
            source,
            essences: config.streams.iter().map(|s| s.essence).collect(),
            stats: Arc::clone(&stats),
            latest: Arc::clone(&latest),
        };

        let thread_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
        let thread = thread::Builder::new()
            .name(format!("lunalux-rtcp-{}", id.0))
            .spawn(move || {
                let _ = ready_tx.send(());
                run(core, thread_stop)
            })
            .map_err(|source| StreamError::SpawnSessionThread { source })?;
        let _ = ready_rx.recv();

        Ok(Self {
            id,
            name,
            stats,
            latest,
            stop,
            thread: Some(thread),
        })
    }

    /// This session's identity within its engine.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The name from the configuration.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now.
    pub fn stats(&self) -> RtcpStatsSnapshot {
        self.stats.snapshot()
    }

    /// The live counters, shareable with a monitoring thread.
    pub fn stats_handle(&self) -> Arc<RtcpStats> {
        Arc::clone(&self.stats)
    }

    /// Whether the session thread is still running.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stop the session and wait for its thread, returning the final
    /// counters.
    pub fn stop(mut self) -> RtcpStatsSnapshot {
        self.stop_and_join();
        self.stats.snapshot()
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RtcpReceiverSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// A consumer's handle on an RTCP session: the reports it has read, and
/// what its counters say.
///
/// Dropping it does not stop the session (that is the engine's job).
#[derive(Debug)]
pub struct RtcpReceiver {
    id: SessionId,
    name: String,
    stats: Arc<RtcpStats>,
    latest: Arc<Latest>,
    /// Per-essence generation of the last report this handle passed on, so
    /// [`RtcpReceiver::drain_into`] delivers each report exactly once.
    seen: [u64; 2],
}

impl RtcpReceiver {
    /// Which session this belongs to.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// The session's name, for diagnostics.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Counters as of now. Keeps working after teardown.
    pub fn stats(&self) -> RtcpStatsSnapshot {
        self.stats.snapshot()
    }

    /// The most recent Sender Report read for `essence`, whether or not
    /// this handle has passed it on before.
    pub fn latest(&self, essence: Essence) -> Option<SenderReport> {
        self.latest.read(essence).report
    }

    /// Hand any reports that have arrived since the last call to `sync`,
    /// returning how many. Cheap enough to call between frames.
    ///
    /// Exactly-once rather than latest-wins, because [`AvSync`] counts the
    /// reports it has been given and a count that grew every time a consumer
    /// looked would say nothing. A report that was superseded before this
    /// was called is simply never delivered — it has been replaced by a
    /// better reading of the same clock, which is what "latest" means.
    pub fn drain_into(&mut self, sync: &mut AvSync) -> usize {
        let mut delivered = 0;
        for essence in [Essence::Video, Essence::Audio] {
            let slot = self.latest.read(essence);
            let index = slot_index(essence);
            if slot.generation > self.seen[index] {
                self.seen[index] = slot.generation;
                if let Some(report) = slot.report {
                    sync.note_report(essence, report);
                    delivered += 1;
                }
            }
        }
        delivered
    }
}

/// Everything one RTCP session thread owns.
struct Core<S: PacketSource> {
    source: S,
    /// Which essence each flow carries, indexed by `FlowId`.
    essences: Vec<Essence>,
    stats: Arc<RtcpStats>,
    latest: Arc<Latest>,
}

fn run<S: PacketSource>(mut core: Core<S>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let mut received = 0usize;
        while received < DRAIN_BURST {
            match core.source.try_recv() {
                Some(packet) => {
                    core.on_packet(&packet);
                    received += 1;
                }
                None => break,
            }
        }
        core.stats.set_rx(core.source.stats_snapshot());
        if received == 0 {
            if !core.source.is_running() {
                break;
            }
            thread::sleep(IDLE_SLEEP);
        }
    }
    core.stats.set_rx(core.source.stats_snapshot());
}

impl<S: PacketSource> Core<S> {
    fn on_packet(&mut self, packet: &RxPacket) {
        let Some(essence) = self.essences.get(packet.flow.0 as usize).copied() else {
            self.stats
                .packets_ignored_flow
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.stats.packets_received.fetch_add(1, Ordering::Relaxed);
        match parse_sender_report(&packet.data) {
            Ok(report) => {
                self.latest.store(essence, report);
                self.stats.report(essence);
            }
            // A legal compound packet with nothing we are looking for in
            // it. The sender had something else to say, and saying it is
            // not a fault.
            Err(RtcpParseError::NoSenderReport) => {
                self.stats
                    .packets_without_report
                    .fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.stats.parse_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Build a consumer handle for a running session.
pub(crate) fn receiver_for(session: &RtcpReceiverSession) -> RtcpReceiver {
    RtcpReceiver {
        id: session.id,
        name: session.name.clone(),
        stats: Arc::clone(&session.stats),
        latest: Arc::clone(&session.latest),
        seen: [0; 2],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avsync::{AvSync, AvSyncConfig, PairingBasis};
    use crate::rtcp::{build_sender_report, MAX_COMPOUND_LEN};
    use lunalux_net::BufferPool;
    use lunalux_timebase::MediaTime;
    use std::collections::VecDeque;

    const BOTH_ESSENCES: &str = "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=two\r\nt=0 0\r\n\
         m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\n\
         a=rtpmap:96 raw/90000\r\na=rtcp:5005\r\n\
         m=audio 5006 RTP/AVP 97\r\nc=IN IP4 239.1.1.1/64\r\n\
         a=rtpmap:97 L24/48000/2\r\na=rtcp:5007\r\n";

    fn parse(sdp: &str) -> lunalux_sdp::model::StreamDescription {
        lunalux_sdp::parse(sdp).expect("SDP parses").description
    }

    /// The ordinary case: both essences declare `a=rtcp:`, and the flows
    /// come out in video-then-audio order because that is the order the
    /// description lists them.
    #[test]
    fn both_control_ports_are_read_from_the_description() {
        let config = RtcpReceiverConfig::from_stream_description(&parse(BOTH_ESSENCES))
            .expect("configurable")
            .expect("there are control ports");
        assert_eq!(config.streams.len(), 2);
        assert_eq!(config.streams[0].essence, Essence::Video);
        assert_eq!(config.streams[0].bind.port(), 5005);
        assert_eq!(config.streams[1].essence, Essence::Audio);
        assert_eq!(config.streams[1].bind.port(), 5007);
        assert_eq!(config.flow_of(Essence::Audio), Some(FlowId(1)));
        assert_eq!(*config.streams[0].bind.ip(), Ipv4Addr::new(239, 1, 1, 1));
    }

    /// Without `a=rtcp:`, RFC 3550 §11's convention applies — but only to
    /// an even media port. Following it from an odd one would point a
    /// socket at somebody else's media.
    #[test]
    fn the_port_convention_applies_only_to_an_even_media_port() {
        let even = parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\na=rtpmap:96 raw/90000\r\n",
        );
        let config = RtcpReceiverConfig::from_stream_description(&even)
            .unwrap()
            .expect("the convention applies");
        assert_eq!(config.streams[0].bind.port(), 5005);

        let odd = parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\n\
             m=video 5005 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\na=rtpmap:96 raw/90000\r\n",
        );
        assert!(
            RtcpReceiverConfig::from_stream_description(&odd)
                .unwrap()
                .is_none(),
            "an odd media port says nothing about where its RTCP is"
        );
    }

    /// ST 2022-7 puts two `m=` sections of one essence in a description.
    /// The redundant leg's reports describe the same clock; a second socket
    /// would deliver the same numbers twice.
    #[test]
    fn a_redundant_leg_does_not_become_a_second_flow() {
        let dup = parse(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.9\r\ns=x\r\nt=0 0\r\na=group:DUP 1 2\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.1/64\r\na=rtpmap:96 raw/90000\r\n\
             a=mid:1\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.2.2.2/64\r\na=rtpmap:96 raw/90000\r\n\
             a=mid:2\r\n",
        );
        let config = RtcpReceiverConfig::from_stream_description(&dup)
            .unwrap()
            .expect("the first leg gives a port");
        assert_eq!(config.streams.len(), 1);
        assert_eq!(*config.streams[0].bind.ip(), Ipv4Addr::new(239, 1, 1, 1));
    }

    // ---- driving the session ------------------------------------------

    struct Scripted {
        packets: VecDeque<RxPacket>,
    }

    impl PacketSource for Scripted {
        fn try_recv(&mut self) -> Option<RxPacket> {
            self.packets.pop_front()
        }
        fn is_running(&self) -> bool {
            !self.packets.is_empty()
        }
        fn stats_snapshot(&self) -> RxStatsSnapshot {
            RxStatsSnapshot::default()
        }
        fn queued(&self) -> usize {
            self.packets.len()
        }
    }

    fn report(ssrc: u32, ntp_time: u64, rtp_time: u32) -> SenderReport {
        SenderReport {
            ssrc,
            ntp_time,
            rtp_time,
            packet_count: 10,
            octet_count: 1000,
        }
    }

    fn datagram(pool: &BufferPool, flow: FlowId, report: &SenderReport) -> RxPacket {
        let mut data = pool.acquire().expect("the pool is deep enough");
        let len = {
            let bytes = data.fill_mut();
            build_sender_report(&mut bytes[..MAX_COMPOUND_LEN], report, "t@10.0.0.9")
                .expect("builds")
        };
        data.set_len(len);
        RxPacket {
            data,
            rx_time: MediaTime(0),
            flow,
        }
    }

    fn drive(packets: Vec<RxPacket>) -> (RtcpReceiver, RtcpStatsSnapshot) {
        let config = RtcpReceiverConfig::from_stream_description(&parse(BOTH_ESSENCES))
            .unwrap()
            .unwrap();
        let source = Scripted {
            packets: packets.into(),
        };
        let session =
            RtcpReceiverSession::spawn(SessionId(0), config, source).expect("session starts");
        let receiver = receiver_for(&session);
        // Wait for the thread to finish the scripted source rather than
        // raising the stop flag under it: `run` checks that flag before it
        // checks for packets, so an immediate `stop()` is a race the main
        // thread sometimes wins, and a test that counts what a session saw
        // must not be able to stop it before it saw anything.
        for _ in 0..1_000 {
            if !session.is_running() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!session.is_running(), "the scripted source never drained");
        let stats = session.stop();
        (receiver, stats)
    }

    /// A report on each flow lands against the right essence, and the
    /// counters name what happened.
    #[test]
    fn a_report_on_each_flow_reaches_its_own_essence() {
        let pool = BufferPool::new(16, 512).expect("a pool");
        let video = report(0x1111_1111, 0x0000_000A_0000_0000, 900_000);
        let audio = report(0x2222_2222, 0x0000_000A_0000_0000, 480_000);
        let (receiver, stats) = drive(vec![
            datagram(&pool, FlowId(0), &video),
            datagram(&pool, FlowId(1), &audio),
        ]);

        assert_eq!(receiver.latest(Essence::Video), Some(video));
        assert_eq!(receiver.latest(Essence::Audio), Some(audio));
        assert_eq!(stats.reports_video, 1);
        assert_eq!(stats.reports_audio, 1);
        assert_eq!(stats.reports(), 2);
        assert_eq!(stats.packets_received, 2);
        assert_eq!(stats.parse_errors, 0);
        assert!(!stats.has_unexplained_drops(), "{stats:#?}");
    }

    /// `drain_into` hands each report to `AvSync` exactly once, so the
    /// count of reports a measurement is based on means something.
    #[test]
    fn reports_are_handed_on_once_each() {
        let pool = BufferPool::new(16, 512).expect("a pool");
        let (mut receiver, _) = drive(vec![
            datagram(&pool, FlowId(0), &report(1, 1 << 32, 90_000)),
            datagram(&pool, FlowId(1), &report(2, 1 << 32, 48_000)),
        ]);

        let mut sync = AvSync::new(AvSyncConfig {
            video_clock_rate: 90_000,
            audio_clock_rate: 48_000,
            mediaclk: None,
            expected_skew_ns: 0,
            tolerance_ns: 1_000_000,
        });
        assert_eq!(receiver.drain_into(&mut sync), 2);
        assert_eq!(receiver.drain_into(&mut sync), 0, "nothing new to say");

        let s = sync.snapshot();
        assert_eq!(s.video_reports, 1);
        assert_eq!(s.audio_reports, 1);

        // ...and with media on both essences, that is a basis.
        sync.note(Essence::Video, 90_000, MediaTime(1_000_000_000));
        sync.note(Essence::Audio, 48_000, MediaTime(1_000_000_000));
        assert_eq!(sync.snapshot().basis, Some(PairingBasis::SenderReports));
        assert_eq!(sync.snapshot().skew_ns, Some(0));
    }

    /// The counter that catches a control port pointing at media. It must
    /// fail a health check, because nothing about that configuration is
    /// going to start working.
    #[test]
    fn media_arriving_on_a_control_port_is_a_named_failure() {
        let pool = BufferPool::new(16, 512).expect("a pool");
        let mut media = datagram(&pool, FlowId(0), &report(1, 0, 0));
        media.data.fill_mut()[1] = 97; // an RTP payload type, not an RTCP one
        let (receiver, stats) = drive(vec![media]);

        assert_eq!(stats.parse_errors, 1);
        assert_eq!(stats.reports(), 0);
        assert_eq!(receiver.latest(Essence::Video), None);
        assert!(stats.has_unexplained_drops(), "{stats:#?}");
    }

    /// A packet for a flow this session has no essence for is not a fault
    /// and is not silently dropped either.
    #[test]
    fn a_packet_from_an_unknown_flow_is_counted_and_ignored() {
        let pool = BufferPool::new(16, 512).expect("a pool");
        let (_, stats) = drive(vec![datagram(&pool, FlowId(7), &report(1, 0, 0))]);
        assert_eq!(stats.packets_ignored_flow, 1);
        assert_eq!(stats.packets_received, 0, "it was never ours to receive");
        assert!(!stats.has_unexplained_drops(), "{stats:#?}");
    }
}
