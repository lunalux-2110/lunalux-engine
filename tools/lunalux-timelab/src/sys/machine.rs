//! What machine, in what state, produced a set of numbers.
//!
//! Timing results are only comparable against the conditions that produced
//! them, so every report carries this block (TR-01 methodology guard:
//! "machine state noted (AC power? other load?)").
//!
//! macOS APIs consulted: `sysctlbyname(3)` for hardware and kernel
//! identity, `getloadavg(3)` for current load, and `pmset(1)` (shelled out,
//! the only supported non-framework way to ask) for power source and Low
//! Power Mode.

use std::process::Command;

use super::ffi;
use crate::json::Json;

/// Hardware, OS and current-state snapshot.
#[derive(Debug, Clone)]
pub struct Machine {
    pub model: Option<String>,
    pub cpu: Option<String>,
    pub logical_cpus: Option<i64>,
    pub performance_cpus: Option<i64>,
    pub efficiency_cpus: Option<i64>,
    pub memory_bytes: Option<i64>,
    pub os_product_version: Option<String>,
    pub kernel_version: Option<String>,
    pub arch: &'static str,
    pub load_average: Option<[f64; 3]>,
    pub power_source: Option<String>,
    pub low_power_mode: Option<bool>,
}

impl Machine {
    /// Collects everything, degrading to `None` for anything this kernel or
    /// this machine does not report (a Mac mini has no battery; a future
    /// macOS may rename a sysctl).
    pub fn detect() -> Machine {
        Machine {
            model: ffi::sysctl_string("hw.model"),
            cpu: ffi::sysctl_string("machdep.cpu.brand_string"),
            logical_cpus: ffi::sysctl_int("hw.logicalcpu"),
            // perflevel0 is the performance ("P") cluster on Apple silicon,
            // perflevel1 the efficiency ("E") cluster; absent on Intel.
            performance_cpus: ffi::sysctl_int("hw.perflevel0.logicalcpu"),
            efficiency_cpus: ffi::sysctl_int("hw.perflevel1.logicalcpu"),
            memory_bytes: ffi::sysctl_int("hw.memsize"),
            os_product_version: ffi::sysctl_string("kern.osproductversion"),
            kernel_version: ffi::sysctl_string("kern.osrelease"),
            arch: std::env::consts::ARCH,
            load_average: ffi::load_average(),
            power_source: power_source(),
            low_power_mode: low_power_mode(),
        }
    }

    /// Filesystem-safe short name for the results directory, e.g. `mac15-12`.
    pub fn slug(&self) -> String {
        let raw = self.model.clone().unwrap_or_else(|| "unknown".to_string());
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect()
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            ("model", opt_str(&self.model)),
            ("slug", Json::str(self.slug())),
            ("cpu", opt_str(&self.cpu)),
            ("arch", Json::str(self.arch)),
            ("logical_cpus", opt_int(self.logical_cpus)),
            ("performance_cpus", opt_int(self.performance_cpus)),
            ("efficiency_cpus", opt_int(self.efficiency_cpus)),
            ("memory_bytes", opt_int(self.memory_bytes)),
            ("os_product_version", opt_str(&self.os_product_version)),
            ("kernel_version", opt_str(&self.kernel_version)),
            (
                "load_average",
                match self.load_average {
                    Some(a) => Json::Arr(a.iter().map(|v| Json::num(*v)).collect()),
                    None => Json::Null,
                },
            ),
            ("power_source", opt_str(&self.power_source)),
            (
                "low_power_mode",
                match self.low_power_mode {
                    Some(b) => Json::Bool(b),
                    None => Json::Null,
                },
            ),
        ])
    }

    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str("machine:\n");
        push_field(&mut out, "model", self.model.as_deref());
        push_field(&mut out, "cpu", self.cpu.as_deref());
        out.push_str(&format!("  arch: {}\n", self.arch));
        let cores = match (self.performance_cpus, self.efficiency_cpus) {
            (Some(p), Some(e)) => format!("{} logical ({p}P + {e}E)", opt_num(self.logical_cpus)),
            _ => format!("{} logical", opt_num(self.logical_cpus)),
        };
        out.push_str(&format!("  cpus: {cores}\n"));
        push_field(&mut out, "macOS", self.os_product_version.as_deref());
        push_field(&mut out, "kernel", self.kernel_version.as_deref());
        match self.load_average {
            Some(a) => out.push_str(&format!(
                "  load_average: {:.2} {:.2} {:.2}\n",
                a[0], a[1], a[2]
            )),
            None => out.push_str("  load_average: unknown\n"),
        }
        push_field(&mut out, "power", self.power_source.as_deref());
        match self.low_power_mode {
            Some(b) => out.push_str(&format!("  low_power_mode: {b}\n")),
            None => out.push_str("  low_power_mode: unknown\n"),
        }
        out
    }
}

fn push_field(out: &mut String, label: &str, value: Option<&str>) {
    out.push_str(&format!("  {label}: {}\n", value.unwrap_or("unknown")));
}

fn opt_str(v: &Option<String>) -> Json {
    match v {
        Some(s) => Json::str(s),
        None => Json::Null,
    }
}

fn opt_int(v: Option<i64>) -> Json {
    match v {
        Some(i) => Json::Int(i),
        None => Json::Null,
    }
}

fn opt_num(v: Option<i64>) -> String {
    v.map(|i| i.to_string()).unwrap_or_else(|| "?".to_string())
}

/// `pmset -g ps` first line names the active source, e.g.
/// `Now drawing from 'AC Power'`.
fn power_source() -> Option<String> {
    let out = Command::new("/usr/bin/pmset")
        .args(["-g", "ps"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?;
    let start = line.find('\'')? + 1;
    let end = line[start..].find('\'')? + start;
    Some(line[start..end].to_string())
}

/// `pmset -g` reports `lowpowermode` as `0` or `1` on machines that have it.
fn low_power_mode() -> Option<bool> {
    let out = Command::new("/usr/bin/pmset").arg("-g").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("lowpowermode") {
            return fields.next().map(|v| v == "1");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_finds_the_basics() {
        let m = Machine::detect();
        assert!(m.logical_cpus.unwrap_or(0) > 0);
        assert!(m.memory_bytes.unwrap_or(0) > 0);
        assert!(m.os_product_version.is_some());
    }

    #[test]
    fn slug_is_filesystem_safe() {
        let m = Machine {
            model: Some("Mac15,12".to_string()),
            ..Machine::detect()
        };
        assert_eq!(m.slug(), "mac15-12");
    }

    #[test]
    fn text_report_covers_every_field() {
        let text = Machine::detect().render_text();
        for label in [
            "model",
            "cpu",
            "arch",
            "cpus",
            "macOS",
            "load_average",
            "power",
        ] {
            assert!(text.contains(label), "missing {label} in:\n{text}");
        }
    }
}
