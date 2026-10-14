//! The socket layer: joining PTP's groups, and getting a trustworthy
//! instant onto every packet that arrives or leaves.
//!
//! Split by platform because the *quality of the answer* is split by
//! platform, which is the whole subject of ADR 0027:
//!
//! - [`darwin`] stamps in the kernel with `SO_TIMESTAMP_MONOTONIC`, on the
//!   mach timebase `lunalux-timebase` already hands the engine. There is
//!   no NIC PHC on macOS and no transmit timestamping of any kind.
//! - [`linux`] stamps at the MAC with `SO_TIMESTAMPING`, in both
//!   directions, on the NIC's own PTP hardware clock — the reference this
//!   project measures macOS against, not a platform it optimises for.
//!
//! # Why this crate opens its own socket
//!
//! `lunalux-net`'s `RxSocketConfig::multicast` binds *the group address*,
//! deliberately, so the kernel filters by destination. M7-01 measured that
//! macOS refuses that form on a port below 1024 for a non-root process:
//! `bind(0.0.0.0:319)` succeeds while `bind(224.0.1.129:319)` and
//! `bind(10.0.0.100:319)` both return `EACCES`. Until that contract gains
//! a wildcard-bind option, a PTP backend cannot use it without running as
//! root — so this module opens its own, as `timelab` does, and needs no
//! privilege on macOS at all.

use std::io;
use std::net::Ipv4Addr;

use crate::bridge::RawMap;
use crate::servo::TimestampQuality;
use crate::wire::PortIdentity;

#[cfg(target_os = "macos")]
pub mod darwin;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod phc;

#[cfg(target_os = "macos")]
pub use darwin as platform;
#[cfg(target_os = "linux")]
pub use linux as platform;

/// One datagram, with the instant it arrived.
#[derive(Debug, Clone, Copy)]
pub struct Received {
    pub len: usize,
    /// The timestamping domain — a kernel or NIC stamp where one was
    /// available.
    pub ts_ns: f64,
    pub sched_ns: f64,
    /// False when the kernel gave us no stamp and `ts_ns` is a userspace
    /// clock read after `recvmsg`. A measurement is only as good as this
    /// is rare, so the caller counts them.
    pub kernel_stamped: bool,
    /// `sched_ns − ts_ns` where both are one clock and the packet was
    /// kernel-stamped: how late this thread read it (PTP-09). `None`
    /// where the two clocks differ.
    pub read_lag_ns: Option<f64>,
}

/// What a platform's I/O layer must provide a follower.
///
/// `Send` because PTP-02 runs the follower on its own thread and hands it
/// the socket: the descriptors and buffers behind this move with it, and
/// nothing in either backend is tied to the thread that opened it.
pub trait PtpIo: Send {
    /// Our port identity, derived from the interface's MAC.
    fn identity(&self) -> PortIdentity;
    /// The interface's IPv4 address.
    fn interface_addr(&self) -> Ipv4Addr;
    /// Which stamping this socket actually got — it may be worse than
    /// asked for, and saying so is the point.
    fn quality(&self) -> TimestampQuality;
    /// A plain monotonic read for pacing and timeouts.
    fn sched_now_ns(&self) -> f64;
    /// Waits up to `timeout_ms` for a readable socket.
    fn wait(&mut self, timeout_ms: i32) -> io::Result<bool>;
    /// Drains one datagram, if any is ready. `None` means would-block.
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<Option<Received>>;
    /// Sends a Delay_Req to the event group and returns `t3` in the
    /// timestamping domain.
    ///
    /// `Ok(None)` means the datagram went out but no usable transmit
    /// timestamp came back — on Linux the NIC's stamp arrives out of band
    /// on the error queue and can be missed. The exchange is then dropped
    /// rather than completed with a timestamp from the wrong clock.
    fn send_delay_req(&mut self, msg: &[u8]) -> io::Result<Option<f64>>;

    /// How to get from this socket's timestamping domain to the host's
    /// **raw** clock — the one `interfaces/ptp-shared-clock.md` anchors
    /// the shared region in, and the only clock a writer in one process
    /// and a reader in another are looking at the same instant of.
    ///
    /// Identity by default, which is macOS: `SO_TIMESTAMP_MONOTONIC`
    /// delivers mach ticks and `lunalux-timebase` reads
    /// `mach_absolute_time`, so the two agree by construction and there
    /// is nothing to convert. Linux with hardware timestamps overrides
    /// it, because a Sync's arrival instant is the NIC's PHC and no
    /// `clock_gettime` reads that clock at all (see [`crate::bridge`]).
    fn raw_map(&self) -> RawMap {
        RawMap::IDENTITY
    }

    /// Refreshes [`PtpIo::raw_map`], if this platform has to measure it.
    ///
    /// Called from the service loop rather than from `recv`, because it
    /// is a clock read and not a packet: it has to keep happening while
    /// the network is quiet, which is exactly when a grandmaster has
    /// gone away and a consumer is coasting on the last estimate.
    fn sample_raw_map(&mut self) {}

    /// Why this socket got the [`PtpIo::quality`] it got, when that is
    /// worse than the platform can do.
    ///
    /// A sentence for a person, never a code — the question behind it is
    /// "why does my Linux box say software timestamps", and the answer
    /// has to name the NIC and the missing capability. `None` means the
    /// socket got what the platform offers and there is nothing to
    /// explain (ADR 0030 §4: the mechanism is displayed, not chosen).
    fn timestamp_note(&self) -> Option<&str> {
        None
    }
}

/// Human-readable description of the interface and stamping in use, for
/// the head of a report.
///
/// The fallback reason is part of the description and not a footnote: a
/// report headed "software timestamps" on a box that has a PHC is a
/// report whose reader will spend an hour on the wrong question.
pub fn describe(io: &dyn PtpIo) -> String {
    let head = format!(
        "{} timestamps, identity {}, joined from {}",
        io.quality().name(),
        io.identity(),
        io.interface_addr()
    );
    match io.timestamp_note() {
        Some(note) => format!("{head}\n  ({note})"),
        None => head,
    }
}

/// The MAC and IPv4 address of a named interface, via `getifaddrs`.
///
/// Shared by both platforms: the struct layouts differ but the walk does
/// not, so each platform supplies [`platform::interface_link_mac`] for the
/// link-layer half and this handles the IPv4 half.
pub(crate) fn interface_ipv4(name: &str) -> io::Result<Ipv4Addr> {
    // SAFETY: `getifaddrs` allocates a list we free with `freeifaddrs` on
    // every path out; nothing in the list escapes this function.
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
                    && (*ifa.ifa_addr).sa_family == libc::AF_INET as libc::sa_family_t
                {
                    let sin = ifa.ifa_addr as *const libc::sockaddr_in;
                    found = Some(Ipv4Addr::from(u32::from_be((*sin).sin_addr.s_addr)));
                    break;
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
        found.ok_or_else(|| {
            io::Error::other(format!("interface {name} has no IPv4 address to join on"))
        })
    }
}

/// Sets an integer socket option, naming it in any error.
pub(crate) fn set_int_opt(fd: i32, level: i32, name: i32, value: i32) -> io::Result<()> {
    // SAFETY: `setsockopt` reads `size_of::<c_int>()` bytes from a pointer
    // to a live `c_int`.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            &value as *const i32 as *const libc::c_void,
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            format!(
                "setsockopt(level {level}, option {name}): {}",
                io::Error::last_os_error()
            ),
        ));
    }
    Ok(())
}
