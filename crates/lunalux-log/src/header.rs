//! The first line of every file: everything a reader on another machine
//! needs before the second line means anything.
//!
//! L-01's requirement, restated: *"The file must make sense on a machine
//! that has never seen this one."* R-28 (an interface with no address) and
//! P-05 (sender/receiver contention) were both diagnosed by reconstructing
//! this afterwards, from a screenshot and a memory of what was plugged in.
//! Everything those two had to reconstruct is written down here by
//! default, at the moment the file opens, whether or not anyone turns out
//! to need it.
//!
//! What is deliberately *not* here: anything secret. This project's tools
//! take no credentials — there is no password, token or key anywhere in
//! `lunalux-config` or on any tool's command line — so the resolved
//! configuration and the argv can go in whole. If that ever stops being
//! true, this is the module that has to learn to redact, and the comment
//! above the argv field is where to start.

use std::borrow::Cow;
use std::process::Command;

use lunalux_net::Interface;

use crate::json::Line;

/// What the tool knows about itself when it opens a log.
#[derive(Debug, Clone)]
pub struct Header {
    /// Which tool: `probe`, `pattern`, `viewer`, `bench`. Also the log
    /// file's name prefix and its subfolder. Borrowed for the tools named
    /// in code; owned for a C host naming itself (TOOL-08's `obs`).
    pub tool: Cow<'static, str>,
    /// The build this binary came from. `lunalux-bench` bakes in
    /// `git describe` (its `build.rs`); tools that don't pass their crate
    /// version, which is still better than nothing.
    pub build: String,
    /// The command line, as run. Safe to record whole — see the module
    /// docs on why there is nothing to redact.
    pub argv: Vec<String>,
    /// The configuration *as resolved*: what the tool decided after the
    /// settings file, the flags and any discovery had all had their say.
    /// Not the file's contents — the answers.
    pub config: Vec<(String, String)>,
}

impl Header {
    /// A header for `tool` at `build`, with this process's argv and no
    /// configuration yet.
    pub fn new(tool: impl Into<Cow<'static, str>>, build: impl Into<String>) -> Header {
        Header {
            tool: tool.into(),
            build: build.into(),
            argv: std::env::args().collect(),
            config: Vec::new(),
        }
    }

    /// Records one resolved setting. Called once per answer the tool
    /// worked out — the interface it is really using, the group and port,
    /// where the NMOS registry turned out to be.
    pub fn setting(mut self, key: impl Into<String>, value: impl Into<String>) -> Header {
        self.config.push((key.into(), value.into()));
        self
    }

    /// Records a setting only when there is one.
    pub fn maybe_setting(self, key: impl Into<String>, value: Option<impl Into<String>>) -> Header {
        match value {
            Some(v) => self.setting(key, v),
            None => self,
        }
    }
}

/// Facts about the machine, gathered once when the file opens.
///
/// Everything is best-effort and degrades to `null`: a diagnostics file
/// that refuses to open because a sysctl was renamed would be worse than
/// one missing a field. Read through subprocesses rather than FFI on
/// purpose — this runs once per run, on the writer thread, before the
/// first record, so the cost is invisible, and it keeps this crate free of
/// platform bindings and of `unsafe` it does not need. (`lunalux-timelab`
/// makes the other trade for the same facts because it reads them inside a
/// measurement.)
#[derive(Debug, Clone, Default)]
pub struct MachineFacts {
    pub hostname: Option<String>,
    pub model: Option<String>,
    pub os_version: Option<String>,
    pub kernel_version: Option<String>,
    pub arch: &'static str,
}

impl MachineFacts {
    pub fn detect() -> MachineFacts {
        MachineFacts {
            hostname: hostname(),
            model: hardware_model(),
            os_version: os_version(),
            kernel_version: sysctl("kern.osrelease").or_else(|| run("uname", &["-r"])),
            arch: std::env::consts::ARCH,
        }
    }
}

/// Writes the header record: the tool, the build, the machine, the
/// resolved configuration and every interface as it stands right now.
pub(crate) fn write(
    line: &mut Line,
    header: &Header,
    machine: &MachineFacts,
    interfaces: &[Interface],
    at: &str,
    path: &str,
) {
    line.object("header")
        .str("at", at)
        .u64("uptime_ms", 0)
        .str("tool", &header.tool)
        .str("build", &header.build)
        .str("path", path)
        .u64("pid", std::process::id() as u64)
        .str_array("argv", header.argv.iter().map(String::as_str));

    line.begin_object("machine")
        .opt_str("hostname", machine.hostname.as_deref())
        .opt_str("model", machine.model.as_deref())
        .opt_str("os_version", machine.os_version.as_deref())
        .opt_str("kernel_version", machine.kernel_version.as_deref())
        .str("arch", machine.arch)
        .str("os", std::env::consts::OS)
        .end_object();

    line.begin_object("config");
    for (key, value) in &header.config {
        line.str(key, value);
    }
    line.end_object();

    // The interface list is written as an object keyed by name rather than
    // an array, so "what was `en5` at the start of the run?" is a lookup
    // in whatever reads this, not a scan.
    line.begin_object("interfaces");
    for interface in interfaces {
        line.begin_object(&interface.name)
            .u64("index", u64::from(interface.index))
            // Addresses are formatted here rather than kept as numbers:
            // the header is written once, on the writer thread, and a
            // reader on another machine wants the dotted quad.
            .str_array("ipv4", interface.ipv4.iter().map(|a| a.to_string()))
            .str_array("netmask", interface.netmask.iter().map(|a| a.to_string()))
            .bool("up", interface.flags.is_up)
            .bool("running", interface.flags.is_running)
            .bool("loopback", interface.flags.is_loopback)
            .bool("multicast", interface.flags.supports_multicast)
            .opt_u64("mtu", interface.mtu.map(u64::from))
            .opt_str("mac", interface.mac_string().as_deref())
            .end_object();
    }
    line.end_object();
}

fn hostname() -> Option<String> {
    run("hostname", &[]).or_else(|| std::env::var("HOSTNAME").ok())
}

/// `hw.model` on macOS is the machine identifier P-05's and R-28's notes
/// are keyed by (`Mac15,12`). Linux keeps the equivalent in DMI, where a
/// container or a VM may simply not have one.
fn hardware_model() -> Option<String> {
    if let Some(model) = sysctl("hw.model") {
        return Some(model);
    }
    std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn os_version() -> Option<String> {
    sysctl("kern.osproductversion").or_else(|| {
        std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                    .map(|v| v.trim_matches('"').to_string())
            })
    })
}

fn sysctl(name: &str) -> Option<String> {
    run("/usr/sbin/sysctl", &["-n", name])
}

/// Runs a command and returns its trimmed stdout, or `None` for anything
/// that went wrong — a missing binary, a non-zero exit, empty output.
fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_carries_this_process_argv() {
        let header = Header::new("probe", "v0.2.4");
        assert_eq!(header.tool, "probe");
        assert_eq!(header.build, "v0.2.4");
        // libtest always runs the binary with at least its own path.
        assert!(!header.argv.is_empty());
    }

    #[test]
    fn settings_keep_the_order_they_were_recorded_in() {
        let header = Header::new("probe", "v0")
            .setting("interface", "en5")
            .maybe_setting("group", Some("239.10.10.10:20000"))
            .maybe_setting("registry", None::<String>);
        assert_eq!(
            header.config,
            vec![
                ("interface".to_string(), "en5".to_string()),
                ("group".to_string(), "239.10.10.10:20000".to_string()),
            ]
        );
    }

    #[test]
    fn machine_detection_finds_something_on_this_machine() {
        let facts = MachineFacts::detect();
        // Arch is compiled in and cannot be missing; the rest is
        // best-effort by design, so this is the only field worth
        // asserting on a machine we know nothing about.
        assert!(!facts.arch.is_empty());
        // On the platforms this project actually runs on, a hostname is
        // always available one way or the other.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(facts.hostname.is_some(), "no hostname on this machine");
    }

    #[test]
    fn the_header_record_names_the_tool_the_build_and_the_interfaces() {
        let mut line = Line::new();
        let header = Header::new("probe", "v0.2.4").setting("interface", "en5");
        let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
        write(
            &mut line,
            &header,
            &MachineFacts::detect(),
            &interfaces,
            "2026-09-01T12:43:00.000Z",
            "/tmp/probe.jsonl",
        );
        let text = line.finish().to_string();
        assert!(text.starts_with("{\"kind\":\"header\","), "{text}");
        assert!(text.contains("\"tool\":\"probe\""));
        assert!(text.contains("\"build\":\"v0.2.4\""));
        assert!(text.contains("\"interface\":\"en5\""));
        assert!(text.ends_with("}\n"));
        assert_eq!(text.matches('\n').count(), 1, "the header is one line");
    }
}
