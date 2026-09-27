//! Local ports a receiver can be aimed at before it binds them.
//!
//! A loopback test (and the viewer's synthetic source) has to name a port
//! *before* anything binds it: the sender is aimed at it, then the
//! receiver binds it. So the port is let go between the asking and the
//! binding, and in that window anyone else may take it.
//!
//! **Not an ephemeral port.** Binding `:0` to find a port hands out one
//! from the kernel's ephemeral range, and once it is released every socket
//! on the machine that binds or connects to 0 may be given it — which
//! every sender's TX socket does. Under a parallel test gate that
//! happened (TEST-02): a bind failed "Address already in use" on macOS,
//! and on Linux, where the receive socket sets `SO_REUSEADDR`, the same
//! collision is *not* an error but two receivers sharing a port and taking
//! each other's datagrams (TEST-03's reading of the `coded_loopback` and
//! `coded_lifecycle` flakes). The ports here are below every kernel's
//! ephemeral range, so only somebody naming them can take them.
//!
//! One allocator for the whole workspace (TEST-03): before it there were
//! ~35 copies of the `:0` probe, one per test file.
//!
//! - Callers in one process walk the range together, so one process never
//!   gets the same port twice.
//! - Separate processes (nextest runs every test in its own) start at
//!   places spread by their pid, so two at once do not walk the same ports.
//! - Every port is bound once, for UDP and for TCP, before it is returned,
//!   so one somebody is already using is skipped — whichever protocol the
//!   caller means to use it for.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Where ports come from: below every kernel's ephemeral range (Linux
/// hands those out from 32768, macOS and Windows from 49152).
pub const RANGE: Range<u16> = 22_000..32_000;

/// How far into [`RANGE`] this process has walked.
static CURSOR: AtomicUsize = AtomicUsize::new(0);

/// One free port, or why there is none. For product code, which reports
/// the reason; a test wants [`free_port`].
pub fn try_free_port() -> io::Result<u16> {
    try_free_ports(1)
}

/// The first of `count` consecutive free ports, or why there are none.
/// The first is even, the RTP convention a paired stream (RTP, then
/// RTCP or a second essence) expects.
pub fn try_free_ports(count: u16) -> io::Result<u16> {
    assert!(count > 0, "a run of no ports");
    let span = RANGE.len();
    let count = usize::from(count);
    // Even, and spread by pid in steps of 64 so neighbouring pids start
    // well apart.
    let start = (std::process::id() as usize).wrapping_mul(64) % span;
    let mut walked = 0;
    while walked < span {
        let taken = CURSOR.fetch_add(count + 1, Ordering::Relaxed);
        walked += count + 1;
        let at = ((start + taken) % span) & !1;
        if at + count > span {
            continue; // a run does not wrap past the end of the range
        }
        let first = RANGE.start + at as u16;
        match (0..count as u16).try_for_each(|offset| probe(first + offset)) {
            Ok(()) => return Ok(first),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!(
            "no run of {count} free port(s) from {} to {}",
            RANGE.start,
            RANGE.end - 1
        ),
    ))
}

/// One free port, for a test. Panics with the reason when there is none.
pub fn free_port() -> u16 {
    try_free_port().unwrap_or_else(|e| panic!("no free port: {e}"))
}

/// The first of `count` consecutive free ports (the first even), for a
/// test. Panics with the reason when there are none.
pub fn free_ports(count: u16) -> u16 {
    try_free_ports(count).unwrap_or_else(|e| panic!("no {count} free ports: {e}"))
}

/// Whether `port` is free for both UDP and TCP on the loopback, as of now.
fn probe(port: u16) -> io::Result<()> {
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    drop(UdpSocket::bind(at)?);
    drop(TcpListener::bind(at)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TEST-02's property, kept: never a port the kernel could hand another
    /// socket on its own, and never the same one twice in a process.
    #[test]
    fn ports_are_below_the_ephemeral_range_and_never_repeat() {
        let mut ports: Vec<u16> = (0..64).map(|_| free_port()).collect();
        for run in (0..16).map(|_| free_ports(4)) {
            ports.extend(run..run + 4);
        }
        for port in &ports {
            assert!(RANGE.contains(port), "{port} is outside {RANGE:?}");
            assert!(*port < 32_768, "{port} is in Linux's ephemeral range");
        }
        let mut distinct = ports.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ports.len(), "a port was handed out twice");
    }

    #[test]
    fn a_run_starts_even_and_every_port_in_it_is_free() {
        let first = free_ports(4);
        assert_eq!(first % 2, 0, "{first} is odd");
        for port in first..first + 4 {
            probe(port).unwrap_or_else(|e| panic!("{port} is not free: {e}"));
        }
    }

    /// A port somebody holds is skipped, whichever protocol holds it.
    /// Probed directly: walking the range to find it again would wrap
    /// this process's cursor under the tests running beside this one.
    #[test]
    fn a_port_held_for_either_protocol_is_not_free() {
        let udp_port = free_port();
        let _udp = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, udp_port))
            .expect("hold a UDP port");
        let tcp_port = free_port();
        let _tcp = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, tcp_port))
            .expect("hold a TCP port");
        for port in [udp_port, tcp_port] {
            let err = probe(port).expect_err("a held port probed free");
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{port}: {err}");
        }
    }
}
