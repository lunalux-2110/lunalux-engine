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
    ///
    /// `available` names the interfaces that *could* have been meant — up,
    /// running, multicast-capable, not loopback — so the refusal is a
    /// correction rather than a dead end. The names differ per platform in
    /// exactly the way that makes this mistake easy: a Mac's `en5` typed at
    /// a Linux box that calls its ports `eno1` and `ens6` is the failure
    /// LX-03 hit, and "no network interface named 'en5'" alone leaves the
    /// operator to go and find `ip link` for themselves.
    #[error("{}", no_such_interface(name, available))]
    InterfaceNotFound {
        name: String,
        available: Vec<String>,
    },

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
    /// falls back to the socket path instead. On Darwin that fallback
    /// reports the same reason through
    /// [`crate::RxReceiver::receive_path_note`]; off Darwin it is not a
    /// fallback at all (the socket path is that platform's receive path,
    /// ADR 0012 amended), so nothing is given up and
    /// `receive_path_note` stays `None` (R-48).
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

    /// A flow was asked to join a thread that was never set up to grow
    /// (MV-03). [`crate::RxConfig::flow_headroom`] defaults to zero, so
    /// this is what every pre-MV-03 caller gets if it tries — a refusal
    /// rather than a silent reallocation under the packet path.
    #[error(
        "this RX thread was not configured to take live joins: set RxConfig::flow_headroom to the number of flows it may grow by"
    )]
    FlowJoinUnsupported,

    /// Every reserved flow slot is in use.
    #[error(
        "this RX thread has no free flow slots ({slots} in use): raise          RxConfig::flow_headroom, or take a flow off it first"
    )]
    FlowJoinNoHeadroom { slots: usize },

    /// A live join named an interface this thread has no BPF tap on.
    ///
    /// Opening a second tap would be the configuration M4-08 measured at
    /// 37.6% loss, so it is refused rather than done quietly: a caller
    /// that needs another interface needs another RX thread.
    #[error(
        "this RX thread has no tap on '{interface}', and opening a second tap is the per-flow-tap configuration M4-08 measured at 37.6% loss — receive that interface on its own RX thread"
    )]
    FlowJoinInterface { interface: String },

    /// A live join or leave reached a thread that has already stopped.
    #[error("the RX thread has stopped, so no flow can join or leave it")]
    FlowJoinAfterShutdown,

    /// More joins and leaves are in flight than the RX thread has had a
    /// chance to apply.
    ///
    /// The control channel is bounded deliberately (see
    /// [`crate::RxConfig::flow_headroom`]): the RX thread drains it every
    /// poll pass, so filling it means a caller issued more patches in a
    /// millisecond than the thread has slots for. Refused rather than
    /// queued, because a patch nobody can apply yet is better retried by
    /// whoever asked than remembered forever.
    #[error("the RX thread has not yet applied the patches already sent to it; retry")]
    FlowControlBusy,

    /// A join named a flow this thread already receives, with different
    /// SSM sources (MV-28).
    ///
    /// One flow on a thread is one stream with one membership, and its
    /// consumers all see what that membership accepted; quietly adding
    /// this one would show it another source's packets. Two source sets on
    /// one destination are two RX threads.
    #[error(
        "{destination} is already being received here from {running:?}; a join from {wanted:?} on the same destination would see those sources' packets, not its own — receive it on its own RX thread"
    )]
    FlowJoinSourcesDiffer {
        destination: std::net::SocketAddrV4,
        running: Vec<std::net::Ipv4Addr>,
        wanted: Vec<std::net::Ipv4Addr>,
    },

    /// A leave named a flow this thread does not have.
    #[error("this RX thread has no flow {flow}")]
    NoSuchFlow { flow: u16 },
}

impl NetError {
    /// Wrap an [`io::Error`] with the syscall that produced it.
    pub(crate) fn socket(op: &'static str) -> impl FnOnce(io::Error) -> NetError {
        move |source| NetError::Socket { op, source }
    }
}

/// The sentence [`NetError::InterfaceNotFound`] prints.
///
/// Written as a function rather than inline in the `#[error]` attribute
/// because the useful message has a branch in it: naming candidates is the
/// point, but "available interfaces: " followed by nothing would be worse
/// than saying plainly that there are none.
fn no_such_interface(name: &str, available: &[String]) -> String {
    if available.is_empty() {
        format!(
            "no network interface named '{name}', and this host has no other interface \
             that could carry a 2110 flow (up, running and multicast-capable)"
        )
    } else {
        format!(
            "no network interface named '{name}' — this host has {}",
            available.join(", ")
        )
    }
}
