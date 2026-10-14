//! The app half: a client that keeps this app's resources registered with
//! the machine's node, and never makes the app wait for it.
//!
//! # The rule that shapes everything here
//!
//! **No call an application makes blocks on the network.** A LunaLux source
//! in OBS renders whether or not this machine has a node service, whether
//! or not it is answering, and whether or not it has ever answered (ADR
//! 0022, N-01 §6 — the manual SDP path is permanent and first-class). So
//! every method below writes down what the app *wants* and returns; two
//! background threads make the machine's node match it.
//!
//! # Why two threads
//!
//! One waits and one works. The **poller** is parked in a long poll almost
//! all of the time, because an IS-05 "start receiving now" should arrive in
//! milliseconds rather than at the end of a poll interval. The **writer**
//! does everything an app asks for — attach, register, rename, remove,
//! report — and must answer to a source being created *now*, which it could
//! not do if it were the thread parked in a 20-second read.
//!
//! # State, not edges
//!
//! What crosses back is a desired state ([`ReceiverChange`]), collapsed per
//! resource, and the client re-reads the whole of it after every reattach.
//! A dropped connection, a Bench restart, a missed message: all of them
//! cost a resync, and none of them can leave the app doing something a
//! controller did not ask for.

use std::collections::BTreeMap;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_nmos_node::{ReceiverChange, SenderChange};

use crate::http::{self, Fault};
use crate::report::{self, Counters, Meter, REPORT_EVERY};
use crate::wire;

/// How long the client asks the service to hold a long poll.
///
/// Shorter than the service's own patience, so the round trip is ended by
/// this side rather than discovered as a timeout on that one.
const POLL_SECONDS: u64 = 15;

/// How long to leave it before trying again after the service was not
/// there. A person who starts Bench should see their sources appear within
/// a couple of seconds, and an idle machine with no Bench should not be
/// making a connection a second for ever.
const RETRY: Duration = Duration::from_secs(2);

/// An empty answer to the long poll sooner than this was not a wait that
/// ran out: the service would not park this poll at all — it parks only so
/// many at once ([`crate::DEFAULT_MAX_WAITERS`]) and answers the rest at
/// once with nothing. Asked again straight away, that is a spin at the
/// speed of a loopback socket (R-52: one app past the cap made ~10,000
/// requests a second and filled prawnstar's 16,384 ephemeral ports with
/// TIME_WAIT in eight seconds). Such an answer waits [`RETRY`] instead.
const PARKED_AT_LEAST: Duration = Duration::from_secs(1);

/// Why this app is not attached, in the terms a person can act on.
///
/// OBS-08: the one sentence there used to be — "Bench is not running" —
/// was said whatever the reason, and on the day it mattered it was wrong:
/// a Bench *was* running, a release too old to have the node service, and
/// the person was told to start something already started. Each reason
/// below has a different fix, so each is told apart and said differently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Absence {
    /// The first attempt has not come back yet.
    #[default]
    NotYet,
    /// Nothing is listening on the port: Bench is not running.
    NothingListening,
    /// A LunaLux answered, and it has no node service — a release
    /// from before N-03. Carries the version it reported, when it did.
    OldBench(Option<String>),
    /// Something answered that is not a LunaLux at all.
    NotBench,
    /// The node service answered and would not take this app.
    Refused(String),
    /// Something is listening and not answering in time.
    Silent,
}

/// Which kind of resource a registration is about.
///
/// Carried on the registration rather than inferred from the key, because
/// the two go to different routes and a sender carries two fields a
/// receiver does not. One `desired` map still holds both: a key is unique
/// within an attachment whatever kind it names, since the node files them
/// all under one namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Receiver,
    Sender,
}

/// What an app can say about a resource it has registered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Desired {
    kind: Kind,
    label: String,
    description: String,
    interface: Option<String>,
    /// The transport file a sender is advertised by — what a controller
    /// reads to route *from* it. `None` for a receiver, and required for a
    /// sender, which the service refuses without one.
    sdp: Option<String>,
    /// Whether a controller may start and stop this sender over IS-05.
    /// Meaningless for a receiver.
    controllable: bool,
    /// What a receiver can be given, advertised as IS-04 `caps.media_types`
    /// (OBS-10). Empty is the node's default, `video/raw` alone, and is
    /// not sent at all — so a registration that never mentions media types
    /// is byte for byte what it was before they existed. Meaningless for a
    /// sender, whose media type is read off its description.
    media_types: Vec<String>,
    /// The attachment generation this registration was last accepted
    /// under. `None` means the service has not been told about it yet —
    /// which is also what every resource becomes after a reattach, and is
    /// what makes reconnecting a resync rather than a special case.
    accepted: Option<u64>,
    /// The app has asked for this to go, and how; it is kept only until
    /// the service has been told.
    gone: Option<Departure>,
}

/// How an app lets go of one of its resources (ADR 0022 addendum §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Departure {
    /// It is gone: what a controller had it doing is forgotten.
    Removed,
    /// Put away, to come back: what a controller had it doing is kept.
    Leaving,
}

/// Which build an app is, told to the service when it attaches (N-18), so
/// the engine can say on its Machines page what each attached app is
/// running.
///
/// Both halves are optional: an app that says neither attaches exactly as
/// one older than N-18 does, and reads "unknown".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Build {
    /// The app's own build string — the OBS plugin's `git describe`.
    pub version: Option<String>,
    /// The LunaLux Library build the app linked — what the engine
    /// compares with its own to call an app stale. An app's own build
    /// cannot be compared (the plugin has its own repo); this can.
    pub library: Option<String>,
}

impl Build {
    /// An app built in this workspace, whose build is the library's:
    /// `lunalux_log::BUILD` for both halves.
    pub fn of_library(build: &str) -> Self {
        Self {
            version: Some(build.to_string()),
            library: Some(build.to_string()),
        }
    }
}

/// Whether this app has an NMOS presence on this machine, and the sentence
/// to show a person about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    /// Whether the machine's node service is answering and this app is
    /// attached to it.
    pub attached: bool,
    /// What the machine's node calls itself, when there is one.
    pub node_label: Option<String>,
    /// The build of whatever hosts the machine's node — Bench today —
    /// as its attach reply said it (OBS-12). `None` when not attached, or
    /// when the host is older than the `version` line and did not say.
    pub host_version: Option<String>,
    /// The whole truth in a few short lines, ready to put in a properties
    /// panel. Never empty.
    pub note: String,
    /// The last thing that went wrong, when something did — a refused
    /// registration, or why the service could not be reached. Already part
    /// of [`Presence::note`]; separate for a caller that logs it.
    pub problem: Option<String>,
}

#[derive(Debug, Default)]
struct State {
    token: Option<String>,
    /// What the service prefixes this app's keys with, learned at attach.
    namespace: String,
    node_label: Option<String>,
    /// The host's build, learned at attach (OBS-12).
    host_version: Option<String>,
    /// Bumped on every attachment. A resource whose `accepted` generation
    /// is not this one has to be registered again.
    generation: u64,
    /// Whether the current generation's resources have all been pushed and
    /// the node's own view read back.
    resynced: bool,
    desired: BTreeMap<String, Desired>,
    /// Status facts the app has reported that the service has not been told
    /// yet — edges, unlike registrations, so they queue rather than
    /// collapse into desired state.
    reports: Vec<Report>,
    /// What this app last said each sender was doing on the wire (N-31),
    /// told again to every new attachment: a host that restarted has a
    /// node that registers each sender idle, and a wall whose output never
    /// stopped would otherwise read off — and be switched off by its own
    /// resync — for good.
    transmitting: BTreeMap<String, bool>,
    /// The newest activation for each receiver, waiting for the app to
    /// collect it.
    changes: BTreeMap<String, ReceiverChange>,
    /// The same for each sender. Two maps rather than one of an enum
    /// because the two sides of the wire already keep them apart, and an
    /// app asking for one kind must never be handed the other.
    sender_changes: BTreeMap<String, SenderChange>,
    /// What each receiver is getting (N-13), fed by the app as often as it
    /// likes and read once a second when the reports go.
    meters: BTreeMap<String, Meter>,
    /// When the last reports went, so they go once a second however often
    /// the app feeds its meters.
    reported_at: Option<Instant>,
    /// The last thing that went wrong, for the log and for a refusal
    /// shown while attached.
    fault: Option<String>,
    /// Why there is no presence, when there is none — what the sentence a
    /// person reads is built from.
    absence: Absence,
    stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Report {
    ReceiverClosed(String),
    /// This sender did (`true`) or did not (`false`) reach the wire.
    SenderTransmitting(String, bool),
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// Wakes the writer: something to register, remove, report, or a
    /// backoff that has run out.
    work: Condvar,
    /// Wakes the poller: there is a token to poll with, or it is time to
    /// stop.
    ready: Condvar,
    /// The socket the poller is parked on, so a client going away can end
    /// its wait now rather than in fifteen seconds.
    parked: Mutex<Option<TcpStream>>,
    stopping: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// This app's attachment to the machine's node service.
///
/// Created by [`Client::attach`], which starts its threads and returns
/// immediately whether or not anything is listening. Dropping it detaches:
/// the app's resources come off the node right away rather than waiting out
/// a lease — as *leaving*, so a controller's routes to them come back when
/// the app does (ADR 0022 addendum §3).
#[derive(Debug)]
pub struct Client {
    shared: Arc<Shared>,
    port: u16,
    threads: Vec<JoinHandle<()>>,
}

impl Client {
    /// Attaches this app to the machine's node service on `port`.
    ///
    /// Never fails and never blocks: with no service there, this is an app
    /// with no NMOS presence and a sentence saying so
    /// ([`Client::presence`]), retrying quietly in the background until
    /// there is one.
    ///
    /// `app` names the application ("lunalux-obs"); the service derives the
    /// namespace this app's keys live under from it, so it is part of
    /// resource identity and must not change between releases. `instance`
    /// tells two runs of it apart and is free-form — a pid will do.
    pub fn attach(app: &str, instance: &str, port: u16) -> Client {
        Self::attach_as(app, instance, Build::default(), port)
    }

    /// [`attach`](Self::attach), saying which build this app is (N-18) —
    /// told on every attach, so a host restarted under a running app
    /// still learns it.
    pub fn attach_as(app: &str, instance: &str, build: Build, port: u16) -> Client {
        let shared = Arc::new(Shared::default());
        shared.lock().fault = Some("not attached yet".to_string());

        let writer = {
            let shared = Arc::clone(&shared);
            let app = app.to_string();
            let instance = instance.to_string();
            std::thread::Builder::new()
                .name("lunalux-node-writer".into())
                .spawn(move || write_loop(&shared, port, &app, &instance, &build))
        };
        let poller = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("lunalux-node-poller".into())
                .spawn(move || poll_loop(&shared, port))
        };

        let threads = [writer, poller].into_iter().flatten().collect();
        Client {
            shared,
            port,
            threads,
        }
    }

    /// Registers a receiver — somewhere on this machine a controller can
    /// route a stream to — or updates the one already under `key`.
    ///
    /// `key` is identity and must be the app's own stable id for the
    /// thing: the same key is the same NMOS resource, with the same UUID,
    /// next week and next release. `label` is what a person sees and may
    /// change as often as they like; a change to it restamps the resource
    /// so controllers notice.
    pub fn register_receiver(
        &self,
        key: &str,
        label: &str,
        description: &str,
        interface: Option<&str>,
    ) {
        self.register_receiver_accepting(key, label, description, interface, &[]);
    }

    /// [`register_receiver`](Self::register_receiver), saying what the
    /// receiver can be given (OBS-10): `["video/raw", "video/pyrowave"]`
    /// for one that will decode PyroWave.
    ///
    /// Advertised as IS-04's `caps.media_types`, which is what a controller
    /// routes by — so an app lists a codec's media type only when it will
    /// really decode it. Empty advertises `video/raw` alone, exactly as
    /// [`register_receiver`](Self::register_receiver) does.
    pub fn register_receiver_accepting(
        &self,
        key: &str,
        label: &str,
        description: &str,
        interface: Option<&str>,
        media_types: &[&str],
    ) {
        self.register(
            key,
            Desired {
                kind: Kind::Receiver,
                label: label.to_string(),
                description: description.to_string(),
                interface: interface.map(str::to_string),
                sdp: None,
                controllable: false,
                media_types: media_types.iter().map(|m| m.to_string()).collect(),
                accepted: None,
                gone: None,
            },
        );
    }

    /// Registers a sender — something on this machine a controller can
    /// route *from* — or updates the one already under `key`.
    ///
    /// `sdp` is the sender's transport file and is not optional: a sender
    /// with no description is one nothing can be routed from, and the
    /// service refuses it by name rather than advertising a resource a
    /// controller cannot use. It is the description of what this sender
    /// *would* send, which is why a standing sender can be advertised
    /// before it has sent a packet.
    ///
    /// `controllable` asks the node to accept IS-05 activations for it —
    /// a controller enabling it is what starts the transmission (M6-07's
    /// rule, from the sender's own side). An app that registers a
    /// controllable sender must carry out every change
    /// [`Client::take_sender_change`] hands it.
    pub fn register_sender(
        &self,
        key: &str,
        label: &str,
        description: &str,
        sdp: &str,
        interface: Option<&str>,
        controllable: bool,
    ) {
        self.register(
            key,
            Desired {
                kind: Kind::Sender,
                label: label.to_string(),
                description: description.to_string(),
                interface: interface.map(str::to_string),
                sdp: Some(sdp.to_string()),
                controllable,
                media_types: Vec::new(),
                accepted: None,
                gone: None,
            },
        );
    }

    /// The half both registrations share: write down what is wanted, and
    /// wake the writer only if it is not already what was wanted before.
    fn register(&self, key: &str, wanted: Desired) {
        let mut state = self.shared.lock();
        match state.desired.get_mut(key) {
            // An unchanged registration is not work: OBS calls `update` for
            // settings that have nothing to do with us, and re-registering
            // on every one of them would be a request per keystroke.
            Some(existing)
                if existing.gone.is_none()
                    && existing.kind == wanted.kind
                    && existing.label == wanted.label
                    && existing.description == wanted.description
                    && existing.interface == wanted.interface
                    && existing.sdp == wanted.sdp
                    && existing.controllable == wanted.controllable
                    && existing.media_types == wanted.media_types => {}
            Some(existing) => {
                *existing = wanted;
                drop(state);
                self.shared.work.notify_all();
            }
            None => {
                state.desired.insert(key.to_string(), wanted);
                drop(state);
                self.shared.work.notify_all();
            }
        }
    }

    /// Stops advertising the resource registered under `key`, because it
    /// is **gone** — the operator deleted it, or set it by hand.
    ///
    /// Whatever a controller had it doing is forgotten: the same key
    /// registered again comes back unrouted. The identity is kept by the
    /// node, so it comes back as the same resource rather than a new one.
    /// For a resource the app is only putting away, see [`Client::leave`].
    pub fn remove(&self, key: &str) {
        self.let_go(key, Departure::Removed);
    }

    /// Stops advertising the resource registered under `key` **for now** —
    /// the app is putting it away and expects to bring it back (OBS closing
    /// a scene collection it may open again).
    ///
    /// It comes off the node exactly as [`Client::remove`] takes it, but
    /// what a controller had it doing is kept: the same key registered
    /// again, by this client or by the app's next launch, is routed where
    /// it was (ADR 0022 addendum §3). Everything still registered when the
    /// client detaches is treated this way too, so an app that is quitting
    /// need not call this for each resource.
    pub fn leave(&self, key: &str) {
        self.let_go(key, Departure::Leaving);
    }

    fn let_go(&self, key: &str, departure: Departure) {
        let mut state = self.shared.lock();
        match state.desired.get_mut(key) {
            // Never registered anywhere: forget it locally and say nothing.
            Some(existing) if existing.accepted.is_none() => {
                state.desired.remove(key);
                return;
            }
            Some(existing) => existing.gone = Some(departure),
            None => return,
        }
        state.changes.remove(key);
        state.sender_changes.remove(key);
        state.meters.remove(key);
        drop(state);
        self.shared.work.notify_all();
    }

    /// Reports that a receiver is not receiving after all — the app could
    /// not show what it was patched to.
    ///
    /// The node puts the receiver back to inactive, so a controller reading
    /// it a moment later sees the truth rather than an activation that
    /// claimed to work.
    pub fn receiver_closed(&self, key: &str) {
        self.report(Report::ReceiverClosed(key.to_string()));
    }

    /// What the receiver registered under `key` has received so far — its
    /// session's running totals — or `None` when it is listening to
    /// nothing (N-13).
    ///
    /// Call it as often as is convenient: every frame tick is fine, and
    /// sampling often only makes the last-frame age sharper. It never
    /// blocks and never sends anything itself; the writer reports every
    /// receiver's meter together, once a second, and a controller reading
    /// this machine's node sees what each one is actually getting — so a
    /// receiver patched to a live sender that gets nothing reads **no
    /// signal**, not "receiving".
    pub fn receiver_counters(&self, key: &str, counters: Option<Counters>) {
        let now = Instant::now();
        let mut state = self.shared.lock();
        // Only a receiver this app still has: a meter fed after its
        // resource went would report on a key the service no longer files.
        let first = match state.desired.get(key) {
            Some(desired) if desired.kind == Kind::Receiver && desired.gone.is_none() => {
                !state.meters.contains_key(key)
            }
            _ => return,
        };
        state
            .meters
            .entry(key.to_string())
            .or_default()
            .sample(now, counters);
        drop(state);
        // The first meter is news to a writer idling on its 60-second wait;
        // after that it wakes itself on the report cadence.
        if first {
            self.shared.work.notify_all();
        }
    }

    /// Reports whether a sender is really on the wire.
    ///
    /// The sender-side twin of [`Client::receiver_closed`], and it carries
    /// both answers rather than only the bad one: an app that starts a
    /// sender of its own accord — somebody pressed the button in the app
    /// rather than in a controller — says `true` here, and one whose
    /// sender stopped or would not start says `false`. Either way a
    /// controller reading the node a moment later sees what is actually
    /// happening.
    pub fn sender_transmitting(&self, key: &str, on: bool) {
        // Not deduplicated against the *opposite* answer: "started" then
        // "stopped" are two facts in an order that matters, and collapsing
        // them would leave the node believing the first.
        self.shared.lock().transmitting.insert(key.to_string(), on);
        self.report(Report::SenderTransmitting(key.to_string(), on));
    }

    /// Queues one status fact for the writer, skipping an identical one
    /// that has not been sent yet.
    fn report(&self, report: Report) {
        let mut state = self.shared.lock();
        if !state.reports.contains(&report) {
            state.reports.push(report);
        }
        drop(state);
        self.shared.work.notify_all();
    }

    /// Takes the newest activation for `key`, if a controller has asked for
    /// anything since this was last called.
    ///
    /// Never blocks, so an app's frame tick can call it every frame. What
    /// comes back is a **desired state**, not an event: an app that acts on
    /// it by reconciling — open this, close that — cannot be left doing the
    /// wrong thing by a message it missed.
    pub fn take_change(&self, key: &str) -> Option<ReceiverChange> {
        self.shared.lock().changes.remove(key)
    }

    /// Takes the newest activation for the sender registered under `key`.
    ///
    /// The sender half of [`Client::take_change`], with the same contract:
    /// never blocks, and what comes back is the state this sender should
    /// now be in rather than a record of somebody having pressed
    /// something.
    pub fn take_sender_change(&self, key: &str) -> Option<SenderChange> {
        self.shared.lock().sender_changes.remove(key)
    }

    /// Whether this app has an NMOS presence, and the sentence to show for
    /// it.
    pub fn presence(&self) -> Presence {
        let state = self.shared.lock();
        let attached = state.token.is_some();
        let node_label = state.node_label.clone();
        // Only while attached: a version from an attachment that has since
        // gone would name a Bench that may no longer be the one running.
        let host_version = state.host_version.clone().filter(|_| attached);
        let problem = state.fault.clone();
        let note = if attached {
            let mut note = format!(
                "NMOS: registered with this machine's node.\nIt is advertised as {}.",
                node_label.as_deref().unwrap_or("this machine")
            );
            // Attached and something still went wrong — a key the node
            // would not file, an interface it does not advertise. Said
            // here, because a refusal nobody sees is a refusal nobody
            // fixes.
            if let Some(problem) = &problem {
                note.push('\n');
                note.push_str(problem);
            }
            note
        } else {
            // N-01 §6, said the way the owner asked for it: what is true,
            // what still works, and what to do about it — never an error.
            // Short lines (the operator-facing copy rule): a panel is read
            // at a glance, not studied.
            let port = self.port;
            let why = match &state.absence {
                Absence::NotYet => {
                    "Looking for this machine's node.\nLunaLux hosts it.".to_string()
                }
                Absence::NothingListening => {
                    "LunaLux is not running.\nIt hosts this machine's node.".to_string()
                }
                Absence::OldBench(Some(version)) => format!(
                    "LunaLux {version} is running.\n\
                     It is too old to host this machine's node.\n\
                     Update LunaLux."
                ),
                Absence::OldBench(None) => "An older LunaLux is running.\n\
                     It is too old to host this machine's node.\n\
                     Update LunaLux."
                    .to_string(),
                Absence::NotBench => format!(
                    "Another program is using port {port}.\n\
                     That is LunaLux's port in this machine's settings."
                ),
                Absence::Refused(message) => {
                    format!("This machine's node refused this app.\n{message}")
                }
                Absence::Silent => format!("Something on port {port} is not answering."),
            };
            format!(
                "NMOS: not available.\n{why}\n\
                 This keeps trying, and joins by itself.\n\
                 Anything set by hand works either way."
            )
        };
        Presence {
            attached,
            node_label,
            host_version,
            note,
            problem,
        }
    }

    /// The port this client is dialling — the machine's node service, on
    /// loopback.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Gives the lease back and stops the threads.
    ///
    /// Everything still registered comes off the node as **leaving**: what
    /// a controller had it doing is kept for the app's next launch (ADR
    /// 0022 addendum §3). A [`Client::remove`] the writer has not sent yet
    /// is sent first, so a resource the operator deleted a moment before
    /// quitting is still forgotten rather than kept by the detach.
    ///
    /// Called by [`Drop`] as well, so an app that simply lets the client go
    /// still leaves the node tidy. Detaching *before* joining is what makes
    /// this quick: the service drops the attachment, the parked long poll
    /// is answered at once, and both threads are already on their way out.
    pub fn detach(&mut self) {
        if self.shared.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let (token, removals) = {
            let mut state = self.shared.lock();
            state.stop = true;
            let removals: Vec<String> = state
                .desired
                .iter()
                .filter(|(_, desired)| desired.gone == Some(Departure::Removed))
                .map(|(key, _)| key.clone())
                .collect();
            (state.token.take(), removals)
        };
        if let Some(token) = token {
            // Said one at a time, as the writer would have, and not waited
            // on beyond the detach's own patience: the writer may be sending
            // the same one, and a second removal of a resource is refused
            // harmlessly.
            for key in removals {
                let _ = http::request(
                    self.port,
                    "POST",
                    &wire::url(wire::REMOVE, ""),
                    Some(&json!({ "token": token, "key": key }).to_string()),
                    Duration::from_secs(2),
                    |_| {},
                );
            }
            let _ = http::request(
                self.port,
                "POST",
                &wire::url(wire::DETACH, ""),
                Some(&json!({ "token": token }).to_string()),
                Duration::from_secs(2),
                |_| {},
            );
        }
        // Whatever the detach did, the poller may still be parked on a
        // socket. Ending it here is the difference between a host
        // application closing now and closing in fifteen seconds.
        if let Some(stream) = self
            .shared
            .parked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.shared.work.notify_all();
        self.shared.ready.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.detach();
    }
}

// ---------------------------------------------------------------- the writer

fn write_loop(shared: &Arc<Shared>, port: u16, app: &str, instance: &str, build: &Build) {
    loop {
        if shared.lock().stop {
            return;
        }
        let token = shared.lock().token.clone();
        let Some(token) = token else {
            if attach_once(shared, port, app, instance, build).is_err() {
                wait(shared, &shared.work, RETRY);
            }
            continue;
        };
        match next_task(shared) {
            Some(task) => {
                if run_task(shared, port, &token, task).is_err() {
                    wait(shared, &shared.work, RETRY);
                }
            }
            // Everything the app has asked for has been done. The poller is
            // renewing the lease; there is nothing to do but wait to be
            // asked for something — or for the receivers' next report.
            None => {
                let due = report_due(&shared.lock(), Instant::now());
                wait(
                    shared,
                    &shared.work,
                    due.unwrap_or(Duration::from_secs(60))
                        .max(Duration::from_millis(10)),
                )
            }
        }
    }
}

fn attach_once(
    shared: &Arc<Shared>,
    port: u16,
    app: &str,
    instance: &str,
    build: &Build,
) -> Result<(), ()> {
    let mut body = json!({ "app": app, "instance": instance });
    // Left out rather than sent empty, as the host's own `version` is: an
    // absent field is "unknown" on both sides of the wire.
    if let Some(version) = build.version.as_deref().filter(|v| !v.is_empty()) {
        body["version"] = json!(version);
    }
    if let Some(library) = build.library.as_deref().filter(|v| !v.is_empty()) {
        body["library"] = json!(library);
    }
    let body = body.to_string();
    let reply = http::request(
        port,
        "POST",
        &wire::url(wire::ATTACH, ""),
        Some(&body),
        Duration::from_secs(5),
        |_| {},
    );
    let mut state = shared.lock();
    match reply {
        Ok(reply) if reply.is_success() => {
            let Some(token) = reply.body.get("token").and_then(Value::as_str) else {
                state.fault = Some("the machine's node service attached without a token".into());
                return Err(());
            };
            state.token = Some(token.to_string());
            state.namespace = reply
                .body
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            state.node_label = reply
                .body
                .get("node_label")
                .and_then(Value::as_str)
                .map(str::to_string);
            // Absent from a Bench older than OBS-12: unknown, not wrong.
            state.host_version = reply
                .body
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|version| !version.is_empty());
            state.fault = None;
            state.absence = Absence::NotYet;
            // Everything this app has is new to this attachment, whether it
            // is new to the app or not. That is the resync.
            state.generation += 1;
            state.resynced = false;
            for desired in state.desired.values_mut() {
                desired.accepted = None;
            }
            // Told again after the registrations, before the resync reads
            // the node back (`next_task`'s order), so the node this app
            // now talks to knows what is on the wire before it says.
            let again: Vec<Report> = state
                .transmitting
                .iter()
                .filter(|(key, _)| {
                    state
                        .desired
                        .get(*key)
                        .is_some_and(|desired| desired.gone.is_none())
                })
                .map(|(key, on)| Report::SenderTransmitting(key.clone(), *on))
                .collect();
            for report in again {
                if !state.reports.contains(&report) {
                    state.reports.push(report);
                }
            }
            drop(state);
            shared.ready.notify_all();
            Ok(())
        }
        Ok(reply) if reply.status == 404 => {
            // Something speaking HTTP holds the port and has no attach
            // route. Every Bench since N-03 has one, so this is either an
            // older Bench or not a Bench — and which is worth one more
            // request to find out, because the two have different fixes.
            // Asked once per spell of absence, not on every retry.
            state.fault = Some(reply.message());
            let known = matches!(state.absence, Absence::OldBench(_) | Absence::NotBench);
            drop(state);
            if !known {
                let absence = match bench_version(port) {
                    Ok(version) => Absence::OldBench(version),
                    Err(()) => Absence::NotBench,
                };
                shared.lock().absence = absence;
            }
            Err(())
        }
        Ok(reply) => {
            state.fault = Some(reply.message());
            state.absence = Absence::Refused(reply.message());
            Err(())
        }
        Err(fault) => {
            state.absence = absence_of(&fault);
            state.fault = Some(fault.to_string());
            Err(())
        }
    }
}

/// What a request that got no answer says about the port.
fn absence_of(fault: &Fault) -> Absence {
    match fault {
        Fault::Unreachable(_) => Absence::NothingListening,
        Fault::TimedOut(_) => Absence::Silent,
        Fault::Protocol(_) => Absence::NotBench,
    }
}

/// Whether what holds the port is a LunaLux, and which release.
///
/// `GET /api/v1/status` carries the running build's version; an engine
/// from before 0.4 (R-41) serves it only at `/api/status`, the one route
/// every one has served since R-02, so that is asked when the first is not
/// there. `Ok(None)` is an engine that did not say its version; `Err` is
/// something that is not one.
fn bench_version(port: u16) -> Result<Option<String>, ()> {
    let ask = |path: &str| http::request(port, "GET", path, None, Duration::from_secs(2), |_| {});
    let reply = match ask("/api/v1/status") {
        Ok(reply) if reply.is_success() => reply,
        _ => ask("/api/status").map_err(|_| ())?,
    };
    if !reply.is_success() || !reply.body.is_object() {
        return Err(());
    }
    // Bench's status always has these; a stranger's JSON is unlikely to.
    let looks_like_bench =
        reply.body.get("version").is_some() || reply.body.get("checked_at").is_some();
    if !looks_like_bench {
        return Err(());
    }
    Ok(reply
        .body
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string))
}

/// One thing the writer can do, taken out of the shared state so the HTTP
/// call happens with no lock held.
enum Task {
    Register {
        key: String,
        desired: Desired,
        generation: u64,
    },
    Remove {
        key: String,
        departure: Departure,
    },
    Report(Report),
    Resync {
        generation: u64,
    },
    /// Every receiver's meter, read now (N-13).
    ReceiverReports(Vec<(String, report::ReceiverReport)>),
}

/// What the writer does next, in the one order these tasks can be done in.
///
/// **Registrations go before reports, and that ordering is load-bearing.**
/// A report is a fact *about a resource* — "this sender is transmitting" —
/// and the service can only file it against a resource it has been told
/// about, so a report sent first is refused by name and lost. An app that
/// registers a sender and immediately says it is already transmitting is
/// doing the ordinary thing (ADR 0022's "say what you are already doing,
/// so a controller connecting later sees the truth rather than a
/// default"), and before MV-06 that app was answered with a refusal and
/// then told by the node's own default that it was not transmitting after
/// all — which switched it off. See
/// `a_sender_that_says_it_is_transmitting_as_it_registers_is_believed`.
///
/// Removals stay first: a resource on its way out should not be
/// re-registered on the way past.
fn next_task(shared: &Arc<Shared>) -> Option<Task> {
    let state = shared.lock();
    let generation = state.generation;
    if let Some((key, departure)) = state
        .desired
        .iter()
        .find_map(|(key, desired)| desired.gone.map(|departure| (key.clone(), departure)))
    {
        return Some(Task::Remove { key, departure });
    }
    if let Some((key, desired)) = state
        .desired
        .iter()
        .find(|(_, desired)| desired.accepted != Some(generation))
        .map(|(key, desired)| (key.clone(), desired.clone()))
    {
        return Some(Task::Register {
            key,
            desired,
            generation,
        });
    }
    if let Some(report) = state.reports.first().cloned() {
        return Some(Task::Report(report));
    }
    // Registered everything; now find out what the node already believes
    // about it all, which is the half of the resync that catches an
    // activation that happened while this app was away.
    if !state.resynced {
        return Some(Task::Resync { generation });
    }
    // Last, and only once a second: what the receivers are getting is a
    // steady trickle, never in the way of a registration or an edge.
    let now = Instant::now();
    if report_due(&state, now) == Some(Duration::ZERO) {
        let reports = state
            .meters
            .iter()
            .filter(|(key, _)| {
                state
                    .desired
                    .get(*key)
                    .is_some_and(|desired| desired.accepted == Some(generation))
            })
            .map(|(key, meter)| (key.clone(), meter.report(now)))
            .collect();
        return Some(Task::ReceiverReports(reports));
    }
    None
}

/// How long until the receivers' reports are next due: `None` when there
/// are no meters to report, `Some(ZERO)` when it is now.
fn report_due(state: &State, now: Instant) -> Option<Duration> {
    if state.meters.is_empty() {
        return None;
    }
    Some(match state.reported_at {
        Some(at) => (at + REPORT_EVERY).saturating_duration_since(now),
        None => Duration::ZERO,
    })
}

fn run_task(shared: &Arc<Shared>, port: u16, token: &str, task: Task) -> Result<(), ()> {
    match task {
        Task::Register {
            key,
            desired,
            generation,
        } => {
            let mut body = json!({
                "token": token,
                "key": key,
                "label": desired.label,
                "description": desired.description,
                "interface": desired.interface,
            });
            let route = match desired.kind {
                Kind::Receiver => {
                    // Only when there is something to say, so a receiver
                    // that declares nothing registers exactly as before.
                    if !desired.media_types.is_empty() {
                        body["media_types"] = json!(desired.media_types);
                    }
                    wire::RECEIVER
                }
                Kind::Sender => {
                    // The two fields only a sender has. Written here
                    // rather than always, so a receiver's registration is
                    // byte for byte what it was before senders existed.
                    body["sdp"] = json!(desired.sdp.clone().unwrap_or_default());
                    body["controllable"] = json!(desired.controllable);
                    wire::SENDER
                }
            };
            let reply = post(shared, port, route, &body)?;
            let mut state = shared.lock();
            if reply.is_success() {
                if let Some(existing) = state.desired.get_mut(&key) {
                    existing.accepted = Some(generation);
                }
                Ok(())
            } else {
                // A refusal is about this one resource — a key the node
                // cannot file, a name nothing can bind to. Remembering it
                // as accepted stops the writer spinning on it; the sentence
                // is what a person sees.
                if let Some(existing) = state.desired.get_mut(&key) {
                    existing.accepted = Some(generation);
                }
                state.fault = Some(reply.message());
                Ok(())
            }
        }
        Task::Remove { key, departure } => {
            let mut body = json!({ "token": token, "key": key });
            // Only said when it is so, so a removal is byte for byte what it
            // was before N-08 — and a host that predates the field reads a
            // leaving as a removal, which is what it always did.
            if departure == Departure::Leaving {
                body[wire::LEAVING] = json!(true);
            }
            let reply = post(shared, port, wire::REMOVE, &body)?;
            let mut state = shared.lock();
            // Forgotten either way. A refusal here means the service has no
            // such resource of ours — it was never registered under this
            // attachment, or the node has already let it go — and in every
            // one of those cases the app has what it asked for. Keeping it
            // to try again would be asking the same question for ever at
            // the speed of a loopback socket, which is a spin with no
            // backoff and exhausts the machine's ephemeral ports in
            // seconds. (It did: O-04's acceptance found it, 16k sockets in
            // TIME_WAIT and a node that could no longer be dialled.)
            state.desired.remove(&key);
            if !reply.is_success() {
                state.fault = Some(reply.message());
            }
            Ok(())
        }
        Task::Report(report) => {
            let body = match &report {
                Report::ReceiverClosed(key) => json!({ "token": token, "key": key }),
                Report::SenderTransmitting(key, on) => {
                    json!({ "token": token, "key": key, "on": on })
                }
            };
            let route = match &report {
                Report::ReceiverClosed(_) => wire::RECEIVER_CLOSED,
                Report::SenderTransmitting(..) => wire::SENDER_TRANSMITTING,
            };
            let reply = post(shared, port, route, &body)?;
            // Dropped either way, and this is the one that bit. A report is
            // a fact about a resource — "this receiver is not receiving",
            // "this sender reached the wire" — and the service refuses one
            // about a key this attachment does not own, which an app
            // reaches simply by reporting on an essence it has since taken
            // off the node. Keeping a refused report meant asking again
            // with no backoff: O-04's acceptance measured sixteen thousand
            // loopback sockets in TIME_WAIT and a machine that could no
            // longer dial its own node.
            let mut state = shared.lock();
            state.reports.retain(|queued| *queued != report);
            if !reply.is_success() {
                state.fault = Some(reply.message());
            }
            Ok(())
        }
        Task::ReceiverReports(reports) => {
            // Marked as sent before the request, so a service that refuses
            // or is slow costs one report and not a spin.
            shared.lock().reported_at = Some(Instant::now());
            if reports.is_empty() {
                return Ok(());
            }
            let body = json!({
                "token": token,
                "reports": reports
                    .iter()
                    .map(|(key, meter)| {
                        let mut item = report::report_json(meter);
                        item["key"] = json!(key);
                        item
                    })
                    .collect::<Vec<_>>(),
            });
            let reply = post(shared, port, wire::RECEIVER_REPORT, &body)?;
            // A Bench older than N-13 has no such route. That is not a
            // fault worth a sentence in the app — the node simply judges
            // its signal the old way — so it is left out of `fault`.
            if !reply.is_success() && reply.status != 404 {
                shared.lock().fault = Some(reply.message());
            }
            Ok(())
        }
        Task::Resync { generation } => {
            let reply = http::request(
                port,
                "GET",
                &wire::url(wire::RESOURCES, &format!("token={token}")),
                None,
                Duration::from_secs(5),
                |_| {},
            );
            let reply = handled(shared, reply)?;
            if !reply.is_success() {
                // Asked and answered, even though the answer was a refusal:
                // a resync that stayed pending would be retried without a
                // backoff for as long as the attachment lived. What it
                // costs is one stale view until the next reattach, which is
                // exactly what a resync is for.
                let mut state = shared.lock();
                if state.generation == generation {
                    state.resynced = true;
                    state.fault = Some(reply.message());
                }
                return Ok(());
            }
            let mut state = shared.lock();
            if state.generation != generation {
                // A reattach happened while this was in flight; the answer
                // describes an attachment that is gone.
                return Ok(());
            }
            let namespace = state.namespace.clone();
            remember_all(&mut state, &namespace, &reply.body);
            state.resynced = true;
            Ok(())
        }
    }
}

fn post(shared: &Arc<Shared>, port: u16, route: &str, body: &Value) -> Result<http::Reply, ()> {
    let reply = http::request(
        port,
        "POST",
        &wire::url(route, ""),
        Some(&body.to_string()),
        Duration::from_secs(5),
        |_| {},
    );
    handled(shared, reply)
}

/// Turns a reply into "carry on" or "start again", and records why when the
/// answer was that nothing is there.
fn handled(shared: &Arc<Shared>, reply: Result<http::Reply, Fault>) -> Result<http::Reply, ()> {
    match reply {
        Ok(reply) if reply.status == 401 && wire::says_attach_again(&reply.body) => {
            let mut state = shared.lock();
            state.token = None;
            state.fault = Some(reply.message());
            drop(state);
            shared.work.notify_all();
            Err(())
        }
        Ok(reply) => Ok(reply),
        Err(fault) => {
            let mut state = shared.lock();
            state.token = None;
            state.absence = absence_of(&fault);
            state.fault = Some(fault.to_string());
            drop(state);
            shared.work.notify_all();
            Err(())
        }
    }
}

// ---------------------------------------------------------------- the poller

fn poll_loop(shared: &Arc<Shared>, port: u16) {
    loop {
        let token = {
            let state = shared.lock();
            if state.stop {
                return;
            }
            match state.token.clone() {
                Some(token) => token,
                None => {
                    // Nothing to poll with. The writer is attaching; this
                    // sleeps until it has.
                    let (guard, _) = shared
                        .ready
                        .wait_timeout(state, RETRY)
                        .unwrap_or_else(PoisonError::into_inner);
                    drop(guard);
                    continue;
                }
            }
        };

        let path = wire::url(wire::CHANGES, &format!("token={token}&wait={POLL_SECONDS}"));
        let asked = Instant::now();
        let reply = http::request(
            port,
            "GET",
            &path,
            None,
            Duration::from_secs(POLL_SECONDS + 5),
            |stream| {
                // Kept so a client that is going away can end this wait
                // now. A failed clone costs only that promptness.
                if let Ok(clone) = stream.try_clone() {
                    *shared.parked.lock().unwrap_or_else(PoisonError::into_inner) = Some(clone);
                }
            },
        );
        *shared.parked.lock().unwrap_or_else(PoisonError::into_inner) = None;

        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let Ok(reply) = handled(shared, reply) else {
            wait(shared, &shared.ready, RETRY);
            continue;
        };
        if !reply.is_success() {
            wait(shared, &shared.ready, RETRY);
            continue;
        }
        // A change goes straight back to waiting for the next: the service
        // takes what it hands over, so the same change cannot come twice.
        if carries_nothing(&reply.body) && asked.elapsed() < PARKED_AT_LEAST {
            wait(shared, &shared.ready, RETRY);
            continue;
        }
        let mut state = shared.lock();
        let namespace = state.namespace.clone();
        remember_all(&mut state, &namespace, &reply.body);
    }
}

/// Whether a long poll's answer has no change in it for anybody.
fn carries_nothing(body: &Value) -> bool {
    ["receivers", "senders"].iter().all(|kind| {
        body.get(kind)
            .and_then(Value::as_array)
            .is_none_or(|changes| changes.is_empty())
    })
}

/// Files everything one answer carried — from the long poll or from the
/// resync, which say the same thing in the same shape.
fn remember_all(state: &mut State, namespace: &str, body: &Value) {
    if let Some(receivers) = body.get("receivers").and_then(Value::as_array) {
        for mut change in receivers.iter().filter_map(wire::receiver_change_of) {
            if let Some(key) = own_key(state, namespace, &change.key) {
                // The key an app reads is the key an app registered. The
                // node's own `<app>:<key>` spelling is the node's business,
                // and a change carrying it would be a change an app could
                // not match against anything it knows. The label likewise:
                // the node's has the machine in front (N-28), and the app
                // is handed back the words it registered.
                change.label = own_label(state, &key, change.label);
                change.key = key.clone();
                state.changes.insert(key, change);
            }
        }
    }
    if let Some(senders) = body.get("senders").and_then(Value::as_array) {
        for mut change in senders.iter().filter_map(wire::sender_change_of) {
            if let Some(key) = own_key(state, namespace, &change.key) {
                change.label = own_label(state, &key, change.label);
                change.key = key.clone();
                state.sender_changes.insert(key, change);
            }
        }
    }
}

/// An activation's node key as the app's own key, so an app looks up what
/// it registered rather than what the node calls it.
///
/// `None` for a change about something this app no longer has: keeping it
/// would let a resource registered under that key later collect it and act
/// on it out of nowhere.
fn own_key(state: &State, namespace: &str, node_key: &str) -> Option<String> {
    let prefix = format!("{namespace}:");
    let key = node_key
        .strip_prefix(&prefix)
        .unwrap_or(node_key)
        .to_string();
    state.desired.contains_key(&key).then_some(key)
}

/// The label this app registered `key` with — what it calls the resource,
/// not the node's `<machine> · …` (N-28). The node's when the app's is not
/// known.
fn own_label(state: &State, key: &str, node_label: String) -> String {
    state
        .desired
        .get(key)
        .map(|desired| desired.label.clone())
        .unwrap_or(node_label)
}

/// Waits on `condvar` unless the client is already stopping, so a shutdown
/// is never delayed by a backoff.
fn wait(shared: &Arc<Shared>, condvar: &Condvar, patience: Duration) {
    let state = shared.lock();
    if state.stop {
        return;
    }
    let (guard, _) = condvar
        .wait_timeout(state, patience)
        .unwrap_or_else(PoisonError::into_inner);
    drop(guard);
}
