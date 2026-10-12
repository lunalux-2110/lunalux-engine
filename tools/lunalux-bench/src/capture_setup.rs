//! Capture setup from the page (R-46): a button and macOS's own password
//! dialog, never a terminal.
//!
//! The warning Settings shows when this machine has too few BPF capture devices
//! (R-40) or a small capture-buffer ceiling (R-44) used to end in a `sudo`
//! line to paste into a terminal. Its button runs the same script instead,
//! through `do shell script … with administrator privileges`: macOS draws
//! the password dialog itself (SecurityAgent, above every app window), and
//! the operator types their password there. It is the call LunaLux
//! Uninstall already makes (`scripts/package.sh`).
//!
//! Why not a privileged helper registered with `SMAppService`: that needs
//! macOS 13 (the deployment target is 11), a Developer ID signature and the
//! operator's approval in System Settings' Login Items. A one-time setup
//! needs none of that.
//!
//! The script is compiled into the engine rather than read from the bundle,
//! so every build — installed, dev, or `cargo run` — can set up the machine
//! it runs on, with the script of its own version. It reaches `bash` as an
//! argument, never as a file another process could swap before root runs
//! it.

/// The one definition of what setup does (R-40's devices, R-44's buffer
/// ceiling), the same file `dev-update.sh` tells developers to run.
#[cfg(target_os = "macos")]
const SCRIPT: &str = include_str!("../../../scripts/setup-macos-bpf-capture.sh");

/// What macOS's dialog says above the password field.
#[cfg(target_os = "macos")]
const PROMPT: &str = "LunaLux wants to set up capture on this machine, \
                      so receivers take video without losing packets.";

/// The AppleScript: every value arrives in `argv`, so nothing in the script
/// text or the account name needs escaping here. `quoted form of` makes
/// each one a single shell word.
#[cfg(target_os = "macos")]
const APPLESCRIPT: &str = "on run argv\n\
    do shell script \"/bin/bash -c \" & quoted form of (item 1 of argv) \
    & \" setup-macos-bpf-capture.sh --user \" & quoted form of (item 2 of argv) \
    with prompt (item 3 of argv) with administrator privileges \
    without altering line endings\n\
    end run";

/// One setup at a time: the dialog waits for a person, and a second click
/// (or a second tab) must not stack a second dialog behind it.
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs the setup and says, in a sentence, what happened. Blocks until the
/// operator answers macOS's dialog.
pub(crate) fn run() -> Result<String, String> {
    use std::sync::atomic::Ordering;
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("macOS is already asking for the password. Look for its dialog.".into());
    }
    let outcome = run_once();
    RUNNING.store(false, Ordering::SeqCst);
    outcome
}

#[cfg(target_os = "macos")]
fn run_once() -> Result<String, String> {
    let user = this_account().ok_or("Could not tell which account LunaLux runs as.")?;
    let output = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", APPLESCRIPT, SCRIPT, &user, PROMPT])
        .output()
        .map_err(|e| format!("Could not ask macOS for the password: {e}"))?;
    if !output.status.success() {
        return Err(refusal(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(after_setup(
        lunalux_net::bpf_devices_usable().unwrap_or(0),
        provisioned_devices(),
    ))
}

#[cfg(not(target_os = "macos"))]
fn run_once() -> Result<String, String> {
    Err("Capture setup is for macOS. This machine captures without it.".into())
}

/// The sentence for a setup that did not finish. `osascript` reports the
/// shell's failure as `execution error: <what it printed> (<code>)`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn refusal(stderr: &str) -> String {
    if stderr.contains("(-128)") {
        return "Cancelled. Nothing was changed.".into();
    }
    // "0:250: execution error: <text> (<code>)" → "<text>", last line.
    let said = stderr
        .split_once("execution error:")
        .map_or(stderr, |(_, rest)| rest)
        .trim();
    let said = said
        .rsplit_once(" (")
        .filter(|(_, code)| code.trim_end_matches(')').parse::<i64>().is_ok())
        .map_or(said, |(text, _)| text);
    let said = said
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if said.is_empty() {
        "The setup did not finish.".into()
    } else {
        format!("The setup did not finish: {said}")
    }
}

/// What the operator is told once the script has run: either the warning
/// is about to go, or macOS has not handed this login its new group yet.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn after_setup(usable: u32, provisioned: u32) -> String {
    use crate::utilization::BPF_DEVICES_WANTED;
    if usable >= BPF_DEVICES_WANTED {
        format!("Capture is set up. {usable} capture devices are ready.")
    } else if provisioned >= BPF_DEVICES_WANTED {
        NEEDS_LOGIN.into()
    } else {
        format!(
            "The setup ran, but only {usable} capture devices are usable. \
             Restart this machine, and set up capture again if the warning stays."
        )
    }
}

/// Said by the button's answer and by the warning itself on every poll
/// until it is true: the devices are ready, this login cannot open them.
pub(crate) const NEEDS_LOGIN: &str = "Capture is set up, but this login does not have it yet. \
     Log out and back in, and the warning goes.";

/// Capture devices set up for the `access_bpf` group (group read/write),
/// whether or not this process may open them yet. Read with `stat`, so it
/// takes no device from anyone. The difference between this and
/// `lunalux_net::bpf_devices_usable()` is a login that has not picked up
/// its new group membership.
#[cfg(target_os = "macos")]
pub(crate) fn provisioned_devices() -> u32 {
    use std::os::unix::fs::MetadataExt;
    let Some(gid) = access_bpf_gid() else {
        return 0;
    };
    std::fs::read_dir("/dev")
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|e| {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    name.strip_prefix("bpf")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
                .filter_map(|e| std::fs::metadata(e.path()).ok())
                .filter(|m| m.gid() == gid && m.mode() & 0o060 == 0o060)
                .count() as u32
        })
        .unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn provisioned_devices() -> u32 {
    0
}

#[cfg(target_os = "macos")]
fn access_bpf_gid() -> Option<libc::gid_t> {
    // SAFETY: a NUL-terminated literal; `getgrnam` returns null or a
    // pointer to static storage, read at once and not kept.
    let group = unsafe { libc::getgrnam(c"access_bpf".as_ptr()) };
    // SAFETY: non-null means a valid `group` record (above).
    (!group.is_null()).then(|| unsafe { (*group).gr_gid })
}

/// The account this engine runs as: the one the setup adds to `access_bpf`.
#[cfg(target_os = "macos")]
fn this_account() -> Option<String> {
    // SAFETY: `getpwuid` returns null or a pointer to static storage whose
    // name is copied out before anything else can call it on this thread.
    let entry = unsafe { libc::getpwuid(libc::getuid()) };
    if entry.is_null() {
        return None;
    }
    // SAFETY: non-null `passwd` has a NUL-terminated `pw_name`.
    let name = unsafe { std::ffi::CStr::from_ptr((*entry).pw_name) };
    Some(name.to_string_lossy().into_owned()).filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cancel in macOS's dialog is a calm sentence, not an error code.
    #[test]
    fn cancelling_the_password_dialog_changes_nothing() {
        assert_eq!(
            refusal("0:95: execution error: User canceled. (-128)\n"),
            "Cancelled. Nothing was changed."
        );
    }

    #[test]
    fn a_failed_setup_says_what_the_script_said() {
        assert_eq!(
            refusal("7:157: execution error: dseditgroup: operation failed\n (1)\n"),
            "The setup did not finish: dseditgroup: operation failed"
        );
        assert_eq!(refusal(""), "The setup did not finish.");
    }

    /// Ready devices clear the warning; provisioned devices this login
    /// cannot open yet say to log out; neither says so plainly.
    #[test]
    fn after_setup_tells_the_three_outcomes_apart() {
        assert_eq!(
            after_setup(33, 33),
            "Capture is set up. 33 capture devices are ready."
        );
        assert_eq!(after_setup(0, 33), NEEDS_LOGIN);
        assert!(after_setup(4, 4).starts_with("The setup ran, but only 4"));
    }

    /// Two clicks, one dialog.
    #[test]
    fn a_second_setup_waits_for_the_first() {
        use std::sync::atomic::Ordering;
        RUNNING.store(true, Ordering::SeqCst);
        let second = run();
        RUNNING.store(false, Ordering::SeqCst);
        assert!(second.unwrap_err().contains("already asking"));
    }

    /// The script the button runs takes the account from `--user`: macOS's
    /// dialog runs it as root with no `SUDO_USER`.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_compiled_in_script_takes_the_account_by_name() {
        assert!(SCRIPT.contains(r#"if [[ "${1:-}" == "--user" ]]; then"#));
        assert!(
            SCRIPT.contains("debug.bpf_maxbufsize"),
            "R-44's ceiling is part of setup"
        );
        assert!(APPLESCRIPT.contains("--user"));
        assert!(APPLESCRIPT.contains("with administrator privileges"));
    }

    /// The plumbing, without the password: the script text and an awkward
    /// account name each reach `bash` as one word, unchanged. The same
    /// AppleScript minus its privileges clause, so no dialog appears.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_script_and_the_account_reach_bash_intact() {
        let unprivileged = APPLESCRIPT.replace(" with administrator privileges", "");
        assert_ne!(unprivileged, APPLESCRIPT);
        let probe = "set -euo pipefail\necho \"$0|$1|$2|'|\\$HOME\"";
        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &unprivileged, probe, "o'brien x", PROMPT])
            .output()
            .expect("osascript runs");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            "setup-macos-bpf-capture.sh|--user|o'brien x|'|$HOME"
        );
    }

    /// The AppleScript compiles; a typo in it would otherwise show only as
    /// a failed setup on an operator's Mac.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_applescript_compiles() {
        let dir = std::env::temp_dir().join(format!("r46-osacompile-{}", std::process::id()));
        let out = dir.with_extension("scpt");
        let ok = std::process::Command::new("/usr/bin/osacompile")
            .args(["-o"])
            .arg(&out)
            .args(["-e", APPLESCRIPT])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = std::fs::remove_file(&out);
        assert!(ok, "osacompile rejected the setup AppleScript");
    }
}
