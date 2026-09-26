//! Linux's `/proc` text formats, parsed. Plain functions over strings so
//! that the parsing is tested on every platform; `linux.rs` does the reads.

use super::CpuTicks;

/// The aggregate `cpu` line of `/proc/stat`:
/// `cpu  user nice system idle iowait irq softirq steal guest guest_nice`.
///
/// Waiting on I/O counts as idle, as `top` counts it. `guest` time is
/// already inside `user` and is not added twice.
pub fn stat_cpu(text: &str) -> Option<CpuTicks> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map_while(|f| f.parse().ok())
        .collect();
    let at = |i: usize| fields.get(i).copied().unwrap_or(0);
    if fields.len() < 4 {
        return None;
    }
    let busy = at(0) + at(1) + at(2) + at(5) + at(6) + at(7);
    let idle = at(3) + at(4);
    Some(CpuTicks { busy, idle })
}

/// `MemTotal` and `MemAvailable` from `/proc/meminfo`, in bytes, as
/// (used, total). Used is what is not available — the figure `free`'s
/// "available" column implies.
pub fn meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|rest| rest.trim_start_matches(':').split_whitespace().next())
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    let total = field("MemTotal")?;
    let available = field("MemAvailable")?;
    Some((total.saturating_sub(available), total))
}

/// A process's name and its user + system time in clock ticks, from
/// `/proc/<pid>/stat`.
///
/// The name is in parentheses and may itself contain spaces and
/// parentheses (`(Web Content)`, `(a) b)`), so it runs to the *last* `)`;
/// `utime` and `stime` are the 14th and 15th fields overall, the 12th and
/// 13th after the name.
pub fn pid_stat(text: &str) -> Option<(String, u64)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    let utime: u64 = rest.get(11)?.parse().ok()?;
    let stime: u64 = rest.get(12)?.parse().ok()?;
    Some((name, utime + stime))
}

/// Every interface's (name, rx bytes, tx bytes) from `/proc/net/dev`.
///
/// Two header lines, then `name: rx_bytes rx_packets … (8 rx fields)
/// tx_bytes …`. The name is separated by a colon that may have no space
/// after it when the first number is wide.
pub fn net_dev(text: &str) -> Vec<(String, u64, u64)> {
    text.lines()
        .filter_map(|line| {
            let (name, numbers) = line.split_once(':')?;
            let fields: Vec<u64> = numbers
                .split_whitespace()
                .map_while(|f| f.parse().ok())
                .collect();
            Some((name.trim().to_string(), *fields.first()?, *fields.get(8)?))
        })
        .collect()
}

/// `/sys/class/net/<if>/speed`: megabits per second, or `-1` (and on some
/// drivers an error) with no link. Returned as bits per second.
pub fn link_speed(text: &str) -> Option<u64> {
    text.trim()
        .parse::<i64>()
        .ok()
        .filter(|&mbps| mbps > 0)
        .map(|mbps| mbps as u64 * 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cpu_line_counts_iowait_as_idle_and_guest_once() {
        let text = "cpu  100 5 50 1000 20 3 2 1 40 0\ncpu0 1 2 3 4 5 6 7 8 9 10\nintr 1\n";
        let ticks = stat_cpu(text).unwrap();
        assert_eq!(ticks.busy, 100 + 5 + 50 + 3 + 2 + 1);
        assert_eq!(ticks.idle, 1000 + 20);
    }

    #[test]
    fn meminfo_used_is_total_less_available() {
        let text = "MemTotal:       65536000 kB\nMemFree:  1000 kB\nMemAvailable:   40000000 kB\n";
        assert_eq!(
            meminfo(text),
            Some(((65_536_000 - 40_000_000) * 1024, 65_536_000 * 1024))
        );
    }

    #[test]
    fn a_process_name_with_spaces_and_parentheses_still_parses() {
        let text = "4242 (obs (main) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 75 0 0 20 0 30 0";
        assert_eq!(pid_stat(text), Some(("obs (main) x".to_string(), 325)));
    }

    #[test]
    fn net_dev_reads_rx_and_tx_bytes_even_with_no_space_after_the_colon() {
        let text = "Inter-|   Receive                                                |  Transmit\n \
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    \
             lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0\n\
             enp5s0:123456789012 9 0 0 0 0 0 0 987654321 8 0 0 0 0 0 0\n";
        assert_eq!(
            net_dev(text),
            vec![
                ("lo".to_string(), 1000, 1000),
                ("enp5s0".to_string(), 123_456_789_012, 987_654_321),
            ]
        );
    }

    #[test]
    fn a_link_with_no_carrier_has_no_speed() {
        assert_eq!(link_speed("10000\n"), Some(10_000_000_000));
        assert_eq!(link_speed("-1\n"), None);
        assert_eq!(link_speed(""), None);
    }
}
