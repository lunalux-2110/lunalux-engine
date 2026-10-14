//! macOS: software timestamps on the mach timebase, and no transmit
//! timestamping at all.
//!
//! This is the target platform (ADR 0027 §2) and also the weaker one, for
//! reasons that are structural rather than fixable:
//!
//! - **`SO_TIMESTAMP_MONOTONIC` is a kernel stamp, not a NIC stamp.** It
//!   is taken in the receive path on a CPU, after the packet has come off
//!   the wire, through the driver, and up the stack. M7-01 measured the
//!   resulting arrival jitter at **356 µs p99** through a socket on an
//!   otherwise idle Mac.
//! - **There is no transmit timestamp.** `t3` is a clock read either side
//!   of `sendto`, so the width of the syscall lands directly in the path
//!   delay measurement. [`DarwinIo::send_delay_req`] reports the midpoint
//!   and the caller can see the width.
//! - **There is no PHC**, so the timestamping domain is the mach timebase
//!   — the same clock `lunalux-timebase` hands the engine, which is the
//!   one thing here that goes right: an offset measured in this domain is
//!   directly usable by media timing without a second conversion.
//!
//! It needs no privilege: the wildcard bind M7-01 established is what
//! makes UDP 319 legal for an ordinary user.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{interface_ipv4, set_int_opt, PtpIo, Received};
use crate::servo::TimestampQuality;
use crate::wire::{ClockId, PortIdentity, EVENT_PORT, GENERAL_PORT, PDELAY_GROUP};

/// `SCM_TIMESTAMP_MONOTONIC` from `<sys/socket.h>`. Darwin-only, and not
/// exported by `libc` (which does define the `SO_` half), so it is spelled
/// out here — the same constant `lunalux-timelab`'s `sys::ffi` carries.
const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;

/// `mach_timebase_info`'s numerator/denominator, which convert
/// `mach_absolute_time` ticks to nanoseconds. On Apple silicon the ratio
/// is not 1:1, so this is not optional.
#[derive(Debug, Clone, Copy)]
struct MachTimebase {
    numer: f64,
    denom: f64,
}

#[repr(C)]
struct mach_timebase_info_data_t {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut mach_timebase_info_data_t) -> i32;
    fn mach_absolute_time() -> u64;
}

impl MachTimebase {
    fn get() -> MachTimebase {
        let mut info = mach_timebase_info_data_t { numer: 1, denom: 1 };
        // SAFETY: the kernel fills a struct we own; a non-zero return
        // leaves the 1:1 default, which is right for Intel Macs anyway.
        unsafe {
            mach_timebase_info(&mut info);
        }
        MachTimebase {
            numer: info.numer.max(1) as f64,
            denom: info.denom.max(1) as f64,
        }
    }

    fn ticks_to_ns(&self, ticks: u64) -> f64 {
        ticks as f64 * self.numer / self.denom
    }

    fn now_ns(&self) -> f64 {
        // SAFETY: `mach_absolute_time` takes no arguments and cannot fail.
        self.ticks_to_ns(unsafe { mach_absolute_time() })
    }
}

/// The mach-domain clock reading this backend stamps in, in nanoseconds.
///
/// Exposed so `service`'s tests can assert it is the same clock
/// `lunalux-timebase` reads — the assumption `PtpTimeBase` rests on.
pub fn raw_mach_ns() -> f64 {
    MachTimebase::get().now_ns()
}

/// A `recvmsg` control buffer, aligned for the `cmsghdr`s the kernel
/// writes into it — a bare byte array has alignment 1, and the CMSG walk
/// reads a `cmsghdr` straight out of it (PTP-08; the Linux twin tripped a
/// debug build's alignment check).
#[repr(C, align(8))]
struct ControlBuf([u8; 256]);

/// The macOS PTP socket pair: event (319) and general (320).
pub struct DarwinIo {
    event: OwnedFd,
    general: OwnedFd,
    fds: Vec<libc::pollfd>,
    /// Which descriptor `recv` should drain next, so neither port starves.
    drain: usize,
    timebase: MachTimebase,
    identity: PortIdentity,
    interface_addr: Ipv4Addr,
    group: Ipv4Addr,
    cbuf: ControlBuf,
    /// Widest observed `sendto` bracket, nanoseconds — the uncertainty in
    /// every `t3` this platform can produce.
    pub worst_tx_bracket_ns: f64,
}

impl DarwinIo {
    /// Opens both PTP ports on `interface` and joins `group` plus the
    /// peer-delay group on each.
    pub fn open(interface: &str, group: Ipv4Addr) -> io::Result<DarwinIo> {
        let interface_addr = interface_ipv4(interface)?;
        let groups = [group, PDELAY_GROUP];
        let event = open_listener(EVENT_PORT, &groups, interface_addr)?;
        let general = open_listener(GENERAL_PORT, &groups, interface_addr)?;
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
        Ok(DarwinIo {
            event,
            general,
            fds,
            drain: 0,
            timebase: MachTimebase::get(),
            identity,
            interface_addr,
            group,
            cbuf: ControlBuf([0u8; 256]),
            worst_tx_bracket_ns: 0.0,
        })
    }
}

impl PtpIo for DarwinIo {
    fn identity(&self) -> PortIdentity {
        self.identity
    }

    fn interface_addr(&self) -> Ipv4Addr {
        self.interface_addr
    }

    fn quality(&self) -> TimestampQuality {
        // There is no other answer on this platform, and pretending
        // otherwise is what ADR 0027 §5 forbids.
        TimestampQuality::Software
    }

    fn sched_now_ns(&self) -> f64 {
        self.timebase.now_ns()
    }

    fn wait(&mut self, timeout_ms: i32) -> io::Result<bool> {
        for pfd in self.fds.iter_mut() {
            pfd.revents = 0;
        }
        // SAFETY: `fds` is a live slice of `pollfd` of exactly the length
        // passed; the kernel writes only `revents` in each.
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
        // Alternate which socket is drained first. Sync arrives on 319 at
        // 8/s and Delay_Resp on 320; always draining 319 first would let a
        // burst on the event port delay every response behind it.
        for i in 0..2 {
            let idx = (self.drain + i) % 2;
            let fd = if idx == 0 {
                self.event.as_raw_fd()
            } else {
                self.general.as_raw_fd()
            };
            match recv_stamped(fd, buf, &mut self.cbuf, &self.timebase)? {
                Some(got) => {
                    self.drain = (idx + 1) % 2;
                    return Ok(Some(got));
                }
                None => continue,
            }
        }
        Ok(None)
    }

    fn send_delay_req(&mut self, msg: &[u8]) -> io::Result<Option<f64>> {
        let dest = libc::sockaddr_in {
            sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: EVENT_PORT.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(self.group.octets()),
            },
            sin_zero: [0; 8],
        };
        // No transmit timestamping exists here, so t3 is bracketed by two
        // clock reads and reported as their midpoint. The bracket's width
        // is the honest uncertainty and is kept for the report.
        let before = self.timebase.now_ns();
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
        let after = self.timebase.now_ns();
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        self.worst_tx_bracket_ns = self.worst_tx_bracket_ns.max(after - before);
        Ok(Some((before + after) / 2.0))
    }
}

/// One `recvmsg` with its control message decoded. `Ok(None)` is
/// would-block.
fn recv_stamped(
    fd: i32,
    buf: &mut [u8],
    cbuf: &mut ControlBuf,
    timebase: &MachTimebase,
) -> io::Result<Option<Received>> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.0.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.0.len() as libc::socklen_t;

    // SAFETY: `msg` points at a live iovec and control buffer of the
    // lengths recorded in it; the kernel writes no more than those.
    let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
            _ => Err(err),
        };
    }

    let sched_ns = timebase.now_ns();
    let mut ts_ns = sched_ns;
    let mut kernel_stamped = false;

    // SAFETY: the CMSG walk uses the kernel's own macros over the control
    // buffer it just filled, and each payload is copied out by value.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == SCM_TIMESTAMP_MONOTONIC
            {
                // Unaligned: a control message's payload alignment is
                // not guaranteed by the socket API.
                let ticks = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const u64);
                ts_ns = timebase.ticks_to_ns(ticks);
                kernel_stamped = true;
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
        // One clock, the mach timebase, on both sides.
        read_lag_ns: kernel_stamped.then(|| (sched_ns - ts_ns).max(0.0)),
    }))
}

/// A wildcard-bound UDP socket on `port`, joined to every group, stamping
/// arrivals in the mach domain.
fn open_listener(port: u16, groups: &[Ipv4Addr], interface: Ipv4Addr) -> io::Result<OwnedFd> {
    // SAFETY: a plain socket(2) call; the descriptor is handed straight to
    // `OwnedFd`, which closes it exactly once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh, valid descriptor this function owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    // Darwin needs SO_REUSEPORT for a second listener on the same
    // address/port — a Timelab or Probe watching the same traffic.
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1)?;

    let addr = libc::sockaddr_in {
        sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        // INADDR_ANY: the only form macOS lets a non-root process bind on
        // a port below 1024 (M7-01 measured this).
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

    // Send Delay_Req out of the media interface, not whatever the routing
    // table prefers — the management NIC would be a silent wrong answer.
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
    // PTP is a one-hop protocol on this network; do not let it escape.
    set_int_opt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_TTL, 1)?;
    // Our own Delay_Req must not come back and be parsed as traffic.
    set_int_opt(fd, libc::IPPROTO_IP, libc::IP_MULTICAST_LOOP, 0)?;

    // The kernel stamp this whole measurement rests on.
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP_MONOTONIC, 1)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20)?;

    // SAFETY: `fcntl` with `F_GETFL`/`F_SETFL` takes an int flag argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    // SAFETY: as above; `flags` is the value just read back.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

/// The interface's link-layer address, via `getifaddrs` and `AF_LINK`.
fn interface_mac(name: &str) -> io::Result<[u8; 6]> {
    // SAFETY: `getifaddrs` allocates a list freed with `freeifaddrs` on
    // every path out; nothing in the list escapes.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut found = None;
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                let this = std::ffi::CStr::from_ptr(ifa.ifa_name);
                if this.to_bytes() == name.as_bytes()
                    && (*ifa.ifa_addr).sa_family == libc::AF_LINK as libc::sa_family_t
                {
                    let dl = ifa.ifa_addr as *const libc::sockaddr_dl;
                    if (*dl).sdl_alen == 6 {
                        let base = (*dl).sdl_data.as_ptr().add((*dl).sdl_nlen as usize);
                        let mut mac = [0u8; 6];
                        std::ptr::copy_nonoverlapping(base as *const u8, mac.as_mut_ptr(), 6);
                        found = Some(mac);
                        break;
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
        found.ok_or_else(|| io::Error::other(format!("interface {name} has no link-layer address")))
    }
}
