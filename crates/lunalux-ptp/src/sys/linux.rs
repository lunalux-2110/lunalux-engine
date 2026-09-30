//! Linux: hardware timestamps at the MAC, in both directions — and the
//! bridge from the NIC's clock back to the host's.
//!
//! This is not the platform LunaLux is for (ADR 0027 §2, and the
//! `mac-is-the-target-linux-is-the-reference` rule). It exists because a
//! number needs something to be a number *against*: the-brain's Intel X540
//! stamps Sync on arrival and Delay_Req on departure in the NIC itself, on
//! its own PTP hardware clock, which is as close to ground truth as this
//! bench can get. ADR 0030 §4 then makes it a product path as well — one
//! Rust follower on both platforms, fed hardware timestamps here and
//! kernel ones on macOS, with no `ptp4l` anywhere.
//!
//! Four things are worth knowing about the domain that produces:
//!
//! - **`ts[2]` is the PHC, not `CLOCK_MONOTONIC`.** The `scm_timestamping`
//!   control message carries three timespecs; the third is the raw
//!   hardware clock. Nothing in userspace can read that clock with a
//!   plain `clock_gettime`, which is exactly why [`crate::follower::
//!   Stamp`] keeps the timestamping domain and the scheduling clock
//!   apart — and why [`crate::bridge`] exists to get from one to the
//!   other for the shared region's anchor.
//! - **The stamping domain is rebased at open.** A PHC reads out as
//!   nanoseconds since an epoch the driver chose, which on `ixgbe` is
//!   wall-clock time: about 1.8e18 ns, where an `f64` quantises to
//!   **256 ns**. The follower's arithmetic is `f64`, so every timestamp
//!   is reported relative to a whole second captured when the socket
//!   opened. The servo only ever uses differences, so the origin is
//!   arbitrary — but the precision is not, and 256 ns of quantisation
//!   would sit underneath every sub-microsecond claim PTP-06 makes.
//! - **`ptp4l` is not running and must not be.** The PHC free-runs, which
//!   is what we want: an undisciplined, monotonic, high-quality counter.
//!   A `phc2sys` slewing it underneath us would be an invisible second
//!   servo fighting ours — and [`crate::bridge::ClockBridge`] would see
//!   it as a step and say so.
//! - **Only *event* messages are stamped.** `HWTSTAMP_FILTER_PTP_V2_EVENT`
//!   covers Sync and Delay_Req; Announce and Delay_Resp arrive on port 320
//!   with no hardware stamp at all. That is fine — the servo only ever
//!   uses a Sync's arrival and a Delay_Req's departure — but it means a
//!   caller must never feed an unstamped message's `ts_ns` to the servo.
//!   [`Received::kernel_stamped`] is how it tells.
//!
//! # What it asks the machine for, and what happens when it cannot have it
//!
//! Hardware timestamping needs three things, and each is refused with a
//! sentence rather than a downgrade nobody sees (PTP-06):
//!
//! | Wanted | From | Missing means |
//! |---|---|---|
//! | A NIC with a PHC that stamps PTPv2 events | the driver, via `ETHTOOL_GET_TS_INFO` | software timestamps, with the capability named |
//! | `SIOCSHWTSTAMP` on the interface | `CAP_NET_ADMIN` | software timestamps, saying so |
//! | `/dev/ptpN` open for reading | the `clock` group | software timestamps, saying so |
//!
//! Binding UDP 319 needs `CAP_NET_BIND_SERVICE` and is not negotiable in
//! either mode — a follower that cannot hear Sync is not a follower.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::phc::{raw_now_ns, StampClock, TimestampSupport};
use super::{interface_ipv4, set_int_opt, PtpIo, Received};
use crate::bridge::{BridgeConfig, ClockBridge, RawMap};
use crate::servo::TimestampQuality;
use crate::wire::{ClockId, PortIdentity, EVENT_PORT, GENERAL_PORT, PDELAY_GROUP};

/// How often the bridge between the stamping clock and the host's raw
/// clock takes a sample.
///
/// Four a second over a thirty-second window is 120 samples, which
/// divides the random half of the read noise by eleven, and costs a
/// handful of microseconds of PCIe traffic a second.
const BRIDGE_INTERVAL_NS: f64 = 250e6;

/// Bracketed reads per bridge sample; the tightest is kept.
const BRIDGE_ATTEMPTS: usize = 5;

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
    /// The clock every packet stamp on this socket is taken on — the
    /// NIC's PHC in hardware mode, `CLOCK_REALTIME` in software mode.
    /// Held so the bridge can read it; never written to.
    stamp_clock: StampClock,
    /// The whole second every reported timestamp is relative to. A PHC
    /// reads out near 1.8e18 ns and the follower's arithmetic is `f64`,
    /// which quantises there to 256 ns — see this module's header.
    stamp_epoch_ns: i64,
    /// Stamping domain to `CLOCK_MONOTONIC_RAW`, measured continuously.
    bridge: ClockBridge,
    /// Raw-clock instant the bridge was last sampled at.
    bridge_last_ns: f64,
    /// Why the quality is what it is, when it is not what was asked for.
    timestamp_note: Option<String>,
    /// Whether this socket turned the NIC's stamping on, and so owes it
    /// a restore.
    owns_hwtstamp: bool,
    /// Delay_Req transmissions that never produced a transmit timestamp.
    pub tx_stamp_misses: u64,
}

/// What [`LinuxIo::open`] settled on, before the sockets exist.
struct Stamping {
    quality: TimestampQuality,
    clock: StampClock,
    note: Option<String>,
    owns_hwtstamp: bool,
}

impl LinuxIo {
    /// Opens both PTP ports on `interface`, joins the groups, and turns on
    /// the NIC's timestamping if `quality` asks for hardware **and this
    /// machine can give it**.
    ///
    /// A request for hardware on a NIC that cannot do it is not an error:
    /// it is a software follower and a sentence saying which capability
    /// was missing (ADR 0030 §4 — the mechanism is displayed, not
    /// chosen). [`PtpIo::quality`] then reports what was actually got,
    /// and [`PtpIo::timestamp_note`] why.
    pub fn open(
        interface: &str,
        group: Ipv4Addr,
        quality: TimestampQuality,
    ) -> io::Result<LinuxIo> {
        let interface_addr = interface_ipv4(interface)?;
        let Stamping {
            quality,
            clock: stamp_clock,
            note: timestamp_note,
            owns_hwtstamp,
        } = Stamping::arrange(interface, quality);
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
        // Floored to a whole second so the rebased stamps a `tv_sec`/
        // `tv_nsec` pair produces stay exact integers of nanoseconds.
        let stamp_epoch_ns = stamp_clock.now_ns()? / 1_000_000_000 * 1_000_000_000;
        let mut io = LinuxIo {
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
            stamp_clock,
            stamp_epoch_ns,
            bridge: ClockBridge::measured(BridgeConfig::default()),
            bridge_last_ns: 0.0,
            timestamp_note,
            owns_hwtstamp,
            tx_stamp_misses: 0,
        };
        // One sample before the first packet, so the map is never empty:
        // a follower that published an anchor from an unmeasured bridge
        // would put a reader's clock wherever the two crystals happened
        // to be. One is enough and more would be wasted — samples taken
        // back to back share an instant, so they buy no baseline and the
        // rate stays unknown either way. The follower needs seconds to
        // lock, by which time the loop's 4 Hz has filled the window.
        io.sample_raw_map();
        Ok(io)
    }

    /// Which clock the stamps are on, for a report.
    pub fn stamp_clock_name(&self) -> String {
        self.stamp_clock.name()
    }

    /// Times one of the two clocks jumped underneath the bridge.
    pub fn bridge_resets(&self) -> u64 {
        self.bridge.resets
    }
}

impl Stamping {
    /// Decides what this machine can actually stamp with, and turns it
    /// on. Never fails: the worst outcome is software timestamps and a
    /// sentence.
    fn arrange(interface: &str, wanted: TimestampQuality) -> Stamping {
        let software = |note: Option<String>| Stamping {
            quality: TimestampQuality::Software,
            clock: StampClock::Realtime,
            note,
            owns_hwtstamp: false,
        };
        if wanted != TimestampQuality::Hardware {
            return software(None);
        }
        let support = match TimestampSupport::probe(interface) {
            Ok(support) => support,
            Err(e) => {
                return software(Some(format!(
                    "{interface} could not be asked what it can timestamp ({e}) —                      timestamps are taken by the kernel on the host CPU"
                )))
            }
        };
        let index = match support.hardware_or_why_not() {
            Ok(index) => index,
            Err(why) => return software(Some(why)),
        };
        // Opened **before** the NIC is reconfigured: if the clock node
        // is unreadable there is no point turning stamping on, and no
        // state to put back.
        let clock = match StampClock::phc(index) {
            Ok(clock) => clock,
            Err(e) => {
                return software(Some(format!(
                    "{interface} has a PTP hardware clock but this process cannot                      read it — {e}"
                )))
            }
        };
        if let Err(e) = set_hwtstamp(interface, HWTSTAMP_TX_ON, HWTSTAMP_FILTER_PTP_V2_EVENT) {
            return software(Some(hardware_refused(interface, &e)));
        }
        Stamping {
            quality: TimestampQuality::Hardware,
            clock,
            note: None,
            owns_hwtstamp: true,
        }
    }
}

impl Drop for LinuxIo {
    fn drop(&mut self) {
        // Leaving a NIC stamping PTP forever would quietly change what the
        // next tool on this box measures. Put it back — and only if this
        // socket is the one that turned it on.
        if self.owns_hwtstamp {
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

    fn raw_map(&self) -> RawMap {
        self.bridge.map()
    }

    fn sample_raw_map(&mut self) {
        let now = raw_now_ns();
        if now - self.bridge_last_ns < BRIDGE_INTERVAL_NS && self.bridge_last_ns != 0.0 {
            return;
        }
        self.bridge_last_ns = now;
        // A clock read that fails is not worth stopping a follower for:
        // the map keeps its last fit, which is what it would coast on
        // anyway, and the next pass tries again.
        if let Ok(sample) = self
            .stamp_clock
            .read_bracketed(BRIDGE_ATTEMPTS, self.stamp_epoch_ns)
        {
            self.bridge.push(sample);
        }
    }

    fn timestamp_note(&self) -> Option<&str> {
        self.timestamp_note.as_deref()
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
            if let Some(got) = recv_stamped(
                fd,
                buf,
                &mut self.cbuf,
                self.quality,
                self.stamp_epoch_ns,
                0,
            )? {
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
                    self.stamp_epoch_ns,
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
    stamp_epoch_ns: i64,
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
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_TIMESTAMPING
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
                    // Rebased on the epoch captured at open, in integer
                    // nanoseconds before it ever becomes an `f64`. A PHC
                    // reads out near 1.8e18, where `f64` steps in 256 ns
                    // — and 256 ns of quantisation underneath a
                    // sub-microsecond claim would be the claim.
                    let absolute = chosen.tv_sec as i64 * 1_000_000_000 + chosen.tv_nsec as i64;
                    ts_ns = (absolute - stamp_epoch_ns) as f64;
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

/// The scheduling clock, which on Linux is also the clock the shared
/// region is anchored in.
///
/// `CLOCK_MONOTONIC_RAW` rather than `CLOCK_MONOTONIC`, so that there is
/// exactly **one** host clock in this backend and it is the one
/// `lunalux-timebase` reads and `interfaces/ptp-shared-clock.md` names.
/// The two differ only by NTP's frequency correction — microseconds over
/// a run, irrelevant to the pacing this drives — but having a second
/// nearly-identical clock in a file about reconciling clocks is how a
/// subtle mistake gets somewhere to hide.
fn monotonic_ns() -> f64 {
    raw_now_ns()
}

/// What the PTP page says when the NIC's own timestamping would not turn
/// on, and why (R-49): no command. Refused for want of `CAP_NET_ADMIN` is
/// an install that did not grant it — the .deb's postinst grants it, and a
/// `cargo build` erases it — so the operator is told that installing again
/// grants it. The command goes to this process's log, for developers. Any
/// other refusal (a NIC that cannot stamp PTP) is said as the kernel said
/// it.
fn hardware_refused(interface: &str, error: &io::Error) -> String {
    if error.kind() == io::ErrorKind::PermissionDenied {
        eprintln!(
            "PTP (developers only): {error} — SIOCSHWTSTAMP needs CAP_NET_ADMIN; \
             `sudo setcap cap_net_admin,cap_net_bind_service,cap_sys_nice=ep <lunalux-bench>` \
             grants it."
        );
        return "This copy of LunaLux may not use hardware timestamps.\nInstalling LunaLux \
                again allows it."
            .to_string();
    }
    format!("{interface} would not turn on hardware timestamping — {error}")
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
            return Err(io::Error::other(format!(
                "interface name too long: {interface}"
            )));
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
                format!("SIOCSHWTSTAMP on {interface}: {err}"),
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
            SOF_TIMESTAMPING_RX_SOFTWARE | SOF_TIMESTAMPING_TX_SOFTWARE | SOF_TIMESTAMPING_SOFTWARE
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

#[cfg(test)]
mod tests {
    use super::*;

    /// R-49's landmine: the PTP page is never told to type a command,
    /// whatever `SIOCSHWTSTAMP` answered.
    #[test]
    fn a_refused_hardware_timestamp_names_no_terminal_command() {
        let denied = io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SIOCSHWTSTAMP on enp1s0f0: Operation not permitted (os error 1)",
        );
        let said = hardware_refused("enp1s0f0", &denied);
        assert_eq!(
            said,
            "This copy of LunaLux may not use hardware timestamps.\nInstalling LunaLux again \
             allows it."
        );
        let unsupported = io::Error::from_raw_os_error(libc::EOPNOTSUPP);
        let other = hardware_refused("enp1s0f0", &unsupported);
        assert!(
            other.starts_with("enp1s0f0 would not turn on hardware timestamping"),
            "{other}"
        );
        for said in [said, other] {
            let lower = said.to_ascii_lowercase();
            assert!(
                !lower.contains("sudo") && !lower.contains("bash ") && !lower.contains("setcap"),
                "{said:?}"
            );
        }
    }
}
