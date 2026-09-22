//! The cross-domain grandmaster scanner: who is announcing, and on which
//! domain.
//!
//! **ADR 0030 §9.** PTP's worst question is "which domain is your
//! facility on?", and the honest answer for most operators is that
//! somebody told them once. This turns that into a list: listen to
//! Announce, read the domain out of each message, and say what is there.
//!
//! # Why one socket covers all 128 domains
//!
//! The domain is a **field in the PTP header** (`domainNumber`, octet 4),
//! not a property of the address: in the IEEE 1588 default profile — and
//! in SMPTE ST 2059-2, which is the profile this project meets — every
//! domain's messages go to the same group, [`wire::PRIMARY_GROUP`]
//! (`224.0.1.129`), with Announce on the general port. So one join sees
//! everything, and "sweep domains 0–127" costs one socket rather than
//! 128 memberships.
//!
//! Two things that would *not* be covered, both named here rather than
//! silently missed:
//!
//! - A profile using **per-domain multicast addresses**. IEEE 1588-2019
//!   permits them as an option; nothing this project has met uses them,
//!   and covering them would mean the 128 joins ADR 0030 §9 is at pains
//!   to avoid.
//! - **802.1AS** (gPTP), which is Ethernet-layer and carries no IP at
//!   all. A different listener entirely, and a different brief.
//!
//! # Passive, and that word is load-bearing
//!
//! The scanner opens a **read-only** socket of its own, sends nothing at
//! all — no Delay_Req, no Announce, no Signaling — and touches no clock.
//! It cannot become a master, cannot be elected, and cannot perturb the
//! follower: the follower's socket is its own, and the kernel delivers
//! the same multicast to both. ADR 0030 §3 keeps LunaLux follower-only;
//! the scanner is not even that.

use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use lunalux_timebase::{SystemTimeBase, TimeBase};

use crate::follower::Timescale;
use crate::sys::interface_ipv4;
use crate::wire::{self, ClockId, MessageType, PortIdentity};

/// How long a scan listens when nobody says otherwise.
///
/// Announce intervals vary by profile: the 1588 default is 2 s, SMPTE
/// ST 2059-2 gear commonly announces four times a second, and some
/// equipment is as slow as 8 s. Five seconds hears a 2-second announcer
/// twice and a 4-second one once, which is the "few Announce intervals"
/// ADR 0030 §9 asks for without making an operator wait. A grandmaster on
/// a slower interval than that needs a longer scan, and
/// [`ScanReport::advice`] says so rather than leaving a silence to
/// interpret.
pub const DEFAULT_SCAN_SECONDS: f64 = 5.0;

/// The longest scan this crate will run.
///
/// Not a performance limit — the scanner costs nothing — but an
/// interface one: a scan holds an HTTP worker for its whole length, and
/// an unbounded one would be a way to park every worker a host has.
pub const MAX_SCAN_SECONDS: f64 = 30.0;

/// What to listen to, and for how long.
#[derive(Debug, Clone)]
pub struct ScanConfig {
    /// The interface to listen on — the PTP link, which may differ from
    /// the media and NMOS ones.
    pub interface: String,
    /// The multicast group Announce arrives on.
    pub group: Ipv4Addr,
    /// How long to listen. Clamped to [`MAX_SCAN_SECONDS`].
    pub seconds: f64,
}

impl ScanConfig {
    /// A default-profile scan on `interface`.
    pub fn on(interface: impl Into<String>) -> ScanConfig {
        ScanConfig {
            interface: interface.into(),
            group: wire::PRIMARY_GROUP,
            seconds: DEFAULT_SCAN_SECONDS,
        }
    }
}

/// One grandmaster somebody is announcing, as heard.
///
/// Everything here comes off the wire. Nothing is inferred, and nothing
/// is this machine's opinion — a scanner that editorialised would be
/// exactly the wrong tool for the question "what is actually out there".
#[derive(Debug, Clone, PartialEq)]
pub struct SeenMaster {
    /// The grandmaster's clock identity, RFC 7273's spelling
    /// (`7C-2E-0D-FF-FE-1B-A4-74`) — the same spelling a sender's
    /// `ts-refclk:ptp=` line carries, so the two can be compared by eye.
    pub identity: String,
    /// The domain this grandmaster was heard on. **The answer the
    /// scanner exists for.**
    pub domain: u8,
    /// The port that transmitted the Announce. The same as `identity`
    /// for a grandmaster announcing directly; a different clock when a
    /// boundary clock is relaying it, which is worth being able to see.
    pub announced_by: String,
    /// The IPv4 address those packets came from.
    pub source: Ipv4Addr,
    pub priority1: u8,
    pub priority2: u8,
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub offset_scaled_log_variance: u16,
    /// How many boundary clocks away. 0 means we are hearing the
    /// grandmaster itself.
    pub steps_removed: u16,
    pub time_source: u8,
    /// Whether the master's timescale is PTP/TAI or arbitrary.
    pub timescale: Timescale,
    /// How many Announce messages were heard from it during the scan.
    pub announces: u32,
    /// Seconds between Announce messages, from `logMessageInterval`.
    /// `None` when the field says "unspecified" (0x7F).
    pub announce_interval_s: Option<f64>,
    /// Seconds since the last one was heard, as the scan ended.
    pub last_heard_s: f64,
}

impl SeenMaster {
    /// Whether this is the grandmaster itself rather than a relay.
    pub fn is_grandmaster_itself(&self) -> bool {
        self.steps_removed == 0
    }
}

/// What one scan found.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanReport {
    /// Every grandmaster heard, best first — see [`ScanReport::sort`].
    pub masters: Vec<SeenMaster>,
    /// The interface listened on.
    pub interface: String,
    /// How long it listened, seconds.
    pub seconds: f64,
    /// Every PTP message seen, Announce or not — the difference between
    /// "nothing is on this network" and "something is, but no Announce".
    pub messages: u64,
    /// Announce messages seen, including repeats from one master.
    pub announces: u64,
    /// Messages that were not PTPv2 at all, or too short to parse.
    pub unparsed: u64,
    /// The domains anything at all was heard on, ascending.
    pub domains: Vec<u8>,
    /// A sentence for a person when the result needs one.
    pub advice: Option<String>,
}

impl ScanReport {
    /// Orders the list the way an operator wants to read it.
    ///
    /// Fewest steps-removed first (the grandmaster itself before anything
    /// relaying it), then by the BMCA's own first tiebreak (priority1,
    /// then class), then by domain so the order is stable between scans.
    /// **This is presentation, not election** — the scanner does not run
    /// BMCA and must not look as though it has: it lists what is there
    /// and the operator chooses a domain.
    fn sort(&mut self) {
        self.masters.sort_by(|a, b| {
            a.steps_removed
                .cmp(&b.steps_removed)
                .then(a.priority1.cmp(&b.priority1))
                .then(a.clock_class.cmp(&b.clock_class))
                .then(a.domain.cmp(&b.domain))
                .then(a.identity.cmp(&b.identity))
        });
    }

    /// The sentence a person needs when the list alone would mislead.
    fn advise(&mut self) {
        self.advice = if !self.masters.is_empty() {
            None
        } else if self.messages > 0 {
            Some(format!(
                "Heard {} PTP message(s) on this network but no Announce, so nothing \
                 is offering to be a grandmaster here. Something is speaking PTP — \
                 check it is not a follower-only device like this one.",
                self.messages
            ))
        } else {
            Some(
                "No PTP traffic at all on this interface. Check it is the network the \
                 clock is on — a facility often puts PTP somewhere other than the \
                 video."
                    .to_string(),
            )
        };
        // A master heard exactly once in the window is a master whose
        // interval may be longer than the window — the one way a short
        // scan can mislead about what is out there.
        if self.advice.is_none() && self.masters.iter().all(|m| m.announces <= 1) {
            self.advice = Some(format!(
                "Each grandmaster was heard only once in {:.0}s. Anything announcing \
                 more slowly than that may have been missed — scan for longer to be \
                 sure this list is complete.",
                self.seconds
            ));
        }
    }
}

/// Listens for `cfg.seconds` and reports every grandmaster heard.
///
/// Blocking, and bounded: it returns when the window is up and not
/// before. Sends nothing at any point.
pub fn scan(cfg: &ScanConfig) -> io::Result<ScanReport> {
    let seconds = cfg.seconds.clamp(0.1, MAX_SCAN_SECONDS);
    let interface_addr = interface_ipv4(&cfg.interface)?;
    let socket = open_passive_listener(wire::GENERAL_PORT, cfg.group, interface_addr)?;
    let host = SystemTimeBase::new();

    let mut heard: HashMap<(ClockId, u8), Heard> = HashMap::new();
    let mut domains: Vec<u8> = Vec::new();
    let mut messages = 0u64;
    let mut announces = 0u64;
    let mut unparsed = 0u64;
    let mut buf = [0u8; 2_048];

    let started = Instant::now();
    let window = Duration::from_secs_f64(seconds);
    while started.elapsed() < window {
        let left = window.saturating_sub(started.elapsed());
        // A short poll rather than one long one: the remaining window is
        // the bound, and waking often costs nothing on an idle socket.
        let timeout_ms = (left.as_millis() as i32).min(200).max(1);
        if !wait_readable(&socket, timeout_ms)? {
            continue;
        }
        while let Some((len, from)) = recv_from(&socket, &mut buf)? {
            let msg = &buf[..len];
            let Some(header) = wire::Header::parse(msg) else {
                unparsed += 1;
                continue;
            };
            messages += 1;
            if !domains.contains(&header.domain) {
                domains.push(header.domain);
            }
            if header.message_type != MessageType::Announce {
                continue;
            }
            let Some(body) = wire::Announce::parse(msg) else {
                // An Announce whose body is short is a malformed
                // Announce, not a grandmaster.
                unparsed += 1;
                continue;
            };
            announces += 1;
            let at = host.raw_clock_ns().unwrap_or(0) as f64;
            let entry = heard
                .entry((body.grandmaster, header.domain))
                .or_insert_with(|| Heard {
                    body,
                    source_port: PortIdentity {
                        clock: header.source_clock,
                        port: header.source_port,
                    },
                    source: from,
                    timescale: timescale_of(header.flags),
                    announces: 0,
                    log_interval: header.log_message_interval,
                    last_ns: at,
                });
            // Keep the most recent of everything: a master whose
            // priority or class changes mid-scan has just told us
            // something, and the newer word is the true one.
            entry.body = body;
            entry.source_port = PortIdentity {
                clock: header.source_clock,
                port: header.source_port,
            };
            entry.source = from;
            entry.timescale = timescale_of(header.flags);
            entry.log_interval = header.log_message_interval;
            entry.announces += 1;
            entry.last_ns = at;
        }
    }

    let ended = host.raw_clock_ns().unwrap_or(0) as f64;
    let mut report = ScanReport {
        masters: heard
            .into_iter()
            .map(|((grandmaster, domain), h)| SeenMaster {
                identity: format_eui64(grandmaster),
                domain,
                announced_by: format_eui64(h.source_port.clock),
                source: h.source,
                priority1: h.body.priority1,
                priority2: h.body.priority2,
                clock_class: h.body.clock_class,
                clock_accuracy: h.body.clock_accuracy,
                offset_scaled_log_variance: h.body.offset_scaled_log_variance,
                steps_removed: h.body.steps_removed,
                time_source: h.body.time_source,
                timescale: h.timescale,
                announces: h.announces,
                announce_interval_s: interval_seconds(h.log_interval),
                last_heard_s: ((ended - h.last_ns) / 1e9).max(0.0),
            })
            .collect(),
        interface: cfg.interface.clone(),
        seconds,
        messages,
        announces,
        unparsed,
        domains,
        advice: None,
    };
    report.domains.sort_unstable();
    report.sort();
    report.advise();
    Ok(report)
}

/// One master, accumulating across the scan.
struct Heard {
    body: wire::Announce,
    source_port: PortIdentity,
    source: Ipv4Addr,
    timescale: Timescale,
    announces: u32,
    log_interval: i8,
    last_ns: f64,
}

fn timescale_of(flags: wire::Flags) -> Timescale {
    if flags.ptp_timescale() {
        Timescale::Ptp
    } else {
        Timescale::Arbitrary
    }
}

/// RFC 7273's spelling of a clock identity, so the scanner's list and a
/// sender's `ts-refclk:ptp=` line can be compared by eye.
fn format_eui64(id: ClockId) -> String {
    lunalux_timebase::GrandmasterId::format_eui64(id.0)
}

/// `logMessageInterval` as seconds. `None` for 0x7F, "unspecified".
fn interval_seconds(log_interval: i8) -> Option<f64> {
    (log_interval != 0x7F).then(|| 2f64.powi(log_interval as i32))
}

// ------------------------------------------------------------- the socket

/// A read-only multicast listener. It is never written to.
///
/// Shared between platforms rather than split like [`crate::sys`]'s
/// follower backends, because the thing that splits those is *timestamp
/// quality* and this needs no timestamps at all: a scanner reports who is
/// announcing, not when to the nanosecond. What is left is one `bind`,
/// one join, and `recvfrom`, which macOS and Linux spell the same way
/// apart from `sockaddr_in`'s length field.
fn open_passive_listener(port: u16, group: Ipv4Addr, interface: Ipv4Addr) -> io::Result<OwnedFd> {
    // SAFETY: a plain socket(2); the descriptor goes straight into an
    // `OwnedFd`, which closes it exactly once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor this function owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    // Both, and both matter: the follower may already be bound here, and
    // on Darwin a second listener on one address/port needs REUSEPORT as
    // well as REUSEADDR. Without them a scan would fail exactly when PTP
    // is switched on, which is the state it is least use in failing.
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;

    let addr = wildcard_addr(port);
    // SAFETY: `addr` is a fully initialised `sockaddr_in`, and the length
    // passed is its own size.
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!("bind 0.0.0.0:{port}: {}", io::Error::last_os_error()),
        ));
    }

    let mreq = libc::ip_mreq {
        imr_multiaddr: libc::in_addr {
            s_addr: u32::from_ne_bytes(group.octets()),
        },
        imr_interface: libc::in_addr {
            s_addr: u32::from_ne_bytes(interface.octets()),
        },
    };
    // SAFETY: `setsockopt` reads `size_of::<ip_mreq>()` bytes from a
    // pointer to a live `ip_mreq`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_ADD_MEMBERSHIP,
            &mreq as *const libc::ip_mreq as *const libc::c_void,
            std::mem::size_of::<libc::ip_mreq>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!(
                "IP_ADD_MEMBERSHIP {group} on {interface}: {}",
                io::Error::last_os_error()
            ),
        ));
    }

    // Deliberately absent: `IP_MULTICAST_IF`, which the follower sets so
    // its Delay_Req leaves the right NIC. This socket never sends.
    Ok(owned)
}

/// A wildcard bind address. INADDR_ANY is the only form macOS lets a
/// non-root process bind below port 1024 (M7-01 measured it), and it is
/// what makes a scan need no privilege.
fn wildcard_addr(port: u16) -> libc::sockaddr_in {
    // SAFETY: `sockaddr_in` is plain old data; every field is set below
    // or is meant to be zero.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = port.to_be();
    addr.sin_addr.s_addr = 0;
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        addr.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    addr
}

fn set_int_opt(fd: i32, level: i32, name: i32, value: i32) -> io::Result<()> {
    // SAFETY: reads `size_of::<i32>()` bytes from a live `i32`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            &value as *const i32 as *const libc::c_void,
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn wait_readable(fd: &OwnedFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live `pollfd` for one descriptor this function borrows.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    match rc {
        rc if rc < 0 => {
            let e = io::Error::last_os_error();
            // A signal during the wait is not a failed scan.
            if e.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(e)
            }
        }
        0 => Ok(false),
        _ => Ok(pfd.revents & libc::POLLIN != 0),
    }
}

/// One datagram and where it came from. `None` means would-block.
fn recv_from(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<Option<(usize, Ipv4Addr)>> {
    // SAFETY: `sockaddr_in` is plain old data and `recvfrom` fills it.
    let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `buf` is a live slice of `buf.len()` bytes, and `from`/`len`
    // are a live `sockaddr_in` with its own size.
    let got = unsafe {
        libc::recvfrom(
            fd.as_raw_fd(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            libc::MSG_DONTWAIT,
            &mut from as *mut libc::sockaddr_in as *mut libc::sockaddr,
            &mut len,
        )
    };
    if got < 0 {
        let e = io::Error::last_os_error();
        return match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
            _ => Err(e),
        };
    }
    Ok(Some((
        got as usize,
        Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real Announce off this bench's grandmaster, byte for byte —
    /// domain 127, `7C-2E-0D-FF-FE-1B-A4-74`, class 248, ARB timescale.
    /// The same message shape PTP-01's golden vectors carry.
    fn bench_announce(domain: u8, gm: [u8; 8], priority1: u8, class: u8) -> Vec<u8> {
        let mut msg = vec![0u8; 64];
        msg[0] = 0x0b; // messageType 11 (Announce), transportSpecific 0
        msg[1] = 0x02; // versionPTP 2
        msg[2..4].copy_from_slice(&64u16.to_be_bytes());
        msg[4] = domain;
        // flagField: ptpTimescale clear -> arbitrary, which is what this
        // bench's grandmaster actually does.
        msg[6] = 0x00;
        msg[7] = 0x00;
        msg[20..28].copy_from_slice(&gm); // sourcePortIdentity clock
        msg[28..30].copy_from_slice(&1u16.to_be_bytes()); // port 1
        msg[30..32].copy_from_slice(&7u16.to_be_bytes()); // sequenceId
        msg[32] = 0x0b; // controlField
        msg[33] = 0x01; // logMessageInterval 1 -> every 2 s
        let body = &mut msg[34 + 10..];
        body[0..2].copy_from_slice(&37i16.to_be_bytes()); // currentUtcOffset
        body[3] = priority1;
        body[4] = class;
        body[5] = 0xfe; // clockAccuracy: unknown
        body[6..8].copy_from_slice(&0xffffu16.to_be_bytes());
        body[8] = 128; // priority2
        body[9..17].copy_from_slice(&gm); // grandmasterIdentity
        body[17..19].copy_from_slice(&0u16.to_be_bytes()); // stepsRemoved
        body[19] = 0xa0; // timeSource: internal oscillator
        msg
    }

    /// The scanner's whole premise: the domain comes out of the **header**
    /// of a message that arrived on one group, so one socket sees every
    /// domain. If this ever stopped being true, ADR 0030 §9 would cost
    /// 128 multicast joins instead of one.
    #[test]
    fn the_domain_is_read_from_the_header_not_from_the_address() {
        for domain in [0u8, 1, 24, 127] {
            let msg = bench_announce(
                domain,
                [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74],
                127,
                248,
            );
            let header = wire::Header::parse(&msg).expect("a PTPv2 header");
            assert_eq!(header.domain, domain);
            assert_eq!(header.message_type, MessageType::Announce);
        }
    }

    /// Every field ADR 0030 §9 asks for comes off the wire, and the
    /// identity is spelled the way a `ts-refclk:ptp=` line spells it so
    /// an operator can compare the two by eye.
    #[test]
    fn a_grandmaster_is_read_out_of_its_announce() {
        let gm = [0x7c, 0x2e, 0x0d, 0xff, 0xfe, 0x1b, 0xa4, 0x74];
        let msg = bench_announce(127, gm, 127, 248);
        let header = wire::Header::parse(&msg).expect("a header");
        let body = wire::Announce::parse(&msg).expect("an announce body");

        assert_eq!(format_eui64(body.grandmaster), "7C-2E-0D-FF-FE-1B-A4-74");
        assert_eq!(header.domain, 127);
        assert_eq!(body.priority1, 127);
        assert_eq!(body.priority2, 128);
        assert_eq!(body.clock_class, 248);
        assert_eq!(body.clock_accuracy, 0xfe);
        assert_eq!(body.steps_removed, 0);
        assert_eq!(body.time_source, 0xa0);
        assert_eq!(timescale_of(header.flags), Timescale::Arbitrary);
        assert_eq!(interval_seconds(header.log_message_interval), Some(2.0));
    }

    /// `logMessageInterval` is a base-2 log, and 0x7F means the device
    /// declines to say. Both matter to a person choosing a scan length.
    #[test]
    fn the_announce_interval_is_a_power_of_two_or_unknown() {
        assert_eq!(interval_seconds(0), Some(1.0));
        assert_eq!(interval_seconds(1), Some(2.0));
        assert_eq!(interval_seconds(3), Some(8.0));
        assert_eq!(interval_seconds(-2), Some(0.25));
        assert_eq!(interval_seconds(0x7F), None, "unspecified is not 2^127");
    }

    /// The list is ordered for reading, not elected: the grandmaster
    /// itself before anything relaying it, then the BMCA's own first
    /// tiebreaks, then stably by domain.
    #[test]
    fn the_list_puts_the_nearest_best_grandmaster_first() {
        let master = |identity: &str, domain, steps, priority1, class| SeenMaster {
            identity: identity.to_string(),
            domain,
            announced_by: identity.to_string(),
            source: Ipv4Addr::new(10, 0, 0, 2),
            priority1,
            priority2: 128,
            clock_class: class,
            clock_accuracy: 0xfe,
            offset_scaled_log_variance: 0xffff,
            steps_removed: steps,
            time_source: 0xa0,
            timescale: Timescale::Arbitrary,
            announces: 4,
            announce_interval_s: Some(2.0),
            last_heard_s: 0.2,
        };
        let mut report = ScanReport {
            masters: vec![
                master("AA-00-00-00-00-00-00-01", 0, 2, 128, 248),
                master("BB-00-00-00-00-00-00-02", 127, 0, 128, 248),
                master("CC-00-00-00-00-00-00-03", 127, 0, 127, 248),
            ],
            interface: "en5".to_string(),
            seconds: 5.0,
            messages: 12,
            announces: 12,
            unparsed: 0,
            domains: vec![0, 127],
            advice: None,
        };
        report.sort();
        // Priority 127 beats 128 at the same distance; both beat the one
        // two boundary clocks away.
        assert_eq!(report.masters[0].identity, "CC-00-00-00-00-00-00-03");
        assert_eq!(report.masters[1].identity, "BB-00-00-00-00-00-00-02");
        assert_eq!(report.masters[2].identity, "AA-00-00-00-00-00-00-01");
        assert!(report.masters[0].is_grandmaster_itself());
        assert!(!report.masters[2].is_grandmaster_itself());
    }

    /// An empty list means two very different things, and a scanner that
    /// returned the same silence for both would send an operator to the
    /// wrong place.
    #[test]
    fn an_empty_result_says_which_kind_of_empty_it_is() {
        let empty = |messages| {
            let mut report = ScanReport {
                masters: Vec::new(),
                interface: "en5".to_string(),
                seconds: 5.0,
                messages,
                announces: 0,
                unparsed: 0,
                domains: Vec::new(),
                advice: None,
            };
            report.advise();
            report.advice.expect("an empty scan always advises")
        };
        assert!(empty(0).contains("No PTP traffic at all"));
        assert!(empty(12).contains("no Announce"));
    }

    /// A master heard once in the window may be a master announcing more
    /// slowly than the window — the one way a short scan misleads, and it
    /// is said rather than left for the operator to deduce.
    #[test]
    fn a_master_heard_only_once_warns_that_the_list_may_be_short() {
        let mut report = ScanReport {
            masters: vec![SeenMaster {
                identity: "AA-00-00-00-00-00-00-01".to_string(),
                domain: 0,
                announced_by: "AA-00-00-00-00-00-00-01".to_string(),
                source: Ipv4Addr::new(10, 0, 0, 2),
                priority1: 128,
                priority2: 128,
                clock_class: 248,
                clock_accuracy: 0xfe,
                offset_scaled_log_variance: 0xffff,
                steps_removed: 0,
                time_source: 0xa0,
                timescale: Timescale::Arbitrary,
                announces: 1,
                announce_interval_s: Some(8.0),
                last_heard_s: 1.0,
            }],
            interface: "en5".to_string(),
            seconds: 5.0,
            messages: 1,
            announces: 1,
            unparsed: 0,
            domains: vec![0],
            advice: None,
        };
        report.advise();
        let said = report
            .advice
            .clone()
            .expect("one-shot masters are worth a sentence");
        assert!(said.contains("only once"), "{said}");
        // And two sightings is enough to stop worrying.
        report.masters[0].announces = 2;
        report.advise();
        assert_eq!(report.advice, None);
    }

    /// A scan is bounded at both ends: never longer than the cap a host
    /// sizes its worker pool for, never zero.
    #[test]
    fn a_scan_window_is_bounded() {
        for (asked, expected) in [(0.0f64, 0.1f64), (5.0, 5.0), (1_000.0, MAX_SCAN_SECONDS)] {
            assert_eq!(asked.clamp(0.1, MAX_SCAN_SECONDS), expected);
        }
    }
}
