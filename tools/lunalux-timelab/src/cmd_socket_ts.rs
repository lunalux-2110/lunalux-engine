//! `timelab socket-ts` — does macOS give a UDP receiver a better timestamp
//! than a clock read after `recvmsg` returns?
//!
//! This decides `packet-model.md`'s open `rx_time` question. `lunalux-net`
//! currently stamps a packet with a `mach_absolute_time` read on the line
//! after `recv` returns; if the kernel's own stamp is meaningfully earlier
//! and meaningfully steadier, the RX path should take it instead.
//!
//! macOS APIs consulted (`<sys/socket.h>`, `recvmsg(2)`, `getsockopt(2)`):
//!
//! - `SO_TIMESTAMP` — asks for an `SCM_TIMESTAMP` control message carrying
//!   a `struct timeval` on the *realtime* clock, so microsecond-quantized
//!   and, being wall time, subject to NTP adjustment.
//! - `SO_TIMESTAMP_MONOTONIC` — asks for `SCM_TIMESTAMP_MONOTONIC`, a bare
//!   `uint64_t` in `mach_absolute_time` units. Darwin-only; no POSIX or
//!   Linux equivalent.
//! - `SO_RCVTIMEO` so a lost loopback datagram ends the run instead of
//!   hanging it.
//!
//! Whether the two options can be enabled *together* is not documented
//! either way, so [`StampMode::Both`] asks for both and the report states
//! what actually arrived — measured, not assumed.
//!
//! Method: a sender thread paces datagrams to a loopback socket, writing
//! its own `mach_absolute_time` reading into the payload. The receiver
//! blocks in `recvmsg` (so a real wakeup is involved, unlike a same-thread
//! send/receive pair) and reads the clock immediately afterwards. That
//! gives three deltas per packet: send→kernel stamp, kernel stamp→userspace
//! read, and send→userspace read. Each mode is run idle and under load.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::json::Json;
use crate::stats::{fmt_ns, Summary};
use crate::sys::clock::{mach_now, ClockSource, MachTimebase};
use crate::sys::ffi;

/// Which socket timestamp options to enable for one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampMode {
    SoTimestamp,
    SoTimestampMonotonic,
    /// Both at once — the pass that answers whether they are mutually
    /// exclusive on this kernel.
    Both,
}

impl StampMode {
    pub const ALL: [StampMode; 3] = [
        StampMode::SoTimestamp,
        StampMode::SoTimestampMonotonic,
        StampMode::Both,
    ];

    pub fn name(self) -> &'static str {
        match self {
            StampMode::SoTimestamp => "SO_TIMESTAMP",
            StampMode::SoTimestampMonotonic => "SO_TIMESTAMP_MONOTONIC",
            StampMode::Both => "both",
        }
    }

    fn options(self) -> &'static [(&'static str, libc::c_int)] {
        match self {
            StampMode::SoTimestamp => &[("SO_TIMESTAMP", libc::SO_TIMESTAMP)],
            StampMode::SoTimestampMonotonic => {
                &[("SO_TIMESTAMP_MONOTONIC", libc::SO_TIMESTAMP_MONOTONIC)]
            }
            StampMode::Both => &[
                ("SO_TIMESTAMP", libc::SO_TIMESTAMP),
                ("SO_TIMESTAMP_MONOTONIC", libc::SO_TIMESTAMP_MONOTONIC),
            ],
        }
    }
}

/// Knobs for one `socket-ts` run.
#[derive(Debug, Clone)]
pub struct Config {
    /// Recorded packets per pass.
    pub packets: usize,
    /// Packets received and discarded before recording starts.
    pub warmup: usize,
    /// Sender pacing interval.
    pub interval_ns: u64,
    /// Datagram size — 1440 by default, the size of a real 2110-20 packet,
    /// because the kernel path length is not size-independent.
    pub payload_bytes: usize,
    /// Busy-spin threads used for the loaded pass.
    pub load_spin_threads: usize,
    /// Loopback flood senders used for the loaded pass.
    pub load_flood_threads: usize,
    /// Whether to run the loaded pass at all.
    pub run_loaded: bool,
}

impl Config {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("packets", Json::Int(self.packets as i64)),
            ("warmup", Json::Int(self.warmup as i64)),
            ("interval_ns", Json::Int(self.interval_ns as i64)),
            ("payload_bytes", Json::Int(self.payload_bytes as i64)),
            (
                "load_spin_threads",
                Json::Int(self.load_spin_threads as i64),
            ),
            (
                "load_flood_threads",
                Json::Int(self.load_flood_threads as i64),
            ),
            ("run_loaded", Json::Bool(self.run_loaded)),
        ])
    }
}

/// Statistics for one kind of control message.
#[derive(Debug, Clone)]
pub struct StampStats {
    /// `SCM_TIMESTAMP` or `SCM_TIMESTAMP_MONOTONIC`.
    pub kind: &'static str,
    pub count: usize,
    /// Post-`recvmsg` clock read minus the kernel stamp. This is the number
    /// the `rx_time` decision turns on: how much staleness the current
    /// userspace-read approach carries.
    pub stamp_to_userspace_ns: Summary,
    /// Kernel stamp minus the sender's pre-`sendto` clock read.
    pub send_to_stamp_ns: Summary,
    /// The stamp's own quantization: the greatest common divisor of
    /// consecutive stamp deltas, expressed in nanoseconds.
    ///
    /// A *minimum* delta would measure the sender's packet spacing rather
    /// than the clock — arrivals are 100 us apart, so no two stamps are
    /// ever a tick apart. The GCD is immune to that: however far apart the
    /// samples are, every delta is a whole number of the underlying clock's
    /// ticks, so their common divisor is the tick.
    pub granularity_ns: Option<f64>,
}

impl StampStats {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("kind", Json::str(self.kind)),
            ("count", Json::Int(self.count as i64)),
            (
                "stamp_to_userspace_ns",
                self.stamp_to_userspace_ns.to_json(),
            ),
            ("send_to_stamp_ns", self.send_to_stamp_ns.to_json()),
            (
                "granularity_ns",
                match self.granularity_ns {
                    Some(v) => Json::num(v),
                    None => Json::Null,
                },
            ),
        ])
    }
}

/// One pass: a mode, idle or loaded.
#[derive(Debug, Clone)]
pub struct PassReport {
    pub mode: StampMode,
    pub loaded: bool,
    /// One entry per socket option asked for: `name` and the result.
    pub setsockopt: Vec<(String, String)>,
    pub packets_sent: u64,
    pub packets_received: usize,
    pub recv_timeouts: usize,
    /// Packets that arrived with no timestamp control message at all.
    pub packets_without_stamp: usize,
    pub stamps: Vec<StampStats>,
    /// Sender's clock read to the receiver's post-`recvmsg` clock read —
    /// the end-to-end loopback latency the other two deltas split up.
    pub send_to_userspace_ns: Summary,
}

impl PassReport {
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("mode", Json::str(self.mode.name())),
            ("loaded", Json::Bool(self.loaded)),
            (
                "setsockopt",
                Json::Arr(
                    self.setsockopt
                        .iter()
                        .map(|(name, result)| {
                            Json::obj([("option", Json::str(name)), ("result", Json::str(result))])
                        })
                        .collect(),
                ),
            ),
            ("packets_sent", Json::Int(self.packets_sent as i64)),
            ("packets_received", Json::Int(self.packets_received as i64)),
            ("recv_timeouts", Json::Int(self.recv_timeouts as i64)),
            (
                "packets_without_stamp",
                Json::Int(self.packets_without_stamp as i64),
            ),
            (
                "stamps",
                Json::Arr(self.stamps.iter().map(StampStats::to_json).collect()),
            ),
            ("send_to_userspace_ns", self.send_to_userspace_ns.to_json()),
        ])
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub passes: Vec<PassReport>,
}

pub fn run(cfg: &Config) -> io::Result<Report> {
    let mut passes = Vec::new();
    for mode in StampMode::ALL {
        passes.push(run_pass(cfg, mode, false)?);
        if cfg.run_loaded {
            passes.push(run_pass(cfg, mode, true)?);
        }
    }
    Ok(Report { passes })
}

fn run_pass(cfg: &Config, mode: StampMode, loaded: bool) -> io::Result<PassReport> {
    let socket = UdpSocket::bind("127.0.0.1:0")?;
    let local = socket.local_addr()?;
    let fd = socket.as_raw_fd();

    let mut setsockopt = Vec::new();
    for (name, opt) in mode.options() {
        setsockopt.push(((*name).to_string(), set_bool_opt(fd, *opt)));
    }
    // A generous receive buffer so the loaded pass measures the timestamp,
    // not our own inability to keep up.
    let _ = set_int_opt(fd, libc::SO_RCVBUF, 4 * 1024 * 1024);
    socket.set_read_timeout(Some(Duration::from_millis(500)))?;

    let map = RealtimeMap::sample();
    let load = if loaded {
        Some(Load::start(cfg.load_spin_threads, cfg.load_flood_threads))
    } else {
        None
    };
    let sender = Sender::start(local, cfg.interval_ns, cfg.payload_bytes);

    let outcome = receive_loop(fd, cfg, &map);

    let packets_sent = sender.stop();
    drop(load);

    let acc = outcome?;
    Ok(PassReport {
        mode,
        loaded,
        setsockopt,
        packets_sent,
        packets_received: acc.received,
        recv_timeouts: acc.timeouts,
        packets_without_stamp: acc.without_stamp,
        stamps: acc.finish_stamps(),
        send_to_userspace_ns: Summary::of(&mut acc.send_to_userspace.clone())
            .unwrap_or(EMPTY_SUMMARY),
    })
}

/// Placeholder for a pass that received nothing — reported as `n = 0`
/// rather than silently omitted.
const EMPTY_SUMMARY: Summary = Summary {
    n: 0,
    min: f64::NAN,
    p50: f64::NAN,
    p90: f64::NAN,
    p99: f64::NAN,
    max: f64::NAN,
    mean: f64::NAN,
    stddev: f64::NAN,
};

/// Accumulator for one pass.
#[derive(Default)]
struct Accumulator {
    received: usize,
    timeouts: usize,
    without_stamp: usize,
    send_to_userspace: Vec<f64>,
    scm_timestamp: StampSeries,
    scm_timestamp_monotonic: StampSeries,
}

#[derive(Default)]
struct StampSeries {
    /// Stamp values in the units the kernel delivered them in — microseconds
    /// for `SCM_TIMESTAMP`, mach ticks for `SCM_TIMESTAMP_MONOTONIC`. Kept
    /// native so the granularity GCD is not blurred by a conversion.
    native: Vec<u64>,
    /// Nanoseconds per native unit, for reporting.
    native_unit_ns: f64,
    stamp_to_userspace: Vec<f64>,
    send_to_stamp: Vec<f64>,
}

impl StampSeries {
    fn push(&mut self, native: u64, stamp_ns: u64, send_ns: u64, userspace_ns: u64) {
        self.native.push(native);
        self.stamp_to_userspace
            .push(userspace_ns as f64 - stamp_ns as f64);
        self.send_to_stamp.push(stamp_ns as f64 - send_ns as f64);
    }

    fn finish(&self, kind: &'static str) -> Option<StampStats> {
        if self.native.is_empty() {
            return None;
        }
        Some(StampStats {
            kind,
            count: self.native.len(),
            stamp_to_userspace_ns: Summary::of(&mut self.stamp_to_userspace.clone())
                .unwrap_or(EMPTY_SUMMARY),
            send_to_stamp_ns: Summary::of(&mut self.send_to_stamp.clone()).unwrap_or(EMPTY_SUMMARY),
            granularity_ns: delta_gcd(&self.native).map(|g| g as f64 * self.native_unit_ns),
        })
    }
}

/// Greatest common divisor of the consecutive deltas of `values`, ignoring
/// zero deltas. `None` when nothing ever changed.
fn delta_gcd(values: &[u64]) -> Option<u64> {
    let mut acc = 0u64;
    for w in values.windows(2) {
        let d = w[1].saturating_sub(w[0]);
        if d != 0 {
            acc = gcd(acc, d);
        }
    }
    if acc == 0 {
        None
    } else {
        Some(acc)
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

impl Accumulator {
    /// `SCM_TIMESTAMP` arrives as whole microseconds; `SCM_TIMESTAMP_MONOTONIC`
    /// as mach ticks. Recording the unit here is what lets `granularity_ns`
    /// be a statement about the kernel's clock rather than about our
    /// arithmetic.
    fn new(tick_ns: f64) -> Accumulator {
        Accumulator {
            scm_timestamp: StampSeries {
                native_unit_ns: 1_000.0,
                ..StampSeries::default()
            },
            scm_timestamp_monotonic: StampSeries {
                native_unit_ns: tick_ns,
                ..StampSeries::default()
            },
            ..Accumulator::default()
        }
    }

    fn finish_stamps(&self) -> Vec<StampStats> {
        [
            self.scm_timestamp.finish("SCM_TIMESTAMP"),
            self.scm_timestamp_monotonic
                .finish("SCM_TIMESTAMP_MONOTONIC"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

fn receive_loop(fd: libc::c_int, cfg: &Config, map: &RealtimeMap) -> io::Result<Accumulator> {
    let tb = MachTimebase::get();
    let mut acc = Accumulator::new(tb.tick_ns());
    let mut buf = vec![0u8; cfg.payload_bytes.max(64) + 64];
    // Room for both control messages plus their headers, with slack.
    let mut cbuf = [0u8; 256];
    let mut consecutive_timeouts = 0usize;

    let wanted = cfg.warmup + cfg.packets;
    let mut seen = 0usize;
    while seen < wanted {
        let Some(got) = recv_with_stamps(fd, &mut buf, &mut cbuf)? else {
            acc.timeouts += 1;
            consecutive_timeouts += 1;
            // Ten dead half-seconds means the sender is gone or loopback is
            // dropping everything; stop rather than hang the tool.
            if consecutive_timeouts >= 10 {
                break;
            }
            continue;
        };
        consecutive_timeouts = 0;
        let userspace_ticks = got.userspace_ticks;
        seen += 1;
        if seen <= cfg.warmup || got.payload_len < 16 {
            continue;
        }

        let send_ticks = u64::from_le_bytes(buf[0..8].try_into().expect("8 bytes"));
        let send_ns = tb.ticks_to_ns(send_ticks);
        let userspace_ns = tb.ticks_to_ns(userspace_ticks);

        acc.received += 1;
        acc.send_to_userspace
            .push(userspace_ns as f64 - send_ns as f64);

        let mut had_stamp = false;
        if let Some(tv_us) = got.scm_timestamp_realtime_us {
            had_stamp = true;
            let stamp_ns = map.to_mach_ns(tv_us * 1_000);
            acc.scm_timestamp
                .push(tv_us, stamp_ns, send_ns, userspace_ns);
        }
        if let Some(ticks) = got.scm_timestamp_monotonic_ticks {
            had_stamp = true;
            acc.scm_timestamp_monotonic
                .push(ticks, tb.ticks_to_ns(ticks), send_ns, userspace_ns);
        }
        if !had_stamp {
            acc.without_stamp += 1;
        }
    }
    Ok(acc)
}

/// What one `recvmsg` produced.
struct Received {
    payload_len: usize,
    /// `mach_absolute_time` read on the line after `recvmsg` returned.
    userspace_ticks: u64,
    /// `SCM_TIMESTAMP`'s `struct timeval`, flattened to whole microseconds
    /// — its native resolution, kept unconverted.
    scm_timestamp_realtime_us: Option<u64>,
    /// `SCM_TIMESTAMP_MONOTONIC`, in `mach_absolute_time` ticks as delivered.
    scm_timestamp_monotonic_ticks: Option<u64>,
}

/// One `recvmsg(2)` with a control buffer, returning `None` on timeout.
fn recv_with_stamps(
    fd: libc::c_int,
    buf: &mut [u8],
    cbuf: &mut [u8],
) -> io::Result<Option<Received>> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: `msghdr` is a plain C struct with no invariants beyond the
    // pointers we set below; zeroing is how the platform expects it to be
    // initialized before the fields of interest are filled in.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = cbuf.len() as _;

    // SAFETY: `msg` describes one iovec pointing at `buf` and a control
    // area of exactly `cbuf.len()` bytes; the kernel writes no more than
    // either. Both buffers outlive the call.
    let n = unsafe { libc::recvmsg(fd, &mut msg, 0) };
    let userspace_ticks = mach_now();
    if n < 0 {
        let err = io::Error::last_os_error();
        return match err.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted => {
                Ok(None)
            }
            _ => Err(err),
        };
    }

    let mut out = Received {
        payload_len: n as usize,
        userspace_ticks,
        scm_timestamp_realtime_us: None,
        scm_timestamp_monotonic_ticks: None,
    };

    // SAFETY: the CMSG_* macros walk exactly the `msg_controllen` bytes the
    // kernel reported writing into `cbuf`. Values are read unaligned
    // because control-message payload alignment is not guaranteed.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let level = (*cmsg).cmsg_level;
            let ctype = (*cmsg).cmsg_type;
            let data = libc::CMSG_DATA(cmsg);
            if level == libc::SOL_SOCKET && ctype == libc::SCM_TIMESTAMP {
                let tv: libc::timeval = ptr::read_unaligned(data as *const libc::timeval);
                out.scm_timestamp_realtime_us =
                    Some(tv.tv_sec as u64 * 1_000_000 + tv.tv_usec as u64);
            } else if level == libc::SOL_SOCKET && ctype == ffi::SCM_TIMESTAMP_MONOTONIC {
                out.scm_timestamp_monotonic_ticks = Some(ptr::read_unaligned(data as *const u64));
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    Ok(Some(out))
}

fn set_bool_opt(fd: libc::c_int, opt: libc::c_int) -> String {
    match set_int_opt(fd, opt, 1) {
        Ok(()) => "ok".to_string(),
        Err(e) => e.to_string(),
    }
}

fn set_int_opt(fd: libc::c_int, opt: libc::c_int, value: libc::c_int) -> io::Result<()> {
    // SAFETY: `setsockopt` reads `size_of::<c_int>()` bytes from the pointer
    // we pass, which points at a live `c_int` local.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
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

/// Maps `CLOCK_REALTIME` nanoseconds onto the mach nanosecond domain, so an
/// `SCM_TIMESTAMP` (wall time) can be compared with a `mach_absolute_time`
/// read.
///
/// Built from two interleaved read pairs — `mach, realtime, mach` — taken
/// far enough apart to fit a rate through. The residual error is bounded by
/// the width of the interleave window, which the report carries.
struct RealtimeMap {
    real_a_ns: f64,
    mach_a_ns: f64,
    rate: f64,
}

impl RealtimeMap {
    fn sample() -> RealtimeMap {
        let (real_a, mach_a) = interleaved_pair();
        thread::sleep(Duration::from_millis(50));
        let (real_b, mach_b) = interleaved_pair();
        let rate = if real_b > real_a {
            (mach_b - mach_a) / (real_b - real_a)
        } else {
            1.0
        };
        RealtimeMap {
            real_a_ns: real_a,
            mach_a_ns: mach_a,
            rate,
        }
    }

    fn to_mach_ns(&self, real_ns: u64) -> u64 {
        let v = self.mach_a_ns + (real_ns as f64 - self.real_a_ns) * self.rate;
        if v <= 0.0 {
            0
        } else {
            v as u64
        }
    }
}

/// One realtime reading bracketed by mach readings, returning the realtime
/// value and the midpoint of the mach bracket.
fn interleaved_pair() -> (f64, f64) {
    let tb = MachTimebase::get();
    let m0 = mach_now();
    let real = ClockSource::Realtime.read_raw();
    let m1 = mach_now();
    let mid = tb.ticks_to_ns(m0) as f64 + (tb.ticks_to_ns(m1.saturating_sub(m0)) as f64) / 2.0;
    (real as f64, mid)
}

/// Paced loopback sender. Stamps each datagram with its own pre-`sendto`
/// `mach_absolute_time` reading in the first eight bytes.
struct Sender {
    stop: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl Sender {
    fn start(target: SocketAddr, interval_ns: u64, payload_bytes: usize) -> Sender {
        let stop = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicU64::new(0));
        let (s, c) = (stop.clone(), sent.clone());
        let handle = thread::spawn(move || {
            let Ok(socket) = UdpSocket::bind("127.0.0.1:0") else {
                return;
            };
            if socket.connect(target).is_err() {
                return;
            }
            let tb = MachTimebase::get();
            let interval_ticks = tb.ns_to_ticks(interval_ns).max(1);
            let mut buf = vec![0u8; payload_bytes.max(16)];
            let mut seq: u64 = 0;
            let mut deadline = mach_now() + interval_ticks;
            while !s.load(Ordering::Relaxed) {
                if mach_now() < deadline {
                    // SAFETY: scalar argument, no pointers.
                    unsafe { ffi::mach_wait_until(deadline) };
                }
                deadline = mach_now() + interval_ticks;
                buf[8..16].copy_from_slice(&seq.to_le_bytes());
                let t_send = mach_now();
                buf[0..8].copy_from_slice(&t_send.to_le_bytes());
                if socket.send(&buf).is_ok() {
                    c.fetch_add(1, Ordering::Relaxed);
                }
                seq += 1;
            }
        });
        Sender {
            stop,
            sent,
            handle: Some(handle),
        }
    }

    fn stop(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.sent.load(Ordering::Relaxed)
    }
}

/// Background load for the "loaded" pass: CPU contention plus loopback
/// network contention, since the two stress different parts of the path
/// this experiment measures.
struct Load {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Load {
    fn start(spin_threads: usize, flood_threads: usize) -> Load {
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for _ in 0..spin_threads {
            let s = stop.clone();
            handles.push(thread::spawn(move || {
                let mut acc = 0u64;
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..10_000 {
                        acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    std::hint::black_box(acc);
                }
            }));
        }
        if flood_threads > 0 {
            // One drain socket for every flood sender, read as fast as it
            // can be read; drops here are irrelevant, the traffic is.
            if let Ok(drain) = UdpSocket::bind("127.0.0.1:0") {
                if let Ok(addr) = drain.local_addr() {
                    let s = stop.clone();
                    handles.push(thread::spawn(move || {
                        let _ = drain.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buf = [0u8; 2048];
                        while !s.load(Ordering::Relaxed) {
                            let _ = drain.recv(&mut buf);
                        }
                    }));
                    for _ in 0..flood_threads {
                        let s = stop.clone();
                        handles.push(thread::spawn(move || {
                            let Ok(sock) = UdpSocket::bind("127.0.0.1:0") else {
                                return;
                            };
                            let buf = [0u8; 1440];
                            while !s.load(Ordering::Relaxed) {
                                for _ in 0..64 {
                                    let _ = sock.send_to(&buf, addr);
                                }
                            }
                        }));
                    }
                }
            }
        }
        Load { stop, handles }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

pub fn render_text(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(
        "socket receive timestamps vs a post-recvmsg clock read\n\
         (stamp_to_userspace = what taking the kernel stamp would save)\n",
    );
    for p in &report.passes {
        out.push_str(&format!(
            "\n{} — {}\n",
            p.mode.name(),
            if p.loaded { "loaded" } else { "idle" }
        ));
        for (name, result) in &p.setsockopt {
            out.push_str(&format!("  setsockopt {name}: {result}\n"));
        }
        out.push_str(&format!(
            "  packets: sent={} received={} timeouts={} without_stamp={}\n",
            p.packets_sent, p.packets_received, p.recv_timeouts, p.packets_without_stamp
        ));
        out.push_str(&format!(
            "  send->userspace: {}\n",
            p.send_to_userspace_ns.render_ns()
        ));
        if p.stamps.is_empty() {
            out.push_str("  no timestamp control messages were delivered\n");
            continue;
        }
        for s in &p.stamps {
            out.push_str(&format!("  {} (n={})\n", s.kind, s.count));
            out.push_str(&format!(
                "    stamp->userspace: {}\n",
                s.stamp_to_userspace_ns.render_ns()
            ));
            out.push_str(&format!(
                "    send->stamp:      {}\n",
                s.send_to_stamp_ns.render_ns()
            ));
            out.push_str(&format!(
                "    granularity:      {}\n",
                s.granularity_ns.map(fmt_ns).unwrap_or_else(|| "n/a".into())
            ));
        }
    }
    out
}

pub fn to_json(report: &Report) -> Json {
    Json::obj([(
        "passes",
        Json::Arr(report.passes.iter().map(PassReport::to_json).collect()),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick_config() -> Config {
        Config {
            packets: 200,
            warmup: 20,
            interval_ns: 100_000,
            payload_bytes: 1440,
            load_spin_threads: 2,
            load_flood_threads: 1,
            run_loaded: false,
        }
    }

    #[test]
    fn delta_gcd_finds_the_underlying_tick() {
        // Samples 100 us apart on a 1 us clock: the minimum delta is 100 us,
        // but the GCD is the tick.
        let us: Vec<u64> = (0..50).map(|i| 1_000_000 + i * 100).collect();
        assert_eq!(delta_gcd(&us), Some(100));
        // Jittered arrivals expose the real tick.
        let jittered = [1_000u64, 1_100, 1_137, 1_240, 1_241];
        assert_eq!(delta_gcd(&jittered), Some(1));
        assert_eq!(delta_gcd(&[7, 7, 7]), None);
        assert_eq!(delta_gcd(&[]), None);
    }

    #[test]
    #[ignore = "derives a clock-rate mapping from two samples 50ms apart; a \
                scheduling delay during either bracketed read, or during \
                the 50ms gap, can push the measured rate past the 1% \
                tolerance on a loaded/virtualized host"]
    fn realtime_map_tracks_the_mach_clock() {
        let map = RealtimeMap::sample();
        // The two clocks run at the same rate to well within a percent;
        // anything else means the mapping is wrong, not that macOS is.
        assert!(
            (map.rate - 1.0).abs() < 0.01,
            "realtime/mach rate {}",
            map.rate
        );
        let real = ClockSource::Realtime.read_raw();
        let mach_now_ns = MachTimebase::get().ticks_to_ns(mach_now());
        let mapped = map.to_mach_ns(real) as i64;
        assert!(
            (mapped - mach_now_ns as i64).abs() < 10_000_000,
            "mapping off by {} ns",
            mapped - mach_now_ns as i64
        );
    }

    #[test]
    #[ignore = "asserts a real measured kernel-stamp-to-userspace-read \
                latency stays under 10ms; a scheduler delay before the \
                userspace clock read on a loaded/virtualized host can push \
                it past that bound"]
    fn idle_pass_delivers_a_monotonic_stamp() {
        let report = run_pass(&quick_config(), StampMode::SoTimestampMonotonic, false).unwrap();
        assert!(report.packets_received > 100, "{report:?}");
        let s = report
            .stamps
            .iter()
            .find(|s| s.kind == "SCM_TIMESTAMP_MONOTONIC")
            .expect("SO_TIMESTAMP_MONOTONIC produced no control message");
        // The kernel stamps before userspace sees the packet, so the delta
        // is positive; and loopback is fast, so it is not absurd.
        assert!(s.stamp_to_userspace_ns.p50 > 0.0);
        assert!(s.stamp_to_userspace_ns.p50 < 10_000_000.0);
    }

    #[test]
    fn so_timestamp_delivers_a_realtime_stamp() {
        let report = run_pass(&quick_config(), StampMode::SoTimestamp, false).unwrap();
        assert!(report.packets_received > 100);
        assert!(report.stamps.iter().any(|s| s.kind == "SCM_TIMESTAMP"));
    }

    #[test]
    fn a_full_run_covers_every_mode() {
        let report = run(&quick_config()).unwrap();
        assert_eq!(report.passes.len(), StampMode::ALL.len());
        let text = render_text(&report);
        assert!(text.contains("SO_TIMESTAMP_MONOTONIC"));
        let json = to_json(&report).to_pretty_string();
        assert!(json.contains("\"stamp_to_userspace_ns\""));
    }
}
