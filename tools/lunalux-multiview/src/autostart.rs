//! "Open at login": a saved wall that comes back by itself when the
//! machine does (MV-10 — the owner's "save its state so it can be auto
//! started up on boot").
//!
//! One entry per wall, each opening that wall by id, so a machine with two
//! walls brings both back:
//!
//! | Platform | Where | What starts it |
//! |---|---|---|
//! | macOS | `~/Library/LaunchAgents/org.lunalux.multiview.<id>.plist` | launchd, at login, in the desktop session |
//! | Linux | `~/.config/autostart/org.lunalux.multiview-<id>.desktop` | the desktop session (GNOME runs these as systemd user units) |
//!
//! Both are the platform's own per-user mechanism, written by the wall
//! itself with no password: a window needs the desktop session, which is
//! exactly what these start in, and a system service would start before
//! there is a desktop to open on. (A wall with no desktop at all is
//! MV-14's headless mode, which is a different entry.)
//!
//! The entry is written, not loaded: loading a launchd job with
//! `RunAtLoad` now would open a second copy of the wall that is already on
//! the screen. It takes effect at the next login.

use std::path::{Path, PathBuf};

/// Make wall `id`'s login entry match `on`. `reopen` is this executable
/// and the arguments that open this wall (`--wall <id>`). Returns the
/// entry's path when one was written.
pub fn set(id: &str, name: &str, reopen: &[String], on: bool) -> Result<Option<PathBuf>, String> {
    let home = home()?;
    let path = entry_path(&home, id);
    if !on {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("could not remove {}: {e}", path.display())),
        };
    }
    let text = entry_text(id, name, reopen);
    // Rewritten only when it differs, so a wall reconciling its entry at
    // every start does not make macOS announce a new background item.
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return Ok(Some(path));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
    }
    std::fs::write(&path, text).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    lunalux_log::say!(
        "lunalux-multiview: {name} opens at login ({})",
        path.display()
    );
    Ok(Some(path))
}

/// Whether wall `id` has a login entry right now.
pub fn is_set(id: &str) -> bool {
    home().is_ok_and(|home| entry_path(&home, id).exists())
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "there is no home directory to put a login item in".to_string())
}

/// Where wall `id`'s login entry lives, under `home`.
pub fn entry_path(home: &Path, id: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("org.lunalux.multiview.{id}.plist"))
    } else {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        config
            .join("autostart")
            .join(format!("org.lunalux.multiview-{id}.desktop"))
    }
}

/// The entry itself.
pub fn entry_text(id: &str, name: &str, reopen: &[String]) -> String {
    if cfg!(target_os = "macos") {
        launch_agent(id, reopen)
    } else {
        desktop_entry(name, reopen)
    }
}

/// A launchd job for the desktop session (`Aqua`), started once at login
/// and not kept alive: a wall the operator quits stays quit until the
/// next login, which is what "open at login" means.
fn launch_agent(id: &str, reopen: &[String]) -> String {
    let arguments: String = reopen
        .iter()
        .map(|arg| format!("        <string>{}</string>\n", xml_escape(arg)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>org.lunalux.multiview.{id}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// An XDG autostart entry.
fn desktop_entry(name: &str, reopen: &[String]) -> String {
    let exec: Vec<String> = reopen.iter().map(|arg| desktop_quote(arg)).collect();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=LunaLux Multiview — {name}\n\
         Comment=Opens this wall at login\n\
         Exec={}\n\
         Icon=org.lunalux.multiview\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exec.join(" ")
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One `Exec` argument, quoted the way the Desktop Entry spec wants: in
/// double quotes when it has anything but plain characters, with `"`,
/// `` ` ``, `$` and `\` escaped, and `%` doubled.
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

    fn reopen() -> Vec<String> {
        vec![
            "/Applications/LunaLux Multiview.app/Contents/MacOS/lunalux-multiview".to_string(),
            "--wall".to_string(),
            "2".to_string(),
        ]
    }

    #[test]
    fn a_launch_agent_opens_this_wall_in_the_desktop_session_once() {
        let text = launch_agent("2", &reopen());
        assert!(text.contains("<string>org.lunalux.multiview.2</string>"));
        assert!(text.contains(
            "<string>/Applications/LunaLux Multiview.app/Contents/MacOS/lunalux-multiview</string>"
        ));
        assert!(text.contains("<string>--wall</string>\n        <string>2</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(text.contains("<string>Aqua</string>"));
        assert!(!text.contains("KeepAlive"), "a quit wall stays quit");
    }

    #[test]
    fn an_autostart_entry_quotes_a_path_with_spaces() {
        let text = desktop_entry("Studio A", &reopen());
        assert!(text.contains(
            "Exec=\"/Applications/LunaLux Multiview.app/Contents/MacOS/lunalux-multiview\" --wall 2\n"
        ));
        assert!(text.contains("Name=LunaLux Multiview — Studio A\n"));
        assert_eq!(desktop_quote("100%"), "\"100%%\"");
        assert_eq!(
            desktop_quote("/usr/bin/lunalux-multiview"),
            "/usr/bin/lunalux-multiview"
        );
        assert_eq!(desktop_quote("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn each_wall_has_an_entry_of_its_own() {
        let home = Path::new("/home/op");
        assert_ne!(entry_path(home, "1"), entry_path(home, "2"));
        assert!(
            entry_path(home, "1").starts_with(home)
                || std::env::var_os("XDG_CONFIG_HOME").is_some()
        );
    }
}
