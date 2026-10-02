//! `recvmsg` + control data: the honest version of "how big was that
//! datagram, and when did the kernel see it."
//!
//! Three things live here instead of in `rx.rs`: the platform receive-
//! timestamp option (Darwin's `SO_TIMESTAMP_MONOTONIC`; nothing else this
//! crate targets has a monotonic-domain kernel stamp available without much
//! deeper plumbing — see [`Received`]'s docs), the `recvmsg(2)` call itself
//! (decoding `MSG_TRUNC` and control messages needs the raw `msghdr` shape
//! `std::net::UdpSocket` does not expose), and [`RecvBatch`] — the seam
//! that turns N datagrams into one syscall where the platform has a way.
//!
//! # What one "syscall" means
//!
//! Every syscall figure this project prints — `datagrams_per_syscall` on
//! the send side, `datagrams_per_read` on the receive side — counts **one
//! per call into the kernel**, and this module is the only place that can
//! make that true. A caller increments its counter once per
//! [`RecvBatch::recv`] or [`SendBatch::send`], so the number is honest
//! exactly to the extent that one of those really is one trip into the
//! kernel.
//!
//! On both platforms this crate targets, it is:
//!
//! | | one batch is | ceiling |
//! |---|---|---|
//! | Darwin | one `recvmsg_x` / `sendmsg_x` | [`RECV_BATCH`] / [`SEND_BATCH`] |
//! | Linux | one `recvmmsg` / `sendmmsg` | the same |
//! | anywhere else | a loop of `recvmsg` / `send` | **1** |
//!
//! The third row is the trap, and LX-02 is the bug it caused: until then
//! the non-Darwin arm was a loop of `count` individual syscalls that the
//! caller still counted as *one*, so Linux reported up to 64 datagrams per
//! syscall where the platform truth was 1, and every Linux CPU-per-packet
//! figure was under-reported by the same factor. A platform that cannot
//! batch must therefore leave [`RecvBatch::is_batched`] /
//! [`SendBatch::is_batched`] false, and a reader comparing two machines
//! must read the figure against the path that was **in force** — which is
//! why both are runtime answers and why
//! [`ReceivePath`](crate::ReceivePath) / [`SendPath`](crate::SendPath)
//! name the actual syscall rather than the platform.

use std::io;
use std::os::fd::RawFd;

/// Room for one control message. `SCM_TIMESTAMP_MONOTONIC` carries a bare
/// `uint64_t` — the only control message this crate ever asks for — so this
/// is sized with generous headroom over `CMSG_SPACE(size_of::<u64>())`
/// rather than computed exactly, which varies by platform.
pub(crate) const CONTROL_BUF_LEN: usize = 64;

/// One `recvmsg(2)` result: what `recv_from` could tell us, plus the two
/// things it could not.
#[derive(Debug, Clone, Copy)]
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

/// The same walk, entered from a bare control-data pointer and length —
/// which is all [`RecvBatch`] has, since `recvmsg_x` reports per-message
/// control data in a `msghdr_x` rather than a `msghdr`.
#[cfg(target_os = "macos")]
fn kernel_stamp_ns_from(control: *const libc::c_void, controllen: libc::socklen_t) -> Option<u64> {
    if control.is_null() || controllen == 0 {
        return None;
    }
    // SAFETY: zeroing is the documented way to initialize a `msghdr`; only
    // the two control fields are read by the CMSG_* macros below, and they
    // are set to the caller's own live control area and the length the
    // kernel reported writing into it.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_control = control as *mut libc::c_void;
    msg.msg_controllen = controllen as _;
    kernel_stamp_ns(&msg)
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

    /// `THREAD_TIME_CONSTRAINT_POLICY` — `<mach/thread_policy.h>`. `libc`
    /// provides the matching [`libc::thread_time_constraint_policy`] struct
    /// but not the flavor id.
    pub(super) const THREAD_TIME_CONSTRAINT_POLICY: libc::thread_policy_flavor_t = 2;

    /// `THREAD_TIME_CONSTRAINT_POLICY_COUNT` — `<mach/thread_policy.h>`:
    /// the struct's four 32-bit fields.
    pub(super) const THREAD_TIME_CONSTRAINT_POLICY_COUNT: libc::mach_msg_type_number_t = 4;

    extern "C" {
        /// `mach_timebase_info(3)` — the tick-to-nanosecond ratio for this
        /// machine. A fixed hardware property, queried once and cached.
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;

        /// `mach_absolute_time(3)` — the raw tick counter, and the domain
        /// [`mach_wait_until`] deadlines are expressed in. ADR 0008
        /// clause 5: timing-sensitive threads read raw clocks only, never
        /// Darwin's NTP-disciplined `CLOCK_MONOTONIC`.
        pub(super) fn mach_absolute_time() -> u64;

        /// `mach_wait_until(2)` — block until `deadline`, in
        /// `mach_absolute_time` units. The only macOS wait that takes an
        /// *absolute* deadline rather than a relative duration, which is
        /// what a paced sender needs: relative sleeps accumulate every
        /// wakeup's overshoot into permanent lateness (research/01).
        pub(super) fn mach_wait_until(deadline: u64) -> libc::kern_return_t;

        /// `mach_thread_self(3)` — a send right to the calling thread's
        /// port. The caller owns the right and must deallocate it.
        pub(super) fn mach_thread_self() -> libc::mach_port_t;

        /// `mach_task_self(3)` — the calling task's port.
        pub(super) fn mach_task_self() -> libc::mach_port_t;

        /// `mach_port_deallocate(3)` — release a right acquired above.
        pub(super) fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;

        /// `thread_info(2)` — ask the kernel what one thread has done.
        /// `libc` exposes neither this nor `thread_basic_info`.
        pub(super) fn thread_info(
            target: libc::mach_port_t,
            flavor: libc::thread_flavor_t,
            info: *mut libc::integer_t,
            count: *mut libc::mach_msg_type_number_t,
        ) -> libc::kern_return_t;
    }

    /// `THREAD_BASIC_INFO` — `<mach/thread_info.h>`.
    pub(super) const THREAD_BASIC_INFO: libc::thread_flavor_t = 3;

    /// `THREAD_BASIC_INFO_COUNT`: `struct thread_basic_info` is two
    /// `time_value_t` (two `integer_t` each) followed by six `integer_t`.
    pub(super) const THREAD_BASIC_INFO_COUNT: libc::mach_msg_type_number_t = 10;

    /// `struct thread_basic_info` — `<mach/thread_info.h>`. Only the two
    /// times are read; the rest is named so the layout is checkable
    /// against the header rather than being a bare array of integers.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub(super) struct ThreadBasicInfo {
        pub user_time_sec: libc::integer_t,
        pub user_time_usec: libc::integer_t,
        pub system_time_sec: libc::integer_t,
        pub system_time_usec: libc::integer_t,
        pub cpu_usage: libc::integer_t,
        pub policy: libc::integer_t,
        pub run_state: libc::integer_t,
        pub flags: libc::integer_t,
        pub suspend_count: libc::integer_t,
        pub sleep_time: libc::integer_t,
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

    /// The inverse of [`ticks_to_ns`], for handing the kernel a
    /// reservation in the units `thread_policy_set` judges. Saturating at
    /// `u32::MAX` because that is the width of every field in
    /// `thread_time_constraint_policy`.
    pub(super) fn ns_to_ticks(ns: u64) -> u32 {
        let info = timebase_info();
        if info.numer == 0 {
            return ns.min(u32::MAX as u64) as u32;
        }
        let ticks = (ns as u128) * (info.denom as u128) / (info.numer as u128);
        ticks.min(u32::MAX as u128) as u32
    }

    /// [`ns_to_ticks`] without the `u32` saturation: the pacer's deadlines
    /// are full-width counter values, not the 32-bit fields of
    /// `thread_time_constraint_policy`.
    pub(super) fn ns_to_ticks_u64(ns: u64) -> u64 {
        let info = timebase_info();
        if info.numer == 0 {
            return ns;
        }
        (((ns as u128) * (info.denom as u128)) / (info.numer as u128)) as u64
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

/// Linux's batching syscalls, and the flags that say they are still there.
///
/// # Why they are the right answer, not a workaround
///
/// `recvmmsg(2)` and `sendmmsg(2)` are the Linux analogue of Darwin's
/// `recvmsg_x`/`sendmsg_x`: many datagrams per call, on ordinary datagram
/// sockets, with no new abstraction above them. The difference is that
/// these two are **documented, stable POSIX-adjacent Linux API** (glibc
/// wrappers over real syscalls, `recvmmsg` since 2.6.33 and `sendmmsg`
/// since 3.0) rather than the semi-private Darwin pair — so the risk
/// paragraphs [`darwin_batch`] and [`darwin_send_batch`] carry do not
/// apply here in the same way.
///
/// # The stand-down, kept anyway
///
/// Each direction still gets the same permanent fallback flag the Darwin
/// paths have. Not because the calls are expected to vanish, but because
/// this crate's rule is that a *degraded* path must be reportable rather
/// than fatal: a kernel or a seccomp policy that refuses `sendmmsg` costs
/// throughput and honestly says so (via [`SendBatch::is_batched`], which
/// [`SendPath`](crate::SendPath) is built from) instead of failing to
/// send. The flags are process-wide and set at most once, so the steady
/// state is one relaxed load per batch.
#[cfg(target_os = "linux")]
mod linux_mmsg {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Set once `recvmmsg` has proved absent.
    pub(super) static RECV_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    /// Set once `sendmmsg` has proved absent.
    pub(super) static SEND_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    /// Set once UDP segmentation offload (`UDP_SEGMENT`) has been refused
    /// (MV-22). Batches then go out one datagram a message, as before.
    pub(super) static GSO_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    /// Whether this errno is a refusal of `UDP_SEGMENT` itself: `EIO` is
    /// what a device without checksum offload answers, the others what a
    /// kernel without the option does.
    pub(super) fn is_gso_refused(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::EIO) | Some(libc::EINVAL) | Some(libc::ENOPROTOOPT) | Some(libc::EOPNOTSUPP)
        )
    }

    /// Whether the batching call is still the one in use.
    pub(super) fn in_use(flag: &AtomicBool) -> bool {
        !flag.load(Ordering::Relaxed)
    }

    /// Give up on the batching call for the life of the process.
    pub(super) fn stand_down(flag: &AtomicBool) {
        flag.store(true, Ordering::Relaxed);
    }

    /// Whether this errno means "this kernel does not have the call"
    /// rather than "not right now" — the same three the Darwin batch paths
    /// stand down on, for the same reason: they are the answers a missing
    /// or refused syscall gives, and none of them is a transient socket
    /// condition (`EAGAIN`, `ENOBUFS`, `ECONNREFUSED`) that the caller
    /// must still see.
    pub(super) fn is_missing(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
        )
    }
}

// =====================================================================
// Batched receive
// =====================================================================

/// Datagrams one [`RecvBatch`] asks for per syscall.
///
/// M2-06 measured the RX thread draining ~7 datagrams per `poll` at
/// 1080p60 rate, so most batches are far short of this; the cost of asking
/// for more than arrives is one `iovec` and one `msghdr_x`/`mmsghdr` slot
/// of scratch, which is why this is sized for the overload case rather
/// than the median.
pub(crate) const RECV_BATCH: usize = 64;

/// Preallocated scratch for receiving many datagrams per syscall.
///
/// One of these lives on the RX thread for its whole life. Nothing here
/// allocates after [`RecvBatch::new`] — the hot-path rule in
/// `conventions.md` — and the same three-call shape works on every
/// platform:
///
/// 1. [`RecvBatch::set_buffer`] for each slot that has a pool buffer,
/// 2. [`RecvBatch::recv`] once,
/// 3. [`RecvBatch::message`] for each datagram it reports.
///
/// Step 2 is **one syscall per batch on both platforms this crate
/// targets** — `recvmsg_x` on Darwin, `recvmmsg` on Linux — and a loop of
/// `recvmsg` that stops at the first `EWOULDBLOCK` anywhere else. Callers
/// see identical behaviour either way; only the syscall count changes, and
/// [`RecvBatch::is_batched`] is how a run says which it got. See
/// [this module's note on what a syscall count means](self#what-one-syscall-means).
pub(crate) struct RecvBatch {
    /// Where each slot's datagram went and what came with it, filled by
    /// [`RecvBatch::recv`] and read back by [`RecvBatch::message`].
    #[cfg(not(target_os = "macos"))]
    results: Box<[Received]>,
    #[cfg(not(target_os = "macos"))]
    iovs: Box<[libc::iovec]>,
    #[cfg(not(target_os = "macos"))]
    control: Box<[u8]>,
    /// Linux only: one `mmsghdr` per slot, wired once in
    /// [`RecvBatch::new`] to that slot's iovec and control area, so
    /// `recvmmsg` fills a whole burst in a single call. The kernel writes
    /// `msg_len`, `msg_flags` and `msg_controllen`; everything else is set
    /// up front and never moves.
    #[cfg(target_os = "linux")]
    msgs: Box<[libc::mmsghdr]>,

    #[cfg(target_os = "macos")]
    inner: darwin_batch::Batch,
}

impl RecvBatch {
    /// Scratch for up to `capacity` datagrams. Allocated once, on the RX
    /// thread, before the loop starts.
    pub(crate) fn new(capacity: usize) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                inner: darwin_batch::Batch::new(capacity),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            #[allow(unused_mut)]
            let mut batch = Self {
                results: (0..capacity)
                    .map(|_| Received {
                        len: 0,
                        truncated: false,
                        kernel_stamp_ns: None,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                iovs: (0..capacity)
                    .map(|_| libc::iovec {
                        iov_base: std::ptr::null_mut(),
                        iov_len: 0,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                control: vec![0u8; capacity * CONTROL_BUF_LEN].into_boxed_slice(),
                // SAFETY: an all-zero `mmsghdr` is a message that names
                // nothing, points at nothing and carries no control data
                // — the same "empty" the Darwin batch starts its slots
                // as. Every field that matters is filled in below.
                #[cfg(target_os = "linux")]
                msgs: vec![unsafe { std::mem::zeroed::<libc::mmsghdr>() }; capacity]
                    .into_boxed_slice(),
            };

            // Wire each message to its own iovec and control area. Done
            // after boxing: these are pointers into heap allocations,
            // which do not move when `batch` is returned by value.
            #[cfg(target_os = "linux")]
            for index in 0..capacity {
                let iov = &mut batch.iovs[index] as *mut libc::iovec;
                let control =
                    batch.control[index * CONTROL_BUF_LEN..].as_mut_ptr() as *mut libc::c_void;
                let hdr = &mut batch.msgs[index].msg_hdr;
                hdr.msg_iov = iov;
                hdr.msg_iovlen = 1;
                hdr.msg_control = control;
                hdr.msg_controllen = CONTROL_BUF_LEN as _;
            }

            batch
        }
    }

    /// Point slot `index` at `buf`, where the kernel will write one
    /// datagram.
    ///
    /// `buf` must stay alive and untouched until the [`RecvBatch::recv`]
    /// that follows has returned — the caller holds the pool buffers for
    /// exactly that long.
    pub(crate) fn set_buffer(&mut self, index: usize, buf: &mut [u8]) {
        #[cfg(target_os = "macos")]
        {
            self.inner.set_buffer(index, buf);
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.iovs[index] = libc::iovec {
                iov_base: buf.as_mut_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            };
        }
    }

    /// Receive up to `count` datagrams into the slots prepared above.
    ///
    /// Returns how many arrived — never more than `count`, and `0` only if
    /// `count` was `0`. As with a plain non-blocking `recvmsg`, an empty
    /// socket is `Err` of kind `WouldBlock`; a short batch means the socket
    /// is drained and is the normal way a burst ends.
    pub(crate) fn recv(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        #[cfg(target_os = "macos")]
        {
            self.inner.recv(fd, count)
        }
        #[cfg(not(target_os = "macos"))]
        {
            #[cfg(target_os = "linux")]
            if linux_mmsg::in_use(&linux_mmsg::RECV_UNAVAILABLE) {
                match self.recv_mmsg(fd, count) {
                    Ok(received) => return Ok(received),
                    // "This kernel does not have the call" — stop asking,
                    // and serve this batch from the portable path below.
                    Err(e) if linux_mmsg::is_missing(&e) => {
                        linux_mmsg::stand_down(&linux_mmsg::RECV_UNAVAILABLE);
                    }
                    Err(e) => return Err(e),
                }
            }
            self.recv_one_at_a_time(fd, count)
        }
    }

    /// Linux's batched receive: one `recvmmsg(2)` for the whole burst.
    ///
    /// The exact twin of Darwin's `recvmsg_x`, and unlike it a documented,
    /// stable Linux call (2.6.33). `timeout` is null and the flags are the
    /// same `0` the single-datagram [`recv`] uses: the socket is already
    /// non-blocking, so an empty socket is `EWOULDBLOCK` and a short batch
    /// is the normal end of a burst — identical to what the portable loop
    /// reports, which is why the two are interchangeable at any moment.
    ///
    /// No truncation sentinel is needed here (Darwin's `recvmsg_x` wants
    /// one): `recvmmsg` sets `MSG_TRUNC` in each message's own `msg_flags`,
    /// so truncation is exact from the kernel directly.
    #[cfg(target_os = "linux")]
    fn recv_mmsg(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        // The kernel writes `msg_len`, `msg_flags` and `msg_controllen`
        // back; reset them so a short batch cannot be read as the previous
        // batch's leftovers.
        for msg in self.msgs[..count].iter_mut() {
            msg.msg_len = 0;
            msg.msg_hdr.msg_flags = 0;
            msg.msg_hdr.msg_controllen = CONTROL_BUF_LEN as _;
        }

        // SAFETY: `msgs[..count]` are `mmsghdr` values whose `msg_iov`
        // points at this struct's own boxed iovec array and whose
        // `msg_control` points at `CONTROL_BUF_LEN` bytes of this struct's
        // own boxed control area, both wired in `new`. Slot `i`'s iovec was
        // pointed at a live caller buffer of `iov_len` bytes by
        // `set_buffer`, and the caller holds those buffers across this
        // call. The kernel writes no more than each `iov_len` and
        // `msg_controllen` allows, and `timeout` is null by design.
        let n = unsafe {
            libc::recvmmsg(
                fd,
                self.msgs.as_mut_ptr(),
                count as libc::c_uint,
                0,
                std::ptr::null_mut(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }

        let received = n as usize;
        for (result, msg) in self.results[..received]
            .iter_mut()
            .zip(self.msgs[..received].iter())
        {
            *result = Received {
                len: msg.msg_len as usize,
                truncated: msg.msg_hdr.msg_flags & libc::MSG_TRUNC != 0,
                // The same walk the single-datagram path makes, from the
                // same function: `None` on Linux today, and the one place
                // `SO_TIMESTAMPING` has to land for both paths to get it.
                kernel_stamp_ns: kernel_stamp_ns(&msg.msg_hdr),
            };
        }
        Ok(received)
    }

    /// The always-available path: one `recvmsg` per datagram, stopping at
    /// the first `EWOULDBLOCK`. What every platform without a batching
    /// receive syscall uses, and what Linux falls back to permanently if
    /// `recvmmsg` ever turns out not to be there.
    #[cfg(not(target_os = "macos"))]
    fn recv_one_at_a_time(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        for index in 0..count {
            // SAFETY: `set_buffer` filled this slot with a pointer to a
            // live buffer of `iov_len` bytes, which the caller holds
            // for the duration of this call.
            let buf = unsafe {
                std::slice::from_raw_parts_mut(
                    self.iovs[index].iov_base as *mut u8,
                    self.iovs[index].iov_len,
                )
            };
            let cbuf = &mut self.control[index * CONTROL_BUF_LEN..(index + 1) * CONTROL_BUF_LEN];
            match recv(fd, buf, cbuf) {
                Ok(received) => self.results[index] = received,
                Err(e) if index > 0 && e.kind() == io::ErrorKind::WouldBlock => return Ok(index),
                Err(e) => return Err(e),
            }
        }
        Ok(count)
    }

    /// What landed in slot `index` of the last [`RecvBatch::recv`]. Only
    /// meaningful for slots that call reported as filled.
    pub(crate) fn message(&self, index: usize) -> Received {
        #[cfg(target_os = "macos")]
        {
            self.inner.message(index)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.results[index]
        }
    }

    /// Whether datagrams are still coming off the socket in batches, or
    /// the platform fell back to one syscall each.
    ///
    /// Deliberately a runtime answer, not `cfg!` — see [`RecvBatch::path`].
    pub(crate) fn is_batched() -> bool {
        #[cfg(target_os = "macos")]
        {
            darwin_batch::Batch::is_batched()
        }
        #[cfg(target_os = "linux")]
        {
            linux_mmsg::in_use(&linux_mmsg::RECV_UNAVAILABLE)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    /// The fast path must actually be the one compiled in, on every
    /// platform that has one. This is the regression guard for the whole
    /// point of M2-06: if a future edit quietly drops back to one syscall
    /// per datagram, the throughput tests would still pass on an idle
    /// machine and only the hardware bench would notice.
    ///
    /// LX-02 extended it to Linux. Before that this assertion read
    /// `cfg!(target_os = "macos")` and passing on Linux meant "the loop is
    /// in use" — which was true, while the *counter* said otherwise. Both
    /// sides of that are now the same statement.
    #[test]
    fn the_platform_batch_path_is_the_one_in_use() {
        assert_eq!(
            RecvBatch::is_batched(),
            cfg!(any(target_os = "macos", target_os = "linux")),
            "the platform's batch path is not the one in use"
        );
    }

    /// Scratch for a burst is allocated once, up front — the hot-path rule.
    #[test]
    fn a_batch_can_be_built_and_pointed_at_buffers() {
        let mut batch = RecvBatch::new(RECV_BATCH);
        let mut buf = [0u8; 1500];
        batch.set_buffer(0, &mut buf);
        // Nothing received yet; this only proves the wiring holds together.
        assert_eq!(
            batch.recv(-1, 0).unwrap(),
            0,
            "a zero-count batch is a no-op"
        );
    }
}

/// Darwin's batched receive: `recvmsg_x(2)`.
///
/// # Why a semi-private syscall
///
/// macOS has no `recvmmsg`. `recvmsg_x` is its equivalent — declared in
/// `<sys/socket.h>` but outside POSIX, exported from `libsystem_kernel.dylib`,
/// and long relied on by serious networking software (WireGuard/Tailscale,
/// Chromium's QUIC stack). M2-06 measured why it is worth the risk: at
/// 1080p60 the portable path spends ~1.14 `recvmsg` calls *plus* ~0.14
/// `poll` calls per datagram, and the syscall is essentially the entire
/// per-packet budget (~30% of a core at 259k pkt/s, of which the profile
/// puts >98% inside `recvmsg` itself).
///
/// # The risk, stated honestly
///
/// It is not a stable, documented API. Apple could change or withdraw it
/// in any release. Two things contain that: the portable `recvmsg` loop
/// above is a complete, always-compiled implementation of the same
/// behaviour, and [`Batch::recv`] falls back to it permanently the first
/// time `recvmsg_x` fails in a way that suggests it is not there
/// (`ENOSYS`/`EINVAL`), so a future macOS that drops it degrades to the
/// M2-01 performance profile instead of failing to receive.
///
/// # The behavioural difference that matters
///
/// `recvmsg_x` does **not** set `MSG_TRUNC` in `msg_flags`, and its
/// `msg_datalen` reports the *clipped* length, not the datagram's real
/// size (measured, M2-06). Taken naively that silently reintroduces the
/// bug M2-04 fixed: an over-long datagram delivered as a short, corrupt
/// one. So every slot gets a second one-byte `iovec` after the pool
/// buffer: a datagram that fits reports its true length, and one that does
/// not spills into the sentinel and reports `buffer_bytes + 1`. Truncation
/// is therefore still *exact* — `datalen > buffer_bytes` — rather than
/// M2-04's rejected "it filled the buffer exactly" guess, which would have
/// mis-flagged a datagram of exactly `buffer_bytes`.
#[cfg(target_os = "macos")]
mod darwin_batch {
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{kernel_stamp_ns_from, Received, CONTROL_BUF_LEN};

    /// `struct msghdr_x` — `<sys/socket.h>`. 56 bytes on arm64 and x86_64
    /// (asserted in the tests below), laid out exactly as the header
    /// declares it.
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct MsghdrX {
        msg_name: *mut libc::c_void,
        msg_namelen: libc::socklen_t,
        msg_iov: *mut libc::iovec,
        msg_iovlen: libc::c_int,
        msg_control: *mut libc::c_void,
        msg_controllen: libc::socklen_t,
        msg_flags: libc::c_int,
        msg_datalen: usize,
    }

    impl MsghdrX {
        /// A message that names nothing, carries no control data and
        /// points at no buffer yet: what a send batch's slots start as
        /// before [`Batch::set_buffer`] fills them.
        pub(super) fn empty() -> Self {
            Self {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: std::ptr::null_mut(),
                msg_iovlen: 0,
                msg_control: std::ptr::null_mut(),
                msg_controllen: 0,
                msg_flags: 0,
                msg_datalen: 0,
            }
        }

        /// Point this message at `count` iovecs starting at `iov`.
        ///
        /// The pointer must outlive every syscall this message is passed
        /// to; both batch types satisfy that by keeping their iovecs in a
        /// box the message lives beside.
        pub(super) fn set_iov(&mut self, iov: *mut libc::iovec, count: libc::c_int) {
            self.msg_iov = iov;
            self.msg_iovlen = count;
        }

        /// Clear (or set) the byte count the kernel writes back.
        pub(super) fn set_datalen(&mut self, bytes: usize) {
            self.msg_datalen = bytes;
        }
    }

    extern "C" {
        /// `recvmsg_x(2)` — receive `cnt` datagrams into `msgp`, returning
        /// how many arrived. Datagram sockets only.
        fn recvmsg_x(
            s: libc::c_int,
            msgp: *const MsghdrX,
            cnt: libc::c_uint,
            flags: libc::c_int,
        ) -> isize;
    }

    /// Set once `recvmsg_x` has proved absent, so the fallback costs one
    /// relaxed load per batch rather than a failing syscall per batch.
    static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    pub(super) struct Batch {
        msgs: Box<[MsghdrX]>,
        /// Two per slot: the pool buffer, then the one-byte truncation
        /// sentinel. Boxed so the pointers `msgs` holds into it stay valid
        /// when the `Batch` itself moves.
        iovs: Box<[[libc::iovec; 2]]>,
        sentinels: Box<[u8]>,
        control: Box<[u8]>,
    }

    impl Batch {
        pub(super) fn new(capacity: usize) -> Self {
            let mut batch = Self {
                msgs: vec![
                    MsghdrX {
                        msg_name: std::ptr::null_mut(),
                        msg_namelen: 0,
                        msg_iov: std::ptr::null_mut(),
                        msg_iovlen: 2,
                        msg_control: std::ptr::null_mut(),
                        msg_controllen: 0,
                        msg_flags: 0,
                        msg_datalen: 0,
                    };
                    capacity
                ]
                .into_boxed_slice(),
                iovs: vec![
                    [libc::iovec {
                        iov_base: std::ptr::null_mut(),
                        iov_len: 0,
                    }; 2];
                    capacity
                ]
                .into_boxed_slice(),
                sentinels: vec![0u8; capacity].into_boxed_slice(),
                control: vec![0u8; capacity * CONTROL_BUF_LEN].into_boxed_slice(),
            };

            // Wire each message to its own iovec pair and control area.
            // Done after boxing: these are pointers into heap allocations,
            // which do not move when `batch` is returned by value.
            for index in 0..capacity {
                batch.iovs[index][1] = libc::iovec {
                    iov_base: &mut batch.sentinels[index] as *mut u8 as *mut libc::c_void,
                    iov_len: 1,
                };
                batch.msgs[index].msg_iov = batch.iovs[index].as_mut_ptr();
                batch.msgs[index].msg_control =
                    batch.control[index * CONTROL_BUF_LEN..].as_mut_ptr() as *mut libc::c_void;
            }
            batch
        }

        pub(super) fn set_buffer(&mut self, index: usize, buf: &mut [u8]) {
            self.iovs[index][0] = libc::iovec {
                iov_base: buf.as_mut_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            };
        }

        pub(super) fn recv(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
            if UNAVAILABLE.load(Ordering::Relaxed) {
                return self.recv_one_at_a_time(fd, count);
            }

            // The kernel writes `msg_controllen`, `msg_flags` and
            // `msg_datalen`; reset them so a short batch cannot be read as
            // the previous batch's leftovers.
            for msg in self.msgs[..count].iter_mut() {
                msg.msg_controllen = CONTROL_BUF_LEN as libc::socklen_t;
                msg.msg_flags = 0;
                msg.msg_datalen = 0;
            }

            // SAFETY: `msgs[..count]` are fully initialized `msghdr_x`
            // values whose `msg_iov` points at this struct's own boxed
            // iovec pairs and whose `msg_control` points at
            // `CONTROL_BUF_LEN` bytes of this struct's own boxed control
            // area. Slot `i`'s first iovec was pointed at a live caller
            // buffer of `iov_len` bytes by `set_buffer`, and the caller
            // holds those buffers across this call. The kernel writes no
            // more than each `iov_len` and `msg_controllen` allows.
            let n = unsafe { recvmsg_x(fd, self.msgs.as_ptr(), count as libc::c_uint, 0) };
            if n >= 0 {
                return Ok(n as usize);
            }

            let err = io::Error::last_os_error();
            // ENOSYS/EINVAL here means this kernel does not have the call
            // (or no longer takes it in this shape) rather than "no data":
            // stop asking, and serve this batch from the portable path.
            let missing = matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
            );
            if missing {
                UNAVAILABLE.store(true, Ordering::Relaxed);
                return self.recv_one_at_a_time(fd, count);
            }
            Err(err)
        }

        /// The always-available path: one `recvmsg` per datagram, stopping
        /// at the first `EWOULDBLOCK`. Used when `recvmsg_x` is not there.
        fn recv_one_at_a_time(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
            for index in 0..count {
                // SAFETY: as in `recv` — slot `index`'s first iovec points
                // at a live caller buffer of `iov_len` bytes.
                let buf = unsafe {
                    std::slice::from_raw_parts_mut(
                        self.iovs[index][0].iov_base as *mut u8,
                        self.iovs[index][0].iov_len,
                    )
                };
                let cbuf =
                    &mut self.control[index * CONTROL_BUF_LEN..(index + 1) * CONTROL_BUF_LEN];
                match super::recv(fd, buf, cbuf) {
                    Ok(received) => {
                        self.msgs[index].msg_datalen = received.len;
                        // Re-encode "truncated" the way `message` reads it
                        // below, so both paths decode identically.
                        if received.truncated {
                            self.msgs[index].msg_datalen = self.iovs[index][0].iov_len + 1;
                        }
                        self.msgs[index].msg_controllen = match received.kernel_stamp_ns {
                            Some(_) => CONTROL_BUF_LEN as libc::socklen_t,
                            None => 0,
                        };
                    }
                    Err(e) if index > 0 && e.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(index)
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(count)
        }

        /// Whether `recvmsg_x` is still in use, or the fallback has taken
        /// over for the life of the process. The answer
        /// [`crate::ReceivePath`] is built from.
        pub(super) fn is_batched() -> bool {
            !UNAVAILABLE.load(Ordering::Relaxed)
        }

        pub(super) fn message(&self, index: usize) -> Received {
            let msg = &self.msgs[index];
            let capacity = self.iovs[index][0].iov_len;
            // The sentinel iovec is what makes this exact: anything that
            // did not fit spilled into it and reports `capacity + 1`.
            let truncated = msg.msg_datalen > capacity;
            Received {
                len: msg.msg_datalen,
                truncated,
                kernel_stamp_ns: kernel_stamp_ns_from(
                    msg.msg_control as *const libc::c_void,
                    msg.msg_controllen,
                ),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn msghdr_x_matches_the_kernel_layout() {
            // If this ever fails, `recvmsg_x` is being handed a struct the
            // kernel does not recognise and the fallback is the only safe
            // path — see this module's docs on API stability.
            assert_eq!(std::mem::size_of::<MsghdrX>(), 56);
            assert_eq!(std::mem::align_of::<MsghdrX>(), 8);
        }
    }
}

// =====================================================================
// Batched send
// =====================================================================

/// Datagrams one [`SendBatch`] offers the kernel per syscall.
///
/// The same 64 as [`RECV_BATCH`], and for the symmetric reason: a 1 ms
/// burst at 1080p60 is ~259 packets, so this turns one burst's worth of
/// `send` calls into five batched calls (`sendmsg_x` on Darwin, `sendmmsg`
/// on Linux) rather than 259. Larger
/// batches buy less and less — the syscall's fixed cost is amortised
/// away by 64 — while costing a longer stretch of the burst in which the
/// TX thread holds pool buffers it has not yet handed over.
pub(crate) const SEND_BATCH: usize = 64;

/// Preallocated scratch for sending many datagrams per syscall.
///
/// The mirror of [`RecvBatch`], with the same three-call shape and the
/// same promise: one of these lives on the TX thread for its whole life
/// and nothing here allocates after [`SendBatch::new`].
///
/// 1. [`SendBatch::set_buffer`] for each slot that has a datagram,
/// 2. [`SendBatch::send`] once,
/// 3. read how many the kernel took from its return value.
///
/// Step 2 is **one syscall per batch on both platforms this crate
/// targets** — `sendmsg_x` on Darwin, `sendmmsg` on Linux — and a loop of
/// `send` that stops at the first refusal anywhere else. Callers see
/// identical behaviour either way; only the syscall count changes, and
/// [`SendBatch::is_batched`] is how a run says which it got. See
/// [this module's note on what a syscall count means](self#what-one-syscall-means).
pub(crate) struct SendBatch {
    #[cfg(not(target_os = "macos"))]
    iovs: Box<[libc::iovec]>,
    /// Linux only: one `mmsghdr` per slot, wired once in
    /// [`SendBatch::new`] to that slot's iovec, so `sendmmsg` offers the
    /// whole batch in a single call. Zeroed otherwise — a connected socket
    /// wants no name and this crate sends no control data.
    #[cfg(target_os = "linux")]
    msgs: Box<[libc::mmsghdr]>,
    /// Linux only (MV-22): one `UDP_SEGMENT` control message per slot,
    /// and how many datagrams each message of the last batch carried.
    #[cfg(target_os = "linux")]
    gso: LinuxGso,

    #[cfg(target_os = "macos")]
    inner: darwin_send_batch::Batch,
}

/// The scratch a segmented send needs (MV-22), allocated once with the
/// batch.
#[cfg(target_os = "linux")]
struct LinuxGso {
    /// A `cmsghdr` carrying one `u16` segment size, per message slot.
    /// `u64`s for the alignment `cmsghdr` wants.
    control: Box<[[u64; GSO_CONTROL_WORDS]]>,
    /// Datagrams in each message of the batch being sent.
    carried: Box<[usize]>,
}

/// Room for one `cmsghdr` and a `u16`: `CMSG_SPACE(2)` is 24 bytes on
/// every 64-bit Linux, 16 on 32-bit.
#[cfg(target_os = "linux")]
const GSO_CONTROL_WORDS: usize = 4;

/// Most datagrams one segmented message carries: the kernel's
/// `UDP_MAX_SEGMENTS` was 64 until 6.x raised it, so 64 is safe on every
/// kernel that has `UDP_SEGMENT` at all.
#[cfg(target_os = "linux")]
const GSO_MAX_SEGMENTS: usize = 64;

/// Most payload bytes one segmented message carries: a UDP datagram's
/// ceiling (65,507) with room to spare.
#[cfg(target_os = "linux")]
const GSO_MAX_BYTES: usize = 65_000;

impl SendBatch {
    /// Scratch for up to `capacity` datagrams, allocated once on the TX
    /// thread before the pacing loop starts.
    pub(crate) fn new(capacity: usize) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                inner: darwin_send_batch::Batch::new(capacity),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            #[allow(unused_mut)]
            let mut batch = Self {
                iovs: (0..capacity)
                    .map(|_| libc::iovec {
                        iov_base: std::ptr::null_mut(),
                        iov_len: 0,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                // SAFETY: an all-zero `mmsghdr` names nothing and carries
                // no control data, which is exactly the shape a connected
                // datagram socket wants; `msg_iov` is filled in below.
                #[cfg(target_os = "linux")]
                msgs: vec![unsafe { std::mem::zeroed::<libc::mmsghdr>() }; capacity]
                    .into_boxed_slice(),
                #[cfg(target_os = "linux")]
                gso: LinuxGso {
                    control: vec![[0u64; GSO_CONTROL_WORDS]; capacity].into_boxed_slice(),
                    carried: vec![0usize; capacity].into_boxed_slice(),
                },
            };

            // Wire each message to its own iovec. Done after boxing: these
            // are pointers into a heap allocation, which does not move when
            // `batch` is returned by value.
            #[cfg(target_os = "linux")]
            for index in 0..capacity {
                let iov = &mut batch.iovs[index] as *mut libc::iovec;
                let hdr = &mut batch.msgs[index].msg_hdr;
                hdr.msg_iov = iov;
                hdr.msg_iovlen = 1;
            }

            batch
        }
    }

    /// Point slot `index` at the datagram `buf`.
    ///
    /// `buf` must stay alive and unmodified until the [`SendBatch::send`]
    /// that follows has returned — the TX thread holds the pool buffers
    /// for exactly that long.
    pub(crate) fn set_buffer(&mut self, index: usize, buf: &[u8]) {
        #[cfg(target_os = "macos")]
        {
            self.inner.set_buffer(index, buf);
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.iovs[index] = libc::iovec {
                // Cast away const: the kernel only reads through this
                // pointer on a send, and `iovec` has no const spelling.
                iov_base: buf.as_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            };
        }
    }

    /// Offer the first `count` slots to the kernel on the connected
    /// socket `fd`.
    ///
    /// Returns **how many datagrams the kernel took**, which may be fewer
    /// than `count`: a full send buffer or interface queue stops the batch
    /// where it is. A short return is not an error and carries no errno —
    /// see [`crate::tx`] for what the sender does with the remainder.
    /// `Err` means the kernel took none, and the error is the one the
    /// first datagram earned.
    pub(crate) fn send(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        #[cfg(target_os = "macos")]
        {
            self.inner.send(fd, count)
        }
        #[cfg(not(target_os = "macos"))]
        {
            #[cfg(target_os = "linux")]
            if linux_mmsg::in_use(&linux_mmsg::SEND_UNAVAILABLE)
                && linux_mmsg::in_use(&linux_mmsg::GSO_UNAVAILABLE)
            {
                match self.send_segmented(fd, count) {
                    Ok(taken) => return Ok(taken),
                    Err(e) if linux_mmsg::is_gso_refused(&e) => {
                        linux_mmsg::stand_down(&linux_mmsg::GSO_UNAVAILABLE);
                    }
                    Err(e) => return Err(e),
                }
            }
            #[cfg(target_os = "linux")]
            if linux_mmsg::in_use(&linux_mmsg::SEND_UNAVAILABLE) {
                match self.send_mmsg(fd, count) {
                    Ok(taken) => return Ok(taken),
                    // "This kernel does not have the call" — stop asking,
                    // and serve this batch from the portable path below.
                    Err(e) if linux_mmsg::is_missing(&e) => {
                        linux_mmsg::stand_down(&linux_mmsg::SEND_UNAVAILABLE);
                    }
                    Err(e) => return Err(e),
                }
            }
            self.send_one_at_a_time(fd, count)
        }
    }

    /// Linux's batched send: one `sendmmsg(2)` for the whole batch.
    ///
    /// The exact twin of Darwin's `sendmsg_x`, and unlike it a documented,
    /// stable Linux call (3.0). It reports **how many messages it took**,
    /// which is the same short-batch contract [`SendBatch::send`] already
    /// describes: a full send buffer stops the batch where it is and
    /// carries no errno, and `Err` means the kernel took none.
    #[cfg(target_os = "linux")]
    fn send_mmsg(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        // The kernel writes `msg_len` back with what it sent; clear it so
        // a short batch cannot be read as the previous batch's leftovers.
        // Each message is re-wired to its own slot's iovec as well: a
        // segmented send (`send_segmented`) points messages elsewhere.
        for (index, msg) in self.msgs[..count].iter_mut().enumerate() {
            msg.msg_len = 0;
            msg.msg_hdr.msg_iov = &mut self.iovs[index] as *mut libc::iovec;
            msg.msg_hdr.msg_iovlen = 1;
            msg.msg_hdr.msg_control = std::ptr::null_mut();
            msg.msg_hdr.msg_controllen = 0;
        }

        // SAFETY: `msgs[..count]` are `mmsghdr` values with a null name
        // and no control data, whose `msg_iov` points at this struct's own
        // boxed iovec array. Slot `i`'s iovec was pointed at a live caller
        // buffer of `iov_len` bytes by `set_buffer`, and the caller holds
        // those buffers across this call. The kernel only reads them.
        let n = unsafe {
            libc::sendmmsg(
                fd,
                self.msgs.as_mut_ptr(),
                count as libc::c_uint,
                SEND_FLAGS,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    /// Linux's segmented send (MV-22): one `sendmmsg(2)` whose messages
    /// each carry a run of equal-sized datagrams as **one** buffer, cut
    /// back into those datagrams below the socket (`UDP_SEGMENT`, 4.18) —
    /// by the NIC when it offers UDP segmentation, by the kernel's GSO
    /// otherwise.
    ///
    /// # Why
    ///
    /// A 1080p60 -20 flow is ~259,000 datagrams a second, and on Linux the
    /// stack's cost per datagram is the pacer's budget: the-brain measured
    /// 2.3–3.5 µs each through `sendmmsg`, so a wall that also receives four
    /// flows could not get its raw re-send out on time. Segmentation pays
    /// the stack's cost once per message instead of once per datagram. What
    /// leaves is unchanged — the same datagrams, in order, back to back on
    /// the burst's boundary, which is all ADR 0008 asks of a burst.
    ///
    /// # The shape of a run
    ///
    /// A message's datagrams must all be one size except the last, which
    /// may be shorter. A -20 frame is exactly that (every packet full, the
    /// frame's last one short); an RTCP report or an audio packet between
    /// them simply starts a run of its own. A run of one is sent as an
    /// ordinary message, with no control data.
    ///
    /// Returns how many **datagrams** the kernel took, the contract
    /// [`SendBatch::send`] states.
    #[cfg(target_os = "linux")]
    fn send_segmented(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        let mut messages = 0usize;
        let mut start = 0usize;
        while start < count {
            let size = self.iovs[start].iov_len;
            let mut end = start + 1;
            let mut bytes = size;
            while end < count
                && end - start < GSO_MAX_SEGMENTS
                && bytes + self.iovs[end].iov_len <= GSO_MAX_BYTES
                && self.iovs[end].iov_len <= size
                && size > 0
            {
                bytes += self.iovs[end].iov_len;
                end += 1;
                if self.iovs[end - 1].iov_len < size {
                    // A shorter datagram closes the run.
                    break;
                }
            }
            let carried = end - start;
            let msg = &mut self.msgs[messages];
            msg.msg_len = 0;
            msg.msg_hdr.msg_iov = &mut self.iovs[start] as *mut libc::iovec;
            msg.msg_hdr.msg_iovlen = carried as _;
            if carried > 1 {
                let control = &mut self.gso.control[messages];
                // SAFETY: `control` is GSO_CONTROL_WORDS u64s, at least
                // CMSG_SPACE(2) bytes and aligned for `cmsghdr`; the
                // header and its u16 are written inside it.
                unsafe {
                    let space = libc::CMSG_SPACE(std::mem::size_of::<u16>() as u32) as usize;
                    debug_assert!(space <= std::mem::size_of_val(control));
                    msg.msg_hdr.msg_control = control.as_mut_ptr() as *mut libc::c_void;
                    msg.msg_hdr.msg_controllen = space as _;
                    let cmsg = libc::CMSG_FIRSTHDR(&msg.msg_hdr);
                    (*cmsg).cmsg_level = libc::SOL_UDP;
                    (*cmsg).cmsg_type = libc::UDP_SEGMENT;
                    (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<u16>() as u32) as _;
                    std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut u16, size as u16);
                }
            } else {
                msg.msg_hdr.msg_control = std::ptr::null_mut();
                msg.msg_hdr.msg_controllen = 0;
            }
            self.gso.carried[messages] = carried;
            messages += 1;
            start = end;
        }

        // SAFETY: `msgs[..messages]` each point at a run of this struct's
        // own boxed iovecs, every one filled by `set_buffer` with a live
        // caller buffer held across this call, and at control data inside
        // `gso.control`, which lives as long as `self`. The kernel only
        // reads them.
        let n = unsafe {
            libc::sendmmsg(
                fd,
                self.msgs.as_mut_ptr(),
                messages as libc::c_uint,
                SEND_FLAGS,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(self.gso.carried[..n as usize].iter().sum())
    }

    /// The always-available path: one `send` per datagram, stopping at the
    /// first refusal. What every platform without a batching send syscall
    /// uses, and what Linux falls back to permanently if `sendmmsg` ever
    /// turns out not to be there.
    #[cfg(not(target_os = "macos"))]
    fn send_one_at_a_time(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
        for index in 0..count {
            // SAFETY: `set_buffer` filled this slot with a pointer to
            // a live buffer of `iov_len` bytes, which the caller holds
            // for the duration of this call.
            let buf = unsafe {
                std::slice::from_raw_parts(
                    self.iovs[index].iov_base as *const u8,
                    self.iovs[index].iov_len,
                )
            };
            match send_one(fd, buf) {
                Ok(_) => {}
                // Anything after the first datagram makes this a short
                // batch, which is how the caller hears "the kernel
                // stopped here" on both paths.
                Err(_) if index > 0 => return Ok(index),
                Err(e) => return Err(e),
            }
        }
        Ok(count)
    }

    /// Whether runs of equal-sized datagrams leave as one segmented
    /// message (MV-22): Linux, until the kernel refuses `UDP_SEGMENT`.
    pub(crate) fn is_segmented() -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_mmsg::in_use(&linux_mmsg::SEND_UNAVAILABLE)
                && linux_mmsg::in_use(&linux_mmsg::GSO_UNAVAILABLE)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Whether datagrams are still leaving in batches, or the platform
    /// fell back to one syscall each.
    ///
    /// Deliberately a runtime answer, exactly as [`RecvBatch::is_batched`]
    /// is: what is *in force* is what a throughput number has to be read
    /// against.
    pub(crate) fn is_batched() -> bool {
        #[cfg(target_os = "macos")]
        {
            darwin_send_batch::Batch::is_batched()
        }
        #[cfg(target_os = "linux")]
        {
            linux_mmsg::in_use(&linux_mmsg::SEND_UNAVAILABLE)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            false
        }
    }
}

/// One `send(2)` on a connected socket. The always-available path, and
/// what the fallback is made of.
fn send_one(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: `buf` is a live slice of `buf.len()` bytes for the duration
    // of the call; `send` only reads from it.
    let n = unsafe {
        libc::send(
            fd,
            buf.as_ptr() as *const libc::c_void,
            buf.len(),
            SEND_FLAGS,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Flags every send in this crate uses.
///
/// `MSG_DONTWAIT` is not among them: the TX socket is opened
/// `O_NONBLOCK` (see [`crate::TxSocket::open`]), which is the property the
/// pacer actually depends on, and Darwin's `sendmsg_x` does not take
/// per-call flags the way `send` does.
const SEND_FLAGS: libc::c_int = 0;

#[cfg(test)]
mod send_batch_tests {
    use super::*;

    /// The fast path must be the one compiled in — the same regression
    /// guard `batch_tests` keeps for the receive side, and for the same
    /// reason: dropping back to one syscall per datagram is invisible on
    /// an idle machine and obvious only on the bench.
    #[test]
    fn the_platform_send_batch_path_is_the_one_in_use() {
        assert_eq!(
            SendBatch::is_batched(),
            cfg!(any(target_os = "macos", target_os = "linux")),
            "the platform's send batch path is not the one in use"
        );
    }

    /// Scratch for a burst is allocated once, up front — the hot-path rule.
    #[test]
    fn a_send_batch_can_be_built_and_pointed_at_buffers() {
        let mut batch = SendBatch::new(SEND_BATCH);
        let buf = [0u8; 1500];
        batch.set_buffer(0, &buf);
        assert_eq!(
            batch.send(-1, 0).unwrap(),
            0,
            "a zero-count batch is a no-op"
        );
    }
}

/// LX-02: the batch paths are exercised against a real socket, on every
/// platform, rather than only asserted about.
#[cfg(test)]
mod batch_roundtrip_tests {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use super::*;

    /// A whole batch goes out through [`SendBatch`] and comes back through
    /// [`RecvBatch`], payloads and lengths intact and in order.
    ///
    /// What this guards is the wiring the batched paths need and the
    /// portable loop does not: Darwin's `msghdr_x` array and Linux's
    /// `mmsghdr` array, each slot pointed at its own iovec and its own
    /// control area. A slot wired to the wrong buffer still sends and
    /// still receives — it only delivers the wrong bytes to the wrong
    /// place, which every counter in this crate would report as a clean
    /// run. Distinct lengths *and* distinct fills are what make that
    /// impossible to pass by coincidence.
    #[test]
    fn a_batch_goes_out_and_comes_back_intact() {
        const COUNT: usize = 8;
        const BYTES: usize = 200;

        let rx = UdpSocket::bind("127.0.0.1:0").expect("bind the receiver");
        rx.set_nonblocking(true)
            .expect("the receiver is non-blocking");
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind the sender");
        tx.connect(rx.local_addr().expect("the receiver's address"))
            .expect("connect the sender");

        let payloads: Vec<Vec<u8>> = (0..COUNT)
            .map(|index| vec![b'a' + index as u8; BYTES + index])
            .collect();

        let mut send = SendBatch::new(COUNT);
        for (index, payload) in payloads.iter().enumerate() {
            send.set_buffer(index, payload);
        }
        assert_eq!(
            send.send(tx.as_raw_fd(), COUNT)
                .expect("loopback took the batch"),
            COUNT,
            "loopback took a short batch"
        );

        // Loopback delivery is prompt but not synchronous everywhere, and
        // a short batch is legal on both paths, so keep asking until the
        // whole burst is in hand or the deadline says it never will be.
        let mut bufs = vec![[0u8; 1500]; COUNT];
        let mut batch = RecvBatch::new(COUNT);
        let mut received: Vec<Vec<u8>> = Vec::with_capacity(COUNT);
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.len() < COUNT && Instant::now() < deadline {
            let want = COUNT - received.len();
            for (slot, buf) in bufs[..want].iter_mut().enumerate() {
                batch.set_buffer(slot, buf);
            }
            let count = match batch.recv(rx.as_raw_fd(), want) {
                Ok(count) => count,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => panic!("the batch failed to receive: {e}"),
            };
            for (slot, buf) in bufs.iter().enumerate().take(count) {
                let message = batch.message(slot);
                assert!(
                    !message.truncated,
                    "slot {slot} truncated a {} byte datagram",
                    message.len
                );
                received.push(buf[..message.len].to_vec());
            }
        }

        assert_eq!(
            received, payloads,
            "the batch did not come back as it went out"
        );
    }
}

/// MV-22: runs of equal-sized datagrams leave as segmented messages and
/// arrive as the datagrams they were — each one whole, in order.
#[cfg(all(test, target_os = "linux"))]
mod segmented_send_tests {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use super::*;

    /// A -20 burst's shape: full packets, a frame's short last one, more
    /// full packets, and a small datagram (an RTCP report) between them —
    /// four runs, one of them longer than a message may carry. Distinct
    /// fills make a datagram cut at the wrong place impossible to miss.
    #[test]
    fn a_burst_is_cut_back_into_its_own_datagrams() {
        let mut sizes = vec![1200usize; 70];
        sizes.push(344);
        sizes.extend([1200; 5]);
        sizes.push(52);
        sizes.extend([1200; 3]);
        let payloads: Vec<Vec<u8>> = sizes
            .iter()
            .enumerate()
            .map(|(index, &len)| {
                let mut payload = vec![(index % 251) as u8; len];
                payload[..4].copy_from_slice(&(index as u32).to_be_bytes());
                payload
            })
            .collect();
        let count = payloads.len();

        let rx = UdpSocket::bind("127.0.0.1:0").expect("bind the receiver");
        rx.set_nonblocking(true).expect("non-blocking");
        let tx = UdpSocket::bind("127.0.0.1:0").expect("bind the sender");
        tx.connect(rx.local_addr().expect("its address"))
            .expect("connect");

        let mut send = SendBatch::new(count);
        for (index, payload) in payloads.iter().enumerate() {
            send.set_buffer(index, payload);
        }
        assert_eq!(send.send(tx.as_raw_fd(), count).expect("sent"), count);
        assert!(
            linux_mmsg::in_use(&linux_mmsg::GSO_UNAVAILABLE),
            "this kernel refused UDP_SEGMENT, so the segmented path was not tested"
        );

        let mut received = Vec::with_capacity(count);
        let mut buf = [0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.len() < count && Instant::now() < deadline {
            match rx.recv(&mut buf) {
                Ok(len) => received.push(buf[..len].to_vec()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("receive failed: {e}"),
            }
        }
        assert_eq!(received.len(), count, "every datagram arrived");
        for (index, (got, sent)) in received.iter().zip(&payloads).enumerate() {
            assert!(
                got == sent,
                "datagram {index}: {} bytes back, {} sent",
                got.len(),
                sent.len()
            );
        }
    }
}

/// Darwin's batched send: `sendmsg_x(2)`.
///
/// # Why a semi-private syscall
///
/// The transmit half of the argument [`darwin_batch`] makes for
/// `recvmsg_x`: macOS has no `sendmmsg`, `sendmsg_x` is its equivalent,
/// declared in `<sys/socket.h>` and outside POSIX, and the same
/// well-known networking stacks lean on it. P-01 measured why it is worth
/// the risk on this side too — one 1080p60 flow out of a real NIC put
/// **98% of the TX thread's samples inside `__sendto`**, at ~290k
/// syscalls a second, and 91% of its packets left late.
///
/// # The risk, contained the same way
///
/// It is not a stable, documented API. The portable `send` loop in
/// [`SendBatch`] is a complete implementation of the same behaviour, and
/// [`Batch::send`] falls back to it permanently the first time
/// `sendmsg_x` fails in a way that suggests it is not there
/// (`ENOSYS`/`EINVAL`/`EOPNOTSUPP`), so a future macOS that withdraws it
/// costs throughput rather than correctness.
///
/// # The behavioural difference that matters
///
/// `sendmsg_x` reports **how many messages it took**, not why it stopped.
/// A short batch therefore carries no errno, and the sender cannot
/// distinguish "the send buffer filled" from an error on the next
/// datagram. It counts the remainder as blocked, which is what a short
/// batch means in practice — see [`crate::TxStatsSnapshot::drops_send_blocked`].
#[cfg(target_os = "macos")]
mod darwin_send_batch {
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::darwin_batch::MsghdrX;

    extern "C" {
        /// `sendmsg_x(2)` — send `cnt` datagrams from `msgp`, returning how
        /// many were taken. Datagram sockets only; `msg_name` may be null
        /// on a connected socket, which is the only shape this crate uses.
        fn sendmsg_x(
            s: libc::c_int,
            msgp: *const MsghdrX,
            cnt: libc::c_uint,
            flags: libc::c_int,
        ) -> isize;
    }

    /// Set once `sendmsg_x` has proved absent, so the fallback costs one
    /// relaxed load per batch rather than a failing syscall per batch.
    static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

    pub(super) struct Batch {
        msgs: Box<[MsghdrX]>,
        /// One per slot. Boxed so the pointers `msgs` holds into it stay
        /// valid when the `Batch` itself moves.
        iovs: Box<[libc::iovec]>,
    }

    impl Batch {
        pub(super) fn new(capacity: usize) -> Self {
            let mut batch = Self {
                msgs: vec![MsghdrX::empty(); capacity].into_boxed_slice(),
                iovs: vec![
                    libc::iovec {
                        iov_base: std::ptr::null_mut(),
                        iov_len: 0,
                    };
                    capacity
                ]
                .into_boxed_slice(),
            };
            // Wire each message to its own iovec. Done after boxing:
            // these are pointers into a heap allocation, which does not
            // move when `batch` is returned by value.
            for index in 0..capacity {
                batch.msgs[index].set_iov(&mut batch.iovs[index], 1);
            }
            batch
        }

        pub(super) fn set_buffer(&mut self, index: usize, buf: &[u8]) {
            self.iovs[index] = libc::iovec {
                // Cast away const: the kernel only reads through this
                // pointer on a send.
                iov_base: buf.as_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            };
        }

        pub(super) fn send(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
            if UNAVAILABLE.load(Ordering::Relaxed) {
                return self.send_one_at_a_time(fd, count);
            }

            // The kernel writes `msg_datalen` back with what it sent;
            // clear it so a short batch cannot be read as the previous
            // batch's leftovers.
            for msg in self.msgs[..count].iter_mut() {
                msg.set_datalen(0);
            }

            // SAFETY: `msgs[..count]` are fully initialized `msghdr_x`
            // values with a null name and no control data, whose
            // `msg_iov` points at this struct's own boxed iovec array.
            // Slot `i`'s iovec was pointed at a live caller buffer of
            // `iov_len` bytes by `set_buffer`, and the caller holds those
            // buffers across this call. The kernel only reads them.
            let n = unsafe { sendmsg_x(fd, self.msgs.as_ptr(), count as libc::c_uint, 0) };
            if n >= 0 {
                return Ok(n as usize);
            }

            let err = io::Error::last_os_error();
            // As on the receive side: these three mean "this kernel does
            // not have the call", not "no room right now".
            let missing = matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
            );
            if missing {
                UNAVAILABLE.store(true, Ordering::Relaxed);
                return self.send_one_at_a_time(fd, count);
            }
            Err(err)
        }

        /// The always-available path: one `send` per datagram, stopping at
        /// the first refusal. Used when `sendmsg_x` is not there.
        fn send_one_at_a_time(&mut self, fd: RawFd, count: usize) -> io::Result<usize> {
            for index in 0..count {
                // SAFETY: as in `send` — slot `index`'s iovec points at a
                // live caller buffer of `iov_len` bytes.
                let buf = unsafe {
                    std::slice::from_raw_parts(
                        self.iovs[index].iov_base as *const u8,
                        self.iovs[index].iov_len,
                    )
                };
                match super::send_one(fd, buf) {
                    Ok(_) => {}
                    Err(_) if index > 0 => return Ok(index),
                    Err(e) => return Err(e),
                }
            }
            Ok(count)
        }

        /// Whether `sendmsg_x` is still in use, or the fallback has taken
        /// over for the life of the process.
        pub(super) fn is_batched() -> bool {
            !UNAVAILABLE.load(Ordering::Relaxed)
        }
    }
}

// =====================================================================
// RX thread scheduling
// =====================================================================

/// The real-time reservation actually in force on a thread.
///
/// Reported rather than assumed, because ADR 0009 measured that
/// `KERN_SUCCESS` does not mean "what you asked for": the kernel silently
/// raises `computation` to `constraint / 2` when a request is below that.
/// [`reserve_realtime`] and
/// [`RxReceiver::thread_policy`](crate::RxReceiver::thread_policy) return
/// `None` when the thread runs at ordinary priority — because the platform
/// has no such band, or because the kernel refused.
///
/// **On Linux it is a `SCHED_FIFO` priority, not a reservation** (LX-09).
/// Linux has no time-constraint band; what keeps a receive thread running
/// on a busy machine there is the real-time FIFO class, which needs
/// `CAP_SYS_NICE` (the .deb grants it, and `linux-dev-update.sh` does on a
/// dev box) or an `RLIMIT_RTPRIO`. So on Linux the three durations are zero
/// and [`fifo_priority`](Self::fifo_priority) carries what
/// `pthread_getschedparam` says is in force — the readback, as here, never
/// the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadReservation {
    /// How often the reservation assumes the thread wants CPU.
    pub period_ns: u64,
    /// CPU time reserved within each period.
    pub computation_ns: u64,
    /// Deadline by which that computation must complete.
    pub constraint_ns: u64,
    /// Linux: the `SCHED_FIFO` priority in force. `None` on Darwin.
    pub fifo_priority: Option<u8>,
}

impl std::fmt::Display for ThreadReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.fifo_priority {
            Some(priority) => write!(f, "SCHED_FIFO priority {priority}"),
            None => write!(
                f,
                "{} µs reserved per {} µs period (constraint {} µs)",
                self.computation_ns / 1_000,
                self.period_ns / 1_000,
                self.constraint_ns / 1_000
            ),
        }
    }
}

/// Ask for a real-time reservation for the calling RX thread.
///
/// # Why
///
/// M2-06 measured the failure mode M2-HW-01 hit: under offered overload the
/// receive path's *achieved* throughput collapses rather than saturating —
/// on loopback, 752k pkt/s offered drove achieved down to 231k, worse than
/// the 487k the same code sustained when offered less. The RX thread is not
/// short of work to do, it is short of CPU: whoever is delivering the
/// packets (a NIC driver's input thread on real hardware, the sending
/// threads on loopback) preempts the one thread that drains the socket.
/// That is textbook receive livelock, and a scheduling reservation is the
/// documented lever for it on this platform (research/01 finding 3).
///
/// # Sizing, per ADR 0009
///
/// `constraint = 2 x computation`, never `constraint = period`: research/02
/// found the kernel silently raises `computation` to `constraint / 2`, so
/// the natural-looking sizing quietly buys a much larger reservation than
/// intended.
///
/// The size itself scales with the flows the thread carries, and both
/// terms are measured — see [`receive_computation_ns`].
///
/// # The honesty rule, and where it bites
///
/// ADR 0009's amended clause 2: the scheduler hard-demotes a real-time
/// thread that never blocks within a period. The RX thread blocks in
/// `poll`, so it satisfies that rule *while it is keeping up* — which is
/// the state this reservation exists to preserve. Under sustained overload
/// `poll` returns immediately every time and the thread stops yielding,
/// which is exactly the demotion trigger; see the M2-06 SESSION-NOTES,
/// where this is measured rather than assumed.
///
/// Best-effort: a refusal leaves the thread at its default priority, which
/// is the M2-01 behaviour and still correct, just more easily starved.
#[cfg(target_os = "macos")]
pub(crate) fn elevate_receive_thread(flows: usize) -> Option<ThreadReservation> {
    reserve_realtime(RX_PERIOD_NS, receive_computation_ns(flows))
}

/// How often the reservation assumes the RX thread wants CPU.
///
/// At 1080p60 the thread is woken roughly every 27 µs by arriving bursts,
/// so 500 µs is many wakeups long — deliberately: the reservation is a
/// floor on CPU share, not a wakeup timer (research/01 finding 2:
/// per-packet waking is impossible on this platform).
#[cfg(target_os = "macos")]
const RX_PERIOD_NS: u64 = 500_000;

/// CPU to declare for an RX thread carrying `flows` flows.
///
/// # Measured, not guessed (M4-10)
///
/// ADR 0009 clause 2 requires `computation` to be sized from a measured
/// duty cycle, because admission control reserves what is declared. Until
/// M4-10 there was no instrument to measure it with — M4-08 had to read
/// `ps` — and the declaration was a flat 150 µs per 500 µs (30%) for any
/// number of flows.
///
/// [`RxLoopSnapshot::cpu_duty_cycle`](crate::RxLoopSnapshot::cpu_duty_cycle)
/// now answers it directly. On the bench (en5, real 1080p60 at
/// 259k pkt/s, batched reads, 45 s runs, `fixtures/validation/`):
///
/// | flows | RX thread CPU | of which system |
/// |---|---|---|
/// | 1 | 13.7% of a core | 53% |
/// | 3 | 22.4% of a core | 37% |
///
/// A straight line through those two points is 9.4% fixed plus 4.4% per
/// flow — so **yes, it has to scale**, but the fixed term dominates at the
/// flow counts anyone runs, which is why a flat declaration was survivable
/// until now.
///
/// # Headroom, and why this much
///
/// [`HEADROOM_NUMER`]/[`HEADROOM_DENOM`] over the measured figure. Not
/// more: over-declaring is not free — admission control reserves it, and
/// M4-08 noted per-session wiring already declaring 150% of a core at
/// three streams. Not less: the measured figure is a mean over 45 s and
/// the thread's real demand is bursty at the frame period.
///
/// # The two guards
///
/// The kernel validates `50 µs ≤ computation ≤ 50 ms`, so a request is
/// clamped into that range rather than being refused outright and leaving
/// the thread at ordinary priority. The upper clamp is far below the
/// kernel's: a thread that wants more than half its period is not going
/// to be rescued by asking for more, it is the bottleneck, and declaring
/// most of a core makes it harder for every other real-time thread on the
/// machine to be admitted.
///
/// # What this is calibrated on
///
/// The BPF path — Darwin's default since ADR 0012 — with batched reads.
/// The socket path is a different profile and is not separately measured;
/// it is cheaper per packet at the same rate, so the same declaration is
/// conservative there rather than wrong.
#[cfg(target_os = "macos")]
fn receive_computation_ns(flows: usize) -> u64 {
    /// The fixed cost: polling, waking, and the per-batch work that does
    /// not depend on how many flows the batch holds. 9.4% of a 500 µs
    /// period.
    const BASE_NS: u64 = 47_000;
    /// The marginal cost of one more flow, 4.4% of the period.
    const PER_FLOW_NS: u64 = 22_000;
    /// Headroom over the measured mean, as a fraction: 3/2.
    const HEADROOM_NUMER: u64 = 3;
    const HEADROOM_DENOM: u64 = 2;
    /// The kernel's own floor on `computation` (research/02).
    const KERNEL_MIN_NS: u64 = 50_000;
    /// Half the period. See "the two guards" above.
    const MAX_NS: u64 = RX_PERIOD_NS / 2;

    let measured = BASE_NS + PER_FLOW_NS * (flows.max(1) as u64);
    let with_headroom = measured * HEADROOM_NUMER / HEADROOM_DENOM;
    with_headroom.clamp(KERNEL_MIN_NS, MAX_NS)
}

/// Ask for a real-time reservation for the **calling** thread: `computation`
/// nanoseconds of CPU in every `period`, on the Mach time-constraint policy.
///
/// M2-06 established this as the lever that keeps a receive thread running
/// on a busy machine, and M2-10 as the one that keeps the session thread
/// behind it running too. Every rule the two ADRs attach to it lives here so
/// that a caller cannot get it wrong:
///
/// - **`constraint = 2 x computation`** (ADR 0009), computed here rather
///   than passed in: research/02 measured that the kernel silently raises
///   `computation` to `constraint / 2`, so the natural-looking
///   `constraint = period` quietly buys a much larger reservation than
///   intended.
/// - **The readback** (ADR 0011): what comes back is what
///   `thread_policy_get` says is in force, never the request.
///   `KERN_SUCCESS` does not mean "what you asked for", and a caller that
///   logs its request has logged a wish.
/// - **The honesty rule** (ADR 0009 clause 2): the scheduler hard-demotes a
///   real-time thread that never blocks within a period. Only elevate a
///   thread that genuinely sleeps or blocks in every period, and size
///   `computation` from a measured duty cycle rather than from hope —
///   admission control reserves what is declared.
///
/// Returns `None` if the platform has no such band or the kernel refused,
/// which is not an error: the thread keeps running at ordinary priority.
#[cfg(target_os = "macos")]
pub fn reserve_realtime(period_ns: u64, computation_ns: u64) -> Option<ThreadReservation> {
    // ADR 0009's rule, stated as arithmetic so it cannot drift.
    let constraint_ns = computation_ns * 2;

    let period = darwin::ns_to_ticks(period_ns);
    let computation = darwin::ns_to_ticks(computation_ns);
    let constraint = darwin::ns_to_ticks(constraint_ns);

    let mut policy = libc::thread_time_constraint_policy {
        period,
        computation,
        constraint,
        preemptible: 0,
    };

    // SAFETY: `mach_thread_self` returns a send right to the calling
    // thread's port. `thread_policy_set` reads exactly `count` `integer_t`s
    // through the pointer, and `THREAD_TIME_CONSTRAINT_POLICY_COUNT` is the
    // four 32-bit fields of the struct passed, so it cannot read past it.
    // The right is deallocated below, as `mach_thread_self` requires.
    let rc = unsafe {
        let port = darwin::mach_thread_self();
        let rc = libc::thread_policy_set(
            port,
            darwin::THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy as *mut _ as libc::thread_policy_t,
            darwin::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        darwin::mach_port_deallocate(darwin::mach_task_self(), port);
        rc
    };
    if rc != 0 {
        return None;
    }

    // ADR 0009: `KERN_SUCCESS` does not mean "what you asked for". Report
    // what is actually in force, never the request.
    read_thread_reservation()
}

/// Read back the reservation actually in force on the calling thread.
///
/// Called once at startup by [`reserve_realtime`], and again periodically
/// by the TX loop — because ADR 0009 clause 2's demotion is something the
/// kernel does *later*, to a thread that stopped yielding, and a
/// reservation read only at startup can never see it. `get_default` going
/// true is exactly that event: the thread is no longer in the real-time
/// band and is being told the default policy instead.
#[cfg(target_os = "macos")]
pub(crate) fn read_thread_reservation() -> Option<ThreadReservation> {
    let mut policy = libc::thread_time_constraint_policy {
        period: 0,
        computation: 0,
        constraint: 0,
        preemptible: 0,
    };
    let mut count = darwin::THREAD_TIME_CONSTRAINT_POLICY_COUNT;
    let mut get_default: libc::boolean_t = 0;

    // SAFETY: mirrors the set above — `count` describes the same four-field
    // struct, both out-pointers are live locals, and the port right is
    // released immediately after.
    let rc = unsafe {
        let port = darwin::mach_thread_self();
        let rc = libc::thread_policy_get(
            port,
            darwin::THREAD_TIME_CONSTRAINT_POLICY,
            &mut policy as *mut _ as libc::thread_policy_t,
            &mut count,
            &mut get_default,
        );
        darwin::mach_port_deallocate(darwin::mach_task_self(), port);
        rc
    };
    if rc != 0 || get_default != 0 {
        return None;
    }
    Some(ThreadReservation {
        period_ns: darwin::ticks_to_ns(policy.period as u64),
        computation_ns: darwin::ticks_to_ns(policy.computation as u64),
        constraint_ns: darwin::ticks_to_ns(policy.constraint as u64),
        fifo_priority: None,
    })
}

/// CPU the calling thread has used, split into user and system
/// nanoseconds, or `None` where the platform cannot say.
///
/// # Why the RX loop reads this about itself
///
/// A duty cycle taken as "wall time not spent in `poll`" undercounts, and
/// the size of the undercount is exactly what M4-10 is about: the CPU a
/// `poll` or a `read` burns is spent *inside* the syscall, which a wall
/// clock either side of it charges to waiting. At the bench's ~11 000
/// polls a second that is noise; at the ~2.5 million a second immediate
/// mode reached on loopback it is most of the cost. So the loop asks the
/// kernel what it actually used, and
/// [`RxLoopSnapshot`](crate::RxLoopSnapshot) carries both — the wall-clock
/// split for *where* the time went, and this for *how much of it was CPU*.
///
/// The system/user split is the second reason: it is the evidence that a
/// receive thread's cost is syscalls rather than packet work (M4-08 read
/// 86% system from `ps`), and `ps` cannot be put in a bench artifact.
///
/// Not a hot-path call — one Mach RPC, sampled every few dozen rounds of
/// the receive loop, never per packet.
#[cfg(target_os = "macos")]
pub(crate) fn thread_cpu_time() -> Option<(u64, u64)> {
    let mut info = darwin::ThreadBasicInfo::default();
    let mut count = darwin::THREAD_BASIC_INFO_COUNT;

    // SAFETY: `thread_info` writes `count` `integer_t`s through the
    // pointer, and `THREAD_BASIC_INFO_COUNT` is exactly the number of
    // `integer_t` fields in the struct passed, so it cannot write past it.
    // The port right `mach_thread_self` returns is deallocated below, as
    // that call requires.
    let rc = unsafe {
        let port = darwin::mach_thread_self();
        let rc = darwin::thread_info(
            port,
            darwin::THREAD_BASIC_INFO,
            &mut info as *mut _ as *mut libc::integer_t,
            &mut count,
        );
        darwin::mach_port_deallocate(darwin::mach_task_self(), port);
        rc
    };
    if rc != 0 {
        return None;
    }
    let ns = |sec: libc::integer_t, usec: libc::integer_t| {
        (sec.max(0) as u64) * 1_000_000_000 + (usec.max(0) as u64) * 1_000
    };
    Some((
        ns(info.user_time_sec, info.user_time_usec),
        ns(info.system_time_sec, info.system_time_usec),
    ))
}

/// See the Darwin implementation. Linux would read
/// `clock_gettime(CLOCK_THREAD_CPUTIME_ID)`, which does not separate user
/// from system time — a seam to fill when a Linux receive path needs it,
/// not a reason to report half an answer here.
#[cfg(not(target_os = "macos"))]
pub(crate) fn thread_cpu_time() -> Option<(u64, u64)> {
    None
}

/// Linux: what the calling thread's scheduling class is now — `Some` only
/// while it is `SCHED_FIFO`, so a thread that lost its class reads as
/// having no reservation, exactly as a demoted Darwin thread does.
#[cfg(target_os = "linux")]
pub(crate) fn read_thread_reservation() -> Option<ThreadReservation> {
    let mut policy: libc::c_int = 0;
    let mut param = libc::sched_param { sched_priority: 0 };
    // SAFETY: `pthread_self` is always valid for the calling thread, and
    // both out-pointers are live locals of the types the call writes.
    let rc = unsafe { libc::pthread_getschedparam(libc::pthread_self(), &mut policy, &mut param) };
    if rc != 0 || policy != libc::SCHED_FIFO {
        return None;
    }
    Some(ThreadReservation {
        period_ns: 0,
        computation_ns: 0,
        constraint_ns: 0,
        fifo_priority: Some(param.sched_priority.clamp(0, 99) as u8),
    })
}

/// Linux: move the calling thread into `SCHED_FIFO` at `priority` and say
/// what is in force afterwards (LX-09).
///
/// ADR 0009's honesty rule holds here as it does for Mach: a FIFO thread
/// that never blocks starves everything below it on its core, so only a
/// thread that genuinely waits — the RX loop in `poll`, a session between
/// packets — is elevated. The kernel's RT throttle (95% by default) is the
/// backstop under sustained overload, not the plan.
///
/// Refused without `CAP_SYS_NICE` or an `RLIMIT_RTPRIO` at least this high:
/// the thread keeps its ordinary priority and the caller reports `None`.
#[cfg(target_os = "linux")]
fn request_fifo(priority: i32) -> Option<ThreadReservation> {
    let param = libc::sched_param {
        sched_priority: priority,
    };
    // SAFETY: the calling thread's own handle and a live parameter struct.
    let rc = unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
    if rc != 0 {
        return None;
    }
    read_thread_reservation()
}

/// The RX loop's FIFO priority on Linux: above the receive sessions it
/// feeds, because the queue between them is the RX loop's to fill and a
/// session that preempted it would be starving its own input.
#[cfg(target_os = "linux")]
pub(crate) const RX_LOOP_FIFO_PRIORITY: i32 = 30;

/// A receive session's FIFO priority on Linux: below the RX loop (see
/// [`RX_LOOP_FIFO_PRIORITY`]), above everything ordinary.
#[cfg(target_os = "linux")]
pub(crate) const RX_SESSION_FIFO_PRIORITY: i32 = 25;

/// A compressed receiver's decode thread's FIFO priority on Linux (LX-15):
/// below the session that feeds it, for the RX loop's reason — the
/// hand-off between them is the decode thread's to drain, and the session
/// filling it must never wait behind a decode. Above the pacers, because a
/// decode that falls behind costs a whole frame (LX-10) and, on a box that
/// receives and sends, receiving outranks sending (LX-13).
#[cfg(target_os = "linux")]
pub(crate) const RX_DECODE_FIFO_PRIORITY: i32 = 22;

/// A sender's pacer's FIFO priority on Linux (LX-14): below both receive
/// priorities, so a box that receives and sends at once never lets its
/// sending cost it packets on the way in (LX-13: a wall on the-brain loses
/// again the moment a pacer outranks its readers). Above everything
/// ordinary, which is what keeps the pacer on its 1 ms marks.
#[cfg(target_os = "linux")]
pub(crate) const TX_PACER_FIFO_PRIORITY: i32 = 20;

/// The FIFO priority of the threads that feed a pacer on Linux (LX-14):
/// a sender session, a pattern's frame loop, a view's audio pump — what
/// asks [`reserve_realtime`]. Below the pacer, for the RX loop's reason:
/// the queue between them is the pacer's to drain, and a feeder that
/// preempted it would be making its own packets late.
#[cfg(target_os = "linux")]
pub(crate) const TX_FEEDER_FIFO_PRIORITY: i32 = 15;

/// See the Darwin implementation. Linux asks for `SCHED_FIFO` (LX-09).
#[cfg(target_os = "linux")]
pub(crate) fn elevate_receive_thread(_flows: usize) -> Option<ThreadReservation> {
    request_fifo(RX_LOOP_FIFO_PRIORITY)
}

/// The real-time treatment for a sender's **pacer** (`lunalux-tx`): the
/// Mach reservation on Darwin — [`reserve_realtime`], unchanged — and
/// `SCHED_FIFO` at [`TX_PACER_FIFO_PRIORITY`] on Linux (LX-14).
///
/// A pacer sleeps to within its spin margin of every boundary and spins
/// the rest, so it blocks in every period while it keeps up — ADR 0009's
/// condition. Until LX-14 Linux gave it nothing, on the worry that a FIFO
/// thread which spins starves its core: measured on the-brain, the thread
/// at ordinary priority missed a third of its 1 ms marks and sent 3.4 % of
/// its packets late. The spin is the last 50 µs of a period; the kernel's
/// RT throttle (95 %) is the backstop for a pacer that has fallen so far
/// behind it never sleeps, and `missed_boundaries` says so first.
pub(crate) fn elevate_pacer_thread(
    period_ns: u64,
    computation_ns: u64,
) -> Option<ThreadReservation> {
    #[cfg(target_os = "linux")]
    {
        let _ = (period_ns, computation_ns);
        request_fifo(TX_PACER_FIFO_PRIORITY)
    }
    #[cfg(not(target_os = "linux"))]
    {
        reserve_realtime(period_ns, computation_ns)
    }
}

/// See the Darwin implementation. Nowhere else has a reservation to lose.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn read_thread_reservation() -> Option<ThreadReservation> {
    None
}

/// Nothing to ask for on a platform with no real-time class this crate
/// knows how to reach.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn elevate_receive_thread(_flows: usize) -> Option<ThreadReservation> {
    None
}

/// See the Darwin implementation. On Linux it is `SCHED_FIFO` at
/// [`TX_FEEDER_FIFO_PRIORITY`] (LX-14): what asks for it is a thread that
/// feeds a sender — a sender session, a pattern's frame loop, a view's
/// audio pump — and each blocks on its queue or its frame every period.
/// The pacer itself asks `elevate_pacer_thread` (one priority higher);
/// receive threads ask [`reserve_receive_thread`] (higher still). Refused
/// without `CAP_SYS_NICE` or an `RLIMIT_RTPRIO`, and then `None`.
///
/// Until LX-14 this was a no-op on Linux, because the pacer asked for it
/// too and a pacer spins; the pacer now asks for its own.
///
/// LX-16: it also puts the thread where this process's receive or send
/// threads were placed, off the media NIC's receive-interrupt CPUs.
#[cfg(target_os = "linux")]
pub fn reserve_realtime(_period_ns: u64, _computation_ns: u64) -> Option<ThreadReservation> {
    crate::cpus::place_like_the_readers();
    request_fifo(TX_FEEDER_FIFO_PRIORITY)
}

/// Elsewhere a no-op that says so, so a caller needs no `cfg` of its own.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn reserve_realtime(_period_ns: u64, _computation_ns: u64) -> Option<ThreadReservation> {
    None
}

/// The real-time treatment for a **receive** session thread (LX-09): the
/// Mach reservation on Darwin — [`reserve_realtime`], unchanged — and
/// `SCHED_FIFO` at [`RX_SESSION_FIFO_PRIORITY`] on Linux, where the
/// reservation has no counterpart. Receive threads block between packets,
/// which is the condition both classes demand.
///
/// On Linux it also puts the thread where this process's receive readers
/// were placed, off the CPUs the media NIC's receive interrupts run on
/// (LX-16): a real-time thread there starves `ksoftirqd`.
pub fn reserve_receive_thread(period_ns: u64, computation_ns: u64) -> Option<ThreadReservation> {
    #[cfg(target_os = "linux")]
    {
        let _ = (period_ns, computation_ns);
        // LX-16: off the receive interrupts' CPUs, with the readers.
        crate::cpus::place_like_the_readers();
        request_fifo(RX_SESSION_FIFO_PRIORITY)
    }
    #[cfg(not(target_os = "linux"))]
    {
        reserve_realtime(period_ns, computation_ns)
    }
}

/// The real-time treatment for a compressed receiver's **decode** thread
/// (LX-15): the Mach reservation on Darwin — [`reserve_realtime`],
/// unchanged, sized by the caller from the measured decode time — and
/// `SCHED_FIFO` at [`RX_DECODE_FIFO_PRIORITY`] on Linux, between the
/// session that feeds it and the pacers.
///
/// A decode thread blocks on its hand-off between frames and, on a GPU
/// path, on the GPU within one, so it yields every period while it keeps
/// up — the condition both classes demand. Refused without `CAP_SYS_NICE`
/// or an `RLIMIT_RTPRIO`, and then `None`: the thread decodes at ordinary
/// priority, as it did until LX-15.
pub fn reserve_decode_thread(period_ns: u64, computation_ns: u64) -> Option<ThreadReservation> {
    #[cfg(target_os = "linux")]
    {
        let _ = (period_ns, computation_ns);
        // LX-16: off the receive interrupts' CPUs, with the readers.
        crate::cpus::place_like_the_readers();
        request_fifo(RX_DECODE_FIFO_PRIORITY)
    }
    #[cfg(not(target_os = "linux"))]
    {
        reserve_realtime(period_ns, computation_ns)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_priority_tests {
    use super::*;

    /// LX-13's rule, and LX-14's: on a box that receives and sends, the
    /// receive side outranks the send side, and within each side the
    /// thread that drains a queue outranks the thread that fills it.
    #[test]
    fn senders_rank_below_receivers_and_drainers_above_feeders() {
        const {
            assert!(TX_FEEDER_FIFO_PRIORITY < TX_PACER_FIFO_PRIORITY);
            assert!(TX_PACER_FIFO_PRIORITY < RX_DECODE_FIFO_PRIORITY);
            assert!(RX_DECODE_FIFO_PRIORITY < RX_SESSION_FIFO_PRIORITY);
            assert!(RX_SESSION_FIFO_PRIORITY < RX_LOOP_FIFO_PRIORITY);
            assert!(TX_FEEDER_FIFO_PRIORITY >= 1);
        }
    }

    /// Whatever a thread is granted is read back from the kernel, and it is
    /// the priority asked for or nothing. Runs with and without
    /// `CAP_SYS_NICE`: a test binary usually has neither it nor an
    /// `RLIMIT_RTPRIO`, and then both answers are `None`.
    #[test]
    fn the_pacer_and_its_feeders_get_their_priority_or_nothing() {
        for (ask, want) in [
            (
                (|| elevate_pacer_thread(1_000_000, 550_000)) as fn() -> Option<ThreadReservation>,
                TX_PACER_FIFO_PRIORITY,
            ),
            (
                || reserve_realtime(500_000, 100_000),
                TX_FEEDER_FIFO_PRIORITY,
            ),
            (
                || reserve_decode_thread(16_666_667, 1_000_000),
                RX_DECODE_FIFO_PRIORITY,
            ),
        ] {
            let got = std::thread::spawn(ask).join().unwrap();
            if let Some(r) = got {
                assert_eq!(r.fifo_priority, Some(want as u8), "{r:?}");
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod rx_reservation_tests {
    use super::*;

    /// The rule the M4-10 measurements imply, at the flow counts they were
    /// taken at. Pinned so a future retune has to change the numbers here
    /// and therefore has to say why.
    #[test]
    fn the_declaration_scales_with_the_flows_and_leaves_headroom() {
        // 1 flow: measured 13.7% of a 500 us period = 69 us, x1.5.
        assert_eq!(receive_computation_ns(1), 103_500);
        // 3 flows: measured 22.4% = 113 us, x1.5.
        assert_eq!(receive_computation_ns(3), 169_500);
        assert!(
            receive_computation_ns(3) > receive_computation_ns(1),
            "more flows must declare more CPU, or a shared thread is under-declared \
             exactly as M4-08 found"
        );
    }

    /// Both guards, at the ends the kernel and the machine care about.
    #[test]
    fn the_declaration_stays_inside_what_the_kernel_and_the_machine_allow() {
        // Zero flows is not a thing a caller should ask for, but a
        // reservation of zero would be, so it is clamped like any other.
        assert!(receive_computation_ns(0) >= 50_000, "the kernel's floor");
        assert_eq!(
            receive_computation_ns(64),
            RX_PERIOD_NS / 2,
            "a thread that wants more than half its period is the bottleneck; \
             declaring most of a core only makes admission harder for everyone else"
        );
    }

    /// ADR 0009's arithmetic rule, checked on what actually comes back
    /// rather than on what was asked for. Skipped where the kernel refuses
    /// the band, which is not a failure of this crate.
    #[test]
    fn a_granted_reservation_keeps_the_two_to_one_shape() {
        let Some(policy) = reserve_realtime(RX_PERIOD_NS, receive_computation_ns(3)) else {
            return;
        };
        assert!(
            policy.constraint_ns >= policy.computation_ns,
            "the kernel never grants a constraint below the computation: {policy:?}"
        );
    }
}

// =====================================================================
// Burst pacing (TX)
// =====================================================================
//
// Three calls, one per platform pair, are all [`crate::pacer`] needs: read
// the raw counter, convert between its unit and nanoseconds, and block
// until an absolute deadline in it. The unit is deliberately *not*
// nanoseconds on Darwin — `mach_wait_until` takes `mach_absolute_time`
// ticks, and converting a deadline on every wait would round it — so the
// pacer works in "raw units" and only converts when reporting.

/// Read the raw monotonic counter, in the unit [`wait_until_raw`] accepts.
///
/// Darwin: `mach_absolute_time` ticks (~41.7 ns each on Apple Silicon).
/// Elsewhere: nanoseconds from `CLOCK_MONOTONIC`.
#[inline]
pub(crate) fn raw_now() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: no arguments, no pointers; reads a hardware counter.
        unsafe { darwin::mach_absolute_time() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_gettime` writes one `timespec` through the
        // pointer, which is a live local.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
    }
}

/// Nanoseconds → raw units.
#[inline]
pub(crate) fn raw_units_from_ns(ns: u64) -> u64 {
    #[cfg(target_os = "macos")]
    {
        darwin::ns_to_ticks_u64(ns)
    }
    #[cfg(not(target_os = "macos"))]
    {
        ns
    }
}

/// Raw units → nanoseconds.
#[inline]
pub(crate) fn raw_units_to_ns(units: u64) -> u64 {
    #[cfg(target_os = "macos")]
    {
        darwin::ticks_to_ns(units)
    }
    #[cfg(not(target_os = "macos"))]
    {
        units
    }
}

/// Block until `deadline` (raw units), returning immediately if it has
/// already passed.
///
/// Darwin gets `mach_wait_until`, the platform's only absolute-deadline
/// wait. Everywhere else this is a relative `nanosleep` computed from a
/// fresh clock read — which is what the portable fallback can offer, and
/// why the pacer's precision claims are Darwin measurements (research/02).
/// Either way the caller is expected to leave a spin margin: this returns
/// *near* the deadline, not on it.
#[inline]
pub(crate) fn wait_until_raw(deadline: u64) {
    let now = raw_now();
    if deadline <= now {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: scalar argument, no pointers. A deadline already passed
        // returns immediately, which the check above has ruled out anyway.
        unsafe { darwin::mach_wait_until(deadline) };
    }
    #[cfg(not(target_os = "macos"))]
    {
        let remaining = deadline - now;
        let req = libc::timespec {
            tv_sec: (remaining / 1_000_000_000) as libc::time_t,
            tv_nsec: (remaining % 1_000_000_000) as libc::c_long,
        };
        // SAFETY: `nanosleep` reads one `timespec` through the pointer and
        // writes nothing (null remainder pointer).
        unsafe { libc::nanosleep(&req, std::ptr::null_mut()) };
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn raw_units_round_trip_to_nanoseconds() {
        // Not exact — a tick is coarser than a nanosecond on Darwin — but
        // a round trip must land within one tick's worth of the input.
        for ns in [1_000u64, 50_000, 1_000_000, 16_666_667] {
            let back = raw_units_to_ns(raw_units_from_ns(ns));
            let error = back.abs_diff(ns);
            assert!(error <= 100, "{ns} ns round-tripped to {back} ns");
        }
    }

    #[test]
    fn the_raw_counter_advances() {
        let a = raw_now();
        let b = raw_now();
        assert!(b >= a, "raw counter went backwards: {a} then {b}");
    }

    #[test]
    fn waiting_for_a_past_deadline_returns_at_once() {
        let start = raw_now();
        wait_until_raw(start.saturating_sub(raw_units_from_ns(1_000_000)));
        let elapsed_ns = raw_units_to_ns(raw_now().saturating_sub(start));
        assert!(elapsed_ns < 1_000_000, "took {elapsed_ns} ns to not wait");
    }

    #[test]
    fn waiting_reaches_the_deadline() {
        let start = raw_now();
        let deadline = start + raw_units_from_ns(2_000_000);
        wait_until_raw(deadline);
        // Only "not early" is asserted: how *late* a sleep returns is the
        // measurement research/02 owns, and is why the pacer spins the
        // last stretch instead of trusting this call.
        assert!(
            raw_now() >= deadline,
            "wait_until_raw returned before its deadline"
        );
    }
}
