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

use std::io::{self, Write};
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
const SOF_TIMESTAMPING_OPT_ID: u32 = 1 << 7;
const SOF_TIMESTAMPING_OPT_TSONLY: u32 = 1 << 11;

// `linux/errqueue.h`: what a `sock_extended_err` on the error queue says
// it is. A transmit timestamp is `SO_EE_ORIGIN_TIMESTAMPING`, and with
// `SOF_TIMESTAMPING_OPT_ID` its `ee_data` names the send it stamps.
const SO_EE_ORIGIN_TIMESTAMPING: u8 = 4;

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

/// A `recvmsg` control buffer, aligned for the `cmsghdr`s the kernel
/// writes into it.
///
/// A bare `[u8; 512]` has alignment 1, and the CMSG walk reads a
/// `cmsghdr` — eight-byte aligned — straight out of it. It only worked
/// while the buffer happened to land on a good address inside `LinuxIo`;
/// PTP-08's first test put one on the stack and a debug build caught it.
#[repr(C, align(8))]
struct ControlBuf([u8; 512]);

impl ControlBuf {
    fn new() -> ControlBuf {
        ControlBuf([0u8; 512])
    }
}

/// The Linux PTP socket pair.
pub struct LinuxIo {
    event: OwnedFd,
    general: OwnedFd,
    fds: Vec<libc::pollfd>,
    drain: usize,
    /// Which of `fds` the last [`PtpIo::wait`] found with something on
    /// its error queue — the thing `poll` reports whatever it was asked
    /// for, and `recv` must clear or the next `poll` reports it again
    /// (PTP-08).
    errqueue: [bool; 2],
    /// The key `SOF_TIMESTAMPING_OPT_ID` will give the event socket's next
    /// send: its sends, numbered from zero. The only sends on that socket
    /// are Delay_Reqs, so this is how a transmit stamp is tied to the
    /// Delay_Req it belongs to.
    tx_next_id: u32,
    /// Whether the kernel accepted `SOF_TIMESTAMPING_OPT_ID`. Without it a
    /// stamp carries no key and the stale ones are only cleared before
    /// each send.
    tx_keyed: bool,
    identity: PortIdentity,
    interface_addr: Ipv4Addr,
    group: Ipv4Addr,
    quality: TimestampQuality,
    interface: String,
    cbuf: ControlBuf,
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
    /// Transmit stamps that came back after their Delay_Req had been
    /// given up on, and were thrown away. Each one used to be taken for
    /// the *next* Delay_Req's `t3`, and to leave the error queue one entry
    /// deep for ever — the PTP-08 spin.
    pub late_tx_stamps: u64,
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
        let (event, tx_keyed) = open_listener(EVENT_PORT, &groups, interface_addr, quality)?;
        let (general, _) = open_listener(GENERAL_PORT, &groups, interface_addr, quality)?;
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
            errqueue: [false; 2],
            tx_next_id: 0,
            tx_keyed,
            identity,
            interface_addr,
            group,
            quality,
            interface: interface.to_string(),
            cbuf: ControlBuf::new(),
            stamp_clock,
            stamp_epoch_ns,
            bridge: ClockBridge::measured(BridgeConfig::default()),
            bridge_last_ns: 0.0,
            timestamp_note,
            owns_hwtstamp,
            tx_stamp_misses: 0,
            late_tx_stamps: 0,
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

    /// Empties the event socket's error queue, counting what was on it.
    ///
    /// Everything there is a transmit stamp for a Delay_Req that
    /// [`PtpIo::send_delay_req`] already stopped waiting for: it waits for
    /// its own and takes nothing else. Left there, one stamp keeps `poll`
    /// reporting the socket for ever while `recv` finds nothing — the
    /// PTP-08 spin, which the-brain ran at 100 % of a core for hours.
    fn drain_late_tx_stamps(&mut self) {
        let fd = self.event.as_raw_fd();
        let mut drained = 0u64;
        // Bounded, so a queue that somehow refills as fast as it is read
        // cannot hold this thread either. The loop's empty-wake guard
        // sees the rest.
        for _ in 0..64 {
            match read_tx_stamp(fd, &mut self.cbuf, self.quality, self.stamp_epoch_ns) {
                Ok(Some(_)) => drained += 1,
                Ok(None) | Err(_) => break,
            }
        }
        if drained > 0 {
            if self.late_tx_stamps == 0 {
                let _ = writeln!(
                    io::stderr(),
                    "PTP: a transmit timestamp came back after its Delay_Req was given up \
                     on. Discarded, never used as a later request's; logged once."
                );
            }
            self.late_tx_stamps += drained;
        }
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
        // `POLLERR` is reported whether or not it was asked for, and a
        // socket that stamps its sends has an error queue. A wake-up for
        // that alone is still a wake-up; `recv` empties the queue so the
        // next `poll` sleeps.
        for (flag, pfd) in self.errqueue.iter_mut().zip(&self.fds) {
            *flag = pfd.revents & libc::POLLERR != 0;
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
            if let Some(got) =
                recv_stamped(fd, buf, &mut self.cbuf, self.quality, self.stamp_epoch_ns)?
            {
                self.drain = (idx + 1) % 2;
                return Ok(Some(got));
            }
        }
        // Nothing to read. If the wake-up was the error queue, that is
        // what was readable, and it is emptied here. Only the event
        // socket sends, so only it can have one.
        if std::mem::take(&mut self.errqueue) != [false; 2] {
            self.drain_late_tx_stamps();
        }
        Ok(None)
    }

    fn send_delay_req(&mut self, msg: &[u8]) -> io::Result<Option<f64>> {
        // Anything still queued belongs to an earlier Delay_Req. Cleared
        // first so it can never be taken for this one's `t3` — which is
        // what happened on the-brain: one late stamp, and every exchange
        // after it paired a Delay_Resp with the previous request's
        // departure.
        self.drain_late_tx_stamps();
        let id = self.tx_next_id;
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
        self.tx_next_id = id.wrapping_add(1);

        // The transmit timestamp comes back on the socket's error queue,
        // not from `sendto`. Wait briefly for it: on this NIC it lands in
        // well under a millisecond, and a Delay_Req we cannot stamp is one
        // we must not use. Under load it can land later than this — the
        // kernel delivers it from a worker thread — and then it is a late
        // stamp, cleared by the next `recv` or send and never used.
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
                while let Some(stamp) = read_tx_stamp(
                    self.event.as_raw_fd(),
                    &mut self.cbuf,
                    self.quality,
                    self.stamp_epoch_ns,
                )? {
                    match stamp_for(stamp.id, id, self.tx_keyed) {
                        StampFor::Earlier => {
                            self.late_tx_stamps += 1;
                            continue;
                        }
                        StampFor::ThisResynced(key) => self.tx_next_id = key.wrapping_add(1),
                        StampFor::This => {}
                    }
                    if let Some(ts_ns) = stamp.ts_ns {
                        return Ok(Some(ts_ns));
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
    cbuf: &mut ControlBuf,
    quality: TimestampQuality,
    stamp_epoch_ns: i64,
) -> io::Result<Option<Received>> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: `msghdr` is plain data; every field is set before use.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.0.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.0.len();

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
                if let Some(stamped) = chosen_stamp(&stamps, quality, stamp_epoch_ns) {
                    ts_ns = stamped;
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
        // The stamp is the PHC or `CLOCK_REALTIME`, the read
        // `CLOCK_MONOTONIC`: their difference is not a lag.
        read_lag_ns: None,
    }))
}

/// The one stamp of the three this run claims to be using, rebased on the
/// epoch captured at open. `None` when that one is empty.
fn chosen_stamp(
    stamps: &ScmTimestamping,
    quality: TimestampQuality,
    stamp_epoch_ns: i64,
) -> Option<f64> {
    // ts[2] is the raw NIC clock; ts[0] the kernel's software stamp. Take
    // only the one this run claims to be using — silently falling back
    // would mix two clock domains in one servo, which is worse than
    // having no sample.
    let chosen = match quality {
        TimestampQuality::Hardware => stamps.ts[2],
        TimestampQuality::Software => stamps.ts[0],
    };
    if chosen.tv_sec == 0 && chosen.tv_nsec == 0 {
        return None;
    }
    // Rebased on the epoch captured at open, in integer nanoseconds before
    // it ever becomes an `f64`. A PHC reads out near 1.8e18, where `f64`
    // steps in 256 ns — and 256 ns of quantisation underneath a
    // sub-microsecond claim would be the claim.
    let absolute = chosen.tv_sec * 1_000_000_000 + chosen.tv_nsec;
    Some((absolute - stamp_epoch_ns) as f64)
}

/// A transmit timestamp, read back off a socket's error queue.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TxStamp {
    /// The send it stamps, by `SOF_TIMESTAMPING_OPT_ID`'s key. `None` when
    /// the kernel attached no key.
    id: Option<u32>,
    /// The stamp in this socket's domain, when it carried the one asked
    /// for.
    ts_ns: Option<f64>,
}

/// One entry off `fd`'s error queue. `Ok(None)` is an empty queue.
fn read_tx_stamp(
    fd: i32,
    cbuf: &mut ControlBuf,
    quality: TimestampQuality,
    stamp_epoch_ns: i64,
) -> io::Result<Option<TxStamp>> {
    // `SOF_TIMESTAMPING_OPT_TSONLY`: the entry carries no payload, only
    // control messages, so a few bytes of buffer is plenty.
    let mut scratch = [0u8; 64];
    let mut iov = libc::iovec {
        iov_base: scratch.as_mut_ptr() as *mut libc::c_void,
        iov_len: scratch.len(),
    };
    // SAFETY: `msghdr` is plain data; every field is set before use.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.0.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.0.len();

    // SAFETY: `msg` points at a live iovec and control buffer of the
    // lengths recorded in it; the kernel writes no more than those.
    let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_ERRQUEUE | libc::MSG_DONTWAIT) };
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(None),
            _ => Err(err),
        };
    }

    let mut stamp = TxStamp {
        id: None,
        ts_ns: None,
    };
    // SAFETY: the CMSG walk uses the kernel's own macros over the control
    // buffer it just filled; each payload is copied out by value.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let (level, kind) = ((*cmsg).cmsg_level, (*cmsg).cmsg_type);
            if level == libc::SOL_SOCKET && kind == libc::SCM_TIMESTAMPING {
                let mut stamps: ScmTimestamping = std::mem::zeroed();
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    &mut stamps as *mut ScmTimestamping as *mut u8,
                    std::mem::size_of::<ScmTimestamping>(),
                );
                stamp.ts_ns = chosen_stamp(&stamps, quality, stamp_epoch_ns);
            } else if level == libc::IPPROTO_IP && kind == libc::IP_RECVERR {
                let mut err: libc::sock_extended_err = std::mem::zeroed();
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    &mut err as *mut libc::sock_extended_err as *mut u8,
                    std::mem::size_of::<libc::sock_extended_err>(),
                );
                if err.ee_origin == SO_EE_ORIGIN_TIMESTAMPING {
                    stamp.id = Some(err.ee_data);
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok(Some(stamp))
}

/// Whose transmit stamp this is, against the send being waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StampFor {
    /// The send being waited for — or the socket has no keys, and a queue
    /// cleared before the send leaves nothing else it could be.
    This,
    /// A later key than expected. Nothing was sent after the send being
    /// waited for, so it is that send's, and the count is behind — a
    /// kernel that spent a key on a send that failed. Carries the key to
    /// count on from.
    ThisResynced(u32),
    /// An earlier send's, arriving late. Never this send's `t3`.
    Earlier,
}

fn stamp_for(key: Option<u32>, expected: u32, keyed: bool) -> StampFor {
    match key {
        Some(key) if keyed => match key.wrapping_sub(expected) as i32 {
            0 => StampFor::This,
            ahead if ahead > 0 => StampFor::ThisResynced(key),
            _ => StampFor::Earlier,
        },
        _ => StampFor::This,
    }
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
///
/// The flag says whether the kernel accepted `SOF_TIMESTAMPING_OPT_ID`,
/// which keys each transmit stamp to its send.
fn open_listener(
    port: u16,
    groups: &[Ipv4Addr],
    interface: Ipv4Addr,
    quality: TimestampQuality,
) -> io::Result<(OwnedFd, bool)> {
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
    let keyed = enable_timestamping(fd, flags)?;
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, 1 << 20)?;
    // SAFETY: `fcntl` with `F_GETFL`/`F_SETFL` takes an int flag argument.
    let cur = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    // SAFETY: as above; `cur` is the value just read back.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, cur | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((owned, keyed))
}

/// Turns on `flags`, keyed with `SOF_TIMESTAMPING_OPT_ID` where the kernel
/// allows it. Returns whether it did.
///
/// A key per send is what ties a transmit stamp to the Delay_Req it
/// belongs to. Every kernel this project runs on has had it since 3.17;
/// the fallback is for one that does not, and only loses the check.
fn enable_timestamping(fd: i32, flags: u32) -> io::Result<bool> {
    let keyed = flags | SOF_TIMESTAMPING_OPT_ID;
    match set_int_opt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMPING, keyed as i32) {
        Ok(()) => Ok(true),
        Err(_) => {
            set_int_opt(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMPING, flags as i32)?;
            Ok(false)
        }
    }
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

    /// Whose stamp is whose, with and without keys.
    #[test]
    fn a_transmit_stamp_is_only_taken_for_its_own_send() {
        assert_eq!(stamp_for(Some(7), 7, true), StampFor::This);
        assert_eq!(stamp_for(Some(6), 7, true), StampFor::Earlier);
        // Across the wrap: key u32::MAX is the send before key 0.
        assert_eq!(stamp_for(Some(u32::MAX), 0, true), StampFor::Earlier);
        // Ahead of the count: nothing was sent after this send, so it is
        // this one's and the count catches up.
        assert_eq!(stamp_for(Some(9), 7, true), StampFor::ThisResynced(9));
        // No keys: the queue was cleared before the send, so take it.
        assert_eq!(stamp_for(None, 7, true), StampFor::This);
        assert_eq!(stamp_for(Some(3), 7, false), StampFor::This);
    }

    fn poll_one(fd: i32, timeout_ms: i32) -> (i32, i16) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live `pollfd`, count 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        (rc, pfd.revents)
    }

    /// PTP-08 on the real kernel: a socket whose only news is a transmit
    /// stamp polls ready for `POLLIN` and has nothing to read — the
    /// the-brain spin's condition — and reading the error queue is what
    /// puts it back to sleep. Software stamps on loopback, so it needs no
    /// NIC and no privilege; the keys are the ones hardware stamps carry.
    #[test]
    fn a_socket_readable_only_through_its_error_queue_sleeps_once_drained() {
        use std::net::UdpSocket;

        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.set_nonblocking(true).unwrap();
        let fd = tx.as_raw_fd();
        let keyed = enable_timestamping(
            fd,
            SOF_TIMESTAMPING_TX_SOFTWARE | SOF_TIMESTAMPING_SOFTWARE | SOF_TIMESTAMPING_OPT_TSONLY,
        )
        .unwrap();
        assert!(keyed, "this kernel refused SOF_TIMESTAMPING_OPT_ID");

        let mut cbuf = ControlBuf::new();
        for send in 0..2u32 {
            tx.send_to(b"delay_req", rx.local_addr().unwrap()).unwrap();
            // Ready for POLLIN, because of POLLERR alone...
            let (rc, revents) = poll_one(fd, 200);
            assert_eq!(rc, 1, "send {send}: the stamp never arrived");
            assert_eq!(revents & libc::POLLERR, libc::POLLERR);
            assert_eq!(revents & libc::POLLIN, 0);
            // ...and a plain read finds nothing, as often as it is asked.
            let mut buf = [0u8; 64];
            for _ in 0..3 {
                let err = tx.recv_from(&mut buf).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
                assert_eq!(poll_one(fd, 0).0, 1, "still ready: this is the spin");
            }
            // The error queue holds this send's stamp, keyed to it.
            let stamp = read_tx_stamp(fd, &mut cbuf, TimestampQuality::Software, 0)
                .unwrap()
                .expect("a stamp on the error queue");
            assert_eq!(stamp.id, Some(send));
            assert!(stamp.ts_ns.is_some_and(|ns| ns > 0.0), "{stamp:?}");
            // Drained, it sleeps.
            assert_eq!(
                read_tx_stamp(fd, &mut cbuf, TimestampQuality::Software, 0).unwrap(),
                None
            );
            assert_eq!(poll_one(fd, 0).0, 0, "drained, and still ready");
        }
    }
}
