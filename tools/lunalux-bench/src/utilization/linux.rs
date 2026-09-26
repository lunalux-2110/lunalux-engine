//! Linux's counters: `/proc` for CPU, memory, processes and interface
//! bytes, `/sys/class/net` for link speed, NVML for an NVIDIA GPU.

use super::{procfs, Counters, Memory, NicCounters, ProcessTime};

pub struct Probe {
    /// Clock ticks per second, for `/proc/<pid>/stat`'s times.
    ticks_per_second: u64,
    gpu: Option<super::nvml::Nvml>,
}

impl Probe {
    pub fn new() -> Probe {
        // SAFETY: `sysconf` reads a constant and has no preconditions.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        Probe {
            ticks_per_second: u64::try_from(ticks).ok().filter(|&t| t > 0).unwrap_or(100),
            gpu: super::nvml::Nvml::open(),
        }
    }

    pub fn read(&mut self) -> Counters {
        let read = |path: &str| std::fs::read_to_string(path).ok();
        Counters {
            cores: std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1),
            cpu: read("/proc/stat").as_deref().and_then(procfs::stat_cpu),
            processes: self.processes(),
            memory: read("/proc/meminfo")
                .as_deref()
                .and_then(procfs::meminfo)
                .map(|(used_bytes, total_bytes)| Memory {
                    used_bytes,
                    total_bytes,
                }),
            nics: nics(),
            gpus: self.gpu.as_ref().map(|g| g.read()).unwrap_or_default(),
        }
    }

    fn processes(&self) -> Vec<ProcessTime> {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let ns_per_tick = 1_000_000_000 / self.ticks_per_second;
        entries
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let text = std::fs::read_to_string(entry.path().join("stat")).ok()?;
                let (name, ticks) = procfs::pid_stat(&text)?;
                Some(ProcessTime {
                    pid,
                    name,
                    cpu_ns: ticks * ns_per_tick,
                })
            })
            .collect()
    }
}

fn nics() -> Vec<NicCounters> {
    let addressed = super::addressed_interfaces();
    let text = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
    procfs::net_dev(&text)
        .into_iter()
        .filter_map(|(name, rx_bytes, tx_bytes)| {
            if name == "lo" {
                return None;
            }
            let link_bps = std::fs::read_to_string(format!("/sys/class/net/{name}/speed"))
                .ok()
                .as_deref()
                .and_then(procfs::link_speed);
            super::worth_a_row(&name, &addressed, link_bps).then_some(NicCounters {
                name,
                rx_bytes,
                tx_bytes,
                link_bps,
            })
        })
        .collect()
}
