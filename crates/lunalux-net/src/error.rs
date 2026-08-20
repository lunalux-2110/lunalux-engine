//! One error type for everything this crate can fail at.
//!
//! Every variant that wraps an OS failure keeps the original [`io::Error`]
//! as its source, plus the syscall it came from — a bare "Invalid argument"
//! from `setsockopt` is useless to the human staring at Probe.

use std::io;
use std::net::Ipv4Addr;

use thiserror::Error;

/// Failures from socket setup, interface enumeration and RX thread startup.
///
/// Nothing here is a *steady-state* error: packets lost at run time are
/// counted in [`crate::RxStats`], never returned as errors (packet-model.md
/// rule 3 — silent loss is the cardinal sin, and so is loss reported once
/// and then thrown away).
#[derive(Debug, Error)]
pub enum NetError {
    /// `getifaddrs` (or the MTU ioctl behind it) failed.
    #[error("enumerating network interfaces failed: {source}")]
    EnumerateInterfaces {
        #[source]
        source: io::Error,
    },

    /// No interface with that name exists on this host.
    #[error("no network interface named '{name}'")]
    InterfaceNotFound { name: String },

    /// No interface with that kernel index exists on this host.
    #[error("no network interface with index {index}")]
    InterfaceIndexNotFound { index: u32 },

    /// No interface carries that IPv4 address.
    #[error("no network interface has the address {addr}")]
    InterfaceAddressNotFound { addr: Ipv4Addr },

    /// The interface exists but has no IPv4 address, so it cannot be named
    /// as the join interface for an IPv4 multicast group.
    #[error("interface '{name}' has no IPv4 address to join multicast on")]
    InterfaceHasNoIpv4 { name: String },

    /// A source-specific join was requested for a non-multicast address, or
    /// a multicast config was given a unicast group.
    #[error("{addr} is not an IPv4 multicast address")]
    NotMulticast { addr: Ipv4Addr },

    /// A syscall failed during socket setup. `op` names it (`"bind"`,
    /// `"IP_ADD_MEMBERSHIP"`, …) so the message is actionable.
    #[error("{op} failed: {source}")]
    Socket {
        op: &'static str,
        #[source]
        source: io::Error,
    },

    /// [`crate::BufferPool::new`] was given a zero capacity or zero-sized
    /// buffers, or more buffers than the free-list index space allows.
    #[error("invalid buffer pool: {reason}")]
    InvalidPool { reason: &'static str },

    /// The RX → consumer queue capacity was zero.
    #[error("RX queue capacity must be at least 1")]
    InvalidQueueCapacity,

    /// [`crate::spawn_rx`] was handed no sockets, or more than
    /// [`crate::FlowId`] can label.
    #[error("invalid RX socket set: {reason}")]
    InvalidSocketSet { reason: &'static str },

    /// [`crate::spawn_rx_with`] was told to use the BPF receive path and
    /// could not. Only ever returned for
    /// [`crate::ReceivePathPreference::Bpf`] — the default preference
    /// falls back to the socket path instead and reports the same reason
    /// through [`crate::RxReceiver::receive_path_note`].
    #[error("the BPF receive path is unavailable: {reason}")]
    BpfUnavailable { reason: String },

    /// The OS refused to start the RX thread.
    #[error("spawning the RX thread failed: {source}")]
    SpawnRxThread {
        #[source]
        source: io::Error,
    },

    /// [`crate::spawn_tx`] was given a zero burst period. There is no
    /// scheduler floor on the period (research/02), but there is an
    /// arithmetic one: a schedule whose boundaries are zero apart is not a
    /// schedule.
    #[error("TX burst period must be at least 1 ns")]
    InvalidBurstPeriod,

    /// The OS refused to start the TX thread.
    #[error("spawning the TX thread failed: {source}")]
    SpawnTxThread {
        #[source]
        source: io::Error,
    },
}

impl NetError {
    /// Wrap an [`io::Error`] with the syscall that produced it.
    pub(crate) fn socket(op: &'static str) -> impl FnOnce(io::Error) -> NetError {
        move |source| NetError::Socket { op, source }
    }
}
