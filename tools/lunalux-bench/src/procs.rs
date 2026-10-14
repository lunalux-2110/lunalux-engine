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
//!
//! # Stopping one (R-24)
//!
//! P-03 built visibility and deliberately stopped there: the rule was "no
//! auto-stop", because humans run long things on purpose. The owner's
//! finding after living with it was that a page which names a
//! 45-minute-old orphan and offers nothing to do about it is only half a
//! tool — *"theres been a process orphaned for 45 minutes and thers
//! nothing actionable i can do abuout that as a user"*. So [`stop`]
//! exists, and the rule it was written under is unchanged: **nothing here
//! ever stops anything on its own.** The operator asks, by pressing a
//! button next to a row; this module has no timer, no threshold and no
//! opinion about how long is too long.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use lunalux_net::Interface;
use serde_json::{json, Value};

/// The prefixes of a `ps` command name that mark it as one of this
/// project's own binaries. `viewer-dev` (no `lunalux-` prefix) is the exe
/// name a developer's own `cargo build` produces for the viewer — see
/// `launcher.rs`'s `Binary::dev_exe_name`; every shipped binary already
/// starts with `lunalux-` (`launcher.rs`'s `Binary::install_shape`,
/// `scripts/lib-build.sh`'s `LUNALUX_SHIP_NAMES`).
const NAME_PREFIXES: [&str; 2] = ["lunalux-", "viewer-dev"];

/// The engine's own process name (R-41, ADR 0033 "The words"): the one
/// project binary with no `lunalux-` prefix to match on.
const ENGINE_NAME: &str = "lunalux";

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
    /// Whether its parent is `launchd` (pid 1).
    ///
    /// True of every `.app` an operator double-clicks, including Bench
    /// itself — LaunchServices, not a dead parent, is what puts launchd
    /// there. [`Self::unwatched`] is the fact worth acting on.
    pub orphaned: bool,
    /// The pid this process was told to follow down, from the
    /// `--watch-parent <pid>` flag Bench puts on everything it launches
    /// (P-03; `launcher.rs`). `None` for anything nobody launched that
    /// way — a viewer double-clicked in the Finder, a sender started by
    /// hand in a terminal, or Bench itself.
    ///
    /// This is what makes a leftover *provable* rather than merely
    /// suspicious: see [`leftovers`].
    pub watching: Option<u32>,
    /// Present only when this process's own command line names a
    /// `--dest` — a sender, as opposed to a viewer or the bench itself.
    pub sender: Option<SenderTarget>,
    /// Whether this is the LunaLux Viewer *application* (V-06) — see
    /// [`is_viewer_app`].
    viewer_app: bool,
}

impl ProcessInfo {
    /// Whether this is a *tool* — a viewer, a sender, a probe — running
    /// with nothing watching it.
    ///
    /// This, and not [`Self::orphaned`], is what a red row and a startup
    /// sweep are about. Bench's own `.app` is parented to launchd on every
    /// machine it has ever run on, because that is what double-clicking an
    /// app does; a row that flagged it would cry wolf on every launch and
    /// teach an operator to ignore the one row that matters. A viewer or a
    /// sender is never launched that way by Bench (it launches them as its
    /// own children, `launcher.rs`), so launchd as *their* parent means the
    /// thing that started them is gone.
    ///
    /// The LunaLux Viewer application (V-06) is the same case as Bench's
    /// own `.app`: the operator opened it from its icon, and launchd is
    /// its parent because that is what opening an app does. So is the
    /// Settings window (R-43), which the engine opens as an app of its own.
    pub fn unwatched(&self) -> bool {
        self.orphaned && self.part().is_none() && !self.viewer_app
    }

    /// Which half of LunaLux itself this is, if it is: the engine or its
    /// Settings window (N-19).
    fn part(&self) -> Option<&'static str> {
        if is_bench(&self.name) {
            Some("app")
        } else if is_settings_window(&self.name) {
            Some("settings")
        } else {
            None
        }
    }
}

/// What a `viewer-dev` command line names when it is a *tool* showing one
/// thing — a Watch window, a capture replay, a test picture — rather than
/// the Viewer application. Each one picks a source; the application picks
/// none, because its windows are its own.
const VIEWER_SOURCE_FLAGS: [&str; 10] = [
    "--sdp",
    "--stream",
    "--synthetic",
    "--auto",
    "--slot",
    "--addr",
    "--width",
    "--drift-test",
    "--profile-upload",
    "--watch-parent",
];

/// Whether a process is the LunaLux Viewer application (V-06): a viewer
/// started bare, as its icon starts it — no source on its command line, no
/// capture file, and not launched by a Bench (`--watch-parent`). Such a
/// process was opened by the operator and is never a leftover.
fn is_viewer_app(ucomm: &str, args: &str) -> bool {
    let name = basename(ucomm);
    let viewer = name.starts_with("lunalux-viewer") || name.starts_with("viewer-dev");
    viewer
        && !args.split_whitespace().any(|token| {
            token.ends_with(".pcap")
                || token.ends_with(".pcapng")
                || VIEWER_SOURCE_FLAGS.iter().any(|flag| {
                    token == *flag
                        || token
                            .strip_prefix(flag)
                            .is_some_and(|rest| rest.starts_with('='))
                })
        })
}

/// Whether a `ps` name is the engine itself rather than one of the tools
/// it launches.
///
/// `lunalux` since 0.4 (R-41: the `.app`'s executable and the CLI alike);
/// `lunalux-app` is the same `.app` executable in a developer's own build
/// tree. Before 0.4 the engine was `lunalux-bench-app` / `lunalux-bench`,
/// still recognised for the one release an older engine may be found
/// running beside a newer one. Prefix for those: Darwin's 16-character
/// `ucomm` cap cuts `lunalux-bench-app` to `lunalux-bench-ap` (see
/// [`a_kernel_truncated_ucomm_still_matches`] for the same reasoning
/// applied to the prefix list itself).
///
/// [`a_kernel_truncated_ucomm_still_matches`]: tests::a_kernel_truncated_ucomm_still_matches
fn is_bench(name: &str) -> bool {
    let name = basename(name);
    name == ENGINE_NAME || name == "lunalux-app" || name.starts_with("lunalux-bench")
}

/// Whether a `ps` name is LunaLux Settings' window: `lunalux-settings-app`
/// on the Mac, `lunalux-settings-window` on Linux (R-43).
///
/// Since R-43 the engine and this window are two processes, and the
/// window is opened the way an app is, so its parent is launchd. Unnamed,
/// it read as an orphan on every Mac (the owner, 2026-09-29: "prawnstar
/// has 2 processes running, not sure if that's normal"). Compared on 15
/// characters, the shorter of the two kernels' `ucomm` caps (Linux).
fn is_settings_window(name: &str) -> bool {
    basename(name).starts_with("lunalux-setting")
}

/// Where a sender process is aimed, and whether that is still a place
/// video can actually arrive.
#[derive(Debug, Clone, PartialEq)]
pub struct SenderTarget {
    pub destination: String,
    pub interface: Option<String>,
    /// What the interface it names is doing now — see [`LinkState`], and
    /// note in particular that "no carrier" and "not there at all" are
    /// two different answers.
    pub link: LinkState,
}

/// What the interface a sender was told to use is doing, as this machine's
/// interface list describes it *now*.
///
/// The three-way split is R-24's finding and the reason this is an enum
/// rather than the `Option<bool>` P-03 shipped. Unplugging a cable from a
/// NIC that stays in the machine leaves the interface listed with
/// `IFF_RUNNING` clear — [`LinkState::NoCarrier`]. Unplugging a
/// *Thunderbolt Ethernet adapter* takes the whole interface out of
/// `getifaddrs`, so the lookup finds nothing — which read as "unknown",
/// said nothing, and is why P-03's carrier warning never appeared on the
/// bench it was written for. An interface that is gone is the louder of
/// the two reports, not the quieter one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// The interface is there and the driver believes the link is usable
    /// (`InterfaceFlags::is_running` — "cable in", `iface.rs`).
    Carrier,
    /// The interface is there and has no carrier: still plugged into the
    /// machine, nothing plugged into it.
    NoCarrier,
    /// The interface is not in this machine's list at all. The adapter it
    /// named has been unplugged, and this sender is aimed at a NIC that
    /// no longer exists.
    Gone,
    /// Nothing to say: the process named no `--iface`, or this machine's
    /// interface list could not be read at all.
    Unknown,
}

impl LinkState {
    /// The word `/api/v1/ps` carries, and the one the page switches on.
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkState::Carrier => "carrier",
            LinkState::NoCarrier => "no-carrier",
            LinkState::Gone => "gone",
            LinkState::Unknown => "unknown",
        }
    }
}

/// Every LunaLux process this machine's own process table lists right
/// now.
///
/// `interfaces` decides the link state of a sender's `--iface`; pass
/// `lunalux_net::list_interfaces().unwrap_or_default()`, the same
/// tolerance every other caller in this crate gives "the interface list
/// could not be read" — a process still gets listed, its link just reads
/// unknown rather than the whole page failing on it.
///
/// **An empty slice means "this machine's interface list could not be
/// read", not "this machine has no interfaces".** That is what
/// `unwrap_or_default()` above produces on failure, and every machine
/// that can run a sender has at least a loopback interface — so an empty
/// list must never be read as evidence that a named interface has
/// vanished ([`LinkState::Gone`]), or one failed `getifaddrs` would
/// accuse every sender on the page of pointing at an unplugged adapter.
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

pub(crate) fn is_lunalux(ucomm: &str) -> bool {
    let name = basename(ucomm);
    name == ENGINE_NAME || NAME_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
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
            started_by: describe_parent(
                is_bench(&r.ucomm)
                    || is_settings_window(&r.ucomm)
                    || is_viewer_app(&r.ucomm, &r.args),
                r.ppid,
                &names,
            ),
            orphaned: r.ppid == 1,
            watching: arg_value(&r.args, "--watch-parent").and_then(|pid| pid.parse().ok()),
            sender: sender_target(&r.args, interfaces),
            viewer_app: is_viewer_app(&r.ucomm, &r.args),
        })
        .collect()
}

fn describe_parent(app: bool, ppid: u32, names: &HashMap<u32, String>) -> String {
    if ppid == 1 {
        // Bench's own `.app` is *always* here, on every machine, because
        // LaunchServices is what starts a double-clicked app — and so is
        // the Viewer application (V-06). Calling that orphaned spends the
        // word on the processes it never applies to, and R-35 needs it to
        // mean something.
        return if app {
            "launchd (pid 1) — this app was opened normally".to_string()
        } else {
            "orphaned — its parent is launchd (pid 1)".to_string()
        };
    }
    match names.get(&ppid) {
        Some(name) => format!("{name} (pid {ppid})"),
        None => format!("pid {ppid} (no longer running)"),
    }
}

/// Everything on this machine that a *previous* Bench launched and that
/// should not have outlived it, split into what can be proved and what
/// can only be reported.
///
/// R-35, fourth bullet. The owner found a `viewer-dev` at 79% of a core
/// whose parent was launchd, still joined to three multicast groups,
/// invisible everywhere but `/api/v1/ps` — and every measurement taken while
/// it lived was wrong. P-03 called the same shape "orphaned-process
/// contamination"; this is the sweep that stops a fresh Bench inheriting
/// it.
///
/// **The proof is `--watch-parent`, not orphanhood.** Bench puts
/// `--watch-parent <its own pid>` on every process it launches, and
/// nothing else does — so a LunaLux process carrying that flag for a pid
/// that is no longer running is one this project's own Bench started, and
/// which was supposed to follow that Bench down and did not. That is
/// provably ours and provably stale.
///
/// Orphanhood on its own proves nothing of the sort, and is the trap this
/// deliberately avoids: a `LunaLux Viewer.app` **double-clicked in the
/// Finder** has launchd as its parent too, and killing that would be
/// killing a window an operator opened on purpose. Those are handed back
/// separately, to be said out loud and left alone — P-03's rule that this
/// module never stops anything the operator did not ask it to stop is
/// unchanged for everything it cannot prove.
///
/// Another *Bench* is never a candidate either, whichever list it would
/// land in: every Bench `.app` on every machine has launchd as its parent
/// ([`ProcessInfo::unwatched`]), and a second Bench holding the port is
/// M4-10's problem, answered by the `.app`'s own probe-and-adopt dialog
/// rather than by one Bench signalling another at startup.
///
/// `alive` answers "is this pid still running" (`signal(pid, 0)`, which
/// [`is_running`] does); `me` is this process's own pid, so a Bench never
/// counts its *own* children — which are not orphans anyway — as leftovers
/// of somebody else.
pub fn leftovers<'a>(
    processes: &'a [ProcessInfo],
    me: u32,
    alive: &dyn Fn(u32) -> bool,
) -> (Vec<&'a ProcessInfo>, Vec<&'a ProcessInfo>) {
    let mut provable = Vec::new();
    let mut unproven = Vec::new();
    for process in processes {
        if process.pid == me || !process.unwatched() {
            continue;
        }
        match process.watching {
            // Told to follow a Bench that is gone, and still here. There
            // is no reading of that under which it should be running.
            Some(parent) if parent != me && !alive(parent) => provable.push(process),
            // Told to follow a Bench that is still up: not ours to judge.
            Some(_) => {}
            // Nobody's child that we can show. Said, never signalled.
            None => unproven.push(process),
        }
    }
    (provable, unproven)
}

/// Whether `pid` is a live process on this machine — `kill(pid, 0)`, which
/// sends nothing and only reports whether it could have.
///
/// `EPERM` counts as alive: a pid owned by another user is running, it is
/// simply not ours, and reading it as gone would let [`leftovers`] declare
/// a live Bench dead.
pub fn is_running(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    !matches!(signal(pid, 0), Err(SignalError::NoSuchProcess))
}

fn sender_target(args: &str, interfaces: &[Interface]) -> Option<SenderTarget> {
    let destination = arg_value(args, "--dest")?.to_string();
    let interface = arg_value(args, "--iface").map(str::to_string);
    Some(SenderTarget {
        link: link_state(interface.as_deref(), interfaces),
        destination,
        interface,
    })
}

/// What `name` is doing, given the machine's interface list.
///
/// See [`snapshot`] for why an empty `interfaces` is "we could not look"
/// rather than "there is nothing there".
fn link_state(name: Option<&str>, interfaces: &[Interface]) -> LinkState {
    let (Some(name), false) = (name, interfaces.is_empty()) else {
        return LinkState::Unknown;
    };
    match interfaces.iter().find(|i| i.name == name) {
        Some(interface) if interface.flags.is_running => LinkState::Carrier,
        Some(_) => LinkState::NoCarrier,
        None => LinkState::Gone,
    }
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
    let iface = sender.interface.as_deref()?;
    match sender.link {
        LinkState::NoCarrier => Some(format!("sending to {iface}, which has no carrier")),
        // Said as a different sentence on purpose (R-24). "No carrier" is
        // a cable; this is the adapter itself gone from the machine, which
        // is what an operator who has just unplugged a Thunderbolt dongle
        // needs to read back — not a quieter version of the same warning,
        // and certainly not the silence P-03 shipped.
        LinkState::Gone => Some(format!(
            "sending to {iface}, which is no longer on this machine — that adapter has been \
             unplugged"
        )),
        LinkState::Carrier | LinkState::Unknown => None,
    }
}

/// How long a process gets to leave on its own after `SIGTERM` before
/// [`stop`] resorts to `SIGKILL`.
///
/// A viewer unwinding a GPU device, or a sender finishing the frame it is
/// packetising, takes tens of milliseconds; three seconds is generous for
/// that and still short enough that an operator who pressed a button is
/// told what happened rather than left watching a spinner.
const TERM_GRACE: Duration = Duration::from_secs(3);

/// How long `SIGKILL` gets. The kernel does not negotiate, so this only
/// covers the process being torn down.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// How often those waits look at whether the process is still there.
const STOP_POLL: Duration = Duration::from_millis(50);

/// Stops one LunaLux process on this machine, and says what happened.
///
/// `SIGTERM` first, `SIGKILL` only if it is still there after
/// [`TERM_GRACE`] — the ordinary polite-then-firm sequence, so a process
/// that has a shutdown to do gets to do it.
///
/// **This is never called on a timer.** It answers one operator pressing
/// one button; see the module docs.
///
/// It refuses, with a sentence rather than a signal, when the pid is not
/// one of this project's own processes — the page must not become a way to
/// kill anything on the machine by typing a number — and it reports rather
/// than hides the two cases the OS will not let it through: a process
/// owned by another user (`EPERM`), and one that has already gone
/// (`ESRCH`).
pub fn stop(pid: u32) -> Result<String, String> {
    let target = i32::try_from(pid).map_err(|_| format!("{pid} is not a process id."))?;
    if target <= 1 {
        return Err(format!(
            "pid {pid} is the kernel or launchd, which LunaLux will not signal."
        ));
    }
    if pid == std::process::id() {
        return Err(
            "That is LunaLux itself — the process drawing this page. Quit it the ordinary \
             way instead."
                .to_string(),
        );
    }

    // Named from the machine's own process table rather than trusted from
    // the request: whoever asked can only stop something this page would
    // have listed, and the answer can say what it stopped by name.
    let listed = parse(&run_ps()?, &[]);
    let name = match listed.iter().find(|p| p.pid == pid) {
        Some(process) => process.name.clone(),
        None => {
            return Err(format!(
                "Nothing on this machine's process list with pid {pid} is a LunaLux process. \
                 LunaLux only stops its own."
            ))
        }
    };

    // The row this pid drew on the page is about to become stale — the
    // next `/api/v1/ps` read must not hand back a cached answer that still
    // shows it running.
    PS_CACHE.invalidate();

    match signal(target, libc::SIGTERM) {
        Ok(()) => {}
        Err(SignalError::NoSuchProcess) => {
            return Ok(format!("{name} (pid {pid}) had already stopped."))
        }
        Err(SignalError::NotPermitted) => {
            return Err(format!(
                "{name} (pid {pid}) belongs to another user, so this machine will not let LunaLux \
                 stop it. It has to be stopped from the account that started it, or with `sudo \
                 kill {pid}` in a terminal."
            ))
        }
        Err(SignalError::Other(error)) => {
            return Err(format!("Could not stop {name} (pid {pid}): {error}"))
        }
    }
    if wait_until_gone(target, TERM_GRACE) {
        return Ok(format!("{name} (pid {pid}) stopped."));
    }

    match signal(target, libc::SIGKILL) {
        Ok(()) => {}
        Err(SignalError::NoSuchProcess) => return Ok(format!("{name} (pid {pid}) stopped.")),
        Err(SignalError::NotPermitted) => {
            return Err(format!(
                "{name} (pid {pid}) ignored the request to stop, and this machine will not let \
                 LunaLux kill it — it belongs to another user."
            ))
        }
        Err(SignalError::Other(error)) => {
            return Err(format!("Could not kill {name} (pid {pid}): {error}"))
        }
    }
    if wait_until_gone(target, KILL_GRACE) {
        return Ok(format!(
            "{name} (pid {pid}) ignored the request to stop, so it was killed."
        ));
    }
    Err(format!(
        "{name} (pid {pid}) is still there after being killed, which means it is stuck in the \
         kernel — an unkillable process needs a restart of this machine, not another button."
    ))
}

/// Why a signal did not land. Only the two an operator can do anything
/// about are named; everything else carries the OS's own words.
#[derive(Debug)]
enum SignalError {
    /// `ESRCH` — no such process. Between listing a pid and signalling it,
    /// the ordinary case rather than a failure.
    NoSuchProcess,
    /// `EPERM` — it is not ours to signal.
    NotPermitted,
    Other(std::io::Error),
}

/// `kill(2)`. Signal `0` sends nothing and only reports whether the
/// process is there, which is how the waits below work.
fn signal(pid: libc::pid_t, sig: libc::c_int) -> Result<(), SignalError> {
    // SAFETY: `kill` takes two integers and returns one — no memory is
    // shared with the kernel here, so there is nothing to keep alive and
    // no invariant for a caller to uphold. The established FFI pattern in
    // `lunalux-net/src/sys.rs` and `lunalux-timebase/src/sys/darwin.rs`
    // (conventions.md: a comment, no ADR). What makes this *safe to do*
    // rather than merely sound is above it, not here: `stop` has already
    // checked the pid against this machine's own process table.
    if unsafe { libc::kill(pid, sig) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Err(SignalError::NoSuchProcess),
        Some(libc::EPERM) => Err(SignalError::NotPermitted),
        _ => Err(SignalError::Other(error)),
    }
}

/// Waits up to `budget` for `pid` to leave the process table.
fn wait_until_gone(pid: libc::pid_t, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if matches!(signal(pid, 0), Err(SignalError::NoSuchProcess)) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(STOP_POLL.min(left));
    }
    // Still answering `kill(pid, 0)` — which a **zombie** does too. A
    // process this Bench started and has not yet reaped has genuinely
    // stopped; the kernel is only holding its exit status until somebody
    // collects it, and reporting that as "would not stop" would be a lie
    // told about a process that did exactly what it was asked. `ps` is the
    // one that can tell the difference, and it is already this module's
    // instrument. Asked once, at the end, rather than inside the poll.
    is_zombie(pid)
}

/// Whether `pid` is a zombie: stopped, but not yet reaped by its parent.
fn is_zombie(pid: libc::pid_t) -> bool {
    Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_start()
                .starts_with('Z')
        })
        .unwrap_or(false)
}

/// R-31: the single most expensive thing an idle Bench tab does — forking
/// `ps` on a timer for a diagnostic panel nobody may be reading — costs
/// once per [`PS_CACHE_TTL`] no matter how many tabs (or browser windows)
/// are polling `/api/v1/ps` inside that window, rather than once per poll per
/// tab. A short-lived cache rather than gating the poll on which panel is
/// on screen: the header's own process-count badge (`ps-indicator`) reads
/// this same endpoint from every section, not just Settings, so the
/// endpoint itself has to stay cheap rather than rarely called.
const PS_CACHE_TTL: Duration = Duration::from_secs(2);

/// A single cached answer, valid for `ttl` after it was computed. Generic
/// over the refresh closure so the caching *policy* — one write, read
/// until stale — can be tested on its own, without spawning a real `ps`
/// or fighting the process-wide static every other test in this module
/// also exercises.
struct TtlCache {
    entry: Mutex<Option<(Instant, Value)>>,
    ttl: Duration,
}

impl TtlCache {
    const fn new(ttl: Duration) -> Self {
        Self {
            entry: Mutex::new(None),
            ttl,
        }
    }

    /// Returns the cached value if it is still fresh; otherwise calls
    /// `refresh`, caches what it returns, and hands that back instead.
    fn get_or_refresh(&self, refresh: impl FnOnce() -> Value) -> Value {
        let mut guard = self.entry.lock().unwrap();
        if let Some((at, value)) = guard.as_ref() {
            if at.elapsed() < self.ttl {
                return value.clone();
            }
        }
        let value = refresh();
        *guard = Some((Instant::now(), value.clone()));
        value
    }

    /// Forces the next [`Self::get_or_refresh`] to call through rather
    /// than serve a stale answer — used after [`stop`] changes what `ps`
    /// would report, so the operator who just pressed a button does not
    /// read the process they stopped as still running.
    fn invalidate(&self) {
        *self.entry.lock().unwrap() = None;
    }
}

static PS_CACHE: TtlCache = TtlCache::new(PS_CACHE_TTL);

/// `/api/v1/ps`'s whole answer: every LunaLux process on this machine, or an
/// error sentence if `ps` itself could not be read — never a hard
/// failure, since this panel is a diagnostic, not a control.
pub fn page_json() -> Value {
    PS_CACHE.get_or_refresh(page_json_uncached)
}

fn page_json_uncached() -> Value {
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
        "unwatched": p.unwatched(),
        "part": p.part(),
        "sender": p.sender.as_ref().map(|s| json!({
            "destination": s.destination,
            "interface": s.interface,
            "link": s.link.as_str(),
            "note": sender_note(s),
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_net::InterfaceFlags;
    use std::cell::Cell;

    /// R-31: a second call inside the TTL must not run `refresh` again —
    /// this is the whole point of caching `ps`'s output, and it is tested
    /// against a `TtlCache` built fresh in the test rather than the real
    /// process-wide [`PS_CACHE`], which every other test touching `stop`
    /// or `page_json` also shares and would make this flaky under
    /// `cargo test`'s default parallelism.
    #[test]
    fn a_second_call_within_the_ttl_does_not_refresh() {
        let cache = TtlCache::new(Duration::from_secs(60));
        let calls = Cell::new(0);
        let refresh = || {
            calls.set(calls.get() + 1);
            json!({ "call": calls.get() })
        };

        let first = cache.get_or_refresh(refresh);
        let second = cache.get_or_refresh(refresh);

        assert_eq!(first, second);
        assert_eq!(calls.get(), 1, "the second call forked ps again");
    }

    /// The other half: once the TTL has genuinely elapsed, the next call
    /// must see fresh data rather than serve the cached answer forever.
    #[test]
    fn a_call_after_the_ttl_refreshes() {
        let cache = TtlCache::new(Duration::from_millis(1));
        let calls = Cell::new(0);
        let refresh = || {
            calls.set(calls.get() + 1);
            json!({ "call": calls.get() })
        };

        let first = cache.get_or_refresh(refresh);
        std::thread::sleep(Duration::from_millis(20));
        let second = cache.get_or_refresh(refresh);

        assert_ne!(first, second);
        assert_eq!(calls.get(), 2);
    }

    /// `invalidate` is what keeps an operator who just pressed Stop from
    /// reading the process they stopped as still running for up to
    /// [`PS_CACHE_TTL`] afterwards.
    #[test]
    fn invalidate_forces_the_next_call_to_refresh_even_inside_the_ttl() {
        let cache = TtlCache::new(Duration::from_secs(60));
        let calls = Cell::new(0);
        let refresh = || {
            calls.set(calls.get() + 1);
            json!({ "call": calls.get() })
        };

        let first = cache.get_or_refresh(refresh);
        cache.invalidate();
        let second = cache.get_or_refresh(refresh);

        assert_ne!(first, second);
        assert_eq!(calls.get(), 2);
    }

    fn interface(name: &str, running: bool) -> Interface {
        Interface {
            name: name.to_string(),
            index: 1,
            ipv4: vec![],
            netmask: vec![],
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
    /// aimed at a dead interface (the ten-hour-ghost shape), a second
    /// sender that named no `--iface` at all, and one ordinary process
    /// this page must never mention. `ucomm` values here
    /// are left full-length; [`a_kernel_truncated_ucomm_still_matches`]
    /// below covers the truncated case on its own.
    const SAMPLE: &str = "\
  501     1 3-01:23:45  12.5 lunalux-bench-app /Applications/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app
  620   501    00:04:10   3.0 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/a.sdp --iface en5
  731     1    10:00:02 634.0 lunalux-pattern lunalux-pattern bars --dest 239.20.20.1:6000 --iface bridge0 --rate 60
  800   501    00:00:30   2.0 lunalux-pattern lunalux-pattern bars --dest 239.20.20.9:6000 --rate 60
   88     1    02:11:00   0.1 loginwindow /System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow
";

    #[test]
    fn only_lunalux_rows_survive() {
        let processes = parse(SAMPLE, &[]);
        assert_eq!(processes.len(), 4, "{processes:?}");
        assert!(processes.iter().all(|p| p.name != "loginwindow"));
    }

    /// The shrimpbrat shape (R-35), plus the three things around it that
    /// must be told apart from it:
    ///
    /// * 43599 — a viewer orphaned onto launchd, told to follow a Bench
    ///   (43000) that is gone. **Provably a leftover.**
    /// * 43600 — orphaned, but watching a Bench that is still running.
    ///   Somebody else's child, however odd its parentage looks.
    /// * 43601 — orphaned with no `--watch-parent` at all: a
    ///   `LunaLux Viewer.app` double-clicked in the Finder, which is a
    ///   deliberate window and must not be killed.
    /// * 44628 — this Bench's own current viewer, parented to it.
    /// * 42000 — a Bench `.app` that is not this one. Orphaned onto
    ///   launchd like every Bench ever launched from the Finder, and not
    ///   this sweep's business either way (M4-10 owns that conversation).
    const LEFTOVERS: &str = "\
42000     1 02:00:00   4.0 lunalux-bench-ap lunalux-bench-app
44000     1 00:20:00   5.0 lunalux-bench-app lunalux-bench-app
43599     1 14:17:00  78.9 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/a.sdp --iface en5 --watch-parent 43000
43600     1 00:09:00  40.0 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/b.sdp --watch-parent 44000
43601     1 00:03:00  30.0 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/c.sdp
44628 44000 00:01:19  84.7 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/d.sdp --watch-parent 44000
";

    /// Only 43000 is gone; this machine's own Bench (44000) is up.
    fn alive_except_the_dead_bench(pid: u32) -> bool {
        pid != 43000
    }

    #[test]
    fn a_viewer_watching_a_bench_that_is_gone_is_provably_a_leftover() {
        let processes = parse(LEFTOVERS, &[]);
        let (stale, _) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        assert_eq!(
            stale.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [43599],
            "the ghost the owner found — and nothing else — is provably ours to stop"
        );
    }

    #[test]
    fn a_viewer_nobody_launched_from_bench_is_named_and_left_alone() {
        // The Finder case. Orphaned onto launchd looks identical to the
        // ghost from the outside; the difference is that Bench never
        // started it, so Bench does not get to end it.
        let processes = parse(LEFTOVERS, &[]);
        let (stale, unproven) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        assert!(!stale.iter().any(|p| p.pid == 43601), "{stale:?}");
        assert_eq!(unproven.iter().map(|p| p.pid).collect::<Vec<_>>(), [43601]);
    }

    #[test]
    fn a_viewer_still_watching_a_live_bench_is_neither_stopped_nor_reported() {
        let processes = parse(LEFTOVERS, &[]);
        let (stale, unproven) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        for group in [&stale, &unproven] {
            assert!(
                !group.iter().any(|p| p.pid == 43600),
                "a process following a Bench that is still up was touched: {group:?}"
            );
        }
    }

    #[test]
    fn a_benchs_own_children_are_never_leftovers() {
        let processes = parse(LEFTOVERS, &[]);
        let (stale, unproven) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        for group in [&stale, &unproven] {
            assert!(!group.iter().any(|p| p.pid == 44628), "{group:?}");
            assert!(!group.iter().any(|p| p.pid == 44000), "{group:?}");
        }
    }

    #[test]
    fn a_command_line_gives_up_the_bench_it_was_told_to_follow() {
        let processes = parse(LEFTOVERS, &[]);
        let ghost = processes.iter().find(|p| p.pid == 43599).unwrap();
        assert_eq!(ghost.watching, Some(43000));
        assert!(ghost.orphaned);
        let finder = processes.iter().find(|p| p.pid == 43601).unwrap();
        assert_eq!(finder.watching, None);
        let ours = processes.iter().find(|p| p.pid == 44628).unwrap();
        assert!(!ours.orphaned);
    }

    /// V-06: the Viewer application, opened from its icon, is launchd's
    /// child exactly as a double-clicked Bench is — never a leftover, and
    /// never a row nobody is watching. A viewer showing one thing (a Watch
    /// window, a replay, a test picture) with nothing watching it still is.
    const VIEWER_APP: &str = "\
50001     1 00:10:00   3.0 lunalux-viewer-d /Applications/LunaLux Viewer.app/Contents/MacOS/lunalux-viewer-dev
50002     1 00:10:00   3.0 lunalux-viewer-dev /usr/bin/lunalux-viewer-dev
50003     1 00:10:00   3.0 viewer-dev /home/me/.local/bin/viewer-dev --log
50004     1 00:10:00   3.0 lunalux-viewer-dev lunalux-viewer-dev --sdp /tmp/a.sdp
50005     1 00:10:00   3.0 lunalux-viewer-dev lunalux-viewer-dev fixtures/bmd_1080p60_colorbars.pcap
50006     1 00:10:00   3.0 lunalux-viewer-dev lunalux-viewer-dev --synthetic --streams 3
50007     1 00:10:00   3.0 lunalux-viewer-dev lunalux-viewer-dev --stream=Camera
50008     1 00:10:00   3.0 lunalux-pattern lunalux-pattern bars --dest 239.20.20.1:6000
";

    #[test]
    fn the_viewer_app_is_opened_not_left_over() {
        let processes = parse(VIEWER_APP, &[]);
        let (stale, unproven) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        assert!(stale.is_empty(), "{stale:?}");
        assert_eq!(
            unproven.iter().map(|p| p.pid).collect::<Vec<_>>(),
            [50004, 50005, 50006, 50007, 50008],
            "only the tools with nothing watching them are said"
        );
        for pid in [50001, 50002, 50003] {
            let app = processes.iter().find(|p| p.pid == pid).unwrap();
            assert!(app.orphaned && !app.unwatched(), "{app:?}");
            assert_eq!(
                app.started_by,
                "launchd (pid 1) — this app was opened normally"
            );
        }
        let watch = processes.iter().find(|p| p.pid == 50004).unwrap();
        assert_eq!(watch.started_by, "orphaned — its parent is launchd (pid 1)");
    }

    #[test]
    fn a_viewer_a_bench_launched_is_not_the_viewer_app() {
        assert!(is_viewer_app("lunalux-viewer-dev", "lunalux-viewer-dev"));
        assert!(!is_viewer_app(
            "lunalux-viewer-dev",
            "lunalux-viewer-dev --sdp /tmp/a.sdp --watch-parent 4242"
        ));
        assert!(!is_viewer_app("lunalux-pattern", "lunalux-pattern bars"));
        assert!(!is_viewer_app("lunalux-bench", "lunalux-bench"));
    }

    /// `kill(pid, 0)` against two pids nothing can be wrong about: this
    /// process, and one that cannot exist.
    /// N-19: prawnstar's own two rows on 2026-09-29, `ucomm` as Darwin
    /// cuts it, and the Linux window's name as Linux cuts it. LunaLux is
    /// the engine and its Settings window, both opened as apps, and
    /// neither is an orphan.
    const LUNALUX_ITSELF: &str = "\
78403     1 10:56:23   0.0 lunalux-bench-ap /Users/engineer/Applications/LunaLux/LunaLux Bench.app/Contents/MacOS/lunalux-bench-app
78445     1 10:56:22   0.0 lunalux-settings /Users/engineer/Applications/LunaLux/LunaLux Settings.app/Contents/MacOS/lunalux-settings-app --url http://127.0.0.1:7810
78500     1 00:01:00   0.0 lunalux-setting /usr/bin/lunalux-settings-window
";

    #[test]
    fn the_settings_window_is_part_of_lunalux_not_an_orphan() {
        let processes = parse(LUNALUX_ITSELF, &[]);
        assert_eq!(processes.len(), 3, "{processes:?}");
        for p in &processes {
            assert!(p.orphaned, "launchd really is its parent: {p:?}");
            assert!(!p.unwatched(), "{p:?}");
            assert_eq!(
                p.started_by,
                "launchd (pid 1) — this app was opened normally"
            );
        }
        let parts: Vec<_> = processes.iter().map(|p| p.part()).collect();
        assert_eq!(parts, [Some("app"), Some("settings"), Some("settings")]);

        let (stale, unproven) = leftovers(&processes, 1, &|_| true);
        assert!(
            stale.is_empty() && unproven.is_empty(),
            "{stale:?} {unproven:?}"
        );
    }

    /// The row that would have cried wolf on every machine: Bench's own
    /// `.app` has launchd as its parent because that is what
    /// double-clicking an app does, not because anything died.
    #[test]
    fn a_bench_app_is_never_called_an_orphan_or_swept() {
        let processes = parse(LEFTOVERS, &[]);
        let other = processes.iter().find(|p| p.pid == 42000).unwrap();
        assert!(other.orphaned, "launchd really is its parent");
        assert!(
            !other.unwatched(),
            "a double-clicked Bench must not read as a process nobody is watching"
        );
        assert_eq!(
            other.started_by,
            "launchd (pid 1) — this app was opened normally"
        );

        let (stale, unproven) = leftovers(&processes, 44000, &alive_except_the_dead_bench);
        for group in [&stale, &unproven] {
            assert!(
                !group.iter().any(|p| p.pid == 42000),
                "one Bench must not sweep another: {group:?}"
            );
        }
    }

    #[test]
    fn a_pid_that_is_running_is_told_from_one_that_is_not() {
        assert!(is_running(std::process::id()));
        assert!(!is_running(0x7fff_fffe));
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

    fn sender_in(sample_pid: u32, interfaces: &[Interface]) -> SenderTarget {
        let processes = parse(SAMPLE, interfaces);
        processes
            .iter()
            .find(|p| p.pid == sample_pid)
            .expect("the sample has this pid")
            .sender
            .clone()
            .expect("a --dest process is a sender")
    }

    #[test]
    fn a_sender_to_a_carrierless_interface_is_named_as_such() {
        let sender = sender_in(731, &[interface("bridge0", false)]);
        assert_eq!(sender.destination, "239.20.20.1:6000");
        assert_eq!(sender.interface.as_deref(), Some("bridge0"));
        assert_eq!(sender.link, LinkState::NoCarrier);
        assert_eq!(
            sender_note(&sender).as_deref(),
            Some("sending to bridge0, which has no carrier")
        );
    }

    #[test]
    fn a_sender_with_carrier_gets_no_warning_note() {
        let sender = sender_in(731, &[interface("bridge0", true)]);
        assert_eq!(sender.link, LinkState::Carrier);
        assert_eq!(sender_note(&sender), None);
    }

    /// **The R-24 test that unplugs nothing.** P-03's acceptance — "a
    /// sender to a carrier-less interface is named on the page within one
    /// poll cycle" — passed on synthetic `ps` output and then did nothing
    /// on a real Mac, because pulling the Thunderbolt adapter does not
    /// leave `bridge0` carrier-less: it takes the interface out of
    /// `getifaddrs` altogether. The lookup then found nothing, which read
    /// as "unknown" and said nothing at all. This feeds the snapshot an
    /// interface list that simply does not contain the sender's `--iface`,
    /// which is exactly what that unplug looks like from here.
    #[test]
    fn a_sender_whose_interface_has_vanished_from_the_machine_says_so() {
        let still_here = [interface("en0", true)];
        let sender = sender_in(731, &still_here);
        assert_eq!(
            sender.interface.as_deref(),
            Some("bridge0"),
            "the process still names the interface it was started with"
        );
        assert_eq!(sender.link, LinkState::Gone);
        let note = sender_note(&sender).expect("a vanished adapter is worth a sentence");
        assert!(
            note.contains("no longer on this machine") && note.contains("unplugged"),
            "an operator who has just pulled a dongle should read that back: {note}"
        );
        assert!(
            note != "sending to bridge0, which has no carrier",
            "a gone interface and a carrier-less one are different reports"
        );
    }

    /// The other half of the same distinction: a failed `getifaddrs`
    /// arrives here as an empty list (`unwrap_or_default`), and must not
    /// be mistaken for "every adapter on this machine has been unplugged".
    #[test]
    fn an_unreadable_interface_list_accuses_nobody_of_being_unplugged() {
        let sender = sender_in(731, &[]);
        assert_eq!(sender.link, LinkState::Unknown);
        assert_eq!(sender_note(&sender), None);
    }

    /// A sender started without `--iface` names no interface, so there is
    /// nothing to have a link state about.
    #[test]
    fn a_sender_that_named_no_interface_has_nothing_to_report_about_one() {
        let sender = sender_in(800, &[interface("en0", true)]);
        assert_eq!(sender.destination, "239.20.20.9:6000");
        assert_eq!(sender.interface, None);
        assert_eq!(sender.link, LinkState::Unknown);
        assert_eq!(sender_note(&sender), None);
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

    /// pid 1 is `launchd` on macOS and `init` on Linux. Signalling it is
    /// never what an operator meant, and there is no undo.
    #[test]
    fn the_machine_itself_is_not_something_this_page_can_stop() {
        let refusal = stop(1).expect_err("pid 1 is not ours to signal");
        assert!(refusal.contains("launchd"), "{refusal}");
    }

    /// Stopping the process that is drawing the page would take the page
    /// with it, and the answer would never arrive.
    #[test]
    fn bench_will_not_stop_itself_from_its_own_page() {
        let refusal =
            stop(std::process::id()).expect_err("this process is the one serving the button");
        assert!(refusal.contains("LunaLux itself"), "{refusal}");
    }

    /// The guard that matters most: this panel must not become a way to
    /// kill anything on the machine by typing a number into it. A real,
    /// live, unrelated process is refused **and is still running
    /// afterwards** — the second half being the part that would catch a
    /// future refactor that signals first and checks second.
    #[test]
    fn a_process_that_is_not_one_of_ours_is_refused_and_left_alone() {
        let mut bystander = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("this machine has sleep(1)");
        let pid = bystander.id();

        let refusal = stop(pid).expect_err("sleep is not a LunaLux process");
        assert!(
            refusal.contains("only stops its own"),
            "the refusal should say why: {refusal}"
        );
        assert!(
            bystander.try_wait().expect("wait").is_none(),
            "the bystander was signalled anyway"
        );

        bystander.kill().ok();
        bystander.wait().ok();
    }

    /// A pid nothing is using answers the same way a non-LunaLux one does
    /// — there is no such LunaLux process — rather than pretending to have
    /// stopped something.
    #[test]
    fn a_pid_that_is_not_running_at_all_is_refused_rather_than_reported_stopped() {
        // `ps` was just read by `stop` itself, so pick a pid that was not
        // in it: the highest one on the machine plus a margin.
        let highest = parse(&run_ps().expect("ps runs on this machine"), &[])
            .iter()
            .map(|p| p.pid)
            .max()
            .unwrap_or(1000);
        let refusal = stop(highest + 100_000).expect_err("nothing is running under that pid");
        assert!(refusal.contains("only stops its own"), "{refusal}");
    }

    /// The bug this module actually shipped with once, on a real machine:
    /// a LaunchServices-started `LunaLux.app` has `lunalux-bench-app`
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

    /// R-41: the engine is `lunalux` from 0.4 — no `lunalux-` prefix to
    /// match on — and is still the engine, never a stray tool or orphan.
    /// The pre-0.4 names stay recognised for one release.
    #[test]
    fn the_engine_is_lunalux_and_its_old_names_still_count() {
        for name in [
            "lunalux",
            "lunalux-app",
            "lunalux-bench",
            "lunalux-bench-ap",
        ] {
            assert!(is_lunalux(name), "{name}");
            assert!(is_bench(name), "{name}");
        }
        assert!(!is_bench("lunalux-pattern"));
        assert!(!is_lunalux("lunaluxd"));
        let table = "\
  20001     1 01:00:00   1.0 lunalux /Applications/LunaLux.app/Contents/MacOS/lunalux
  20002     1 01:00:00   0.0 lunalux-settings /Applications/LunaLux Settings.app/Contents/MacOS/lunalux-settings-app
";
        let processes = parse(table, &[]);
        assert_eq!(processes.len(), 2, "{processes:?}");
        assert_eq!(processes[0].part(), Some("app"));
        assert!(!processes[0].unwatched(), "the engine is never an orphan");
    }
}
