//! `recvmsg` + control data: the honest version of "how big was that
//! datagram, and when did the kernel see it."
//!
//! Two things live here instead of in `rx.rs`: the platform receive-
//! timestamp option (Darwin's `SO_TIMESTAMP_MONOTONIC`; nothing else this
//! crate targets has a monotonic-domain kernel stamp available without much
//! deeper plumbing — see [`Received`]'s docs) and the `recvmsg(2)` call
//! itself, since decoding `MSG_TRUNC` and control messages needs the raw
//! `msghdr` shape `std::net::UdpSocket` does not expose.

use std::io;
use std::os::fd::RawFd;

/// Room for one control message. `SCM_TIMESTAMP_MONOTONIC` carries a bare
/// `uint64_t` — the only control message this crate ever asks for — so this
/// is sized with generous headroom over `CMSG_SPACE(size_of::<u64>())`
/// rather than computed exactly, which varies by platform.
pub(crate) const CONTROL_BUF_LEN: usize = 64;

/// One `recvmsg(2)` result: what `recv_from` could tell us, plus the two
/// things it could not.
pub(crate) struct Received {
    /// The datagram's real length. Equal to the bytes written into `buf`
    /// unless `truncated` is set, in which case this is the *original*
    /// datagram size (recvmsg's documented behaviour) and may exceed
    /// `buf.len()` — the caller must not index `buf` with it in that case.
    pub len: usize,
    /// `MSG_TRUNC` was set: the datagram did not fit `buf` and the kernel
    /// discarded the overflow. Exact, unlike the old "filled the buffer
    /// exactly" guess — packet-model.md rule 3 says this is a drop, not a
    /// delivered-but-flagged packet, because the payload lunalux-net would
    /// hand upward is incomplete.
    pub truncated: bool,
    /// The kernel receive timestamp, if the platform delivered one for this
    /// datagram: nanoseconds in the same raw clock domain
    /// [`lunalux_timebase::TimeBase::raw_clock_ns`] reads from, ready to
    /// hand straight to [`lunalux_timebase::TimeBase::media_time_from_raw_ns`].
    ///
    /// Darwin: `SCM_TIMESTAMP_MONOTONIC`, a bare `mach_absolute_time` tick
    /// count, scaled here by the same `mach_timebase_info` ratio
    /// `lunalux-timebase` uses internally (duplicated rather than shared —
    /// four `extern` declarations of stable ABI is not enough duplication
    /// to justify coupling this crate to `lunalux-timebase`'s private `sys`
    /// module, the same call `lunalux-timelab`'s `ffi.rs` makes).
    ///
    /// Always `None` elsewhere. Linux's nearest equivalent, `SO_TIMESTAMPNS`
    /// / `SCM_TIMESTAMPNS`, is `CLOCK_REALTIME`-based by default — the same
    /// NTP-disciplined hazard `lunalux-timebase`'s crate docs warn about,
    /// not a fix for it — and reaching a monotonic-domain stamp there needs
    /// `SO_TIMESTAMPING`'s `scm_timestamping` struct and flag negotiation,
    /// a materially bigger feature. Documented seam, not an oversight: see
    /// the M2-04 SESSION-NOTES. The RX path's fallback (a post-`recv` clock
    /// read, counted via `rx_time_fallbacks`) covers Linux unconditionally.
    pub kernel_stamp_ns: Option<u64>,
}

/// Ask the kernel for this platform's best receive-timestamp option, if it
/// has one. Best-effort and silent on failure: every packet on this socket
/// simply takes the fallback path, which is still correct, just later.
pub(crate) fn enable_kernel_timestamps(_fd: RawFd) {
    #[cfg(target_os = "macos")]
    {
        let value: libc::c_int = 1;
        // SAFETY: `value` is a live `c_int` for the duration of the call;
        // `setsockopt` reads exactly `size_of::<c_int>()` bytes through the
        // pointer we give it and nothing else.
        unsafe {
            libc::setsockopt(
                _fd,
                libc::SOL_SOCKET,
                libc::SO_TIMESTAMP_MONOTONIC,
                &value as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// `recvmsg(2)` into `buf`, with `cbuf` as scratch control-message space.
/// Mirrors `UdpSocket::recv_from`'s blocking behaviour (the socket is
/// non-blocking, so this returns `Err` of kind `WouldBlock` when nothing is
/// queued) but decodes `MSG_TRUNC` and, on Darwin, the kernel timestamp.
///
/// The source address is never requested (`msg_name` stays null): SSM/ASM
/// filtering is the kernel's job, and nothing in this crate has ever used
/// the sender's address after the fact.
pub(crate) fn recv(fd: RawFd, buf: &mut [u8], cbuf: &mut [u8]) -> io::Result<Received> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: zeroing is the documented way to initialize a `msghdr` before
    // filling in the fields that matter; it carries no invariants beyond
    // those fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len() as _;

    // SAFETY: `msg` describes exactly one iovec pointing at `buf` and a
    // control area of exactly `cbuf.len()` bytes; both outlive the call and
    // the kernel writes no more than either bound allows.
    let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(Received {
        len: n as usize,
        truncated: msg.msg_flags & libc::MSG_TRUNC != 0,
        kernel_stamp_ns: kernel_stamp_ns(&msg),
    })
}

/// Darwin: pull `SCM_TIMESTAMP_MONOTONIC` out of the control data `recvmsg`
/// just filled in, if present. Elsewhere, no platform this crate targets
/// has an equivalent control message enabled (see [`Received`]'s docs), so
/// there is nothing to walk.
#[cfg(target_os = "macos")]
fn kernel_stamp_ns(msg: &libc::msghdr) -> Option<u64> {
    // SAFETY: the CMSG_* macros walk exactly the `msg_controllen` bytes the
    // kernel reported writing into `cbuf`; the payload is read unaligned
    // because control-message data has no alignment guarantee.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET
                && (*cmsg).cmsg_type == darwin::SCM_TIMESTAMP_MONOTONIC
            {
                let ticks: u64 = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const u64);
                return Some(darwin::ticks_to_ns(ticks));
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn kernel_stamp_ns(_msg: &libc::msghdr) -> Option<u64> {
    None
}

/// The Darwin symbols `libc` does not expose, plus the tick→ns scaling
/// `SCM_TIMESTAMP_MONOTONIC` needs to be usable at all.
#[cfg(target_os = "macos")]
mod darwin {
    use std::sync::OnceLock;

    /// `SCM_TIMESTAMP_MONOTONIC` — `<sys/socket.h>`, Darwin only. `libc`
    /// exposes the `SO_TIMESTAMP_MONOTONIC` socket option (used directly
    /// above) but not the control-message type it produces.
    pub(super) const SCM_TIMESTAMP_MONOTONIC: libc::c_int = 0x04;

    /// `struct mach_timebase_info` — `<mach/mach_time.h>`.
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    extern "C" {
        /// `mach_timebase_info(3)` — the tick-to-nanosecond ratio for this
        /// machine. A fixed hardware property, queried once and cached.
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }

    fn timebase_info() -> MachTimebaseInfo {
        static INFO: OnceLock<MachTimebaseInfo> = OnceLock::new();
        *INFO.get_or_init(|| {
            let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: `info` is a valid, uniquely-owned destination for the
            // duration of this call; `mach_timebase_info` only writes
            // through the pointer it is given.
            unsafe {
                mach_timebase_info(&mut info);
            }
            info
        })
    }

    /// `ticks * numer / denom`, widened to `u128` so the multiply cannot
    /// overflow — see `lunalux_timebase::sys::darwin::scale_ticks`, which
    /// this mirrors exactly (same reasoning, independently duplicated per
    /// this module's doc comment).
    pub(super) fn ticks_to_ns(ticks: u64) -> u64 {
        let info = timebase_info();
        if info.denom == 0 {
            return ticks;
        }
        ((ticks as u128) * (info.numer as u128) / (info.denom as u128)) as u64
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ticks_to_ns_is_in_the_right_ballpark() {
            // Apple Silicon's ratio is 125/3 (~41.67 ns/tick, TR-01). A
            // wildly different result means the FFI or the arithmetic is
            // broken, not that the hardware differs.
            let ns = ticks_to_ns(1_000_000);
            assert!(
                (10_000_000..200_000_000).contains(&ns),
                "1e6 ticks scaled to {ns} ns, expected tens of ms"
            );
        }
    }
}
