//! How busy this machine is, measured by the engine itself (TOOL-06, ADR
//! 0034 §4).
//!
//! The owner, 2026-09-26: *"i'd rather present the user with the
//! utilization numbers, that way i could see that from within lunalux
//! rather than having to open activity monitor to answer why is something
//! slow."* So once a second this module reads the machine's own counters —
//! CPU (the whole machine and each process), memory, GPU, and the bytes
//! every network interface has moved — turns two readings into rates, and
//! publishes one JSON document. The same document is served on the node
//! service (`/node-service/v1/utilization`) and on the automation API
//! (`/api/v1/utilization`), drawn by the Utilization page, and written to
//! the run log when logging is on.
//!
//! # What "10 Gb/s" means here
//!
//! Ethernet is full duplex: a 10 Gb/s link carries 10 Gb/s *in* and 10
//! Gb/s *out* at the same time. So a NIC's fraction is per direction —
//! 3 Gb/s in and 3 Gb/s out on a 10 Gb/s link is 30 % busy each way, not
//! 60 % — and the fraction a row turns red on is the busier direction's
//! (the owner chose this over the brief's summed "6 of 10", 2026-09-26).
//!
//! # LunaLux's own traffic
//!
//! Beside each interface's totals the document says what LunaLux itself
//! accounts for, so traffic nobody here started shows up as the
//! difference. A sender row is *measured*: `lunalux-pattern` reports its
//! own payload and packet counts, and the headers each packet carries on
//! the wire are added so the figure compares with the NIC's. A receiver
//! row is *measured* too since N-13: every receiver on this machine's node
//! — a viewer window, a wall tile, an OBS source — reports what it gets
//! through the node service, headers included, and its row carries that
//! report (frames per second, loss, damage, how long since its last
//! frame). Only a Watch window, which is not a receiver on the node, is
//! still *estimated* from its stream's format and marked so.
//!
//! # What this machine can receive with
//!
//! The document also says how many BPF capture devices this machine can
//! open (macOS; `null` elsewhere). Each receiving process holds one, and a
//! machine that runs out drops its next receiver onto the socket path,
//! which loses packets (R-40) — so a network view reading another
//! machine's document can warn about it the way that machine's own page
//! does.
//!
//! # Where the numbers come from
//!
//! Only the operating system's own counters, read without privileges:
//! `host_statistics`/`proc_pidinfo`/`sysctl(NET_RT_IFLIST2)`/IOKit on
//! macOS, `/proc` and `/sys` on Linux, and NVML (loaded at run time, never
//! linked) for an NVIDIA GPU. Anything a machine cannot say is `null` in
//! the document and "unknown" on the page — never a zero.

use std::collections::HashMap;

use serde_json::{json, Value};

use lunalux_node_service::report::{report_json, ReceiverReport};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod nvml;
// The text formats of `/proc` and `/sys` are parsed by plain functions that
// build everywhere, so the parsing is tested on the Mac too — only the
// file reads are Linux's own.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod procfs;
mod rate;
mod sampler;

pub use rate::{format_bps, WIRE_HEADER_BYTES};
pub(crate) use sampler::watch_report_key;
pub use sampler::{spawn, Sampler};

/// Above this fraction of what it can do, a CPU, a GPU or a direction of a
/// network link is drawn red — here and in the network view (N-12).
pub const HOT: f64 = 0.9;

/// How many of the busiest processes that are *not* LunaLux's own the
/// document names, beside every LunaLux process. "Why is OBS slow" is
/// usually answered by something that is not LunaLux; three is enough to
/// name it without becoming Activity Monitor.
pub const OTHER_PROCESSES: usize = 3;

/// One reading of the machine's cumulative counters. Two of these, a known
/// time apart, make one [`Utilization`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counters {
    /// Logical CPUs — what a process's "100 %" is one of.
    pub cores: u32,
    /// All CPUs' time since boot, busy and idle, in the OS's own ticks.
    pub cpu: Option<CpuTicks>,
    /// Every process this user can read the CPU time of.
    pub processes: Vec<ProcessTime>,
    pub memory: Option<Memory>,
    pub nics: Vec<NicCounters>,
    /// Instantaneous, not cumulative: the GPU APIs report a recent
    /// average themselves.
    pub gpus: Vec<GpuReading>,
}

/// Time the CPUs spent working and idle, cumulative.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTicks {
    pub busy: u64,
    pub idle: u64,
}

/// One process's CPU time so far, both user and system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessTime {
    pub pid: u32,
    pub name: String,
    pub cpu_ns: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Memory {
    /// What Activity Monitor calls "Memory Used" (app + wired +
    /// compressed); on Linux, total less `MemAvailable`.
    pub used_bytes: u64,
    pub total_bytes: u64,
}

/// One interface's byte counters since it came up, and its link speed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NicCounters {
    pub name: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// The negotiated speed, per direction. `None` where the driver does
    /// not say (Wi-Fi on macOS, a virtual interface).
    pub link_bps: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuReading {
    pub name: String,
    /// 0–100, the driver's own recent average. `None` when the GPU is
    /// there but will not say.
    pub percent: Option<f64>,
    /// The graphics clock right now. Apple Silicon does not publish one
    /// without root (`powermetrics`), so on a Mac this is `None`.
    pub clock_mhz: Option<u32>,
}

/// Which way a LunaLux session's traffic goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// A sender: bytes out.
    Out,
    /// A receiver: bytes in.
    In,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Out => "out",
            Direction::In => "in",
        }
    }
}

/// What a LunaLux session can say about its own traffic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Amount {
    /// Bytes on the wire so far, headers included — a measured rate.
    WireBytes(u64),
    /// The rate its format implies, when the format fixes one — an
    /// estimate. `None` for a stream whose rate its format does not fix
    /// (compressed video).
    Format(Option<f64>),
    /// What the receiver itself reported getting (N-13) — measured, with
    /// the rest of its report beside the rate.
    Reported(ReceiverReport),
}

/// One of this engine's senders or receivers, as the sampler is told about
/// it each second.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTraffic {
    /// Stable across seconds, so a byte count can be differenced.
    pub key: String,
    /// What the operator knows it as.
    pub label: String,
    pub kind: &'static str,
    pub direction: Direction,
    pub amount: Amount,
    /// The NMOS id of the receiver this row is (N-13), so a network view
    /// reading another machine's document can lay the row's report over
    /// the destination a controller lists. `None` for anything that is not
    /// a receiver on the node.
    pub id: Option<String>,
}

/// What the sampler needs to know about the machine that is not a counter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// The node's label (`<host>`), so a document read elsewhere says
    /// whose it is.
    pub host: String,
    /// The media interface: where LunaLux's own sessions send and receive.
    pub media_interface: Option<String>,
    /// The interface the NMOS node is published on, when it is set apart
    /// from media (ADR 0020).
    pub node_interface: Option<String>,
    /// How many BPF capture devices this process may open — `None` where
    /// there is no BPF receive path (off Darwin). See the module docs.
    pub bpf_devices_usable: Option<u32>,
    /// The ceiling on one capture buffer, in bytes (R-44) — `None` where
    /// there is no BPF receive path.
    pub bpf_max_buffer_bytes: Option<usize>,
}

/// Below this many usable BPF devices a busy machine runs out: each
/// receiving process, the PTP follower and a probe holds one (R-40).
pub const BPF_DEVICES_WANTED: u32 = 8;

/// One interface over one interval.
#[derive(Debug, Clone, PartialEq)]
pub struct NicRate {
    pub name: String,
    pub link_bps: Option<u64>,
    pub rx_bps: f64,
    pub tx_bps: f64,
    /// This interval's reading of the interface was missed — it was absent
    /// from the list, or its counter went backwards — so the rates are the
    /// last ones measured. The row stays where it was (R-47).
    pub stale: bool,
}

impl NicRate {
    pub fn rx_fraction(&self) -> Option<f64> {
        fraction(self.rx_bps, self.link_bps)
    }

    pub fn tx_fraction(&self) -> Option<f64> {
        fraction(self.tx_bps, self.link_bps)
    }

    /// The busier direction's fraction — the one that runs out first.
    pub fn fraction(&self) -> Option<f64> {
        match (self.rx_fraction(), self.tx_fraction()) {
            (Some(rx), Some(tx)) => Some(rx.max(tx)),
            _ => None,
        }
    }
}

fn fraction(bps: f64, link: Option<u64>) -> Option<f64> {
    link.filter(|&l| l > 0).map(|l| bps / l as f64)
}

/// One process over one interval. `percent` is Activity Monitor's: 100 is
/// one whole core.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRate {
    pub pid: u32,
    pub name: String,
    pub percent: f64,
    pub lunalux: bool,
}

/// One LunaLux session over one interval.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRate {
    pub label: String,
    pub kind: &'static str,
    pub direction: Direction,
    /// `None` when neither a count nor the format gives a rate.
    pub bps: Option<f64>,
    /// From the format rather than counted.
    pub estimated: bool,
    /// A receiver's own report of what it is getting (N-13), when it made
    /// one.
    pub report: Option<ReceiverReport>,
    /// See [`SessionTraffic::id`].
    pub id: Option<String>,
}

/// The machine over the last interval: what the page, the API and the log
/// all show.
#[derive(Debug, Clone, PartialEq)]
pub struct Utilization {
    pub host: String,
    pub at_unix_ms: u64,
    pub interval_ms: u64,
    pub cores: u32,
    /// The whole machine, 0–1.
    pub cpu: Option<f64>,
    /// LunaLux's own processes together, as a fraction of the whole
    /// machine (so it compares with `cpu`).
    pub lunalux_cpu: Option<f64>,
    pub memory: Option<Memory>,
    pub gpus: Vec<GpuReading>,
    pub nics: Vec<NicRate>,
    pub media_interface: Option<String>,
    pub node_interface: Option<String>,
    pub sessions: Vec<SessionRate>,
    /// LunaLux processes first, busiest first, then the busiest others.
    pub processes: Vec<ProcessRate>,
    /// See [`Context::bpf_devices_usable`].
    pub bpf_devices_usable: Option<u32>,
    /// See [`Context::bpf_max_buffer_bytes`].
    pub bpf_max_buffer_bytes: Option<usize>,
}

impl Utilization {
    /// Everything LunaLux's own sessions account for, out and in.
    pub fn lunalux_bps(&self) -> (f64, f64) {
        // Folded from +0.0: an empty `f64` sum is -0.0, which a JSON
        // reader prints as "-0".
        let sum = |direction| {
            self.sessions
                .iter()
                .filter(|s| s.direction == direction)
                .filter_map(|s| s.bps)
                .fold(0.0, |total, bps| total + bps)
        };
        (sum(Direction::In), sum(Direction::Out))
    }

    /// Whether anything is past [`HOT`].
    pub fn hot(&self) -> bool {
        let gpu_hot = self
            .gpus
            .iter()
            .any(|g| g.percent.is_some_and(|p| p / 100.0 > HOT));
        self.cpu.is_some_and(|c| c > HOT)
            || gpu_hot
            || self
                .nics
                .iter()
                .any(|n| n.fraction().is_some_and(|f| f > HOT))
    }

    /// The document `/api/v1/utilization` and the node service serve.
    ///
    /// Fractions are 0–1 and rates are bits per second throughout, so a
    /// client (the network view, an automation system) computes nothing
    /// and chooses its own units. `null` is "this machine cannot say",
    /// never zero.
    pub fn to_json(&self) -> Value {
        let (lunalux_rx, lunalux_tx) = self.lunalux_bps();
        let media = self
            .media_interface
            .as_deref()
            .and_then(|name| self.nics.iter().find(|n| n.name == name));
        let role = |name: &str| {
            let media = self.media_interface.as_deref() == Some(name);
            let node = self.node_interface.as_deref() == Some(name);
            match (media, node) {
                (true, true) => Some("media+node"),
                (true, false) => Some("media"),
                (false, true) => Some("node"),
                (false, false) => None,
            }
        };
        json!({
            "host": self.host,
            "at_unix_ms": self.at_unix_ms,
            "interval_ms": self.interval_ms,
            "hot_above": HOT,
            "hot": self.hot(),
            "cpu": {
                "fraction": self.cpu,
                "cores": self.cores,
                "lunalux_fraction": self.lunalux_cpu,
            },
            "memory": self.memory.map(|m| json!({
                "used_bytes": m.used_bytes,
                "total_bytes": m.total_bytes,
                "fraction": (m.total_bytes > 0).then(|| m.used_bytes as f64 / m.total_bytes as f64),
            })),
            "gpus": self.gpus.iter().map(|g| json!({
                "name": g.name,
                "fraction": g.percent.map(|p| p / 100.0),
                "clock_mhz": g.clock_mhz,
            })).collect::<Vec<_>>(),
            "nics": self.nics.iter().map(|n| json!({
                "name": n.name,
                "role": role(&n.name),
                "link_bps": n.link_bps,
                "rx_bps": n.rx_bps.round(),
                "tx_bps": n.tx_bps.round(),
                "rx_fraction": n.rx_fraction(),
                "tx_fraction": n.tx_fraction(),
                "fraction": n.fraction(),
                "hot": n.fraction().is_some_and(|f| f > HOT),
                "stale": n.stale,
            })).collect::<Vec<_>>(),
            "lunalux": {
                "interface": self.media_interface,
                "rx_bps": lunalux_rx.round(),
                "tx_bps": lunalux_tx.round(),
                // What the media interface moved that no LunaLux session
                // accounts for — OBS's own output, a second app, a
                // backup. Null when there is no media interface to
                // compare with.
                "other_rx_bps": media.map(|m| (m.rx_bps - lunalux_rx).max(0.0).round()),
                "other_tx_bps": media.map(|m| (m.tx_bps - lunalux_tx).max(0.0).round()),
                "sessions": self.sessions.iter().map(|s| json!({
                    "label": s.label,
                    "id": s.id,
                    "kind": s.kind,
                    "direction": s.direction.as_str(),
                    "bps": s.bps.map(f64::round),
                    "estimated": s.estimated,
                    // N-13: frames per second, loss, damage, last-frame
                    // age and the signal the receiver judges from them.
                    // Absent from a sender and from an estimated row.
                    "report": s.report.as_ref().map(report_json),
                })).collect::<Vec<_>>(),
            },
            // What this machine can receive with (N-13, R-40): a network
            // view warns below `bpf_devices_wanted` as the machine's own
            // page does. `null` off Darwin.
            "receive": {
                "bpf_devices_usable": self.bpf_devices_usable,
                "bpf_devices_wanted": BPF_DEVICES_WANTED,
                // R-44: how far one tap can grow before it drops (N-12).
                "max_buffer_bytes": self.bpf_max_buffer_bytes,
            },
            "processes": self.processes.iter().map(|p| json!({
                "pid": p.pid,
                "name": p.name,
                "cpu_percent": (p.percent * 10.0).round() / 10.0,
                "lunalux": p.lunalux,
            })).collect::<Vec<_>>(),
        })
    }

    /// Writes this interval into the run log (L-01), when it is on.
    ///
    /// Events rather than a new record kind: an interval is a handful of
    /// named numbers per subject — the machine, each interface, each
    /// session, each named process — which is exactly what an event
    /// carries, and TOOL-05's graphs read them by `event` and `subject`.
    pub fn log(&self) {
        if !lunalux_log::is_on() {
            return;
        }
        let (lunalux_rx, lunalux_tx) = self.lunalux_bps();
        let gpu = self.gpus.first();
        let opt = |v: Option<f64>| v.map_or(lunalux_log::Value::Null, lunalux_log::Value::F64);
        lunalux_log::event("utilization")
            .about(&self.host)
            .field("interval_ms", self.interval_ms)
            .field("cpu_fraction", opt(self.cpu))
            .field("lunalux_cpu_fraction", opt(self.lunalux_cpu))
            .field(
                "memory_used_bytes",
                self.memory.map_or(lunalux_log::Value::Null, |m| {
                    lunalux_log::Value::U64(m.used_bytes)
                }),
            )
            .field(
                "memory_total_bytes",
                self.memory.map_or(lunalux_log::Value::Null, |m| {
                    lunalux_log::Value::U64(m.total_bytes)
                }),
            )
            .field(
                "gpu_fraction",
                opt(gpu.and_then(|g| g.percent).map(|p| p / 100.0)),
            )
            .field(
                "gpu_clock_mhz",
                gpu.and_then(|g| g.clock_mhz)
                    .map_or(lunalux_log::Value::Null, |c| {
                        lunalux_log::Value::U64(c.into())
                    }),
            )
            .field("lunalux_rx_bps", lunalux_rx)
            .field("lunalux_tx_bps", lunalux_tx)
            .emit();
        for nic in &self.nics {
            lunalux_log::event("nic_utilization")
                .about(&nic.name)
                .field("rx_bps", nic.rx_bps)
                .field("tx_bps", nic.tx_bps)
                .field(
                    "link_bps",
                    nic.link_bps
                        .map_or(lunalux_log::Value::Null, lunalux_log::Value::U64),
                )
                .field("fraction", opt(nic.fraction()))
                .emit();
        }
        for session in &self.sessions {
            let mut event = lunalux_log::event("session_rate")
                .about(&session.label)
                .field("kind", session.kind)
                .field("direction", session.direction.as_str())
                .field("bps", opt(session.bps))
                .field("estimated", session.estimated);
            if let Some(report) = &session.report {
                let millis = |d: Option<std::time::Duration>| {
                    d.map_or(lunalux_log::Value::Null, |d| {
                        lunalux_log::Value::U64(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                    })
                };
                event = event
                    .field("frames_per_s", report.frames_per_s)
                    .field("packets_lost", report.packets_lost)
                    .field("frames_damaged", report.frames_damaged)
                    .field("last_frame_age_ms", millis(report.last_frame_age))
                    .field(
                        "signal",
                        report
                            .signal()
                            .map_or(lunalux_log::Value::Null, lunalux_log::Value::Bool),
                    );
            }
            event.emit();
        }
        for process in &self.processes {
            lunalux_log::event("process_cpu")
                .about(&process.name)
                .field("pid", u64::from(process.pid))
                .field("cpu_percent", process.percent)
                .field("lunalux", process.lunalux)
                .emit();
        }
    }
}

/// The platform's counter reader. Holds whatever it must open once — the
/// NVML library, the mach timebase — for the life of the sampler thread.
pub struct Probe {
    #[cfg(target_os = "macos")]
    inner: darwin::Probe,
    #[cfg(target_os = "linux")]
    inner: linux::Probe,
}

impl Probe {
    pub fn new() -> Probe {
        Probe {
            #[cfg(target_os = "macos")]
            inner: darwin::Probe::new(),
            #[cfg(target_os = "linux")]
            inner: linux::Probe::new(),
        }
    }

    /// Reads every counter once. Never fails as a whole: a counter this
    /// machine will not give is left out and says "unknown" downstream.
    pub fn read(&mut self) -> Counters {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.inner.read()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Counters {
                cores: std::thread::available_parallelism()
                    .map(|n| n.get() as u32)
                    .unwrap_or(1),
                ..Counters::default()
            }
        }
    }
}

impl Default for Probe {
    fn default() -> Self {
        Probe::new()
    }
}

/// The interfaces worth a row: up, not loopback, and either addressed or
/// with a link speed — which is what a person means by "this machine's
/// network ports", and leaves out the dozen virtual interfaces macOS keeps
/// (`awdl0`, `utun3`, `anpi1`, `llw0`, …).
pub(crate) fn worth_a_row(name: &str, addressed: &[String], link_bps: Option<u64>) -> bool {
    addressed.iter().any(|a| a == name) || link_bps.is_some_and(|l| l > 0)
}

/// The interfaces that are up and carry an IPv4 address, loopback aside.
pub(crate) fn addressed_interfaces() -> Vec<String> {
    lunalux_net::list_interfaces()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.flags.is_loopback && i.flags.is_up && !i.ipv4.is_empty())
        .map(|i| i.name)
        .collect()
}

/// Differences two readings of one counter, or `None` when it went
/// backwards — an interface that was reset, a pid that was reused.
fn delta(now: u64, before: u64) -> Option<u64> {
    now.checked_sub(before)
}

/// Keyed by pid *and* name, so a pid the kernel reused for a different
/// program in the last second is a new process, not a negative one.
type ProcessKey = (u32, String);

fn process_times(counters: &Counters) -> HashMap<ProcessKey, u64> {
    counters
        .processes
        .iter()
        .map(|p| ((p.pid, p.name.clone()), p.cpu_ns))
        .collect()
}

#[cfg(test)]
mod tests;
