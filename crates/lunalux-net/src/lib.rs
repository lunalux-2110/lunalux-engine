//! Moving UDP packets at 2110 rates on ordinary OS network stacks —
//! the "works like Rivermax, isn't Rivermax" layer.
//!
//! Owns every platform-specific networking trick (multicast joins, buffer
//! sizing, batched RX/TX, pacing) so the crates above stay portable. Knows
//! nothing about RTP or 2110: bytes and timestamps in and out, per
//! `../lunalux-meta/interfaces/packet-model.md`. Goal doc:
//! `../lunalux-meta/goals/lunalux-net.md`.
//!
//! # Receiving (M2-01)
//!
//! ```no_run
//! use std::net::Ipv4Addr;
//! use std::sync::Arc;
//! use lunalux_net::{spawn_rx, BufferPool, InterfaceSelector, RxSocket, RxSocketConfig};
//! use lunalux_timebase::{SystemTimeBase, TimeBase};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = RxSocketConfig::multicast(Ipv4Addr::new(239, 100, 0, 1), 5004)
//!     .with_interface(InterfaceSelector::Name("en7".into()))
//!     .with_source(Ipv4Addr::new(10, 0, 0, 5)); // SSM; omit for any-source
//! let socket = RxSocket::bind(&config)?;
//!
//! // 8192 buffers of 1500 bytes ≈ 30 ms of a 1080p59.94 flow.
//! let pool = BufferPool::new(8192, 1500)?;
//! let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
//! let rx = spawn_rx(vec![socket], pool, timebase, 4096)?;
//!
//! while let Some(packet) = rx.try_recv() {
//!     let _bytes: &[u8] = &packet.data; // RTP starts here
//!     let _when = packet.rx_time;
//! }                                     // packet dropped → buffer recycled
//! eprintln!("{:?}", rx.stats_snapshot());
//! # Ok(())
//! # }
//! ```
//!
//! # Sending (M4-01)
//!
//! ```no_run
//! use std::net::Ipv4Addr;
//! use std::sync::Arc;
//! use lunalux_net::{spawn_tx, BufferPool, FlowId, InterfaceSelector, TxConfig,
//!                   TxPacket, TxSocket, TxSocketConfig};
//! use lunalux_timebase::{MediaTime, SystemTimeBase, TimeBase};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = TxSocketConfig::multicast(Ipv4Addr::new(239, 100, 0, 1), 5004)
//!     .with_interface(InterfaceSelector::Name("en7".into()));
//! let socket = TxSocket::open(&config)?;
//!
//! let pool = BufferPool::new(8192, 1500)?;
//! let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
//! let mut tx = spawn_tx(vec![socket], pool, Arc::clone(&timebase), &TxConfig::new(8192))?;
//!
//! let mut depart = timebase.now();
//! while let Some(mut buffer) = tx.acquire() {
//!     let len = { let bytes = buffer.fill_mut(); bytes[..12].fill(0); 12 };
//!     buffer.set_len(len);                  // RTP was written by a layer up
//!     depart = MediaTime(depart.0 + 3_858); // one 1080p59.94 packet interval
//!     let packet = TxPacket { data: buffer, depart, flow: FlowId(0) };
//!     if tx.try_send(packet).is_err() {
//!         break;                            // queue full: the pacer decides when
//!     }
//! }
//! eprintln!("{:?} {:?}", tx.stats_snapshot(), tx.pacer_snapshot());
//! # Ok(())
//! # }
//! ```
//!
//! The TX thread wakes on burst boundaries (~1 ms by default) and emits
//! everything due before the next one — never per packet, which macOS
//! cannot do (ADR 0008/0009, research/01–02). What it achieved is
//! reported, not assumed: see [`TxStatsSnapshot::packets_late`] and
//! [`TxPacerSnapshot`].
//!
//! Three rules hold everywhere below this line, from
//! `../lunalux-meta/interfaces/conventions.md`: no async, no locks, and no
//! per-packet allocation once the pool is built. A packet that cannot be
//! delivered is dropped *and counted* — see [`RxStatsSnapshot`] and
//! [`TxStatsSnapshot`].
//!
//! # Platforms
//!
//! Unix only for now (macOS is the primary target, Linux keeps us honest).
//! The socket layer leans on `getifaddrs`, `poll` and BSD multicast socket
//! options; a Windows port would replace the interface enumeration and the
//! `poll` call in the RX loop, nothing else.

mod error;
mod link;
mod packet;
mod pool;
mod spsc;

#[cfg(unix)]
mod pacer;

#[cfg(target_os = "macos")]
mod bpf;
#[cfg(unix)]
mod cpus;
#[cfg(unix)]
mod describe;
#[cfg(unix)]
mod duty;
#[cfg(unix)]
mod iface;
#[cfg(unix)]
mod rejoin;
#[cfg(unix)]
mod rx;
#[cfg(unix)]
mod sys;
#[cfg(unix)]
mod tx;

pub use error::NetError;
pub use link::{unwrap_ethernet, unwrap_frame, LinkType, SkipReason, UdpPacket};
pub use packet::{FlowId, RxPacket, TxPacket};
pub use pool::{BufferPool, PoolBuf};

#[cfg(unix)]
pub use cpus::{cpu_list, receive_cpus, ReaderCpusFrom, ReceiveCpus, RECEIVE_CPUS_CONF};
#[cfg(unix)]
pub use describe::LinkState;
#[cfg(unix)]
pub use duty::RxLoopSnapshot;
#[cfg(unix)]
pub use iface::{
    default_route_interfaces, find_interface, list_interfaces, max_udp_cap, Interface,
    InterfaceFlags, InterfaceSelector, EXTENDED_UDP_SIZE_LIMIT, JUMBO_MTU,
};
#[cfg(unix)]
pub use rejoin::{RxLink, RxLinkSnapshot, RxLinkState};
#[cfg(unix)]
pub use rx::{
    spawn_rx, spawn_rx_fanout, spawn_rx_flows, spawn_rx_with, ConsumerId, FlowJoin, ReceivePath,
    ReceivePathPreference, RxConfig, RxFlow, RxReaders, RxReceiver, RxSocket, RxSocketConfig,
    RxStats, RxStatsSnapshot, RxThread, DEFAULT_RECV_BUFFER_BYTES,
};
#[cfg(unix)]
pub use sys::{reserve_decode_thread, reserve_realtime, reserve_receive_thread, ThreadReservation};
#[cfg(unix)]
pub use tx::{
    spawn_tx, SendPath, TxConfig, TxPacerSnapshot, TxSender, TxSocket, TxSocketConfig, TxStats,
    TxStatsSnapshot, DEFAULT_BURST_PERIOD_NS, DEFAULT_MULTICAST_LOOP, DEFAULT_MULTICAST_TTL,
    DEFAULT_SEND_BUFFER_BYTES, DEFAULT_SPIN_MARGIN_NS,
};

/// The largest kernel buffer a capture tap can be granted on this machine
/// (`debug.bpf_maxbufsize`), in bytes — `None` off Darwin, or if it cannot
/// be read.
///
/// 512 KiB out of the box, which a multi-stream wall outruns; the BPF
/// setup's boot daemon raises it to the kernel's cap (R-44). Bench reports
/// it so a machine still on the default says so.
pub fn bpf_max_buffer_bytes() -> Option<usize> {
    #[cfg(target_os = "macos")]
    {
        bpf::max_buffer_bytes()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// How many `/dev/bpf*` capture devices this process may open, busy or not
/// — `None` where there is no BPF receive path (off Darwin).
///
/// Each open capture holds one device, and macOS creates them lazily and
/// root-only, so a machine whose boot daemon did not provision them runs
/// out after four or so and the next receiver falls back to the socket
/// path (R-40). Bench warns below eight.
pub fn bpf_devices_usable() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        Some(bpf::usable_devices())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}
