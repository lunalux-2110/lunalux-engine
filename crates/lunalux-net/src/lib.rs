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
//! Three rules hold everywhere below this line, from
//! `../lunalux-meta/interfaces/conventions.md`: no async, no locks, and no
//! per-packet allocation once the pool is built. A packet that cannot be
//! delivered is dropped *and counted* — see [`RxStatsSnapshot`].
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

#[cfg(target_os = "macos")]
mod bpf;
#[cfg(unix)]
mod iface;
#[cfg(unix)]
mod rx;
#[cfg(unix)]
mod sys;

pub use error::NetError;
pub use link::{unwrap_ethernet, unwrap_frame, LinkType, SkipReason, UdpPacket};
pub use packet::{FlowId, RxPacket};
pub use pool::{BufferPool, PoolBuf};

#[cfg(unix)]
pub use iface::{find_interface, list_interfaces, Interface, InterfaceFlags, InterfaceSelector};
#[cfg(unix)]
pub use rx::{
    spawn_rx, spawn_rx_with, ReceivePath, ReceivePathPreference, RxConfig, RxReceiver, RxSocket,
    RxSocketConfig, RxStats, RxStatsSnapshot, DEFAULT_RECV_BUFFER_BYTES,
};
#[cfg(unix)]
pub use sys::{reserve_realtime, ThreadReservation};
