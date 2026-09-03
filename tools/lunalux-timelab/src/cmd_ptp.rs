//! `timelab ptp` — listen to the house clock and measure ourselves against
//! it.
//!
//! Reconnaissance for M7 (`goals/timing-research.md` question 2): what PTP
//! is on the media network, and what the frequency relationship is between
//! whatever is mastering it and this Mac's media timebase. Nothing here
//! transmits — no Delay_Req, no Announce, no BMCA participation — so the
//! tool cannot perturb a facility's timing while it looks at it.
//!
//! Receive instants are the kernel's own `SCM_TIMESTAMP_MONOTONIC` stamps,
//! in mach ticks, converted with `mach_timebase_info` — the same source
//! packet-model.md ratified for `rx_time` and the same clock
//! `lunalux-timebase` hands the engine. Measuring PTP against anything else
//! (the wall clock in particular) answers a question nobody asked; see this
//! module's `ptp_pcap` sibling for what that mistake costs.
//!
//! # Binding PTP's ports on macOS
//!
//! PTP uses UDP 319 and 320, below the 1024 the BSDs reserve for root.
//! Measured on macOS 26.6 (this is not folklore — a session tried it):
//! binding a low port succeeds for an ordinary user **only with a wildcard
//! local address**. `bind(INADDR_ANY:319)` is fine; `bind(224.0.1.129:319)`
//! and `bind(10.0.0.100:319)` both fail with `EACCES`. So this listener
//! binds the wildcard and joins its groups afterwards, and needs no
//! privilege at all.
//!
//! That has a consequence for the engine, recorded in M7-01's SESSION-NOTES
//! rather than acted on here: `lunalux-net`'s `RxSocketConfig::multicast`
//! deliberately binds *the group address* (so the kernel filters by
//! destination), which is exactly the form macOS refuses on port 319. A
//! future PTP backend for `lunalux-timebase` cannot use that socket
//! constructor as it stands without running as root.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::json::Json;
use crate::ptp::{Analysis, Analyzer, LocalClock, EVENT_PORT, GENERAL_PORT, PDELAY_GROUP};
use crate::ptp_pcap;
use crate::sys::clock::{mach_now, MachTimebase};
use crate::sys::ffi;

/// One `timelab ptp` run.
pub struct Config {
    /// Interface to listen on — the media network, not the management one
    /// (ADR 0020).
    pub interface: String,
    /// Multicast group. The default PTP domain's group serves every domain;
    /// only peer-delay traffic uses another, and that one is joined too.
    pub group: Ipv4Addr,
    /// How long to listen. The project caps unattended bench runs at 45 s
    /// unless the owner authorises longer in writing, and that is this
    /// tool's default.
    pub secs: u64,
    /// Restrict the analysis to one PTP domain; `None` reports every domain
    /// heard, which is what reconnaissance wants.
    pub domain: Option<u8>,
    /// Analyze a capture file instead of listening. The measurement is then
    /// against the capture's wall-clock timestamps — see [`crate::ptp_pcap`].
    pub pcap: Option<PathBuf>,
}

impl Config {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("interface", Json::str(self.interface.clone())),
            ("group", Json::str(self.group.to_string())),
            ("secs", Json::Int(self.secs as i64)),
            (
                "domain",
                self.domain
                    .map(|d| Json::Int(d as i64))
                    .unwrap_or(Json::Null),
            ),
            (
                "pcap",
                self.pcap
                    .as_ref()
                    .map(|p| Json::str(p.display().to_string()))
                    .unwrap_or(Json::Null),
            ),
        ])
    }
}

/// What one run produced: the analysis, plus how the packets reached it.
pub struct Report {
    pub analysis: Analysis,
    /// Datagrams whose receive instant came from a clock read after
    /// `recvmsg` instead of a kernel stamp. A measurement is only as good
    /// as this number is small.
    pub rx_time_fallbacks: u64,
    pub source: &'static str,
}

/// Listens (or replays) and analyzes.
pub fn run(cfg: &Config) -> Result<Report, String> {
    if let Some(path) = &cfg.pcap {
        return Ok(Report {
            analysis: ptp_pcap::analyze_file(path, cfg.domain)?,
            rx_time_fallbacks: 0,
            source: "pcap",
        });
    }
    listen(cfg).map_err(|e| e.to_string())
}

fn listen(cfg: &Config) -> io::Result<Report> {
    let interface_addr = interface_ipv4(&cfg.interface)?;
    let groups = [cfg.group, PDELAY_GROUP];

    // One socket per port, joining both groups on it: the wildcard bind is
    // what makes the low port legal (see the module docs), and a wildcard
    // socket receives every group it has joined, so there is nothing to
    // gain from a socket per group.
    let mut sockets = Vec::new();
    for port in [EVENT_PORT, GENERAL_PORT] {
        sockets.push(open_listener(port, &groups, interface_addr)?);
    }

    let timebase = MachTimebase::get();
    // Anchor the mach domain to the Unix epoch once, adjacent reads, so an
    // absolute offset can be quoted alongside the frequency.
    let anchor_mach = timebase.ticks_to_ns(mach_now()) as f64;
    let anchor_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as f64)
        .unwrap_or(0.0);

    let mut analyzer = Analyzer::new(
        cfg.domain,
        LocalClock {
            name: "SCM_TIMESTAMP_MONOTONIC (mach, the lunalux-timebase media domain)".to_string(),
            unix_anchor: Some((anchor_mach, anchor_unix)),
        },
    );

    let mut fallbacks = 0u64;
    let mut buf = [0u8; 2_048];
    let mut cbuf = [0u8; 256];
    let mut fds: Vec<libc::pollfd> = sockets
        .iter()
        .map(|s| libc::pollfd {
            fd: s.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();

    let deadline = Instant::now() + Duration::from_secs(cfg.secs);
    while Instant::now() < deadline {
        // SAFETY: `fds` is a live slice of `pollfd` of exactly the length
        // passed; the kernel writes only `revents` in each.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 200) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        for pollfd in &fds {
            if pollfd.revents & libc::POLLIN == 0 {
                continue;
            }
            while let Some(got) = recv_with_stamp(pollfd.fd, &mut buf, &mut cbuf)? {
                let local_ns = match got.stamp_ticks {
                    Some(ticks) => timebase.ticks_to_ns(ticks),
                    None => {
                        fallbacks += 1;
                        timebase.ticks_to_ns(got.userspace_ticks)
                    }
                };
                analyzer.observe(local_ns as f64, got.from, &buf[..got.len]);
            }
        }
    }

    Ok(Report {
        analysis: analyzer.finish(),
        rx_time_fallbacks: fallbacks,
        source: "live",
    })
}

/// The interface's IPv4 address, which the multicast joins need.
fn interface_ipv4(name: &str) -> io::Result<Ipv4Addr> {
    let interface = lunalux_net::find_interface(name)
        .map_err(|e| io::Error::other(e.to_string()))?
        .ok_or_else(|| io::Error::other(format!("no interface named {name}")))?;
    interface
        .primary_ipv4()
        .ok_or_else(|| io::Error::other(format!("interface {name} has no IPv4 address to join on")))
}

/// A wildcard-bound UDP socket on `port`, joined to every group, stamping
/// arrivals in the mach domain.
fn open_listener(port: u16, groups: &[Ipv4Addr], interface: Ipv4Addr) -> io::Result<OwnedFd> {
    // SAFETY: a plain socket(2) call; the returned descriptor is handed
    // straight to `OwnedFd`, which closes it exactly once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor this function owns.
    let owned = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };

    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    // Darwin needs SO_REUSEPORT for a second listener on the same
    // address/port — another Timelab, or Probe, watching the same traffic.
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;

    let addr = libc::sockaddr_in {
        sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        // INADDR_ANY: the only form macOS lets a non-root process bind on a
        // port below 1024.
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    // SAFETY: `addr` is a fully initialized `sockaddr_in` and the length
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

    for group in groups {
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
    }

    // The kernel stamp this whole measurement rests on.
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP_MONOTONIC, 1)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20)?;
    // Non-blocking: one `poll` covers both sockets, then each is drained.
    // SAFETY: `fcntl` with `F_SETFL` takes an int flag argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    // SAFETY: as above; `flags` is the value just read back.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

fn set_int_opt(
    fd: libc::c_int,
    level: libc::c_int,
    opt: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: `setsockopt` reads `size_of::<c_int>()` bytes from a pointer
    // to a live `c_int`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            opt,
            &value as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// What one `recvmsg` produced.
struct Received {
    len: usize,
    from: Ipv4Addr,
    /// `SCM_TIMESTAMP_MONOTONIC`, in `mach_absolute_time` ticks.
    stamp_ticks: Option<u64>,
    /// A clock read on the line after `recvmsg` returned, used only when
    /// the kernel supplied no stamp.
    userspace_ticks: u64,
}

/// One `recvmsg(2)` with a control buffer. `None` when the socket is drained.
fn recv_with_stamp(
    fd: libc::c_int,
    buf: &mut [u8],
    cbuf: &mut [u8],
) -> io::Result<Option<Received>> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: both are plain C structs whose only invariant is the fields
    // set below; zeroing is how the platform expects them initialized.
    let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = &mut from as *mut libc::sockaddr_in as *mut libc::c_void;
    msg.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len() as _;

    // SAFETY: `msg` describes one iovec pointing at `buf`, a control area
    // of exactly `cbuf.len()` bytes and a `sockaddr_in` to fill in; the
    // kernel writes no more than each. All three outlive the call.
    let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
    let userspace_ticks = mach_now();
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
            _ => Err(err),
        };
    }

    let mut out = Received {
        len: n as usize,
        from: Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)),
        stamp_ticks: None,
        userspace_ticks,
    };

    // SAFETY: the CMSG_* macros walk exactly the `msg_controllen` bytes the
    // kernel reported writing. The payload is read unaligned because
    // control-message alignment is not guaranteed.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == ffi::SCM_TIMESTAMP_MONOTONIC
            {
                out.stamp_ticks = Some(ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const u64));
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok(Some(out))
}

pub fn to_json(report: &Report) -> Json {
    Json::obj([
        ("input", Json::str(report.source)),
        (
            "rx_time_fallbacks",
            Json::Int(report.rx_time_fallbacks as i64),
        ),
        ("ptp", report.analysis.to_json()),
    ])
}

pub fn render_text(report: &Report) -> String {
    let mut out = report.analysis.render_text();
    if report.source == "live" {
        out.push_str(&format!(
            "\nReceive path\n  rx_time fallbacks {}   <- non-zero means some instants are not kernel stamps\n",
            report.rx_time_fallbacks
        ));
    }
    out
}
