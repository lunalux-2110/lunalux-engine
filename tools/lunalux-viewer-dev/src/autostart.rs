//! "Open at login" for LunaLux Viewer (V-06: windows and their routes
//! restore on launch, "and at login if asked") — the wall's mechanism
//! (MV-10's `autostart.rs`), with one entry for the whole app, since one
//! Viewer opens every window it had open.
//!
//! | Platform | Where | What starts it |
//! |---|---|---|
//! | macOS | `~/Library/LaunchAgents/org.lunalux.viewer.plist` | launchd, at login, in the desktop session |
//! | Linux | `~/.config/autostart/org.lunalux.viewer.desktop` | the desktop session |
//!
//! Written, not loaded: loading a launchd job with `RunAtLoad` now would
//! open a second Viewer beside the one on the screen (which would only
//! bring the first forward — but it is still not what was asked). It takes
//! effect at the next login.

use std::path::{Path, PathBuf};

/// Make Viewer's login entry match `on`. Returns the entry's path when one
/// was written.
pub fn set(on: bool) -> Result<Option<PathBuf>, String> {
    let home = home()?;
    let path = entry_path(&home);
    if !on {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("could not remove {}: {e}", path.display())),
        };
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not tell where this program is: {e}"))?;
    let text = entry_text(&exe.display().to_string());
    // Rewritten only when it differs, so reconciling it at every start
    // does not make macOS announce a new background item.
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return Ok(Some(path));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    }
    std::fs::write(&path, text).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    lunalux_log::say!(
        "viewer-dev: LunaLux Viewer opens at login ({})",
        path.display()
    );
    Ok(Some(path))
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "there is no home directory to put a login item in".to_string())
}

/// Where Viewer's login entry lives, under `home`.
pub fn entry_path(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("LaunchAgents")
            .join("org.lunalux.viewer.plist")
    } else {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        config.join("autostart").join("org.lunalux.viewer.desktop")
    }
}

/// The entry itself: this program, with no arguments — the Viewer app.
pub fn entry_text(program: &str) -> String {
    if cfg!(target_os = "macos") {
        launch_agent(program)
    } else {
        desktop_entry(program)
    }
}

/// A launchd job for the desktop session (`Aqua`), started once at login
/// and not kept alive: a Viewer the operator quits stays quit.
fn launch_agent(program: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>org.lunalux.viewer</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        program
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    )
}

/// An XDG autostart entry.
fn desktop_entry(program: &str) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=LunaLux Viewer\n\
         Comment=Opens LunaLux Viewer's windows at login\n\
         Exec={}\n\
         Icon=org.lunalux.viewer\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        desktop_quote(program)
    )
}

/// One `Exec` argument, quoted the way the Desktop Entry spec wants.
fn desktop_quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "/-_.=:,+@".contains(ch));
    let arg = arg.replace('%', "%%");
    if plain {
        return arg;
    }
    let mut quoted = String::from("\"");
    for ch in arg.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = "/Applications/LunaLux Viewer.app/Contents/MacOS/viewer-dev";

    #[test]
    fn a_launch_agent_opens_viewer_bare_in_the_desktop_session_once() {
        let text = launch_agent(PROGRAM);
        assert!(text.contains("<string>org.lunalux.viewer</string>"));
        assert!(text.contains(&format!("<string>{PROGRAM}</string>\n    </array>")));
        assert!(text.contains("<string>Aqua</string>"));
        assert!(!text.contains("KeepAlive"), "a quit Viewer stays quit");
    }

    #[test]
    fn an_autostart_entry_quotes_a_path_with_spaces() {
        let text = desktop_entry(PROGRAM);
        assert!(text.contains(&format!("Exec=\"{PROGRAM}\"\n")));
        assert_eq!(desktop_quote("/usr/bin/viewer-dev"), "/usr/bin/viewer-dev");
    }
}
