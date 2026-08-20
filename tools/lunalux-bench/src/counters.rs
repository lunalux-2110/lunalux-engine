//! The layers a packet passes through before we see it, bracketed around a
//! run so a verdict can say *where* the loss happened.
//!
//! Ported from `scripts/bench-run.sh`'s `snap before` / `snap after`. The
//! numbers come from `netstat`, and the raw text is kept as well as the
//! parsed figures: `netstat` output is what an analysis session reads when
//! it disagrees with our arithmetic, and research/04's whole argument is
//! built out of these deltas.
//!
//! macOS is the bench platform and these are its `netstat` spellings. On
//! another OS the commands simply fail and every figure is `None` — the
//! verdict then reports the layers `lunalux-stream` counts itself, which
//! are the ones that decide pass or fail anyway.

use std::process::Command;

/// One reading of the system's packet counters.
#[derive(Debug, Clone, Default)]
pub struct SystemCounters {
    /// `netstat -I <iface> -b`: packets the interface has taken off the
    /// wire. The top of the layer stack — full wire rate, if the sender is
    /// sending.
    pub interface_packets: Option<u64>,
    /// `netstat -I <iface> -b`: interface-level errors. Non-zero means a
    /// cabling or NIC problem, not a software one.
    pub interface_errors: Option<u64>,
    /// `netstat -s -p ip`, "total packets received": what the IP layer got.
    /// research/04's ceiling shows up as this being about half of
    /// `interface_packets`.
    pub ip_received: Option<u64>,
    /// `netstat -s -p udp`, "dropped due to full socket buffers": loss
    /// because *our* socket was not drained fast enough.
    pub udp_socket_drops: Option<u64>,
    /// The raw command output, saved next to a run's results.
    pub raw_interface: String,
    pub raw_ip: String,
    pub raw_udp: String,
}

impl SystemCounters {
    /// Reads every counter this bench brackets its runs with.
    pub fn read(interface: &str) -> Self {
        let raw_interface = run(&["netstat", "-I", interface, "-b"]);
        let raw_ip = run(&["netstat", "-s", "-p", "ip"]);
        let raw_udp = run(&["netstat", "-s", "-p", "udp"]);
        let (interface_packets, interface_errors) = interface_line(&raw_interface, interface);
        Self {
            interface_packets,
            interface_errors,
            ip_received: stat_line(&raw_ip, "total packets received"),
            udp_socket_drops: stat_line(&raw_udp, "dropped due to full socket buffers"),
            raw_interface,
            raw_ip,
            raw_udp,
        }
    }
}

/// How much each counter moved across a run. `None` where the counter was
/// unreadable at either end — never a silent zero, because "the interface
/// saw nothing" and "we could not read the interface" are opposite
/// diagnoses.
#[derive(Debug, Clone, Copy, Default)]
pub struct CounterDelta {
    pub interface_packets: Option<u64>,
    pub interface_errors: Option<u64>,
    pub ip_received: Option<u64>,
    pub udp_socket_drops: Option<u64>,
}

impl CounterDelta {
    pub fn between(before: &SystemCounters, after: &SystemCounters) -> Self {
        Self {
            interface_packets: delta(before.interface_packets, after.interface_packets),
            interface_errors: delta(before.interface_errors, after.interface_errors),
            ip_received: delta(before.ip_received, after.ip_received),
            udp_socket_drops: delta(before.udp_socket_drops, after.udp_socket_drops),
        }
    }
}

fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    Some(after?.saturating_sub(before?))
}

/// The kernel settings that change how packets are dispatched, as
/// `name = value` pairs. research/04 spent two rounds on these, so a run
/// that does not record them cannot be compared with one that did.
pub fn sysctl_state() -> Vec<(String, String)> {
    let text = run(&["sysctl", "net.link.generic.system"]);
    text.lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Reads one `sysctl` value, for the sweep's "what was it before?" record.
pub fn sysctl_get(name: &str) -> Option<String> {
    let text = run(&["sysctl", "-n", name]);
    let value = text.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// Machine and OS, for the run manifest.
pub fn os_description() -> String {
    let text = run(&["sw_vers"]);
    let mut product = String::new();
    let mut version = String::new();
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':') {
            match name.trim() {
                "ProductName" => product = value.trim().to_string(),
                "ProductVersion" => version = value.trim().to_string(),
                _ => {}
            }
        }
    }
    if product.is_empty() {
        std::env::consts::OS.to_string()
    } else {
        format!("{product} {version}").trim().to_string()
    }
}

/// The commit the tool was built from, so a result can be tied to code.
/// `None` outside a git checkout.
pub fn git_commit() -> Option<String> {
    let text = run(&["git", "rev-parse", "--short", "HEAD"]);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn run(argv: &[&str]) -> String {
    let Some((program, args)) = argv.split_first() else {
        return String::new();
    };
    Command::new(program)
        .args(args)
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// `Ipkts` and `Ierrs` for one interface from `netstat -I <iface> -b`.
///
/// The command prints one row per address family; the columns are the same
/// in each, so the first row for the interface is enough.
fn interface_line(text: &str, interface: &str) -> (Option<u64>, Option<u64>) {
    let mut lines = text.lines();
    let header = lines.next().unwrap_or_default();
    let columns: Vec<&str> = header.split_whitespace().collect();
    let ipkts = columns.iter().position(|c| *c == "Ipkts");
    let ierrs = columns.iter().position(|c| *c == "Ierrs");
    for line in lines {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() != Some(&interface) {
            continue;
        }
        let at = |index: Option<usize>| index.and_then(|i| fields.get(i)?.parse().ok());
        return (at(ipkts), at(ierrs));
    }
    (None, None)
}

/// A `netstat -s` figure: the number at the start of the line containing
/// `needle`, with the thousands separators macOS puts in it removed.
fn stat_line(text: &str, needle: &str) -> Option<u64> {
    for line in text.lines() {
        if !line.contains(needle) {
            continue;
        }
        let digits: String = line
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == ',')
            .filter(char::is_ascii_digit)
            .collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETSTAT_I: &str = "\
Name       Mtu   Network       Address            Ipkts Ierrs    Opkts Oerrs  Coll
lo0        16384 <Link#1>                        1173420     0  1173420     0     0
en5        1500  <Link#21>     36:1e:0e:c1:23:9a 156780123    0     4211     0     0
en5        1500  10.0.0/24     10.0.0.100        156780123    0     4211     0     0";

    const NETSTAT_S_UDP: &str = "\
udp:
\t123456789 datagrams received
\t0 with incomplete header
\t1,234,567 dropped due to full socket buffers
\t0 not for hashed pcb";

    #[test]
    fn the_interface_row_is_found_among_the_others() {
        let (packets, errors) = interface_line(NETSTAT_I, "en5");
        assert_eq!(packets, Some(156_780_123));
        assert_eq!(errors, Some(0));
        assert_eq!(interface_line(NETSTAT_I, "en9"), (None, None));
    }

    #[test]
    fn netstat_figures_survive_their_thousands_separators() {
        assert_eq!(
            stat_line(NETSTAT_S_UDP, "dropped due to full socket buffers"),
            Some(1_234_567)
        );
        assert_eq!(
            stat_line(NETSTAT_S_UDP, "datagrams received"),
            Some(123_456_789)
        );
        assert_eq!(stat_line(NETSTAT_S_UDP, "nothing like this"), None);
    }

    #[test]
    fn an_unreadable_counter_stays_unknown_rather_than_becoming_zero() {
        let before = SystemCounters {
            ip_received: Some(10),
            ..Default::default()
        };
        let after = SystemCounters {
            ip_received: Some(25),
            udp_socket_drops: Some(3),
            ..Default::default()
        };
        let delta = CounterDelta::between(&before, &after);
        assert_eq!(delta.ip_received, Some(15));
        assert_eq!(
            delta.udp_socket_drops, None,
            "unknown at one end is unknown"
        );
    }

    #[test]
    fn a_counter_that_wrapped_or_reset_does_not_underflow() {
        let before = SystemCounters {
            interface_packets: Some(100),
            ..Default::default()
        };
        let after = SystemCounters {
            interface_packets: Some(10),
            ..Default::default()
        };
        assert_eq!(
            CounterDelta::between(&before, &after).interface_packets,
            Some(0)
        );
    }
}
