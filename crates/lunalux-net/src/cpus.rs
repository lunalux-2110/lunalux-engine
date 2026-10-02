//! Which CPUs a receive reader runs on (LX-16).
//!
//! **A reader that shares a CPU with the softirq receiving its traffic
//! loses packets at the socket.** MV-29 found it on the-brain: in every
//! second with drops, a reader was on a CPU running the media NIC's
//! receive softirq (NET_RX). The softirq always wins that CPU, and a
//! 1080p60 reader at ~55 % of a core does not fit beside it. Elsewhere it
//! lost nothing. LX-16 measured the cure before building it: the same wall
//! of four sources, kept off the three CPUs doing NET_RX, lost 0 where it
//! had lost 25,000–47,000 packets a tile.
//!
//! The kernel decides where NET_RX runs: on the CPU an RX queue's
//! interrupt is delivered to (RSS picks the queue from the flow's
//! addresses). So the machine's side of the fix is to deliver the media
//! NIC's queue interrupts to a few named CPUs — the installer does it,
//! `scripts/deb/lunalux-receive-cpus` — and this crate's side is for every
//! reader to run on the others. Readers learn which CPUs those are from
//! the interrupts themselves (`/sys/class/net/<if>/device/msi_irqs`, then
//! each one's `/proc/irq/<n>/effective_affinity_list`), so a machine that
//! was pinned by hand, or by another tool, is followed just the same.
//!
//! A reader cannot learn its own flow's CPU from its socket:
//! `SO_INCOMING_CPU` is only kept for connected UDP sockets, and a 2110
//! receiver's is not (measured on the-brain: -1 on every read).
//!
//! **Configurable** (both halves are the operator's):
//! - where the interrupts go: `interrupt_cpus` in
//!   [`RECEIVE_CPUS_CONF`], applied by the installer;
//! - where readers go: `reader_cpus` in the same file, or
//!   `LUNALUX_RX_CPUS` for one process (`auto`, `off`, or a CPU list such
//!   as `2-7,10-15`). The variable wins, as `LUNALUX_RX_READERS` does.
//!
//! Everything here runs on the caller's thread, at spawn or at a join.
//! The reader itself only makes one `sched_setaffinity` call with a set it
//! is handed: no file is read and nothing allocated on an RX thread.

// Off Linux the kernel places receive work and readers are left alone, so
// the set arithmetic and the decision are reached only from tests there.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::fmt;

/// Where the installer writes the machine's receive CPU plan, and where an
/// operator changes it. Read by the readers for `reader_cpus` only: where
/// the interrupts *are* is read from the interrupts.
pub const RECEIVE_CPUS_CONF: &str = "/etc/lunalux/receive-cpus.conf";

/// The variable that overrides `reader_cpus` for one process.
const ENV: &str = "LUNALUX_RX_CPUS";

/// As many CPUs as Linux's `cpu_set_t` holds.
const WORDS: usize = 16;

/// A set of CPUs — the shape of Linux's `cpu_set_t`, and `Copy`, so it can
/// travel to an RX thread inside a join without allocating there.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CpuSet([u64; WORDS]);

impl CpuSet {
    pub(crate) const MAX: usize = WORDS * 64;

    pub(crate) fn insert(&mut self, cpu: usize) {
        if cpu < Self::MAX {
            self.0[cpu / 64] |= 1 << (cpu % 64);
        }
    }

    pub(crate) fn contains(&self, cpu: usize) -> bool {
        cpu < Self::MAX && self.0[cpu / 64] & (1 << (cpu % 64)) != 0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub(crate) fn union(mut self, other: &CpuSet) -> CpuSet {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a |= b;
        }
        self
    }

    pub(crate) fn intersection(mut self, other: &CpuSet) -> CpuSet {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a &= b;
        }
        self
    }

    pub(crate) fn without(mut self, other: &CpuSet) -> CpuSet {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a &= !b;
        }
        self
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..Self::MAX).filter(|cpu| self.contains(*cpu))
    }

    pub(crate) fn to_vec(self) -> Vec<u32> {
        self.iter().map(|cpu| cpu as u32).collect()
    }

    /// A kernel CPU list: `0-3,8,10-11`. `None` for anything else,
    /// including an empty list.
    pub(crate) fn parse_list(text: &str) -> Option<CpuSet> {
        let mut set = CpuSet::default();
        for part in text.trim().split(',') {
            let part = part.trim();
            let (first, last) = match part.split_once('-') {
                Some((a, b)) => (a.trim().parse::<usize>().ok()?, b.trim().parse().ok()?),
                None => {
                    let one = part.parse::<usize>().ok()?;
                    (one, one)
                }
            };
            if first > last || last >= Self::MAX {
                return None;
            }
            for cpu in first..=last {
                set.insert(cpu);
            }
        }
        (!set.is_empty()).then_some(set)
    }
}

impl fmt::Display for CpuSet {
    /// The kernel's list form, ranges joined: `0-1,8-9`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&cpu_list(&self.to_vec()))
    }
}

impl fmt::Debug for CpuSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CpuSet({self})")
    }
}

/// CPUs in the kernel's list form, ranges joined: `[0, 1, 2, 8]` is
/// `0-2,8`. Empty for none.
pub fn cpu_list(cpus: &[u32]) -> String {
    let mut sorted = cpus.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out = String::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        if !out.is_empty() {
            out.push(',');
        }
        if end == start {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}-{end}"));
        }
        i += 1;
    }
    out
}

/// What a reader is told to do about its CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReaderPolicy {
    /// Every CPU but the receive interrupts' (the default).
    Auto,
    /// Leave readers wherever the scheduler puts them.
    Off,
    /// These CPUs, as configured.
    List(CpuSet),
}

impl ReaderPolicy {
    /// `auto`, `off` (or `any`), or a CPU list. `None` for anything else.
    fn parse(text: &str) -> Option<ReaderPolicy> {
        match text.trim() {
            "" | "auto" => Some(ReaderPolicy::Auto),
            "off" | "any" => Some(ReaderPolicy::Off),
            list => CpuSet::parse_list(list).map(ReaderPolicy::List),
        }
    }
}

/// What decided where a machine's readers run — the reason Settings gives
/// beside the CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderCpusFrom {
    /// Every CPU but those the receive interrupts are delivered to.
    Auto,
    /// The receive interrupts are spread over most of this machine's CPUs
    /// (not pinned), so there is no set of CPUs free of them to take:
    /// readers run anywhere. Installing LunaLux pins them.
    NotPinned,
    /// `reader_cpus` in [`RECEIVE_CPUS_CONF`], or `LUNALUX_RX_CPUS`.
    Configured,
    /// Turned off by the same two settings (`off`).
    Off,
}

/// Where this machine's receive work runs, as LunaLux sees it (LX-16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveCpus {
    /// The CPUs this process may run on.
    pub online: Vec<u32>,
    /// The CPUs the interface's receive interrupts are delivered to: where
    /// its receive softirqs run. Empty where they cannot be read.
    pub interrupts: Vec<u32>,
    /// The CPUs receive readers run on. Every CPU in `online` when they are
    /// not placed.
    pub readers: Vec<u32>,
    /// What decided `readers`.
    pub readers_from: ReaderCpusFrom,
    /// The interface's receive ring, in descriptors (LX-17): `None` where
    /// the driver does not say.
    pub ring: Option<u32>,
    /// The largest ring the card allows.
    pub ring_max: Option<u32>,
}

/// Where receive work runs for `interface` on this machine: its receive
/// interrupts' CPUs and its readers'. `None` off Linux, where the kernel
/// decides and there is nothing to read.
pub fn receive_cpus(interface: &str) -> Option<ReceiveCpus> {
    #[cfg(target_os = "linux")]
    {
        let online = linux::process_cpus()?;
        let interrupts = linux::interrupt_cpus(std::path::Path::new("/"), interface)
            .unwrap_or_default()
            .intersection(&online);
        let (readers, from) = decide(online, interrupts, configured_policy());
        let ring = linux::ring(interface);
        Some(ReceiveCpus {
            online: online.to_vec(),
            interrupts: interrupts.to_vec(),
            readers: readers.unwrap_or(online).to_vec(),
            readers_from: from,
            ring: ring.map(|(now, _)| now),
            ring_max: ring.map(|(_, max)| max),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        None
    }
}

/// The CPUs a real-time thread receiving or sending on `interfaces` is to
/// run on, or `None` to leave it where the scheduler puts it. Called on the
/// caller's thread.
pub(crate) fn placement_off_interrupts<'a>(
    interfaces: impl IntoIterator<Item = &'a str>,
) -> Option<CpuSet> {
    #[cfg(target_os = "linux")]
    {
        let online = linux::process_cpus()?;
        let mut interrupts = CpuSet::default();
        for interface in interfaces {
            if let Some(cpus) = linux::interrupt_cpus(std::path::Path::new("/"), interface) {
                interrupts = interrupts.union(&cpus);
            }
        }
        let placement = decide(
            online,
            interrupts.intersection(&online),
            configured_policy(),
        )
        .0;
        remember(placement);
        placement
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interfaces.into_iter().count();
        None
    }
}

/// Put the calling thread on `cpus`. Best-effort, like the real-time
/// request beside it: a refusal leaves the reader where it was.
pub(crate) fn place_this_thread(cpus: &CpuSet) {
    #[cfg(target_os = "linux")]
    linux::set_this_thread(cpus);
    #[cfg(not(target_os = "linux"))]
    let _ = cpus;
}

/// The placement this process's readers (or senders) were last given, for
/// the other real-time threads: receive sessions and decoders, and what
/// feeds a sender's pacer.
///
/// **A real-time thread on a softirq CPU starves the softirq too.** When
/// NET_RX has more to do than it may do on the way out of an interrupt,
/// the kernel hands the rest to `ksoftirqd`, an ordinary thread, and a
/// `SCHED_FIFO` session on that CPU outranks it. LX-16 measured it: with
/// the readers placed and the sessions not, the socket lost nothing and
/// the NIC dropped 225 packets for want of a free descriptor on one
/// flow's queue (`rx_no_dma_resources`); with both placed, 0. And again
/// from another process: with another session's `lunalux-pattern` (pacer at
/// `SCHED_FIFO` 20) running on the box, one flow's queue lost 1,351.
///
/// Atomics rather than a lock: written on a caller's thread at a spawn or
/// a join, read once by each session thread as it starts.
static LAST_PLACEMENT: [std::sync::atomic::AtomicU64; WORDS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; WORDS];

/// Remember `placement` as the one sessions and feeders take. `None` (a
/// thread left alone, a loopback interface) changes nothing: a process
/// that placed its wall's readers keeps them placed when it also sends to
/// itself.
pub(crate) fn remember(placement: Option<CpuSet>) {
    let Some(placement) = placement else {
        return;
    };
    for (slot, word) in LAST_PLACEMENT.iter().zip(placement.0) {
        slot.store(word, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Put the calling real-time thread (a session, a decoder, a feeder) where
/// this process's readers or senders were last placed, off the receive
/// interrupts' CPUs. Nothing when none was placed.
pub(crate) fn place_like_the_readers() {
    let mut set = CpuSet::default();
    for (word, slot) in set.0.iter_mut().zip(&LAST_PLACEMENT) {
        *word = slot.load(std::sync::atomic::Ordering::Relaxed);
    }
    if !set.is_empty() {
        place_this_thread(&set);
    }
}

/// The variable, then the file, then `auto`. A value that does not parse
/// is said once on stderr and ignored, as `LUNALUX_RX_READERS`'s is.
fn configured_policy() -> ReaderPolicy {
    if let Ok(raw) = std::env::var(ENV) {
        match ReaderPolicy::parse(&raw) {
            Some(policy) => return policy,
            None => eprintln!("{ENV}: {raw:?} is not auto, off or a CPU list - ignored"),
        }
    }
    let file = std::fs::read_to_string(RECEIVE_CPUS_CONF).unwrap_or_default();
    match conf_value(&file, "reader_cpus") {
        Some(raw) => ReaderPolicy::parse(raw).unwrap_or_else(|| {
            eprintln!(
                "{RECEIVE_CPUS_CONF}: reader_cpus={raw:?} is not auto, off or a CPU list - ignored"
            );
            ReaderPolicy::Auto
        }),
        None => ReaderPolicy::Auto,
    }
}

/// `key=value` from the conf file's shell-style lines; the last one wins.
fn conf_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().trim_matches('"'))
}

/// Whether an interrupt whose handler is named `action` (the entry under
/// `/proc/irq/<n>/`) carries `interface`'s received packets (LX-17).
///
/// A NIC's queue vectors are where its receive softirqs run; its misc
/// vector (link changes, mailbox) almost never fires, so its CPU is not
/// news — and until it next fires, its effective CPU is still the one it
/// had before pinning, which made `show` call ens6 "not pinned" and took a
/// CPU from the readers. Names, by driver: ixgbe, igb, bnxt `ens6-TxRx-3`
/// (misc: `ens6`); e1000e `enp8s0-rx-0`, `-tx-0`; i40e and ice
/// `i40e-ens6-TxRx-3` (misc: `…:misc`); mlx5 `mlx5_comp3@pci:…` (misc:
/// `mlx5_async…`); virtio `virtio0-input.0` (`-output.`, `-config`). So a
/// vector receives unless it is named for the interface alone, or for
/// sending only, or for the device's own business.
pub(crate) fn is_receive_vector(action: &str, interface: &str) -> bool {
    let lower = action.to_ascii_lowercase();
    action != interface
        && !["-tx-", "-output.", "misc", "async", "config", "other"]
            .iter()
            .any(|word| lower.contains(word))
}

/// The decision itself, apart from where its inputs come from.
///
/// `Auto` places readers on every CPU but the interrupts' **only when the
/// interrupts are on at most half of the CPUs this process has**. An
/// unpinned NIC with a queue per CPU (the-brain's ens6: 16 queues on 16
/// CPUs) leaves no CPU free of them, and one with 15 queues on 16 CPUs
/// would leave one CPU for every reader; both are left to the scheduler,
/// and Settings says the interrupts are not pinned.
fn decide(
    online: CpuSet,
    interrupts: CpuSet,
    policy: ReaderPolicy,
) -> (Option<CpuSet>, ReaderCpusFrom) {
    match policy {
        ReaderPolicy::Off => (None, ReaderCpusFrom::Off),
        ReaderPolicy::List(cpus) => {
            let usable = cpus.intersection(&online);
            if usable.is_empty() {
                (None, ReaderCpusFrom::Configured)
            } else {
                (Some(usable), ReaderCpusFrom::Configured)
            }
        }
        ReaderPolicy::Auto => {
            if interrupts.is_empty() || interrupts.len() * 2 > online.len() {
                (None, ReaderCpusFrom::NotPinned)
            } else {
                (Some(online.without(&interrupts)), ReaderCpusFrom::Auto)
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{is_receive_vector, CpuSet};
    use std::path::Path;

    /// The CPUs the calling thread may run on — the process's, unless a
    /// caller was itself placed.
    pub(super) fn process_cpus() -> Option<CpuSet> {
        // SAFETY: `cpu_set_t` is plain data, zeroed is a valid empty set,
        // and the kernel writes at most `size_of::<cpu_set_t>()` bytes.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let rc =
            unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
        if rc != 0 {
            return None;
        }
        let mut out = CpuSet::default();
        for cpu in 0..CpuSet::MAX.min(libc::CPU_SETSIZE as usize) {
            // SAFETY: `cpu` is below CPU_SETSIZE.
            if unsafe { libc::CPU_ISSET(cpu, &set) } {
                out.insert(cpu);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub(super) fn set_this_thread(cpus: &CpuSet) {
        // SAFETY: as above; the set is built from `cpus` below CPU_SETSIZE.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        for cpu in 0..CpuSet::MAX.min(libc::CPU_SETSIZE as usize) {
            if cpus.contains(cpu) {
                unsafe { libc::CPU_SET(cpu, &mut set) };
            }
        }
        // 0 is the calling thread.
        unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
    }

    /// The CPUs `interface`'s interrupts are delivered to, read under
    /// `root` (`/` but in tests). `None` when it has no device whose
    /// interrupts can be read: `lo`, a bridge.
    ///
    /// Every MSI interrupt of the device, the queues' and the one for link
    /// events alike: the device's queues are where its receive softirqs
    /// run, and the link interrupt is too rare to matter. A VLAN or
    /// macvlan is followed to the device under it.
    pub(crate) fn interrupt_cpus(root: &Path, interface: &str) -> Option<CpuSet> {
        let net = root.join("sys/class/net").join(interface);
        let mut device = net.join("device");
        // The interface whose name the vectors carry.
        let mut owner = interface.to_string();
        if !device.exists() {
            // `ens6.100` has a `lower_ens6` link to the interface under it.
            let lower = std::fs::read_dir(&net)
                .ok()?
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().starts_with("lower_"))?;
            owner = lower.file_name().to_string_lossy()["lower_".len()..].to_string();
            device = lower.path().join("device");
        }
        let mut irqs: Vec<String> = match std::fs::read_dir(device.join("msi_irqs")) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect(),
            // No MSI: a legacy line interrupt, named in `irq`.
            Err(_) => vec![std::fs::read_to_string(device.join("irq"))
                .ok()?
                .trim()
                .to_string()],
        };
        irqs.retain(|irq| irq.chars().all(|c| c.is_ascii_digit()) && irq != "0");
        // LX-17: only the receive queues' vectors, by their handlers' names,
        // where the driver names them; every vector where it names none.
        let receiving: Vec<String> = irqs
            .iter()
            .filter(|irq| {
                std::fs::read_dir(root.join("proc/irq").join(irq))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|entry| entry.path().is_dir())
                    .any(|entry| is_receive_vector(&entry.file_name().to_string_lossy(), &owner))
            })
            .cloned()
            .collect();
        if !receiving.is_empty() {
            irqs = receiving;
        }
        let mut cpus = CpuSet::default();
        for irq in irqs {
            let dir = root.join("proc/irq").join(&irq);
            // Where it is actually delivered; the allowed list where the
            // kernel does not say (it is the same set or a superset).
            let list = std::fs::read_to_string(dir.join("effective_affinity_list"))
                .ok()
                .filter(|text| !text.trim().is_empty())
                .or_else(|| std::fs::read_to_string(dir.join("smp_affinity_list")).ok());
            if let Some(set) = list.as_deref().and_then(CpuSet::parse_list) {
                cpus = cpus.union(&set);
            }
        }
        (!cpus.is_empty()).then_some(cpus)
    }

    /// `interface`'s receive ring and the largest it may be, in descriptors
    /// (`ETHTOOL_GRINGPARAM`, which needs no privilege). A VLAN answers for
    /// the card under it. `None` where the driver does not say.
    pub(crate) fn ring(interface: &str) -> Option<(u32, u32)> {
        let net = Path::new("/sys/class/net").join(interface);
        let name = if net.join("device").exists() {
            interface.to_string()
        } else {
            std::fs::read_dir(&net)
                .ok()?
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .find_map(|entry| entry.strip_prefix("lower_").map(str::to_string))?
        };
        // struct ethtool_ringparam (linux/ethtool.h).
        #[repr(C)]
        #[derive(Default)]
        struct Ringparam {
            cmd: u32,
            rx_max_pending: u32,
            rx_mini_max_pending: u32,
            rx_jumbo_max_pending: u32,
            tx_max_pending: u32,
            rx_pending: u32,
            rx_mini_pending: u32,
            rx_jumbo_pending: u32,
            tx_pending: u32,
        }
        const SIOCETHTOOL: libc::c_ulong = 0x8946;
        const ETHTOOL_GRINGPARAM: u32 = 0x10;
        let bytes = name.as_bytes();
        if bytes.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut param = Ringparam {
            cmd: ETHTOOL_GRINGPARAM,
            ..Ringparam::default()
        };
        // SAFETY: a zeroed ifreq is valid; the name fits with its NUL (checked
        // above); `ifru_data` points at `param`, which outlives the call; the
        // socket is closed on every path.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return None;
            }
            let mut request: libc::ifreq = std::mem::zeroed();
            for (slot, byte) in request.ifr_name.iter_mut().zip(bytes) {
                *slot = *byte as libc::c_char;
            }
            request.ifr_ifru.ifru_data = (&mut param as *mut Ringparam).cast();
            let rc = libc::ioctl(fd, SIOCETHTOOL as _, &mut request);
            libc::close(fd);
            if rc != 0 {
                return None;
            }
        }
        (param.rx_max_pending > 0).then_some((param.rx_pending, param.rx_max_pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(list: &str) -> CpuSet {
        CpuSet::parse_list(list).unwrap()
    }

    #[test]
    fn cpu_lists_parse_and_print_the_kernels_way() {
        assert_eq!(set("0-3,8,10-11").to_vec(), vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(set("0-3,8,10-11").to_string(), "0-3,8,10-11");
        assert_eq!(set(" 5 ").to_string(), "5");
        assert_eq!(cpu_list(&[9, 8, 1, 0, 0]), "0-1,8-9");
        assert_eq!(cpu_list(&[]), "");
        for bad in ["", "a", "3-1", "1,,2", "2000"] {
            assert!(CpuSet::parse_list(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn readers_take_every_cpu_but_the_pinned_interrupts() {
        let (placed, from) = decide(set("0-15"), set("0-1,8-9"), ReaderPolicy::Auto);
        assert_eq!(placed, Some(set("2-7,10-15")));
        assert_eq!(from, ReaderCpusFrom::Auto);
    }

    /// The-brain before LX-16: a queue per CPU, and each queue's interrupt
    /// on its own CPU. No CPU is free of them.
    #[test]
    fn interrupts_on_every_cpu_leave_readers_to_the_scheduler() {
        let (placed, from) = decide(set("0-15"), set("0-15"), ReaderPolicy::Auto);
        assert_eq!((placed, from), (None, ReaderCpusFrom::NotPinned));
        // More than half is not pinned either: nine readers on seven CPUs
        // is worse than anywhere.
        let (placed, _) = decide(set("0-15"), set("0-8"), ReaderPolicy::Auto);
        assert_eq!(placed, None);
        // Half is: an 8-queue NIC on a 16-CPU machine.
        let (placed, _) = decide(set("0-15"), set("0-7"), ReaderPolicy::Auto);
        assert_eq!(placed, Some(set("8-15")));
        // Nothing read (no device): nothing to keep off.
        assert_eq!(
            decide(set("0-15"), CpuSet::default(), ReaderPolicy::Auto).0,
            None
        );
    }

    #[test]
    fn a_configured_list_wins_and_off_is_off() {
        let (placed, from) = decide(set("0-15"), set("0-1"), ReaderPolicy::List(set("4-7")));
        assert_eq!(
            (placed, from),
            (Some(set("4-7")), ReaderCpusFrom::Configured)
        );
        // Only CPUs the process has: a list naming none of them places nothing.
        let (placed, _) = decide(set("0-3"), set("0"), ReaderPolicy::List(set("8-9")));
        assert_eq!(placed, None);
        let (placed, from) = decide(set("0-15"), set("0-1"), ReaderPolicy::Off);
        assert_eq!((placed, from), (None, ReaderCpusFrom::Off));
    }

    /// LX-17: the misc vector is not a receive queue, whatever the driver.
    #[test]
    fn only_receive_queue_vectors_count() {
        for (action, interface) in [
            ("ens6-TxRx-0", "ens6"),
            ("enp8s0-rx-1", "enp8s0"),
            ("i40e-ens6-TxRx-3", "ens6"),
            ("mlx5_comp3@pci:0000:41:00.0", "enp65s0"),
            ("virtio0-input.0", "eth0"),
        ] {
            assert!(is_receive_vector(action, interface), "{action}");
        }
        for (action, interface) in [
            ("ens6", "ens6"),
            ("enp8s0-tx-0", "enp8s0"),
            ("i40e-0000:05:00.0:misc", "ens6"),
            ("mlx5_async0@pci:0000:41:00.0", "enp65s0"),
            ("virtio0-config", "eth0"),
            ("virtio0-output.0", "eth0"),
        ] {
            assert!(!is_receive_vector(action, interface), "{action}");
        }
    }

    #[test]
    fn the_policy_reads_auto_off_and_lists() {
        assert_eq!(ReaderPolicy::parse(""), Some(ReaderPolicy::Auto));
        assert_eq!(ReaderPolicy::parse("auto"), Some(ReaderPolicy::Auto));
        assert_eq!(ReaderPolicy::parse("off"), Some(ReaderPolicy::Off));
        assert_eq!(ReaderPolicy::parse("any"), Some(ReaderPolicy::Off));
        assert_eq!(
            ReaderPolicy::parse("2-7"),
            Some(ReaderPolicy::List(set("2-7")))
        );
        assert_eq!(ReaderPolicy::parse("most"), None);
    }

    #[test]
    fn the_conf_file_is_key_equals_value_with_comments() {
        let file = "# reader_cpus=0\ninterfaces=ens6\n reader_cpus = \"2-7\" \nreader_cpus=3\n";
        assert_eq!(conf_value(file, "reader_cpus"), Some("3"));
        assert_eq!(conf_value(file, "interfaces"), Some("ens6"));
        assert_eq!(conf_value(file, "interrupt_cpus"), None);
    }

    /// LX-17: the ring as the card says it, for every interface with a
    /// device; agreeing with `ethtool -g` where that is installed.
    #[cfg(target_os = "linux")]
    #[test]
    fn rings_are_read_without_privilege() {
        assert_eq!(linux::ring("lo"), None, "lo has no ring");
        for entry in std::fs::read_dir("/sys/class/net").unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((now, max)) = linux::ring(&name) else {
                continue;
            };
            assert!(now > 0 && now <= max, "{name}: ring {now} of {max}");
            let Ok(out) = std::process::Command::new("ethtool")
                .args(["-g", &name])
                .output()
            else {
                continue;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let rx: Vec<u32> = text
                .lines()
                .filter_map(|line| line.strip_prefix("RX:"))
                .filter_map(|value| value.trim().parse().ok())
                .collect();
            if rx.len() == 2 {
                assert_eq!((now, max), (rx[1], rx[0]), "{name} against ethtool -g");
            }
            eprintln!("{name}: ring {now} of {max}");
        }
    }

    /// The-brain's layout, rebuilt under a temporary root: ens6 with its
    /// MSI interrupts, a VLAN over it, and `lo` with none.
    #[cfg(target_os = "linux")]
    #[test]
    fn interrupt_cpus_are_read_from_each_msi_interrupts_effective_affinity() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("lx16-irq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let device = root.join("sys/devices/pci0000:00/0000:05:00.0");
        fs::create_dir_all(device.join("msi_irqs")).unwrap();
        fs::create_dir_all(root.join("sys/class/net/ens6")).unwrap();
        std::os::unix::fs::symlink(&device, root.join("sys/class/net/ens6/device")).unwrap();
        fs::create_dir_all(root.join("sys/class/net/ens6.100")).unwrap();
        std::os::unix::fs::symlink(
            root.join("sys/class/net/ens6"),
            root.join("sys/class/net/ens6.100/lower_ens6"),
        )
        .unwrap();
        fs::create_dir_all(root.join("sys/class/net/lo")).unwrap();
        for (irq, effective, allowed) in [("75", "8", "0,8"), ("76", "0", "0,8"), ("91", "", "1")] {
            fs::write(device.join("msi_irqs").join(irq), "msix").unwrap();
            let dir = root.join("proc/irq").join(irq);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("effective_affinity_list"),
                format!("{effective}\n"),
            )
            .unwrap();
            fs::write(dir.join("smp_affinity_list"), format!("{allowed}\n")).unwrap();
        }
        // 91 has no effective list, so its allowed one stands in.
        assert_eq!(linux::interrupt_cpus(&root, "ens6"), Some(set("0-1,8")));
        assert_eq!(linux::interrupt_cpus(&root, "ens6.100"), Some(set("0-1,8")));
        assert_eq!(linux::interrupt_cpus(&root, "lo"), None);
        assert_eq!(linux::interrupt_cpus(&root, "nothing"), None);

        // LX-17: once the driver names its vectors, only the queues count.
        // ens6's misc vector (named `ens6`) still has its old CPU 15 until
        // it next fires; it is not where packets are received.
        for (irq, action) in [("75", "ens6-TxRx-0"), ("76", "ens6-TxRx-1"), ("91", "ens6")] {
            fs::create_dir_all(root.join("proc/irq").join(irq).join(action)).unwrap();
        }
        fs::write(root.join("proc/irq/91/effective_affinity_list"), "15\n").unwrap();
        assert_eq!(linux::interrupt_cpus(&root, "ens6"), Some(set("0,8")));
        assert_eq!(linux::interrupt_cpus(&root, "ens6.100"), Some(set("0,8")));
        fs::remove_dir_all(&root).unwrap();
    }
}
