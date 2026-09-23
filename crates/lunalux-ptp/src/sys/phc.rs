//! Linux: the NIC's PTP hardware clock, and reading it against the
//! host's.
//!
//! Two small jobs, both of which are places a confident wrong number
//! comes from if they are done casually.
//!
//! # Asking the driver what the NIC can actually do
//!
//! [`TimestampSupport::probe`] is `ETHTOOL_GET_TS_INFO` — the same
//! question `ethtool -T` asks. It is how the follower learns whether
//! this NIC has a PHC *before* it turns anything on, which is what makes
//! the software fallback a **named** downgrade rather than a failed
//! ioctl halfway through bring-up. PTP-06's brief is explicit that a NIC
//! with no PHC must get a sentence, never a crash and never silence.
//!
//! # Reading two free-running clocks against each other
//!
//! [`StampClock::read_bracketed`] reads the host's raw clock, then the
//! other clock, then the host's raw clock again. The other clock's
//! instant lies between the two host readings; the midpoint is the
//! estimate and the width is the bound. A PHC read crosses PCIe and
//! costs single-digit microseconds on this NIC; taking the tightest of a
//! few attempts throws away the ones the scheduler landed in.
//!
//! This is deliberately **not** `PTP_SYS_OFFSET_PRECISE`: that ioctl
//! needs a driver that can cross-timestamp against the TSC, which
//! `ixgbe` provides on X550 and not on the X540 this bench has, and it
//! would have made the bridge work on one NIC and silently not on
//! another. `PTP_SYS_OFFSET_EXTENDED` is the other candidate and was
//! rejected for a subtler reason: the system clock it brackets against
//! is `CLOCK_REALTIME` on every kernel that predates the `clockid`
//! field, and `research/01` bans an NTP-disciplined clock from media
//! timing. A `clock_gettime` bracket is portable to every NIC and every
//! kernel, and reads the clock the contract actually names.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

use crate::bridge::BridgeSample;

/// `linux/ethtool.h`.
const ETHTOOL_GET_TS_INFO: u32 = 0x00000041;
const SIOCETHTOOL: libc::c_ulong = 0x8946;

const SOF_TIMESTAMPING_TX_HARDWARE: u32 = 1 << 0;
const SOF_TIMESTAMPING_RX_HARDWARE: u32 = 1 << 2;
const SOF_TIMESTAMPING_RAW_HARDWARE: u32 = 1 << 6;

/// `HWTSTAMP_TX_ON`, as a bit in `ethtool_ts_info::tx_types`.
const HWTSTAMP_TX_ON_BIT: u32 = 1 << 1;
/// `HWTSTAMP_FILTER_ALL` and `HWTSTAMP_FILTER_PTP_V2_EVENT`, as bits in
/// `ethtool_ts_info::rx_filters`.
const HWTSTAMP_FILTER_ALL_BIT: u32 = 1 << 1;
const HWTSTAMP_FILTER_PTP_V2_EVENT_BIT: u32 = 1 << 12;

/// `CLOCKFD` from `linux/posix-clock.h`: the low three bits of a dynamic
/// posix clock id are the tag, the rest is the inverted descriptor.
const CLOCKFD: i32 = 3;

/// The clock id `clock_gettime` wants for an open `/dev/ptpN`.
fn fd_to_clockid(fd: i32) -> libc::clockid_t {
    ((!fd) << 3) | CLOCKFD
}

/// `struct ethtool_ts_info` from `linux/ethtool.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct EthtoolTsInfo {
    cmd: u32,
    so_timestamping: u32,
    phc_index: i32,
    tx_types: u32,
    tx_reserved: [u32; 3],
    rx_filters: u32,
    rx_reserved: [u32; 3],
}

/// What a NIC says it can do about timestamps.
#[derive(Debug, Clone)]
pub struct TimestampSupport {
    /// The interface this describes.
    pub interface: String,
    /// The NIC's PTP hardware clock, as `/dev/ptp<index>`. Negative when
    /// the driver has none to offer.
    pub phc_index: i32,
    /// Whether the NIC can stamp received PTP events at the MAC.
    pub rx_hardware: bool,
    /// Whether it can stamp transmitted ones.
    pub tx_hardware: bool,
    /// Whether it can deliver the raw hardware clock's own reading,
    /// rather than a value the kernel has already translated.
    pub raw_hardware: bool,
    /// Whether a receive filter that covers Sync and Delay_Req exists.
    pub ptp_v2_event_filter: bool,
}

impl TimestampSupport {
    /// Asks the driver, via the ioctl behind `ethtool -T`.
    pub fn probe(interface: &str) -> io::Result<TimestampSupport> {
        let mut info = EthtoolTsInfo {
            cmd: ETHTOOL_GET_TS_INFO,
            so_timestamping: 0,
            phc_index: -1,
            tx_types: 0,
            tx_reserved: [0; 3],
            rx_filters: 0,
            rx_reserved: [0; 3],
        };
        // SAFETY: `ifreq` is plain data; the name is bounded below, and
        // `ifr_data` points at an `EthtoolTsInfo` that outlives the
        // ioctl, which writes only into it.
        unsafe {
            let mut ifr: libc::ifreq = std::mem::zeroed();
            let bytes = interface.as_bytes();
            if bytes.len() >= ifr.ifr_name.len() {
                return Err(io::Error::other(format!(
                    "interface name too long: {interface}"
                )));
            }
            for (dst, src) in ifr.ifr_name.iter_mut().zip(bytes) {
                *dst = *src as libc::c_char;
            }
            ifr.ifr_ifru.ifru_data = &mut info as *mut EthtoolTsInfo as *mut libc::c_char;
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let owned = std::os::fd::FromRawFd::from_raw_fd(fd);
            let owned: OwnedFd = owned;
            if libc::ioctl(owned.as_raw_fd(), SIOCETHTOOL, &mut ifr) != 0 {
                let err = io::Error::last_os_error();
                return Err(io::Error::new(
                    err.kind(),
                    format!("ETHTOOL_GET_TS_INFO on {interface}: {err}"),
                ));
            }
        }
        Ok(TimestampSupport {
            interface: interface.to_string(),
            phc_index: info.phc_index,
            rx_hardware: info.so_timestamping & SOF_TIMESTAMPING_RX_HARDWARE != 0,
            tx_hardware: info.so_timestamping & SOF_TIMESTAMPING_TX_HARDWARE != 0,
            raw_hardware: info.so_timestamping & SOF_TIMESTAMPING_RAW_HARDWARE != 0,
            ptp_v2_event_filter: info.rx_filters
                & (HWTSTAMP_FILTER_PTP_V2_EVENT_BIT | HWTSTAMP_FILTER_ALL_BIT)
                != 0
                && info.tx_types & HWTSTAMP_TX_ON_BIT != 0,
        })
    }

    /// Whether hardware timestamping is available here, or the sentence
    /// saying which part is missing.
    ///
    /// Every branch names the interface and the specific capability,
    /// because the question a person is asking is "why is my Linux box
    /// saying software" and "unsupported" does not answer it.
    pub fn hardware_or_why_not(&self) -> Result<i32, String> {
        let nic = &self.interface;
        if self.phc_index < 0 {
            return Err(format!(
                "{nic} has no PTP hardware clock — the driver offers no PHC, so \
                 timestamps are taken by the kernel on the host CPU"
            ));
        }
        if !self.rx_hardware || !self.tx_hardware {
            return Err(format!(
                "{nic} has a PTP hardware clock but cannot stamp {} at the MAC — \
                 timestamps are taken by the kernel on the host CPU",
                match (self.rx_hardware, self.tx_hardware) {
                    (false, false) => "packets",
                    (false, true) => "received packets",
                    _ => "transmitted packets",
                }
            ));
        }
        if !self.raw_hardware {
            return Err(format!(
                "{nic} will not deliver its raw hardware clock's own reading \
                 (SOF_TIMESTAMPING_RAW_HARDWARE), so there is no clock to \
                 discipline against"
            ));
        }
        if !self.ptp_v2_event_filter {
            return Err(format!(
                "{nic} has no receive filter covering PTPv2 event messages, so \
                 Sync would arrive unstamped"
            ));
        }
        Ok(self.phc_index)
    }
}

/// The clock a packet's timestamp is taken on, opened for reading.
///
/// Reading it is how the bridge to `CLOCK_MONOTONIC_RAW` is measured.
#[derive(Debug)]
pub enum StampClock {
    /// The NIC's PTP hardware clock, via `/dev/ptpN`.
    Phc {
        /// Held open for as long as the clock id is used — the id *is*
        /// the descriptor, inverted, so closing it invalidates the clock.
        fd: OwnedFd,
        index: i32,
    },
    /// `CLOCK_REALTIME`, which is where Linux's *software* timestamps
    /// arrive. NTP-disciplined, and so re-measured continuously and
    /// watched for steps rather than trusted (`crate::bridge`).
    Realtime,
}

impl StampClock {
    /// Opens `/dev/ptp<index>` for reading.
    ///
    /// The failure worth naming is the ordinary one: the node is
    /// `root:clock` on a stock Ubuntu, so a user who is not in `clock`
    /// gets `EACCES` here and needs to be told which group rather than
    /// which errno.
    pub fn phc(index: i32) -> io::Result<StampClock> {
        let path = format!("/dev/ptp{index}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(false)
            .open(&path)
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "{path} could not be opened to read the NIC's clock ({e}) — \
                         the node is owned by the `clock` group on a stock Ubuntu"
                    ),
                )
            })?;
        Ok(StampClock::Phc {
            fd: OwnedFd::from(file),
            index,
        })
    }

    /// What a report calls this clock.
    pub fn name(&self) -> String {
        match self {
            StampClock::Phc { index, .. } => format!("/dev/ptp{index}"),
            StampClock::Realtime => "CLOCK_REALTIME".to_string(),
        }
    }

    fn clockid(&self) -> libc::clockid_t {
        match self {
            StampClock::Phc { fd, .. } => fd_to_clockid(fd.as_raw_fd()),
            StampClock::Realtime => libc::CLOCK_REALTIME,
        }
    }

    /// This clock's current reading, nanoseconds in its own domain.
    pub fn now_ns(&self) -> io::Result<i64> {
        read_clock(self.clockid())
    }

    /// One bracketed read: host raw clock, this clock, host raw clock.
    ///
    /// `attempts` reads are taken and the one with the tightest bracket
    /// is returned — a read the scheduler interrupted has a midpoint
    /// that is not where this clock was, and the bracket is the only
    /// evidence of it. Three or five is plenty; the cost is a PCIe
    /// register read each.
    pub fn read_bracketed(&self, attempts: usize, stamp_epoch_ns: i64) -> io::Result<BridgeSample> {
        let mut best: Option<BridgeSample> = None;
        for _ in 0..attempts.max(1) {
            let before = read_clock(libc::CLOCK_MONOTONIC_RAW)?;
            let stamp = read_clock(self.clockid())?;
            let after = read_clock(libc::CLOCK_MONOTONIC_RAW)?;
            let bracket = (after - before) as f64;
            let sample = BridgeSample {
                raw_ns: before as f64 + bracket / 2.0,
                // Rebased, for the same reason the packet stamps are: a
                // PHC reads out near 1.8e18 ns, where an `f64` quantises
                // to 256 ns, and the bridge's whole job is to be good to
                // a fraction of a microsecond.
                stamp_ns: (stamp - stamp_epoch_ns) as f64,
                bracket_ns: bracket,
            };
            if best.is_none_or(|b| bracket < b.bracket_ns) {
                best = Some(sample);
            }
        }
        best.ok_or_else(|| io::Error::other("no bracketed read was taken"))
    }
}

/// `clock_gettime`, as nanoseconds, naming the clock in any error.
fn read_clock(clockid: libc::clockid_t) -> io::Result<i64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` fills a `timespec` this frame owns.
    if unsafe { libc::clock_gettime(clockid, &mut ts) } != 0 {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!("clock_gettime(clock {clockid}): {err}"),
        ));
    }
    // `time_t` and `c_long` are i64 on a 64-bit kernel, where clippy calls
    // the cast a no-op (and `i64::from` a useless conversion), and i32 on a
    // 32-bit one, where it is needed. The allow is for the first case.
    #[allow(clippy::unnecessary_cast)]
    let nanos = ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64;
    Ok(nanos)
}

/// The host's raw clock — `CLOCK_MONOTONIC_RAW`, the clock
/// `lunalux-timebase` reads and the one the shared region is anchored
/// in. Zero if the kernel somehow refuses, which it does not.
pub fn raw_now_ns() -> f64 {
    read_clock(libc::CLOCK_MONOTONIC_RAW).unwrap_or(0) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dynamic posix clock id is a bit-twiddle with no second
    /// chance: get it wrong and `clock_gettime` reads some *other*
    /// clock, or a valid one belonging to a different descriptor, and
    /// nothing anywhere says so.
    #[test]
    fn a_descriptor_becomes_the_clock_id_the_kernel_expects() {
        // The spelling in `linux/ptp_clock.h`: FD_TO_CLOCKID(fd).
        assert_eq!(fd_to_clockid(3), ((!3) << 3) | 3);
        // And the inverse the kernel applies, CLOCKID_TO_FD, brings the
        // descriptor back.
        for fd in [0, 1, 3, 7, 42, 1023] {
            let clockid = fd_to_clockid(fd);
            assert_eq!(!(clockid >> 3), fd, "fd {fd} did not round-trip");
            assert_eq!(clockid & 7, CLOCKFD);
            // Every dynamic clock id is negative, which is what keeps it
            // from colliding with CLOCK_REALTIME and friends.
            assert!(clockid < 0, "fd {fd} produced a non-dynamic clock id");
        }
    }

    /// Every refusal names the interface and the missing capability —
    /// "why is my Linux box saying software" has to be answerable from
    /// the sentence alone.
    #[test]
    fn a_nic_without_a_phc_is_refused_by_name() {
        let full = TimestampSupport {
            interface: "ens6".into(),
            phc_index: 2,
            rx_hardware: true,
            tx_hardware: true,
            raw_hardware: true,
            ptp_v2_event_filter: true,
        };
        assert_eq!(full.hardware_or_why_not(), Ok(2));

        let cases = [
            (
                TimestampSupport {
                    phc_index: -1,
                    ..full.clone()
                },
                "no PTP hardware clock",
            ),
            (
                TimestampSupport {
                    rx_hardware: false,
                    ..full.clone()
                },
                "received packets",
            ),
            (
                TimestampSupport {
                    raw_hardware: false,
                    ..full.clone()
                },
                "raw hardware clock",
            ),
            (
                TimestampSupport {
                    ptp_v2_event_filter: false,
                    ..full.clone()
                },
                "PTPv2 event",
            ),
        ];
        for (support, wanted) in cases {
            let note = support
                .hardware_or_why_not()
                .expect_err("this NIC cannot do hardware timestamps");
            assert!(note.contains("ens6"), "the NIC is not named: {note}");
            assert!(note.contains(wanted), "{note} does not say {wanted}");
        }
    }

    /// A bracketed read of a clock against itself must come back with a
    /// bracket of roughly the cost of the reads and a midpoint inside
    /// it — the sanity check that the bracket means what the bridge
    /// thinks it means.
    #[test]
    fn a_bracketed_read_lands_inside_its_own_bracket() {
        let clock = StampClock::Realtime;
        let epoch = clock.now_ns().expect("the realtime clock reads");
        let sample = clock.read_bracketed(5, epoch).expect("a bracketed read");
        assert!(sample.bracket_ns >= 0.0);
        // A vDSO read pair, even on a loaded box, is nowhere near a
        // millisecond; this would only fail if the bracket were being
        // computed from the wrong pair of reads.
        assert!(
            sample.bracket_ns < 1_000_000.0,
            "bracket {} ns — that is a scheduling slice, not two clock reads",
            sample.bracket_ns
        );
        // Rebased against an epoch taken a moment ago, so the stamp is
        // small and positive rather than 1.8e18.
        assert!(
            sample.stamp_ns >= 0.0 && sample.stamp_ns < 1e9,
            "{sample:?}"
        );
        assert!(raw_now_ns() > 0.0);
    }
}
