//! The controller: what is routed where, and how to change it.
//!
//! The operator's ask, in their words (2026-08-29): *"NMOS operations like
//! patching and unpatching between registered sources and destinations."*
//! Every node discovery found, every sender and receiver on it by the name
//! its own device gives it, what each receiver is currently listening to,
//! and two actions — patch and unpatch — that need no address typed
//! anywhere.
//!
//! # Multi-node from the first render
//!
//! The list comes from [`crate::discovery::NodeDirectory`], never from
//! `device.address`. A bench with two converters and two Macs on it is the
//! case this exists for, and a controller that can only drive the one box
//! named in a settings file is a device panel wearing a controller's name.
//! **The manual receiver panel stays exactly as it was** — pasted SDPs,
//! typed channel names, Watch on this Mac. This sits beside it
//! (`goals/app-family.md`: manual paths are permanent first-class
//! features).
//!
//! # Why this polls on its own thread
//!
//! Reading a node's routing is one request per receiver plus one transport
//! file per video sender — a dozen or so for the bench converter. Doing
//! that inside an HTTP handler would put a browser request behind a device
//! that has just been unplugged. So a worker keeps a published view up to
//! date and `/api/connections` only ever reads what it published, which is
//! the same shape `discovery.rs` and `status.rs` already use.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_nmos::discovery::DiscoveredNode;
use lunalux_nmos::{Destination, Explained, NmosClient, StreamSource, TcpTransport};

use crate::discovery::NodeDirectory;

/// How often the routing view is rebuilt.
///
/// Slower than the status poll on purpose: routing changes when somebody
/// changes it, and this asks every node on the network a dozen questions.
/// An action refreshes it immediately anyway ([`Connections::refresh_now`]),
/// so this cadence only has to catch changes *somebody else* made.
const POLL: Duration = Duration::from_secs(5);

/// How patient one node is allowed to be. Same reasoning as discovery's
/// peek: this happens to every node in turn, so a device that has gone
/// away must cost a couple of seconds rather than five.
const NODE_TIMEOUT: Duration = Duration::from_millis(2000);

/// How long a device is given to make its own answer true after a change.
/// Ported from the manual receiver panel, which learned the number the
/// hard way: read `active` immediately after a PATCH and the box will
/// happily tell you it has not done it yet.
const SETTLE: Duration = Duration::from_millis(400);

/// One sender, as something an operator can route *from*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceView {
    /// IS-04 sender id — the page sends this back, never shows it.
    pub id: String,
    /// What the device labels it, e.g. `SDI 1`.
    pub name: String,
    /// The device's longer name for it, when it differs — `SDI 1/Audio`.
    pub also_called: Option<String>,
    /// `video`, `audio`, `ancillary`.
    pub essence: String,
    /// `1920x1080p60`, when the sender described its stream. `None` for a
    /// sender with nothing plugged into it — which is a cabling fact worth
    /// showing, not an error worth hiding.
    pub format: Option<String>,
    /// Where it is sending, when it said.
    pub destination: Option<String>,
    /// One sentence about this sender when there is something to say.
    pub note: Option<String>,
}

/// One receiver, as something an operator can route *to*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestinationView {
    pub id: String,
    pub name: String,
    /// The device's longer name for it, when it differs.
    pub also_called: Option<String>,
    pub essence: String,
    /// Is it receiving right now?
    pub receiving: bool,
    /// The group and port it resolved, from its own `active` document.
    pub listening_to: Option<String>,
    /// The sender that is sending there, when one on this network is —
    /// matched by destination, so it is a statement about the wire rather
    /// than about what somebody meant.
    pub source: Option<String>,
    pub note: Option<String>,
}

/// A node's device, with its resources under it — the grouping the box
/// itself uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub sources: Vec<SourceView>,
    pub destinations: Vec<DestinationView>,
}

/// One node in the controller's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeView {
    /// The name discovery knows it by — what an action sends back to say
    /// which node it meant.
    pub key: String,
    /// What the node calls itself, which is what the operator reads.
    pub label: String,
    pub endpoint: String,
    /// Whether this is this machine's own node.
    pub is_self: bool,
    pub reachable: bool,
    /// Whether anything on it can be routed *to*. False for a node that
    /// publishes no connection API — LunaLux's own, until M6-04 — and the
    /// panel says so rather than offering a button that cannot work.
    pub can_be_routed: bool,
    /// One sentence when something is wrong, or when an empty list needs
    /// explaining.
    pub note: Option<String>,
    /// The developer-facing half, for the small print under the sentence.
    pub detail: Option<String>,
    pub devices: Vec<DeviceView>,
}

/// Everything the Connections panel renders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routing {
    /// False where this build cannot browse the network at all: an empty
    /// list then means "LunaLux cannot look", not "nothing is there".
    pub supported: bool,
    pub message: Option<String>,
    pub nodes: Vec<NodeView>,
}

#[derive(Debug, Default)]
struct Shared {
    routing: Mutex<Routing>,
    stop: AtomicBool,
    /// Bumped by an action so the next tick rebuilds immediately instead of
    /// waiting out [`POLL`] with a stale answer on screen.
    wanted: AtomicBool,
}

/// The live picture of what is routed where.
#[derive(Debug)]
pub struct Connections {
    shared: Arc<Shared>,
    directory: Arc<NodeDirectory>,
    thread: Option<JoinHandle<()>>,
}

impl Connections {
    /// Starts keeping the routing view up to date from `directory`.
    pub fn start(directory: Arc<NodeDirectory>) -> Connections {
        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = Arc::clone(&shared);
            let directory = Arc::clone(&directory);
            std::thread::Builder::new()
                .name("bench-connections".into())
                .spawn(move || run(&shared, &directory))
                .ok()
        };
        Connections {
            shared,
            directory,
            thread,
        }
    }

    /// The view as it stands.
    pub fn routing(&self) -> Routing {
        self.shared
            .routing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Rebuilds on the next tick rather than at the next [`POLL`].
    pub fn refresh_now(&self) {
        self.shared.wanted.store(true, Ordering::Release);
    }

    /// Points `receiver` on `to_node` at what `sender` on `from_node` is
    /// sending, and switches it on.
    ///
    /// Nothing here is typed by an operator: both nodes came from
    /// discovery, the transport file comes from the address the sender
    /// published, and the PATCH goes to the address the receiving device
    /// published. The sentence that comes back is read from the receiver's
    /// own `active` document afterwards — never "done" without asking.
    pub fn patch(
        &self,
        from_node: &str,
        sender_id: &str,
        to_node: &str,
        receiver_id: &str,
    ) -> Result<String, String> {
        let (source_node, source) = self.node(from_node)?;
        let (target_node, target) = self.node(to_node)?;
        let message = patch_between(
            (&source_node, &source),
            sender_id,
            (&target_node, &target),
            receiver_id,
        )?;
        self.refresh_now();
        Ok(message)
    }

    /// Switches a receiver off. Confirmed the same way a patch is.
    pub fn unpatch(&self, node_key: &str, receiver_id: &str) -> Result<String, String> {
        let (node, client) = self.node(node_key)?;
        let message = unpatch_on((&node, &client), receiver_id)?;
        self.refresh_now();
        Ok(message)
    }

    /// The client for a node the panel named, and the label to blame in a
    /// sentence. A node that has gone off the network between the page
    /// rendering and the button being pressed is the ordinary case here,
    /// so it gets a sentence rather than a lookup failure.
    fn node(&self, key: &str) -> Result<(String, NmosClient<TcpTransport>), String> {
        let label = self
            .routing()
            .nodes
            .iter()
            .find(|node| node.key == key)
            .map(|node| node.label.clone())
            .unwrap_or_else(|| key.to_string());
        let node = self.directory.node(key).ok_or_else(|| {
            format!(
                "{label} is no longer on the network. Check that it is powered on, then try \
                 again."
            )
        })?;
        let client = node
            .client()
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?
            .called(&label);
        Ok((label, client))
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A node the controller is talking to: what to call it in a sentence, and
/// how to reach it.
type Talking<'a> = (&'a str, &'a NmosClient<TcpTransport>);

/// Points `receiver_id` on one node at what `sender_id` on another is
/// sending, and switches it on.
///
/// Split out from [`Connections::patch`] so it can be driven by two
/// clients directly: the cross-node case is the one the sprint exists for
/// and it must be testable without a network to browse. Everything that
/// makes it *the controller* — that both nodes came from discovery, that
/// the transport file comes from the address the sender published, that
/// the PATCH goes to the address the receiving device published — is here.
fn patch_between(
    source: Talking<'_>,
    sender_id: &str,
    target: Talking<'_>,
    receiver_id: &str,
) -> Result<String, String> {
    let (source_node, source_client) = source;
    let (target_node, target_client) = target;

    let sender = source_client
        .senders()
        .map_err(|e| explain(source_node, &e))?
        .into_iter()
        .find(|sender| sender.id == sender_id)
        .ok_or_else(|| {
            format!("{source_node} no longer has that output — the list has moved on.")
        })?;
    let receiver = target_client
        .receivers()
        .map_err(|e| explain(target_node, &e))?
        .into_iter()
        .find(|receiver| receiver.id == receiver_id)
        .ok_or_else(|| {
            format!("{target_node} no longer has that input — the list has moved on.")
        })?;

    // A sender that is switched off would be patched onto happily and
    // leave the receiver locked to a group with nothing in it — the M4-06
    // failure in its NMOS-native form. Asking the sender costs one request
    // and, unlike joining the group, does not need this machine to be on
    // the video network at all. A node with no connection API cannot
    // answer and is not held to it: it has a transport file or it has
    // nothing, and the next step finds out which.
    if let Ok(state) = source_client.active(&sender) {
        if !state.transmitting {
            return Err(format!(
                "{} on {source_node} is not sending anything. Start it, then patch it.",
                listing_name(&sender.label, &sender.description).0
            ));
        }
    }

    let sdp = source_client
        .transport_file(&sender)
        .map_err(|e| explain(source_node, &e))?;
    target_client
        .patch_receiver(&receiver, StreamSource::Sdp(&sdp), true)
        .map_err(|e| explain(target_node, &e))?;

    // The device needs a moment before its own answer is true.
    std::thread::sleep(SETTLE);
    let what = format!(
        "{} on {source_node} to {} on {target_node}",
        listing_name(&sender.label, &sender.description).0,
        listing_name(&receiver.label, &receiver.description).0
    );
    Ok(match target_client.receiver_active(&receiver) {
        Ok(state) if state.enabled => match state.listening_to {
            Some(destination) => format!("Patched {what}. It is receiving {destination}."),
            None => format!(
                "Patched {what}, but {target_node} has not settled on a stream for it yet — \
                 look at the box itself."
            ),
        },
        Ok(_) => format!(
            "Patched {what}, but {target_node} says it is not receiving — look at the box itself."
        ),
        Err(e) => format!(
            "Patched {what}, but that could not be confirmed: {}",
            Explained(&e)
        ),
    })
}

/// Switches a receiver off. Confirmed from the device's own answer, the
/// same honesty a patch gets.
fn unpatch_on(target: Talking<'_>, receiver_id: &str) -> Result<String, String> {
    let (node, client) = target;
    let receiver = client
        .receivers()
        .map_err(|e| explain(node, &e))?
        .into_iter()
        .find(|receiver| receiver.id == receiver_id)
        .ok_or_else(|| format!("{node} no longer has that input — the list has moved on."))?;
    client
        .disconnect_receiver(&receiver)
        .map_err(|e| explain(node, &e))?;
    std::thread::sleep(SETTLE);
    let what = format!(
        "{} on {node}",
        listing_name(&receiver.label, &receiver.description).0
    );
    Ok(match client.receiver_active(&receiver) {
        Ok(state) if !state.enabled => format!("Unpatched {what}."),
        Ok(_) => format!("{what} was told to stop, but it says it is still receiving."),
        Err(e) => format!(
            "Unpatched {what}, but that could not be confirmed: {}",
            Explained(&e)
        ),
    })
}

/// The name to put in a list, and the other one the device also gave.
///
/// IS-04 gives every resource a `label` and a `description` and says only
/// that both are human-readable, so devices split them differently — and
/// the two on this bench split them *three* ways:
///
/// - The converter's **senders** label all three of a channel `SDI 1` and
///   describe them `SDI 1`, `SDI 1/Audio`, `SDI 1/Ancillary`. Listing
///   those by label gives three identical rows.
/// - Its **receivers** put the same distinction in the label instead, and
///   repeat it in the description.
/// - LunaLux's own node labels its demo sender by what it is sending and
///   describes it by where — two different facts, neither containing the
///   other.
///
/// So the rule is not "label" or "description" but **whichever says more,
/// and never one repeated inside the other**: when the description is the
/// label plus something (`SDI 1` → `SDI 1/Audio`) it is the whole name and
/// there is no second line; otherwise the label leads and the description
/// follows underneath. That is what the brief's "listed by label" needs to
/// mean for a panel where three rows would otherwise read the same.
///
/// The sentence a patch produces uses the same first half, so it names
/// what the operator actually clicked.
fn listing_name(label: &str, description: &str) -> (String, Option<String>) {
    let label = label.trim();
    let description = description.trim();
    match (label.is_empty(), description.is_empty()) {
        (true, true) => ("unnamed".to_string(), None),
        (true, false) => (description.to_string(), None),
        (false, true) => (label.to_string(), None),
        // The description is the label and then some — including the case
        // where they are the same — so it is the only name worth showing.
        (false, false) if description.starts_with(label) => (description.to_string(), None),
        (false, false) => (label.to_string(), Some(description.to_string())),
    }
}

/// One sentence and its small print, joined the way the panel shows a
/// refusal: what is wrong, then what to do about it.
fn explain(node: &str, error: &lunalux_nmos::NmosError) -> String {
    format!("{node}: {}", Explained(error))
}

fn run(shared: &Arc<Shared>, directory: &Arc<NodeDirectory>) {
    // The first pass happens immediately: a page opened while the poll
    // timer is halfway through should not show an empty panel for five
    // seconds and let the operator conclude there is nothing there.
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        shared.wanted.store(false, Ordering::Release);
        let found = directory.directory();
        let mut routing = Routing {
            supported: found.supported,
            message: found.message.clone(),
            nodes: Vec::with_capacity(found.nodes.len()),
        };
        for summary in &found.nodes {
            let Some(node) = directory.node(&summary.name) else {
                continue;
            };
            routing.nodes.push(read_node(&node, summary.is_self));
            // Published as each node is read, so one unplugged device
            // cannot hold up the rest of the panel.
            attribute_sources(&mut routing);
            publish(shared, &routing);
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
        }
        attribute_sources(&mut routing);
        publish(shared, &routing);

        let deadline = std::time::Instant::now() + POLL;
        while std::time::Instant::now() < deadline {
            if shared.stop.load(Ordering::Acquire) || shared.wanted.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn publish(shared: &Arc<Shared>, routing: &Routing) {
    *shared
        .routing
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = routing.clone();
}

/// Reads one node into the shape the panel renders.
fn read_node(node: &DiscoveredNode, is_self: bool) -> NodeView {
    let mut view = NodeView {
        key: node.name.clone(),
        label: node.name.clone(),
        endpoint: node.endpoint(),
        is_self,
        reachable: false,
        can_be_routed: false,
        note: None,
        detail: None,
        devices: Vec::new(),
    };

    let client = match node.client_with_timeout(NODE_TIMEOUT) {
        Ok(client) => client,
        Err(error) => {
            view.note = Some(format!("{error} {}", error.what_to_do()));
            view.detail = Some(error.detail()).filter(|d| !d.is_empty());
            return view;
        }
    };
    if let Ok(label) = client.node_label() {
        view.label = label;
    }
    let client = client.called(&view.label);

    let (devices, senders, receivers) =
        match (client.devices(), client.senders(), client.receivers()) {
            (Ok(devices), Ok(senders), Ok(receivers)) => (devices, senders, receivers),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                view.note = Some(format!("{error} {}", error.what_to_do()));
                view.detail = Some(error.detail()).filter(|d| !d.is_empty());
                return view;
            }
        };
    view.reachable = true;

    // What every receiver here is listening to, read once so a source can
    // be matched to it below.
    let mut listening: Vec<(String, Option<Destination>, bool)> = Vec::new();
    for receiver in &receivers {
        match client.receiver_active(receiver) {
            Ok(state) => listening.push((receiver.id.clone(), state.listening_to, state.enabled)),
            Err(_) => listening.push((receiver.id.clone(), None, false)),
        }
    }

    for device in &devices {
        let can_route = device.connection_api(&view.label);
        view.can_be_routed |= can_route.is_ok();
        let refusal = can_route.err();

        let sources = senders
            .iter()
            .filter(|sender| sender.device_id == device.id)
            .map(|sender| {
                let format = client.stream_format(sender);
                let (name, also_called) = listing_name(&sender.label, &sender.description);
                SourceView {
                    id: sender.id.clone(),
                    name,
                    also_called,
                    essence: sender.essence.to_string(),
                    format: format.as_ref().ok().map(|f| f.label()),
                    destination: format
                        .as_ref()
                        .ok()
                        .and_then(|f| f.destination.as_ref())
                        .map(ToString::to_string),
                    // A sender with nothing plugged into it is the normal
                    // state of an idle bench, so it is described rather
                    // than reported as a failure.
                    note: format.err().map(|error| error.to_string()),
                }
            })
            .collect();

        let destinations = receivers
            .iter()
            .filter(|receiver| receiver.device_id == device.id)
            .map(|receiver| {
                let state = listening.iter().find(|(id, _, _)| id == &receiver.id);
                let listening_to = state.and_then(|(_, destination, _)| destination.clone());
                let (name, also_called) = listing_name(&receiver.label, &receiver.description);
                DestinationView {
                    id: receiver.id.clone(),
                    name,
                    also_called,
                    essence: receiver.essence.to_string(),
                    receiving: state.is_some_and(|(_, _, enabled)| *enabled),
                    listening_to: listening_to.as_ref().map(ToString::to_string),
                    source: None,
                    note: refusal
                        .as_ref()
                        .map(|error| format!("{error} {}", error.what_to_do())),
                }
            })
            .collect();

        view.devices.push(DeviceView {
            id: device.id.clone(),
            name: device.display_name().to_string(),
            sources,
            destinations,
        });
    }

    // In the order a person reads them, not the order the box happened to
    // list them in — the bench converter answers SDI 3, SDI 1, SDI 2, and
    // an operator scanning a column for "SDI 2" should not have to. The
    // same rule `video_senders` has followed since M2-08.
    view.devices.sort_by(|a, b| a.name.cmp(&b.name));
    for device in &mut view.devices {
        device
            .sources
            .sort_by(|a, b| (&a.name, &a.also_called).cmp(&(&b.name, &b.also_called)));
        device
            .destinations
            .sort_by(|a, b| (&a.name, &a.also_called).cmp(&(&b.name, &b.also_called)));
    }

    if view.devices.is_empty() {
        view.note = Some(format!(
            "{} is answering but lists nothing to route.",
            view.label
        ));
    }
    view
}

/// Fills in "which sender is sending there" across the whole list.
///
/// Deliberately done over every node at once rather than per node: the
/// case the sprint exists for is a sender on node A feeding a receiver on
/// node B, and a match that only looked within one node would show that
/// route as coming from nowhere.
pub fn attribute_sources(routing: &mut Routing) {
    let mut senders: Vec<(String, String)> = Vec::new();
    for node in &routing.nodes {
        for device in &node.devices {
            for source in &device.sources {
                if let Some(destination) = &source.destination {
                    senders.push((
                        destination.clone(),
                        format!("{} on {}", source.name, node.label),
                    ));
                }
            }
        }
    }
    for node in &mut routing.nodes {
        for device in &mut node.devices {
            for destination in &mut device.destinations {
                let Some(listening_to) = &destination.listening_to else {
                    continue;
                };
                destination.source = senders
                    .iter()
                    .find(|(sending_to, _)| sending_to == listening_to)
                    .map(|(_, name)| name.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    use lunalux_nmos::discovery::ApiVersion;

    /// A whole NMOS node on loopback: IS-04 read side, IS-05 connection
    /// management, and a manifest at the address its senders publish.
    ///
    /// Two of these are what the cross-node test needs, and standing them
    /// up costs a thread each — which is why this is a unit test rather
    /// than something that waits for a bench day. What it cannot fake is
    /// the *discovery*, so the tests build a `DiscoveredNode` by hand,
    /// exactly as the browser would have.
    struct FakeNode {
        port: u16,
        running: Arc<AtomicBool>,
        state: Arc<Mutex<FakeState>>,
    }

    #[derive(Default)]
    struct FakeState {
        /// This node's own senders: (id, name, sending, group, port).
        senders: Vec<(String, String, bool, String, u16)>,
        /// Its receivers: (id, name).
        receivers: Vec<(String, String)>,
        /// What each receiver ended up listening to, by id.
        routed: Vec<(String, bool, Option<String>)>,
        /// Whether this node publishes a connection API at all. False is
        /// LunaLux's own shape until M6-04.
        routable: bool,
        label: String,
    }

    const DEVICE: &str = "device-0";

    impl FakeNode {
        fn start(label: &str, state: FakeState) -> FakeNode {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let state = Arc::new(Mutex::new(FakeState {
                label: label.to_string(),
                ..state
            }));
            let running = Arc::new(AtomicBool::new(true));
            let thread_running = Arc::clone(&running);
            let thread_state = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if !thread_running.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(mut stream) = stream else { continue };
                    let mut buf = [0u8; 8192];
                    let Ok(n) = stream.read(&mut buf) else {
                        continue;
                    };
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut head = request.split_whitespace();
                    let method = head.next().unwrap_or_default().to_string();
                    let path = head.next().unwrap_or("/").to_string();
                    let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
                    let (status, kind, answer) = respond(&method, &path, body, port, &thread_state);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {kind}\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        )
                        .as_bytes(),
                    );
                }
            });
            FakeNode {
                port,
                running,
                state,
            }
        }

        /// What the browser would have handed the controller for this node.
        fn discovered(&self, name: &str) -> DiscoveredNode {
            DiscoveredNode {
                name: name.to_string(),
                fullname: format!("{name}._nmos-node._tcp.local."),
                host: "127.0.0.1".into(),
                port: self.port,
                api_versions: vec![ApiVersion::new(1, 3)],
                api_proto: "http".into(),
                api_auth: false,
                counters: None,
                interface_indices: vec![1],
                changes: 0,
            }
        }

        fn client(&self, label: &str) -> NmosClient<TcpTransport> {
            self.discovered(label)
                .client_with_timeout(Duration::from_secs(5))
                .unwrap()
                .called(label)
        }

        fn routed(&self, receiver: &str) -> (bool, Option<String>) {
            let state = self.state.lock().unwrap();
            state
                .routed
                .iter()
                .find(|(id, _, _)| id == receiver)
                .map(|(_, on, group)| (*on, group.clone()))
                .unwrap_or((false, None))
        }
    }

    impl Drop for FakeNode {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            let _ = TcpStream::connect(("127.0.0.1", self.port));
        }
    }

    fn sdp_for(group: &str, port: u16) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=fake\r\nt=0 0\r\n\
             m=video {port} RTP/AVP 96\r\nc=IN IP4 {group}/64\r\n\
             a=rtpmap:96 raw/90000\r\n\
             a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
             exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
             a=mediaclk:direct=0\r\n"
        )
    }

    fn respond(
        method: &str,
        path: &str,
        body: &str,
        port: u16,
        state: &Arc<Mutex<FakeState>>,
    ) -> (u16, &'static str, String) {
        let json = "application/json";
        if path.ends_with("/self") {
            let label = state.lock().unwrap().label.clone();
            return (200, json, format!(r#"{{"label":"{label}"}}"#));
        }
        if path.ends_with("/devices") {
            let controls = if state.lock().unwrap().routable {
                format!(
                    r#"[{{"type":"urn:x-nmos:control:sr-ctrl/v1.1",
                         "href":"http://127.0.0.1:{port}/x-nmos/connection/v1.1",
                         "authorization":false}}]"#
                )
            } else {
                "[]".to_string()
            };
            return (
                200,
                json,
                format!(r#"[{{"id":"{DEVICE}","label":"Box","controls":{controls}}}]"#),
            );
        }
        if path.ends_with("/senders") {
            let listed = state
                .lock()
                .unwrap()
                .senders
                .iter()
                .map(|(id, name, _, _, _)| {
                    format!(
                        r#"{{"id":"{id}","description":"{name}","label":"{name}",
                             "device_id":"{DEVICE}",
                             "manifest_href":"http://127.0.0.1:{port}/x-manifest/{id}.sdp"}}"#
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            return (200, json, format!("[{listed}]"));
        }
        if path.ends_with("/receivers") {
            let listed = state
                .lock()
                .unwrap()
                .receivers
                .iter()
                .map(|(id, name)| {
                    format!(
                        r#"{{"id":"{id}","description":"{name}","label":"{name}",
                             "device_id":"{DEVICE}"}}"#
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            return (200, json, format!("[{listed}]"));
        }
        // The transport file, served only where the sender said it is.
        if let Some(id) = path
            .strip_prefix("/x-manifest/")
            .and_then(|rest| rest.strip_suffix(".sdp"))
        {
            let state = state.lock().unwrap();
            return match state
                .senders
                .iter()
                .find(|(sender, _, sending, _, _)| sender == id && *sending)
            {
                Some((_, _, _, group, port)) => (200, "application/sdp", sdp_for(group, *port)),
                None => (404, json, r#"{"code":404}"#.to_string()),
            };
        }
        if let Some(rest) = path.strip_prefix("/x-nmos/connection/v1.1/single/senders/") {
            let id = rest.split('/').next().unwrap_or_default();
            let sending = state
                .lock()
                .unwrap()
                .senders
                .iter()
                .any(|(sender, _, on, _, _)| sender == id && *on);
            return (
                200,
                json,
                format!(r#"{{"master_enable":{sending},"transport_params":[{{}}]}}"#),
            );
        }
        if let Some(rest) = path.strip_prefix("/x-nmos/connection/v1.1/single/receivers/") {
            let id = rest.split('/').next().unwrap_or_default().to_string();
            if method == "PATCH" {
                let parsed: serde_json::Value =
                    serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                let enable = parsed
                    .get("master_enable")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let group = parsed
                    .get("transport_file")
                    .and_then(|file| file.get("data"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|sdp| {
                        let parsed = lunalux_sdp::parse(sdp).ok()?;
                        lunalux_nmos::StreamFormat::from_sdp(sdp, &parsed.description)?
                            .destination
                            .map(|destination| destination.to_string())
                    });
                let mut state = state.lock().unwrap();
                state.routed.retain(|(routed, _, _)| routed != &id);
                let group = if enable {
                    group
                } else {
                    // Disconnecting leaves the params alone; only the
                    // enable moves. Same as the bench converter.
                    None
                };
                state.routed.push((id, enable, group));
                return (200, json, "{}".to_string());
            }
            let state = state.lock().unwrap();
            let (on, group) = state
                .routed
                .iter()
                .find(|(routed, _, _)| routed == &id)
                .map(|(_, on, group)| (*on, group.clone()))
                .unwrap_or((false, None));
            let (ip, port) = match group.as_deref().and_then(|g| g.split_once(':')) {
                Some((ip, port)) => (format!("\"{ip}\""), port.to_string()),
                None => ("null".to_string(), "\"auto\"".to_string()),
            };
            return (
                200,
                json,
                format!(
                    r#"{{"master_enable":{on},"transport_params":[
                        {{"multicast_ip":{ip},"destination_port":{port}}}]}}"#
                ),
            );
        }
        (200, json, "{}".to_string())
    }

    fn a_sender(id: &str, name: &str, sending: bool, group: &str, port: u16) -> FakeState {
        FakeState {
            senders: vec![(id.into(), name.into(), sending, group.into(), port)],
            routable: true,
            ..Default::default()
        }
    }

    /// The case the sprint exists for: a sender on node A onto a receiver
    /// on node B, with nothing typed — both ends are ids the panel read out
    /// of the list, and the address of the stream came from the sender's
    /// own manifest.
    #[test]
    fn a_sender_on_one_node_is_patched_onto_a_receiver_on_another() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );

        let message = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
        )
        .expect("the patch must go through");

        assert!(
            message.starts_with("Patched Demo on Pattern Mac to SDI 1 on Converter."),
            "{message}"
        );
        assert!(message.contains("239.20.20.1:6000"), "{message}");
        assert_eq!(b.routed("r1"), (true, Some("239.20.20.1:6000".into())));

        // And back off again, confirmed from the device rather than assumed.
        let message = unpatch_on(("Converter", &b.client("Converter")), "r1").unwrap();
        assert_eq!(message, "Unpatched SDI 1 on Converter.");
        assert!(!b.routed("r1").0);
    }

    /// M4-06's failure in its NMOS-native form: patching onto a sender that
    /// is switched off leaves a receiver locked to an empty group. The
    /// sender is asked first, and nothing is sent when the answer is no.
    #[test]
    fn a_sender_that_is_not_sending_is_refused_before_anything_is_patched() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", false, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Converter",
            FakeState {
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let error = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Converter", &b.client("Converter")),
            "r1",
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Demo on Pattern Mac is not sending anything. Start it, then patch it."
        );
        assert_eq!(b.routed("r1"), (false, None));
    }

    /// A node that publishes no connection API — LunaLux's own, until
    /// M6-04 — is refused by name rather than PATCHed at a guessed URL.
    #[test]
    fn a_node_that_cannot_be_routed_to_says_so_naming_itself() {
        let a = FakeNode::start(
            "Pattern Mac",
            a_sender("s1", "Demo", true, "239.20.20.1", 6000),
        );
        let b = FakeNode::start(
            "Bench Mac",
            FakeState {
                receivers: vec![("r1".into(), "Viewer".into())],
                routable: false,
                ..Default::default()
            },
        );
        let error = patch_between(
            ("Pattern Mac", &a.client("Pattern Mac")),
            "s1",
            ("Bench Mac", &b.client("Bench Mac")),
            "r1",
        )
        .unwrap_err();
        assert!(error.starts_with("Bench Mac: "), "{error}");
        assert!(error.contains("cannot be patched from here"), "{error}");
        assert_eq!(b.routed("r1"), (false, None));
    }

    /// The panel's own view of a node, read the way the page renders it.
    #[test]
    fn a_node_reads_as_its_own_label_with_its_resources_under_it() {
        let node = FakeNode::start(
            "2110 IP Video Converter",
            FakeState {
                senders: vec![(
                    "s1".into(),
                    "SDI 1".into(),
                    true,
                    "239.10.10.1".into(),
                    5004,
                )],
                receivers: vec![("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let view = read_node(&node.discovered("bmd_nmos_10-0-0-2"), false);

        // The name in the list is the node's own, not the one mDNS spells
        // it with — one of those is a name, the other is an address.
        assert_eq!(view.key, "bmd_nmos_10-0-0-2");
        assert_eq!(view.label, "2110 IP Video Converter");
        assert!(view.reachable && view.can_be_routed);
        assert_eq!(view.devices.len(), 1);
        assert_eq!(view.devices[0].sources[0].name, "SDI 1");
        assert_eq!(
            view.devices[0].sources[0].format.as_deref(),
            Some("1920x1080p60"),
            "the format comes from the sender's own transport file"
        );
        assert_eq!(
            view.devices[0].sources[0].destination.as_deref(),
            Some("239.10.10.1:5004")
        );
        assert!(!view.devices[0].destinations[0].receiving);
    }

    /// The bench converter answers its devices in the order SDI 3, SDI 1,
    /// SDI 2, and its senders in no order at all. An operator scanning a
    /// column for "SDI 2" should not have to hunt for it.
    #[test]
    fn a_nodes_resources_are_listed_in_the_order_a_person_reads_them() {
        let node = FakeNode::start(
            "Converter",
            FakeState {
                senders: vec![
                    (
                        "s3".into(),
                        "SDI 3".into(),
                        true,
                        "239.10.10.3".into(),
                        5006,
                    ),
                    (
                        "s1".into(),
                        "SDI 1".into(),
                        true,
                        "239.10.10.1".into(),
                        5004,
                    ),
                    (
                        "s2".into(),
                        "SDI 2".into(),
                        true,
                        "239.10.10.2".into(),
                        5005,
                    ),
                ],
                receivers: vec![("r2".into(), "SDI 2".into()), ("r1".into(), "SDI 1".into())],
                routable: true,
                ..Default::default()
            },
        );
        let view = read_node(&node.discovered("box"), false);
        let names: Vec<&str> = view.devices[0]
            .sources
            .iter()
            .map(|source| source.name.as_str())
            .collect();
        assert_eq!(names, ["SDI 1", "SDI 2", "SDI 3"]);
        let names: Vec<&str> = view.devices[0]
            .destinations
            .iter()
            .map(|destination| destination.name.as_str())
            .collect();
        assert_eq!(names, ["SDI 1", "SDI 2"]);
    }

    /// Every naming split the two devices on this bench actually use.
    #[test]
    fn a_resource_is_listed_by_whichever_name_says_more() {
        // The converter's senders: the description is the label plus the
        // essence, so it is the whole name and there is no second line.
        assert_eq!(
            listing_name("SDI 1", "SDI 1/Audio"),
            ("SDI 1/Audio".to_string(), None)
        );
        assert_eq!(listing_name("SDI 1", "SDI 1"), ("SDI 1".to_string(), None));
        // Our own node: two different facts, neither inside the other.
        assert_eq!(
            listing_name(
                "LunaLux Demo — colour bars",
                "LunaLux pattern sender on 239.21.10.1"
            ),
            (
                "LunaLux Demo — colour bars".to_string(),
                Some("LunaLux pattern sender on 239.21.10.1".to_string())
            )
        );
        // A device that gives only one name is listed by the one it gave.
        assert_eq!(
            listing_name("", "SDI 1/Audio"),
            ("SDI 1/Audio".to_string(), None)
        );
        assert_eq!(listing_name("SDI 1", ""), ("SDI 1".to_string(), None));
        assert_eq!(listing_name("  ", ""), ("unnamed".to_string(), None));
    }

    /// A node with an empty list is shown, not hidden. Ours has no
    /// receivers until M6-04 and an operator who cannot see their own
    /// machine in a controller has no way to tell that from a fault.
    #[test]
    fn a_node_with_nothing_on_it_is_still_listed_honestly() {
        let node = FakeNode::start(
            "LunaLux (10.0.0.100)",
            FakeState {
                routable: false,
                ..Default::default()
            },
        );
        let view = read_node(&node.discovered("LunaLux"), true);
        assert!(view.is_self);
        assert!(view.reachable);
        assert!(!view.can_be_routed);
        assert_eq!(view.devices.len(), 1);
        assert!(view.devices[0].sources.is_empty());
        assert!(view.devices[0].destinations.is_empty());
    }

    /// A node that has gone off the network is listed with a sentence
    /// about it, never dropped and never a bare address.
    #[test]
    fn an_unreachable_node_keeps_its_place_in_the_list_with_a_reason() {
        let unreachable = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let node = DiscoveredNode {
            name: "gone".into(),
            fullname: "gone._nmos-node._tcp.local.".into(),
            host: "127.0.0.1".into(),
            port: unreachable,
            api_versions: vec![ApiVersion::new(1, 3)],
            api_proto: "http".into(),
            api_auth: false,
            counters: None,
            interface_indices: vec![1],
            changes: 0,
        };
        let view = read_node(&node, false);
        assert!(!view.reachable);
        let note = view.note.expect("an unreachable node says why");
        assert!(note.contains("powered on"), "{note}");
    }

    /// Cross-node attribution: a receiver on B showing the sender on A that
    /// is feeding it. Matching only within a node would show the route the
    /// sprint exists for as coming from nowhere.
    #[test]
    fn a_route_across_two_nodes_is_named_by_the_sender_feeding_it() {
        let mut routing = Routing {
            supported: true,
            message: None,
            nodes: vec![
                NodeView {
                    key: "a".into(),
                    label: "Pattern Mac".into(),
                    endpoint: "a:7811".into(),
                    is_self: true,
                    reachable: true,
                    can_be_routed: false,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "LunaLux".into(),
                        sources: vec![SourceView {
                            id: "s1".into(),
                            name: "Demo".into(),
                            also_called: None,
                            essence: "video".into(),
                            format: Some("1920x1080p60".into()),
                            destination: Some("239.20.20.1:6000".into()),
                            note: None,
                        }],
                        destinations: Vec::new(),
                    }],
                },
                NodeView {
                    key: "b".into(),
                    label: "Converter".into(),
                    endpoint: "b:8090".into(),
                    is_self: false,
                    reachable: true,
                    can_be_routed: true,
                    note: None,
                    detail: None,
                    devices: vec![DeviceView {
                        id: "d".into(),
                        name: "SDI 1".into(),
                        sources: Vec::new(),
                        destinations: vec![DestinationView {
                            id: "r1".into(),
                            name: "SDI 1".into(),
                            also_called: None,
                            essence: "video".into(),
                            receiving: true,
                            listening_to: Some("239.20.20.1:6000".into()),
                            source: None,
                            note: None,
                        }],
                    }],
                },
            ],
        };
        attribute_sources(&mut routing);
        assert_eq!(
            routing.nodes[1].devices[0].destinations[0]
                .source
                .as_deref(),
            Some("Demo on Pattern Mac")
        );
    }
}
