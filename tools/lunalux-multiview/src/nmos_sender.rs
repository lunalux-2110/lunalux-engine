//! A re-send of this tool's, advertised on the machine's node and obeying
//! IS-05.
//!
//! Extracted from MV-02's `resend.rs` unchanged in behaviour, because
//! MV-06 puts a **second** sender on the same node: the compressed
//! ST 2110-22 wall and the uncompressed ST 2110-20 one. A controller sees
//! two routable sources and starts or stops either without touching the
//! other, which is what "IS-05-independent" has to mean — so the presence
//! is a thing a re-send *has*, one each, rather than something either of
//! them is.
//!
//! What is shared is the whole of the control-plane behaviour: registering
//! through the loopback registration service (ADR 0022), saying what we
//! are already doing so a controller connecting later sees the truth
//! rather than a default, reconciling *desired state* rather than catching
//! edges, and giving the lease back on the way out so a wall that was quit
//! leaves no sender advertising a stream nobody is sending (R-35). What is
//! not shared is anything about codecs, rasters or pixels: this module
//! knows a key, a label, an SDP and a counter line.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_node_service::{Build, Client};

/// How often a sender's thread asks the node service what a controller has
/// decided. The tiles' patch loop uses the same cadence for the same
/// reason: it is a lock and a map lookup, far below what an operator
/// notices.
const POLL: Duration = Duration::from_millis(250);

/// The app name both re-sends register under.
///
/// The same as the tiles', deliberately: one app on this machine owns both
/// the wall's inputs and its outputs, and the service derives a resource's
/// namespace from it — so a wall's senders and its tiles live together in
/// a controller's list rather than looking like three programs.
const APP: &str = "lunalux-multiview";

/// Where the page's line about a sender's presence names it, so a relabel
/// can say the new name.
const ROUTABLE_AS: &str = " routable over NMOS as ";

/// What a controller is told about one re-send.
pub struct Advert<'a> {
    /// The key the node remembers this sender by — the stable id, never
    /// shown to anyone (ADR 0022). **Distinct per re-send**, or the second
    /// registration would take the first's place.
    pub key: &'a str,
    /// What a controller sees, carrying M6-08's literal-middle-word
    /// convention.
    pub label: &'a str,
    /// The sentence a controller shows beside the label.
    pub description: &'a str,
    /// What a receiver is handed.
    pub sdp: &'a str,
    /// Which interface this sender leaves by, if it was told.
    pub interface: Option<&'a str>,
    pub node_service_port: u16,
    /// How this sender names itself in the log — "re-send" or "-20
    /// re-send" — so two senders' lines can be told apart.
    pub what: &'a str,
}

/// One sender, advertised on the machine's node and obeying IS-05.
pub struct SenderPresence {
    /// The registration's lifetime: dropping it gives the lease back and
    /// takes the sender off the machine's node. Read only to relabel.
    client: Arc<Client>,
    /// What the sender was registered with, so a new label can be
    /// registered over it under the same key (N-28).
    key: String,
    description: String,
    sdp: String,
    interface: Option<String>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// What the last `presence()` said, so `identity` can answer without
    /// taking the client's lock on the window thread.
    note: Arc<Mutex<Option<String>>>,
}

impl SenderPresence {
    /// Register this sender and start obeying the controller.
    ///
    /// `enabled` is the flag the producer reads to decide whether to
    /// compose at all; `counters` is asked for a line describing what the
    /// sender has done so far, only when something changes, so that a log
    /// entry about a transition carries the numbers at the moment of it.
    pub fn attach(
        advert: Advert<'_>,
        enabled: Arc<AtomicBool>,
        counters: Box<dyn Fn() -> String + Send>,
    ) -> Self {
        let client = Arc::new(Client::attach_as(
            APP,
            &std::process::id().to_string(),
            Build::of_library(lunalux_log::BUILD),
            advert.node_service_port,
        ));
        client.register_sender(
            advert.key,
            advert.label,
            advert.description,
            advert.sdp,
            advert.interface,
            // Controllable: the whole point is that a controller starts
            // and stops the transmission without anything being typed.
            true,
        );
        // Say what we are already doing, so a controller that connects
        // later sees the truth rather than a default.
        client.sender_transmitting(advert.key, enabled.load(Ordering::Relaxed));

        let stop = Arc::new(AtomicBool::new(false));
        let note = Arc::new(Mutex::new(None));
        let thread = {
            let (client, stop, note) = (Arc::clone(&client), Arc::clone(&stop), Arc::clone(&note));
            let key = advert.key.to_string();
            let label = advert.label.to_string();
            let what = advert.what.to_string();
            std::thread::Builder::new()
                .name(format!("lunalux-multiview-{}", advert.key))
                .spawn(move || {
                    obey(
                        &client, &stop, &note, &key, &label, &what, &enabled, &counters,
                    );
                })
                .ok()
        };
        Self {
            client,
            key: advert.key.to_string(),
            description: advert.description.to_string(),
            sdp: advert.sdp.to_string(),
            interface: advert.interface.map(str::to_string),
            stop,
            thread,
            note,
        }
    }

    /// Call this sender `label` from now on (N-28): the same key, so the
    /// same NMOS sender, with whatever a controller has it doing — only
    /// its label is restamped. The stream is not touched.
    pub fn relabel(&self, label: &str) {
        self.client.register_sender(
            &self.key,
            label,
            &self.description,
            &self.sdp,
            self.interface.as_deref(),
            true,
        );
        let mut note = self.note.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(line) = note.as_mut() {
            if let Some(at) = line.rfind(ROUTABLE_AS) {
                line.truncate(at + ROUTABLE_AS.len());
                line.push_str(label);
            }
        }
    }

    /// The line the no-signal card and the log show about this sender's
    /// NMOS presence.
    pub fn identity(&self) -> Option<String> {
        self.note
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for SenderPresence {
    /// Ends the thread and gives the lease back, so a wall that was quit
    /// leaves no sender advertising a stream nobody is sending. A wall
    /// that was killed leaves it until the lease expires, which is the
    /// promise every client of this service makes (R-35).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // The client's own `Drop` gives the lease back, and it runs when
        // this struct's last field does — there is nothing to do by hand.
    }
}

/// Carry out what a controller has decided, until the run ends.
///
/// A *desired state* to reconcile, never an edge to catch — the same
/// contract the tiles' patch loop keeps: a message lost to a dropped
/// connection costs a resync, not a sender stuck on when a controller
/// thinks it is off.
#[allow(clippy::too_many_arguments)]
fn obey(
    client: &Client,
    stop: &AtomicBool,
    note: &Mutex<Option<String>>,
    key: &str,
    label: &str,
    what: &str,
    enabled: &AtomicBool,
    counters: &(dyn Fn() -> String + Send),
) {
    let mut said_presence = false;
    let said_by = std::time::Instant::now() + Duration::from_secs(3);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);

        if !said_presence {
            let presence = client.presence();
            if presence.attached || std::time::Instant::now() >= said_by {
                // Said whether or not it worked. "This machine has no node
                // service running, so nothing can start or stop this
                // sender" matters to an operator exactly as much as the
                // good news — ADR 0022's honest-degradation rule, which
                // MV-01 found the hard way when a wrong port produced
                // silence.
                lunalux_log::say!(
                    "lunalux-multiview: {what} — {}",
                    presence.note.replace('\n', " · ")
                );
                *note.lock().unwrap_or_else(|p| p.into_inner()) = Some(match presence.node_label {
                    Some(node) => format!("{node} · the wall is{ROUTABLE_AS}{label}"),
                    None => presence.note.lines().next().unwrap_or_default().to_string(),
                });
                said_presence = true;
            }
        }

        let Some(change) = client.take_sender_change(key) else {
            continue;
        };
        let was = enabled.swap(change.transmitting, Ordering::Relaxed);
        if was == change.transmitting {
            continue;
        }
        client.sender_transmitting(key, change.transmitting);
        lunalux_log::say!(
            "lunalux-multiview: {what} {} over NMOS ({})",
            if change.transmitting {
                "started"
            } else {
                "stopped"
            },
            counters(),
        );
    }
}
