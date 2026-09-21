//! Linux: hardware timestamps at the MAC, in both directions — the
//! reference the Mac is measured against.
//!
//! This is not the platform LunaLux is for (ADR 0027 §2, and the
//! `mac-is-the-target-linux-is-the-reference` rule). It exists because a
//! number needs something to be a number *against*: the-brain's Intel X540
//! stamps Sync on arrival and Delay_Req on departure in the NIC itself, on
//! its own PTP hardware clock, which is as close to ground truth as this
//! bench can get.
//!
//! Three things are worth knowing about the domain that produces:
//!
//! - **`ts[2]` is the PHC, not `CLOCK_MONOTONIC`.** The `scm_timestamping`
//!   control message carries three timespecs; the third is the raw
//!   hardware clock. Nothing in userspace can read that clock with
//!   `clock_gettime`, which is exactly why [`crate::follower::Stamp`]
//!   keeps the timestamping domain and the scheduling clock apart.
//! - **`ptp4l` is not running and must not be.** The PHC free-runs, which
//!   is what we want: an undisciplined, monotonic, high-quality counter.
//!   A `phc2sys` slewing it underneath us would be an invisible second
//!   servo fighting ours.
//! - **Only *event* messages are stamped.** `HWTSTAMP_FILTER_PTP_V2_EVENT`
//!   covers Sync and Delay_Req; Announce and Delay_Resp arrive on port 320
//!   with no hardware stamp at all. That is fine — the servo only ever
//!   uses a Sync's arrival and a Delay_Req's departure — but it means a
//!   caller must never feed an unstamped message's `ts_ns` to the servo.
//!   [`Received::kernel_stamped`] is how it tells.
//!
//! Needs `CAP_NET_ADMIN` for the `SIOCSHWTSTAMP` ioctl and
//! `CAP_NET_BIND_SERVICE` for UDP 319, so in practice it runs under sudo.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{interface_ipv4, set_int_opt, PtpIo, Received};
use crate::servo::TimestampQuality;
use crate::wire::{ClockId, PortIdentity, EVENT_PORT, GENERAL_PORT, PDELAY_GROUP};

// `linux/net_tstamp.h`. Stable UAPI numbers, spelled out here rather than
// taken from a binding crate that may or may not export them on every
// target triple the workspace builds for.
const SOF_TIMESTAMPING_TX_HARDWARE: u32 = 1 << 0;
const SOF_TIMESTAMPING_TX_SOFTWARE: u32 = 1 << 1;
const SOF_TIMESTAMPING_RX_HARDWARE: u32 = 1 << 2;
const SOF_TIMESTAMPING_RX_SOFTWARE: u32 = 1 << 3;
const SOF_TIMESTAMPING_SOFTWARE: u32 = 1 << 4;
const SOF_TIMESTAMPING_RAW_HARDWARE: u32 = 1 << 6;
const SOF_TIMESTAMPING_OPT_TSONLY: u32 = 1 << 11;

const HWTSTAMP_TX_OFF: i32 = 0;
const HWTSTAMP_TX_ON: i32 = 1;
const HWTSTAMP_FILTER_NONE: i32 = 0;
const HWTSTAMP_FILTER_PTP_V2_EVENT: i32 = 12;

const SIOCSHWTSTAMP: libc::c_ulong = 0x89b0;

/// `struct hwtstamp_config` from `linux/net_tstamp.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct HwtstampConfig {
    flags: i32,
    tx_type: i32,
    rx_filter: i32,
}

/// `struct scm_timestamping`: software, legacy, raw-hardware.
#[repr(C)]
#[derive(Clone, Copy)]
struct ScmTimestamping {
    ts: [libc::timespec; 3],
}

/// The Linux PTP socket pair.
pub struct LinuxIo {
    event: OwnedFd,
    general: OwnedFd,
    fds: Vec<libc::pollfd>,
    drain: usize,
    identity: PortIdentity,
    interface_addr: Ipv4Addr,
    group: Ipv4Addr,
    quality: TimestampQuality,
    interface: String,
    cbuf: [u8; 512],
    /// Delay_Req transmissions that never produced a transmit timestamp.
    pub tx_stamp_misses: u64,
}

impl LinuxIo {
    /// Opens both PTP ports on `interface`, joins the groups, and turns on
    /// the NIC's timestamping if `quality` asks for hardware.
    pub fn open(
        interface: &str,
        group: Ipv4Addr,
        quality: TimestampQuality,
    ) -> io::Result<LinuxIo> {
        let interface_addr = interface_ipv4(interface)?;
        if quality == TimestampQuality::Hardware {
            set_hwtstamp(interface, HWTSTAMP_TX_ON, HWTSTAMP_FILTER_PTP_V2_EVENT)?;
        }
        let groups = [group, PDELAY_GROUP];
        let event = open_listener(EVENT_PORT, &groups, interface_addr, quality)?;
        let general = open_listener(GENERAL_PORT, &groups, interface_addr, quality)?;
        let identity = PortIdentity {
            clock: ClockId::from_mac(interface_mac(interface)?),
            port: 1,
        };
        let fds = vec![
            libc::pollfd {
                fd: event.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: general.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        Ok(LinuxIo {
            event,
            general,
            fds,
            drain: 0,
            identity,
            interface_addr,
            group,
            quality,
            interface: interface.to_string(),
            cbuf: [0u8; 512],
            tx_stamp_misses: 0,
        })
    }
}

impl Drop for LinuxIo {
    fn drop(&mut self) {
        // Leaving a NIC stamping PTP forever would quietly change what the
        // next tool on this box measures. Put it back.
        if self.quality == TimestampQuality::Hardware {
            let _ = set_hwtstamp(&self.interface, HWTSTAMP_TX_OFF, HWTSTAMP_FILTER_NONE);
        }
    }
}

impl PtpIo for LinuxIo {
    fn identity(&self) -> PortIdentity {
        self.identity
    }

    fn interface_addr(&self) -> Ipv4Addr {
        self.interface_addr
    }

    fn quality(&self) -> TimestampQuality {
        self.quality
    }

    fn sched_now_ns(&self) -> f64 {
        monotonic_ns()
    }

    fn wait(&mut self, timeout_ms: i32) -> io::Result<bool> {
        for pfd in self.fds.iter_mut() {
            pfd.revents = 0;
        }
        // SAFETY: `fds` is a live slice of `pollfd` of the length passed;
        // the kernel writes only `revents` in each.
        let ready = unsafe {
            libc::poll(
                self.fds.as_mut_ptr(),
                self.fds.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(ready > 0)
    }

    fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<Received>> {
        for i in 0..2 {
            let idx = (self.drain + i) % 2;
            let fd = if idx == 0 {
                self.event.as_raw_fd()
            } else {
                self.general.as_raw_fd()
            };
            if let Some(got) = recv_stamped(fd, buf, &mut self.cbuf, self.quality, 0)? {
                self.drain = (idx + 1) % 2;
                return Ok(Some(got));
            }
        }
        Ok(None)
    }

    fn send_delay_req(&mut self, msg: &[u8]) -> io::Result<Option<f64>> {
        let dest = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: EVENT_PORT.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(self.group.octets()),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: `msg` is a live slice of `msg.len()` bytes and `dest` a
        // fully initialized `sockaddr_in` whose own size is passed.
        let sent = unsafe {
            libc::sendto(
                self.event.as_raw_fd(),
                msg.as_ptr() as *const libc::c_void,
                msg.len(),
                0,
                &dest as *const libc::sockaddr_in as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }

        // The transmit timestamp comes back on the socket's error queue,
        // not from `sendto`. Wait briefly for it: on this NIC it lands in
        // well under a millisecond, and a Delay_Req we cannot stamp is one
        // we must not use.
        let deadline = monotonic_ns() + 50e6;
        loop {
            let mut pfd = libc::pollfd {
                fd: self.event.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: one live `pollfd`, count 1.
            let rc = unsafe { libc::poll(&mut pfd, 1, 5) };
            if rc > 0 && pfd.revents & libc::POLLERR != 0 {
                let mut scratch = [0u8; 256];
                if let Some(got) = recv_stamped(
                    self.event.as_raw_fd(),
                    &mut scratch,
                    &mut self.cbuf,
                    self.quality,
                    libc::MSG_ERRQUEUE,
                )? {
                    if got.kernel_stamped {
                        return Ok(Some(got.ts_ns));
                    }
                }
            }
            if monotonic_ns() >= deadline {
                self.tx_stamp_misses += 1;
                return Ok(None);
            }
        }
    }
}

/// One `recvmsg` with its `SCM_TIMESTAMPING` control message decoded.
fn recv_stamped(
    fd: i32,
    buf: &mut [u8],
    cbuf: &mut [u8; 512],
    quality: TimestampQuality,
    flags: i32,
) -> io::Result<Option<Received>> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: `msghdr` is plain data; every field is set before use.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len();

    // SAFETY: `msg` points at a live iovec and control buffer of the
    // lengths recorded in it; the kernel writes no more than those.
    let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
            _ => Err(err),
        };
    }

    let sched_ns = monotonic_ns();
    let mut ts_ns = sched_ns;
    let mut kernel_stamped = false;

    // SAFETY: the CMSG walk uses the kernel's own macros over the control
    // buffer it just filled; the payload is copied out by value.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == libc::SCM_TIMESTAMPING
            {
                let mut stamps: ScmTimestamping = std::mem::zeroed();
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    &mut stamps as *mut ScmTimestamping as *mut u8,
                    std::mem::size_of::<ScmTimestamping>(),
                );
                // ts[2] is the raw NIC clock; ts[0] the kernel's software
                // stamp. Take only the one this run claims to be using —
                // silently falling back would mix two clock domains in one
                // servo, which is worse than having no sample.
                let chosen = match quality {
                    TimestampQuality::Hardware => stamps.ts[2],
                    TimestampQuality::Software => stamps.ts[0],
                };
                if chosen.tv_sec != 0 || chosen.tv_nsec != 0 {
                    ts_ns = chosen.tv_sec as f64 * 1e9 + chosen.tv_nsec as f64;
                    kernel_stamped = true;
                }
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    Ok(Some(Received {
        len: n as usize,
        ts_ns,
        sched_ns,
        kernel_stamped,
    }))
}

fn monotonic_ns() -> f64 {
    // SAFETY: `clock_gettime` fills a `timespec` we own and cannot fail
    // for `CLOCK_MONOTONIC`.
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec as f64 * 1e9 + ts.tv_nsec as f64
}

/// Turns the NIC's own timestamping on or off with `SIOCSHWTSTAMP`.
fn set_hwtstamp(interface: &str, tx_type: i32, rx_filter: i32) -> io::Result<()> {
    let mut cfg = HwtstampConfig {
        flags: 0,
        tx_type,
        rx_filter,
    };
    // SAFETY: `ifreq` is plain data; the name is bounded below and
    // `ifr_data` points at a `HwtstampConfig` that outlives the ioctl.
    unsafe {
        let mut ifr: libc::ifreq = std::mem::zeroed();
        let name = interface.as_bytes();
        if name.len() >= ifr.ifr_name.len() {
            return Err(io::Error::other(format!("interface name too long: {interface}")));
        }
        for (dst, src) in ifr.ifr_name.iter_mut().zip(name) {
            *dst = *src as libc::c_char;
        }
        ifr.ifr_ifru.ifru_data = &mut cfg as *mut HwtstampConfig as *mut libc::c_char;

        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let rc = libc::ioctl(owned.as_raw_fd(), SIOCSHWTSTAMP, &mut ifr);
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "SIOCSHWTSTAMP on {interface} (needs CAP_NET_ADMIN — run under sudo): {err}"
                ),
            ));
        }
    }
    Ok(())
}

/// A wildcard-bound UDP socket on `port`, joined to every group, with
/// timestamping enabled.
fn open_listener(
    port: u16,
    groups: &[Ipv4Addr],
    interface: Ipv4Addr,
    quality: TimestampQuality,
) -> io::Result<OwnedFd> {
    // SAFETY: a plain socket(2) call; the descriptor is handed straight to
    // `OwnedFd`, which closes it exactly once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor this function owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;

    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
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
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("bind 0.0.0.0:{port} (a port below 1024 needs CAP_NET_BIND_SERVICE): {err}"),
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
        // SAFETY: reads `size_of::<ip_mreq>()` bytes from a live `ip_mreq`.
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
            let err = io::Error::last_os_error();
            return Err(io::Error::new(
                err.kind(),
                format!("IP_ADD_MEMBERSHIP {group} on {interface}: {err}"),
            ));
        }
    }

    let ifaddr = libc::in_addr {
        s_addr: u32::from_ne_bytes(interface.octets()),
    };
    // SAFETY: reads `size_of::<in_addr>()` bytes from a live `in_addr`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            &ifaddr as *const libc::in_addr as *const libc::c_void,
            std::mem::size_of::<libc::in_addr>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    set_int_opt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, 1)?;
    set_int_opt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, 0)?;

    let mut flags = SOF_TIMESTAMPING_OPT_TSONLY;
    flags |= match quality {
        TimestampQuality::Hardware => {
            SOF_TIMESTAMPING_RX_HARDWARE
                | SOF_TIMESTAMPING_TX_HARDWARE
                | SOF_TIMESTAMPING_RAW_HARDWARE
        }
        TimestampQuality::Software => {
            SOF_TIMESTAMPING_RX_SOFTWARE
                | SOF_TIMESTAMPING_TX_SOFTWARE
                | SOF_TIMESTAMPING_SOFTWARE
        }
    };
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMPING, flags as i32)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20)?;
    // SAFETY: `fcntl` with `F_GETFL`/`F_SETFL` takes an int flag argument.
    let cur = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    // SAFETY: as above; `cur` is the value just read back.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, cur | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

/// The interface's MAC, via `SIOCGIFHWADDR`.
fn interface_mac(name: &str) -> io::Result<[u8; 6]> {
    // SAFETY: `ifreq` is plain data; the name is bounded below, and the
    // kernel writes only into the union's `ifru_hwaddr`.
    unsafe {
        let mut ifr: libc::ifreq = std::mem::zeroed();
        let bytes = name.as_bytes();
        if bytes.len() >= ifr.ifr_name.len() {
            return Err(io::Error::other(format!("interface name too long: {name}")));
        }
        for (dst, src) in ifr.ifr_name.iter_mut().zip(bytes) {
            *dst = *src as libc::c_char;
        }
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        if libc::ioctl(owned.as_raw_fd(), libc::SIOCGIFHWADDR, &mut ifr) != 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = ifr.ifr_ifru.ifru_hwaddr.sa_data;
        let mut mac = [0u8; 6];
        for (i, m) in mac.iter_mut().enumerate() {
            *m = raw[i] as u8;
        }
        Ok(mac)
    }
}
