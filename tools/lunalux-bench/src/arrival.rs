//! "Is video actually arriving on the wire?" — the check that separates a
//! device that *says* it is transmitting from a bench that is actually
//! carrying video.
//!
//! # The bug this module exists to not have
//!
//! A NIC hardware-filters multicast traffic nobody has joined. Reading an
//! interface counter to answer "is video arriving?" *before* joining the
//! group reads ~0 while the stream is arriving perfectly at full wire rate.
//! That mistake cost an M2-09 bench session (research/04, "two tooling bugs
//! this exposed"), so this samples through a socket that has joined the
//! group — never a counter.
//!
//! # What the number means, and does not
//!
//! This is a *presence* check. A plain UDP socket on this Mac tops out
//! around half the wire at 1080p60 (research/04's dispatch ceiling), so the
//! rate here is a floor, not a measurement: use it to tell "nothing" from
//! "something", and use a real measurement run for anything finer.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

/// Below this, nothing meaningful is arriving: even standard-definition
/// video is thousands of packets a second, and a handful per second is
/// stray traffic. Same threshold the bench scripts settled on.
pub const ARRIVING_THRESHOLD: u32 = 1000;

/// Datagrams enough to answer "is it arriving" with confidence, so a live
/// stream does not have to be read for the whole of `sample_for` (M4-16).
///
/// A live stream at the rates this bench cares about clears this in low
/// single-digit milliseconds; the guard's own recurring poll (`crate::app`)
/// stops sampling entirely while a Run or a Watch is receiving, but this
/// cap is what keeps the *presence check itself* cheap the rest of the
/// time — including the moment it matters most, a channel that actually is
/// live. A silent group still waits out the full `sample_for`: there is no
/// packet to stop early on, and that is the case this check exists to
/// catch, so it keeps the time it was given. Chosen over a shorter fixed
/// window (which would cost the same for a live stream as an idle one) and
/// over reading the joined interface's counter without draining it (this
/// tool has no portable way to read a *per-group* counter — only a
/// per-interface one, which would count every other multicast stream on
/// the wire as this channel's own arrival).
const ENOUGH_PACKETS: u64 = 50;

/// What a sample saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    /// Datagrams per second seen on the stream's group, rounded down.
    pub packets_per_second: u32,
}

impl Arrival {
    /// Is video arriving at all?
    pub fn is_arriving(&self) -> bool {
        self.packets_per_second >= ARRIVING_THRESHOLD
    }
}

/// Joins `group:port` on `local` and counts datagrams for `sample_for`.
///
/// `local` is the address of the bench interface: a Mac with a default
/// route over Wi-Fi joins the group on the wrong interface otherwise and
/// sees nothing (the second tooling bug in research/04).
pub fn sample(
    group: Ipv4Addr,
    port: u16,
    local: Ipv4Addr,
    sample_for: Duration,
) -> Result<Arrival, String> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("opening a socket to listen with: {e}"))?;
    // Both, so this can sample while a measurement session is joined to the
    // same group on the same port — which is exactly what the status panel
    // does while a run is going.
    socket
        .set_reuse_address(true)
        .and_then(|()| socket.set_reuse_port(true))
        .map_err(|e| format!("sharing the port: {e}"))?;
    // 4 MiB: a full frame of 1080p60 in flight, so a scheduling hiccup
    // during the sample does not look like missing video.
    let _ = socket.set_recv_buffer_size(4 << 20);
    socket
        .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
        .map_err(|e| format!("listening on port {port}: {e}"))?;
    if group.is_multicast() {
        socket
            .join_multicast_v4(&group, &local)
            .map_err(|e| format!("joining {group} on {local}: {e}"))?;
    }
    // Shorter than the sample: a stream that stops mid-sample still
    // returns, with the packets it did see. Scaled to the sample itself —
    // a caller asking for a brief burst (status.rs's recurring poll) should
    // not have a fixed 250 ms floor dominate its own window; one clamped to
    // 20 ms keeps the loop from busy-spinning on a silent group.
    let read_timeout = (sample_for / 4).max(Duration::from_millis(20));
    socket
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| format!("setting a read timeout: {e}"))?;

    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 2048];
    let started = Instant::now();
    let mut seen: u64 = 0;
    while started.elapsed() < sample_for && seen < ENOUGH_PACKETS {
        match socket.recv(&mut buf) {
            Ok(_) => seen += 1,
            // Timed out with nothing there: keep waiting out the sample.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("listening for video: {e}")),
        }
    }
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    Ok(Arrival {
        packets_per_second: (seen as f64 / elapsed) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;

    #[test]
    fn a_silent_group_reports_nothing_arriving() {
        let arrival = sample(
            Ipv4Addr::new(239, 200, 200, 200),
            0, // let the OS pick a port nothing is sending to
            Ipv4Addr::LOCALHOST,
            Duration::from_millis(300),
        );
        // Joining a group on loopback is allowed on macOS and refused on
        // some CI kernels; either way, "no video" is the answer.
        match arrival {
            Ok(arrival) => assert!(!arrival.is_arriving(), "{arrival:?}"),
            Err(e) => assert!(e.contains("joining"), "{e}"),
        }
    }

    #[test]
    fn unicast_traffic_is_counted_without_a_join() {
        // Not the bench's usual case, but a sender pointed at one address
        // is legal and must not be reported as "no video arriving".
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = receiver.local_addr().unwrap().port();
        drop(receiver);

        let sending = std::thread::spawn(move || {
            let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                let _ = sender.send_to(&[0u8; 100], ("127.0.0.1", port));
            }
        });

        let arrival = sample(
            Ipv4Addr::LOCALHOST,
            port,
            Ipv4Addr::LOCALHOST,
            Duration::from_millis(400),
        )
        .unwrap();
        sending.join().unwrap();
        assert!(
            arrival.packets_per_second > 0,
            "unicast datagrams were not counted: {arrival:?}"
        );
    }
}
