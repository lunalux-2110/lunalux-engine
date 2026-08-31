//! Process visibility: every LunaLux process alive on this machine, not
//! just the ones this running instance of Bench happens to remember
//! spawning.
//!
//! P-03's ledger is the reason this exists: twelve orphaned
//! load-generator shells at 634% CPU for three days, a pattern sender
//! still aimed at a now-carrier-less bridge for ten hours, a v0.1.0 bench
//! that survived its own uninstaller. None of those would be found by
//! asking *this* process what it remembers starting — they were found by
//! asking the machine what is actually running, which is what
//! [`snapshot`] does: shell out to `ps`, the same instrument
//! `scripts/tr04.sh` already reaches for by hand
//! (`ps -ax -o pid,pcpu,pmem,etime,comm | grep -i lunalux`), and turn it
//! into the sentence an operator needs — "sending 10h to bridge0, which
//! has no carrier" — instead of a column of numbers.

use std::collections::HashMap;
use std::process::Command;

use lunalux_net::Interface;
use serde_json::{json, Value};

/// The prefixes of a `ps` command name that mark it as one of this
/// project's own binaries. `viewer-dev` (no `lunalux-` prefix) is the exe
/// name a developer's own `cargo build` produces for the viewer — see
/// `launcher.rs`'s `Binary::dev_exe_name`; every shipped binary already
/// starts with `lunalux-` (`launcher.rs`'s `Binary::install_shape`,
/// `scripts/lib-build.sh`'s `LUNALUX_SHIP_NAMES`).
const NAME_PREFIXES: [&str; 2] = ["lunalux-", "viewer-dev"];

/// One LunaLux process, as the machine's own process table describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    /// `ps`'s own elapsed-time column (`ps -o etime`): `MM:SS`,
    /// `HH:MM:SS`, or `DD-HH:MM:SS` — already the sentence a human reads
    /// for "how long has this been running", not reinvented here.
    pub runtime: String,
    pub cpu_percent: f64,
    /// Who started it: this machine's node, another LunaLux process, or
    /// nobody watching it any more (`launchd`, pid 1 — the orphan case).
    pub started_by: String,
    /// Present only when this process's own command line names a
    /// `--dest` — a sender, as opposed to a viewer or the bench itself.
    pub sender: Option<SenderTarget>,
}

/// Where a sender process is aimed, and whether that is still a place
/// video can actually arrive.
#[derive(Debug, Clone, PartialEq)]
pub struct SenderTarget {
    pub destination: String,
    pub interface: Option<String>,
    /// `Some(false)` is the ten-hour-ghost case this feature exists to
    /// surface: the named interface's `InterfaceFlags::is_running`
    /// ("the driver believes the link is usable" — `iface.rs`), i.e.
    /// carrier. `None` when the interface could not be found at all, or
    /// the process named none.
    pub has_carrier: Option<bool>,
}

/// Every LunaLux process this machine's own process table lists right
/// now.
///
/// `interfaces` decides carrier for a sender's `--iface`; pass
/// `lunalux_net::list_interfaces().unwrap_or_default()`, the same
/// tolerance every other caller in this crate gives "the interface list
/// could not be read" — a process still gets listed, its carrier just
/// reads unknown rather than the whole page failing on it.
pub fn snapshot(interfaces: &[Interface]) -> Result<Vec<ProcessInfo>, String> {
    Ok(parse(&run_ps()?, interfaces))
}

fn run_ps() -> Result<String, String> {
    let output = Command::new("ps")
        // `-e` (every process) and named `field=` columns are POSIX/Unix98,
        // honoured the same way by macOS's BSD `ps` and Linux's procps —
        // unlike `-ax`, whose meaning drifts between the two. `ucomm`, not
        // `comm`: found the hard way against a real bench.app on this
        // machine — `comm` here is argv[0] as invoked (a LaunchServices
        // double-click gives it the *full bundle path*), and every column
        // but the last one in a `-o` list is truncated to a fixed display
        // width, so a long `comm` silently became "/Applications/Lu" and
        // matched nothing. `ucomm` is the kernel's own short process name
        // (Darwin's `p_comm`, Linux's `/proc/pid/comm`) — always a bare
        // executable name, never a path, so there is nothing for a
        // display-width truncation to cut into but the name itself, which
        // still keeps its `lunalux-` prefix even at each platform's short
        // cap (Darwin ~16 chars, Linux 15) — see `is_lunalux`'s tests.
        .args(["-eo", "pid=,ppid=,etime=,pcpu=,ucomm=,args="])
        .output()
        .map_err(|e| format!("could not run ps: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "ps exited with {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// One parsed `ps` row: `pid ppid etime pcpu ucomm args…`, where `ucomm`
/// is exactly one token and `args` is everything left on the line — a
/// real command's own arguments are themselves space-separated, so this
/// is the only field that must keep its internal whitespace.
struct Row {
    pid: u32,
    ppid: u32,
    etime: String,
    pcpu: f64,
    ucomm: String,
    args: String,
}

fn parse_row(line: &str) -> Option<Row> {
    let mut rest = line;
    let mut tokens: Vec<&str> = Vec::with_capacity(5);
    for _ in 0..5 {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        tokens.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some(Row {
        pid: tokens[0].parse().ok()?,
        ppid: tokens[1].parse().ok()?,
        etime: tokens[2].to_string(),
        pcpu: tokens[3].parse().ok()?,
        ucomm: tokens[4].to_string(),
        args: rest.trim_start().to_string(),
    })
}

/// `ucomm` is already a bare executable name, never a path — but this
/// stays cheap defensive normalisation rather than a bet on that always
/// holding, since the failure mode (a name that quietly stops matching)
/// is exactly what sent `comm` to the wrong field to begin with.
fn basename(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn is_lunalux(ucomm: &str) -> bool {
    let name = basename(ucomm);
    NAME_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn parse(text: &str, interfaces: &[Interface]) -> Vec<ProcessInfo> {
    let rows: Vec<Row> = text.lines().filter_map(parse_row).collect();
    // Every pid on the machine, not only the LunaLux ones: a stray
    // `lunalux-pattern` started by hand from a Terminal should say so,
    // which needs its parent's name even though the parent itself is not
    // a LunaLux process and so never appears as a row of its own.
    let names: HashMap<u32, String> = rows
        .iter()
        .map(|r| (r.pid, basename(&r.ucomm).to_string()))
        .collect();

    rows.iter()
        .filter(|r| is_lunalux(&r.ucomm))
        .map(|r| ProcessInfo {
            pid: r.pid,
            name: basename(&r.ucomm).to_string(),
            runtime: r.etime.clone(),
            cpu_percent: r.pcpu,
            started_by: describe_parent(r.ppid, &names),
            sender: sender_target(&r.args, interfaces),
        })
        .collect()
}

fn describe_parent(ppid: u32, names: &HashMap<u32, String>) -> String {
    if ppid == 1 {
        return "orphaned — its parent is launchd (pid 1)".to_string();
    }
    match names.get(&ppid) {
        Some(name) => format!("{name} (pid {ppid})"),
        None => format!("pid {ppid} (no longer running)"),
    }
}

fn sender_target(args: &str, interfaces: &[Interface]) -> Option<SenderTarget> {
    let destination = arg_value(args, "--dest")?.to_string();
    let interface = arg_value(args, "--iface").map(str::to_string);
    let has_carrier = interface
        .as_deref()
        .and_then(|name| interfaces.iter().find(|i| i.name == name))
        .map(|i| i.flags.is_running);
    Some(SenderTarget {
        destination,
        interface,
        has_carrier,
    })
}

fn arg_value<'a>(args: &'a str, flag: &str) -> Option<&'a str> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    tokens
        .iter()
        .position(|t| *t == flag)
        .and_then(|i| tokens.get(i + 1))
        .copied()
}

/// One sentence naming exactly why a sender is worth a second look, or
/// `None` for a sender that is not obviously in trouble — the reading a
/// glance at the page needs, not just the raw fields.
fn sender_note(sender: &SenderTarget) -> Option<String> {
    match (sender.has_carrier, &sender.interface) {
        (Some(false), Some(iface)) => Some(format!("sending to {iface}, which has no carrier")),
        _ => None,
    }
}

/// `/api/ps`'s whole answer: every LunaLux process on this machine, or an
/// error sentence if `ps` itself could not be read — never a hard
/// failure, since this panel is a diagnostic, not a control.
pub fn page_json() -> Value {
    let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
    match snapshot(&interfaces) {
        Ok(processes) => json!({
            "processes": processes.iter().map(process_json).collect::<Vec<_>>(),
            "error": Value::Null,
        }),
        Err(message) => json!({ "processes": [], "error": message }),
    }
}

fn process_json(p: &ProcessInfo) -> Value {
    json!({
        "pid": p.pid,
        "name": p.name,
        "runtime": p.runtime,
        "cpu_percent": p.cpu_percent,
        "started_by": p.started_by,
        "sender": p.sender.as_ref().map(|s| json!({
            "destination": s.destination,
            "interface": s.interface,
            "has_carrier": s.has_carrier,
            "note": sender_note(s),
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_net::InterfaceFlags;

    fn interface(name: &str, running: bool) -> Interface {
        Interface {
            name: name.to_string(),
            index: 1,
            ipv4: vec![],
            flags: InterfaceFlags {
                is_up: true,
                is_running: running,
                is_loopback: false,
                supports_multicast: true,
            },
            mtu: Some(1500),
            mac: None,
        }
    }

    /// A fixed sample of `ps -eo pid=,ppid=,etime=,pcpu=,ucomm=,args=`
    /// output: a bench, a viewer it started, an orphaned pattern sender
    /// aimed at a dead interface (the ten-hour-ghost shape), and one
    /// ordinary process this page must never mention. `ucomm` values here
    /// are left full-length; [`a_kernel_truncated_ucomm_still_matches`]
    /// below covers the truncated case on its own.
    const SAMPLE: &str = "\
  501     1 3-01:23:45  12.5 lunalux-bench-app /Applications/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app
  620   501    00:04:10   3.0 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/a.sdp --iface en5
  731     1    10:00:02 634.0 lunalux-pattern lunalux-pattern bars --dest 239.20.20.1:6000 --iface bridge0 --rate 60
   88     1    02:11:00   0.1 loginwindow /System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow
";

    #[test]
    fn only_lunalux_rows_survive() {
        let processes = parse(SAMPLE, &[]);
        assert_eq!(processes.len(), 3, "{processes:?}");
        assert!(processes.iter().all(|p| p.name != "loginwindow"));
    }

    #[test]
    fn a_process_started_by_another_lunalux_process_says_which() {
        let processes = parse(SAMPLE, &[]);
        let viewer = processes.iter().find(|p| p.pid == 620).unwrap();
        assert_eq!(viewer.started_by, "lunalux-bench-app (pid 501)");
    }

    #[test]
    fn an_orphaned_process_names_launchd_rather_than_a_dead_parent() {
        let processes = parse(SAMPLE, &[]);
        let pattern = processes.iter().find(|p| p.pid == 731).unwrap();
        assert_eq!(
            pattern.started_by,
            "orphaned — its parent is launchd (pid 1)"
        );
    }

    #[test]
    fn a_sender_to_a_carrierless_interface_is_named_as_such() {
        let interfaces = [interface("bridge0", false)];
        let processes = parse(SAMPLE, &interfaces);
        let pattern = processes.iter().find(|p| p.pid == 731).unwrap();
        let sender = pattern
            .sender
            .as_ref()
            .expect("a --dest process is a sender");
        assert_eq!(sender.destination, "239.20.20.1:6000");
        assert_eq!(sender.interface.as_deref(), Some("bridge0"));
        assert_eq!(sender.has_carrier, Some(false));
        assert_eq!(
            sender_note(sender).as_deref(),
            Some("sending to bridge0, which has no carrier")
        );
    }

    #[test]
    fn a_sender_with_carrier_gets_no_warning_note() {
        let interfaces = [interface("bridge0", true)];
        let processes = parse(SAMPLE, &interfaces);
        let pattern = processes.iter().find(|p| p.pid == 731).unwrap();
        let sender = pattern.sender.as_ref().unwrap();
        assert_eq!(sender.has_carrier, Some(true));
        assert_eq!(sender_note(sender), None);
    }

    #[test]
    fn a_viewer_has_no_sender_at_all() {
        let processes = parse(SAMPLE, &[]);
        let viewer = processes.iter().find(|p| p.pid == 620).unwrap();
        assert!(viewer.sender.is_none());
    }

    #[test]
    fn a_full_path_comm_is_reduced_to_its_executable_name() {
        assert_eq!(
            basename("/usr/local/bin/lunalux-pattern"),
            "lunalux-pattern"
        );
        assert_eq!(basename("lunalux-pattern"), "lunalux-pattern");
    }

    #[test]
    fn the_dev_built_viewer_exe_name_is_recognised_with_no_lunalux_prefix() {
        assert!(is_lunalux("viewer-dev"));
        assert!(is_lunalux(
            "/Users/dev/lunalux-engine/target/release/viewer-dev"
        ));
    }

    #[test]
    fn an_unrelated_process_is_not_mistaken_for_one_of_ours() {
        assert!(!is_lunalux("loginwindow"));
        assert!(!is_lunalux("node")); // not this project's "node" — npm's
    }

    /// The bug this module actually shipped with once, on a real machine:
    /// a LaunchServices-started `LunaLux Bench.app` has `lunalux-bench-app`
    /// (17 chars) as its kernel `ucomm`, which Darwin's `MAXCOMLEN` (16)
    /// truncates to `lunalux-bench-ap`. Matching by prefix rather than
    /// equality is what survives that; this pins it against regressing
    /// back to an equality check that would quietly stop seeing it again.
    #[test]
    fn a_kernel_truncated_ucomm_still_matches() {
        assert!(is_lunalux("lunalux-bench-ap")); // lunalux-bench-app, cut at 16
        assert!(is_lunalux("lunalux-viewer-d")); // lunalux-viewer-dev, cut at 16
        let truncated = "\
  13677     1 12:01:28   0.0 lunalux-bench-ap /Applications/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app
";
        let processes = parse(truncated, &[]);
        assert_eq!(processes.len(), 1, "{processes:?}");
        assert_eq!(processes[0].pid, 13677);
    }
}
