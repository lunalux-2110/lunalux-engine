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
//! This is a *presence* check. A plain UDP socket on this machine tops out
//! around half the wire at 1080p60 (research/04's dispatch ceiling), so the
//! rate here is a floor, not a measurement: use it to tell "nothing" from
//! "something", and use a real measurement run for anything finer.
//!
//! # What it is a presence check *of*
//!
//! Of one flow, and this is the part that had to be made true rather than
//! merely meant (S-02). A socket bound to `0.0.0.0:port` receives every
//! datagram that reaches the port — traffic aimed at this machine's own
//! address, and on some platforms other multicast groups the host has
//! joined. Any of those would be counted as *this group's* arrival, and
//! the sentence Bench then prints names a group by address: "Video is
//! arriving on 239.21.10.1". Confidently wrong, in the tool whose job is
//! diagnosis.
//!
//! So a multicast sample **binds the group address itself**, which is the
//! ordinary BSD-socket way to scope a socket to one group. What reaches it
//! is then addressed to that group and nothing else. A unicast sample
//! still binds `0.0.0.0`: a sender pointed at one address is legal, every
//! loopback run in this project uses one, and there is nothing to narrow
//! to that the port does not already say.
//!
//! Measured on Darwin while making this true, because the reason matters
//! for anyone reading the fix later: macOS *already* filtered the
//! two-groups case per socket, so a `0.0.0.0`-bound sampler joined to
//! `239.200.200.1` counted none of `239.200.200.2`'s traffic on the same
//! port. What it did count — at 50,000 packets a second, reported as that
//! group's arrival — was **unicast traffic to this machine on the same
//! port**. One `send.port` is shared by every sender row, and a unicast
//! `--dest` is normal here, so that is the shape this actually takes on a
//! bench.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};

/// Below this, nothing meaningful is arriving: even standard-definition
/// video is thousands of packets a second, and a handful per second is
/// stray traffic. Same threshold the bench scripts settled on.
pub const ARRIVING_THRESHOLD: u32 = 1000;

/// Datagrams enough to answer "is it arriving" with confidence, so a live
/// stream does not have to be read for the whole of `sample_for` (M4-16) —
/// *once they also prove the rate* (TEST-05, see [`proven`]).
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
    // The group itself for multicast, so nothing else on the port can be
    // counted as this group's arrival — see the module docs. `0.0.0.0` for
    // a unicast destination, which has nothing to narrow to.
    let bind_to = if group.is_multicast() {
        group
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    socket
        .bind(&SocketAddrV4::new(bind_to, port).into())
        .map_err(|e| format!("listening for {group} on port {port}: {e}"))?;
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
    while started.elapsed() < sample_for && !proven(seen, started.elapsed()) {
        match socket.recv(&mut buf) {
            Ok(_) => seen += 1,
            // Timed out with nothing there: keep waiting out the sample.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("listening for video: {e}")),
        }
    }
    Ok(Arrival {
        packets_per_second: rate(seen, started.elapsed()),
    })
}

/// Datagrams per second over `elapsed`, rounded down.
fn rate(seen: u64, elapsed: Duration) -> u32 {
    (seen as f64 / elapsed.as_secs_f64().max(0.001)) as u32
}

/// Whether what has been seen so far already answers "yes, arriving", so
/// the rest of the window need not be read.
///
/// Both halves, never the count alone (TEST-05). This used to stop at
/// [`ENOUGH_PACKETS`] whatever time they took, and report the rate over
/// that stretch. One scheduling stall of this thread at the start of the
/// window — 50 ms is ordinary on a loaded machine — then turned a stream
/// arriving at 100,000 packets a second into "50 packets in 60 ms", 833 a
/// second, under the threshold: "Nothing is arriving" about live video.
/// Stopping early is now only ever a *yes*; a no still waits out the whole
/// window, as a silent group always did.
fn proven(seen: u64, elapsed: Duration) -> bool {
    seen >= ENOUGH_PACKETS && rate(seen, elapsed) >= ARRIVING_THRESHOLD
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_ports::free_port;
    use std::net::UdpSocket;

    /// TEST-05's bug, as arithmetic: fifty datagrams that took 60 ms to
    /// read are not yet an answer, because they do not prove the
    /// threshold; the same fifty in 10 ms are.
    #[test]
    fn enough_packets_stop_the_sample_only_once_they_prove_the_rate() {
        assert!(!proven(ENOUGH_PACKETS, Duration::from_millis(60)));
        assert!(proven(ENOUGH_PACKETS, Duration::from_millis(10)));
        assert!(!proven(ENOUGH_PACKETS - 1, Duration::from_millis(1)));
        // And a long window with the rate but not yet the count waits too.
        assert!(!proven(ENOUGH_PACKETS - 1, Duration::from_micros(10)));
    }

    /// The same bug, on a socket: a stream that is arriving at full tilt,
    /// but whose first datagram lands 100 ms into the window — which is
    /// exactly what a sampler descheduled for 100 ms sees — is arriving.
    /// Before TEST-05 this read fifty packets over ~100 ms, ~500 a second,
    /// and said nothing was there.
    #[test]
    fn a_stream_that_starts_late_in_the_window_is_still_arriving() {
        let port = free_port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sending = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                std::thread::sleep(Duration::from_millis(100));
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = socket.send_to(&[0u8; 64], ("127.0.0.1", port));
                }
            })
        };
        let arrival = sample(
            Ipv4Addr::LOCALHOST,
            port,
            Ipv4Addr::LOCALHOST,
            Duration::from_millis(600),
        )
        .expect("a unicast sample");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sending.join().unwrap();
        assert!(arrival.is_arriving(), "{arrival:?}");
    }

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

    /// A sender on the same port aimed somewhere else must not satisfy
    /// this group's check.
    ///
    /// G-02 shipped the first configuration where this can happen: one
    /// `send.port` shared by every sender row, each row aimed at its own
    /// destination. Before this was fixed the check counted **50,000
    /// packets a second** of traffic that was not this group's at all, and
    /// Bench's sentence names the group by address — "Video is arriving on
    /// 239.200.200.1" while nothing was on it.
    ///
    /// The traffic here is unicast to this machine, which is what a
    /// `0.0.0.0` bind actually lets through on Darwin (see the module
    /// docs). It is also the ordinary case: every loopback run in this
    /// project points a sender at `127.0.0.1`.
    #[test]
    fn a_silent_group_stays_silent_while_the_port_is_busy() {
        let port = free_port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sending = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = sender.send_to(&[0u8; 100], ("127.0.0.1", port));
                }
            })
        };
        std::thread::sleep(Duration::from_millis(50));

        let arrival = sample(
            Ipv4Addr::new(239, 200, 200, 1),
            port,
            Ipv4Addr::LOCALHOST,
            Duration::from_millis(300),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sending.join().unwrap();

        match arrival {
            Ok(arrival) => assert!(
                !arrival.is_arriving(),
                "traffic that is not this group's was counted as its arrival: {arrival:?}"
            ),
            // Joining a group on loopback is refused on some CI kernels;
            // either way this group is not arriving.
            Err(e) => assert!(e.contains("joining"), "{e}"),
        }
    }

    /// Two senders, one port, two groups — the configuration G-02 shipped,
    /// and the one its proposal 3 named.
    ///
    /// **Darwin already filtered this case per socket**, measured while
    /// fixing S-02: a `0.0.0.0`-bound sampler joined to one group counted
    /// none of the other's traffic. So this passes before the fix as well
    /// as after, on this platform. It is kept because the claim is about
    /// the *check*, not about Darwin: a kernel that delivers by host
    /// membership rather than socket membership — which is the older BSD
    /// behaviour and, as far as this project can tell without a Linux
    /// bench, Linux's — would fail it, and so would any future edit that
    /// widened the bind back to `INADDR_ANY`.
    #[test]
    fn two_senders_on_one_port_do_not_satisfy_each_others_checks() {
        let port = free_port();
        let live = Ipv4Addr::new(239, 200, 200, 2);
        let silent = Ipv4Addr::new(239, 200, 200, 1);
        let local = Ipv4Addr::LOCALHOST;

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sending = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let sender = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
                // Loopback multicast is off unless asked for, which is why
                // every self-interop run in this project has to say so.
                if sender.set_multicast_if_v4(&local).is_err()
                    || sender.set_multicast_loop_v4(true).is_err()
                {
                    return;
                }
                let to: std::net::SocketAddr = SocketAddrV4::new(live, port).into();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = sender.send_to(&[0u8; 100], &to.into());
                }
            })
        };
        std::thread::sleep(Duration::from_millis(100));

        let on_live = sample(live, port, local, Duration::from_millis(300));
        let on_silent = sample(silent, port, local, Duration::from_millis(300));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sending.join().unwrap();

        let (Ok(on_live), Ok(on_silent)) = (on_live, on_silent) else {
            // A kernel that will not join a group on loopback cannot run
            // this; `a_silent_group_reports_nothing_arriving` covers the
            // same refusal.
            return;
        };
        if !on_live.is_arriving() {
            // Multicast loopback is a platform courtesy, not a guarantee.
            // Without it there is no live group here and nothing to
            // distinguish from the silent one.
            eprintln!("skipped: multicast does not loop back on this machine");
            return;
        }
        assert!(
            !on_silent.is_arriving(),
            "the group nothing is sending to reported arrival: {on_silent:?} — \
             a check that answers about the wrong stream"
        );
    }

    /// Sampling while something else on this machine is already receiving
    /// the same group on the same port — which is what the status poller
    /// does during a run, and the reason this socket asks for both reuse
    /// options.
    ///
    /// The promise is in `sample`'s own comment and had no test; narrowing
    /// the bind is exactly the change that could have broken it, so it has
    /// one now.
    #[test]
    fn a_sample_still_sees_a_group_something_else_is_already_receiving() {
        let port = free_port();
        let group = Ipv4Addr::new(239, 200, 200, 3);
        let local = Ipv4Addr::LOCALHOST;

        // The measurement session: bound the way a receiver binds, joined
        // to the same group on the same port.
        let receiver = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        receiver.set_reuse_address(true).unwrap();
        receiver.set_reuse_port(true).unwrap();
        receiver
            .bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
            .unwrap();
        if receiver.join_multicast_v4(&group, &local).is_err() {
            return; // a kernel that will not join on loopback
        }

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sending = {
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let sender = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
                if sender.set_multicast_if_v4(&local).is_err()
                    || sender.set_multicast_loop_v4(true).is_err()
                {
                    return;
                }
                let to: std::net::SocketAddr = SocketAddrV4::new(group, port).into();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = sender.send_to(&[0u8; 100], &to.into());
                }
            })
        };
        std::thread::sleep(Duration::from_millis(100));

        let arrival = sample(group, port, local, Duration::from_millis(300));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        sending.join().unwrap();
        drop(receiver);

        let Ok(arrival) = arrival else { return };
        if arrival.packets_per_second == 0 {
            eprintln!("skipped: multicast does not loop back on this machine");
            return;
        }
        assert!(
            arrival.is_arriving(),
            "a receiver on the same port hid the group from the sampler: {arrival:?}"
        );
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
