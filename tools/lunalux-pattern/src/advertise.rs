//! A pattern started from a terminal or a script, advertised on this
//! machine's node so a controller can route from it (UI-04).
//!
//! The owner, bench day 2026-09-26: *"id love to redo that channel ID test
//! but im not sure how to get that pattern from lunalux pattern"*. The
//! pattern was reachable only through a script, and a script-started
//! pattern did not exist as far as NMOS was concerned — so the only way to
//! get it onto a converter was the script's own hand-made IS-05 PATCH.
//! Now it registers itself through the machine's node service, the way the
//! OBS output and the multiviewer's re-send do (ADR 0022), and it shows up
//! in Connections like any other source.
//!
//! # Not controllable, on purpose
//!
//! This process is sending from the moment it starts until it is stopped;
//! a controller cannot start it and has nothing to stop. So it registers
//! as a sender that is *already on the wire* — active by construction on
//! the node (`lunalux_nmos_node::registry`) and fully routable from IS-04 —
//! rather than as a standing sender that would accept an IS-05 enable and
//! then do nothing with it. "Not mine to start" is the true answer.
//!
//! # Names
//!
//! `--label` is what a person calls it (`Channel ID`). A controller elsewhere
//! reads `<machine> · <label>`, the sending side's spelling from ADR 0024 §3
//! — the same as a Bench pattern row — so it is qualified with this
//! machine's node label once the node has said what that is. The key the
//! node remembers its UUID by is the label, made safe for the identity
//! file: the same label next week is the same source, and a controller's
//! saved route still finds it.
//!
//! # Honest degradation
//!
//! Never a reason not to send. With no node service on this machine the
//! pattern sends exactly as it always did, and says once, on stderr, that
//! nothing can route from it (ADR 0022, N-01 §6).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_node_service::Client;

/// The app name this tool registers under. The service derives the
/// namespace a key lives in from it, so it is part of every such sender's
/// identity and must not change between releases.
const APP: &str = "lunalux-pattern";

/// How often the presence thread looks at the client. A lock and a string
/// compare — far below anything an operator notices.
const POLL: Duration = Duration::from_millis(100);

/// How long to wait for the node service before saying it is not there.
const SAY_BY: Duration = Duration::from_secs(3);

/// What a controller is told about one stream.
pub struct Advert {
    /// What a person calls it, before this machine's name goes in front.
    pub label: String,
    /// The sentence a controller shows beside the label.
    pub description: String,
    /// What a receiver is handed.
    pub sdp: String,
    /// The interface it leaves by, when it was told one.
    pub interface: Option<String>,
    /// The machine's node service, on loopback: LunaLux Bench's page port.
    pub port: u16,
}

/// The default label for a pattern nobody named: where it is going, which
/// is what tells two patterns on one machine apart and is the same next
/// time the same script runs.
pub fn default_label(destination: std::net::SocketAddrV4) -> String {
    format!("Pattern {destination}")
}

/// What a picture's sound is called when it is advertised as a sender of
/// its own (P-10): `<label>/Audio`, the converters' spelling (`SDI 1/Audio`)
/// and a Bench row's.
pub fn sound_label(label: &str) -> String {
    format!("{label}/Audio")
}

/// The resource key a label is remembered under.
///
/// The node files keys as lines of its identity file, so the characters
/// that would break a line (`=`, `#`, `:`, line breaks) are spelled `-`.
/// Deterministic, so the same label always lands on the same UUID.
pub fn key_for(label: &str) -> String {
    let key: String = label
        .trim()
        .chars()
        .map(|c| match c {
            '=' | '#' | ':' | '\n' | '\r' => '-',
            c => c,
        })
        .collect();
    // The service's own limit, applied here so a long label is a shorter
    // key rather than a refusal.
    key.chars().take(128).collect()
}

/// What a controller elsewhere calls it: `<machine> · <label>` (ADR 0024 §3,
/// spelt the way every LunaLux label is since N-28 — the node service keeps
/// a machine already in front once).
pub fn label_for(machine: &str, label: &str) -> String {
    format!("{machine} · {label}")
}

/// This pattern's registration on the machine's node, for as long as it
/// is held. Dropping it gives the lease back, so a pattern that was
/// stopped leaves no sender advertising a stream nobody is sending.
pub struct Presence {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Presence {
    /// Attaches to the node service and keeps the sender registered under
    /// this machine's current name. Never blocks and never fails: see the
    /// module docs.
    pub fn attach(advert: Advert) -> Presence {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("lunalux-pattern-nmos".into())
                .spawn(move || keep(&advert, &stop))
                .ok()
        };
        Presence { stop, thread }
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Registers once the node has said what this machine is called, again if
/// that changes, and says once whether anything can route from it.
///
/// The client lives on this thread, so it detaches — giving the lease back
/// — when the loop ends.
fn keep(advert: &Advert, stop: &AtomicBool) {
    let client = Client::attach(APP, &std::process::id().to_string(), advert.port);
    let key = key_for(&advert.label);
    let mut registered_as: Option<String> = None;
    let mut said = false;
    let say_by = Instant::now() + SAY_BY;
    while !stop.load(Ordering::Relaxed) {
        let presence = client.presence();
        if let Some(machine) = &presence.node_label {
            let label = label_for(machine, &advert.label);
            if registered_as.as_deref() != Some(label.as_str()) {
                client.register_sender(
                    &key,
                    &label,
                    &advert.description,
                    &advert.sdp,
                    advert.interface.as_deref(),
                    false,
                );
                registered_as = Some(label);
            }
        }
        if !said && (presence.attached || Instant::now() >= say_by) {
            said = true;
            if presence.attached {
                eprintln!(
                    "pattern: NMOS — routable from Connections as {}",
                    registered_as.as_deref().unwrap_or(&advert.label)
                );
            } else {
                // Short lines, and the good news first: it is sending.
                eprintln!("pattern: NMOS — {}", presence.note.replace('\n', " · "));
            }
        }
        std::thread::sleep(POLL);
    }
    drop(client);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key is a line in the node's identity file, so it must never carry
    /// what would break one — and must be the same every time, or the same
    /// pattern would be a new source on every run.
    #[test]
    fn a_key_is_safe_for_the_identity_file_and_stable() {
        assert_eq!(key_for("Channel ID"), "Channel ID");
        let dest = "239.21.10.3:5004".parse().unwrap();
        let label = default_label(dest);
        assert_eq!(label, "Pattern 239.21.10.3:5004");
        let key = key_for(&label);
        assert_eq!(key, "Pattern 239.21.10.3-5004");
        assert!(!key.contains([':', '=', '#', '\n']));
        assert_eq!(key, key_for(&label));
        assert_eq!(key_for(&"x".repeat(300)).chars().count(), 128);
    }

    /// The sending side's label spelling, the same a Bench row uses.
    #[test]
    fn a_label_says_whose_it_is() {
        assert_eq!(
            label_for("Rack 3 Mac", "Channel ID"),
            "Rack 3 Mac · Channel ID"
        );
    }
}
