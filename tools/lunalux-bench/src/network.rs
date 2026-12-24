//! One network of LunaLux engines, one Settings page (N-12, ADR 0033 §3–4).
//!
//! The owner, at the bench on 2026-09-26: *"having to jump between all
//! these lunalux nodes is really inconvenient. Any of these settings pages
//! should be able to be explored over the lunalux network."* So every
//! engine's Settings lists every other engine it can find, and opens any of
//! them through itself.
//!
//! # No second protocol
//!
//! Each engine already serves its page and its `/api`. This adds three
//! small things around them and nothing between them:
//!
//! - **A door** ([`admit`]). The page's server listens on loopback, as it
//!   always has, and — when the machine has an NMOS link — on that link's
//!   address too, at the same port. A request through the door must carry
//!   the **site token** (`X-LunaLux-Token`, or `Authorization: Bearer`),
//!   the one secret an operator sets on every machine of a site. No token
//!   set means no other machine gets in, and it is told so in a sentence.
//!   The node service stays loopback-only (ADR 0020 §4): the door refuses
//!   its prefix.
//! - **A way to be found** ([`settings_service`]). The engine lists its
//!   door in its IS-04 node's `services` as [`SETTINGS_SERVICE`], so the
//!   discovery every engine already runs — DNS-SD, and the registry's query
//!   API when there is one — finds every engine without a new announcement.
//! - **A proxy** (`/machines/<key>/…` in `server.rs`). The browser only
//!   ever talks to its own engine on loopback; that engine forwards to the
//!   other one with the token. The page uses relative URLs, so the same
//!   page, served under `/machines/<key>/`, is that machine's page and
//!   drives that machine's API. An engine forwards to its own walls and
//!   Viewer the same way (`/apps/<port>/…`), which is how another machine
//!   reaches a wall whose page listens on loopback.
//!
//! # What each engine says about itself
//!
//! `GET /api/v1/engine` ([`engine_json`]): version, PTP, on-air, its own
//! node's senders and receivers as its own controller sees them, its walls
//! and Viewer, and its utilization document. The Machines page is that
//! document for every engine found, one row each.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunalux_nmos_node::NodeService;
use serde_json::{json, Value};

use crate::app::App;
use crate::connections::{NodeView, Routing};

/// The `type` an engine's Settings door is listed under in its IS-04
/// node's `services`.
pub const SETTINGS_SERVICE: &str = "urn:x-lunalux:service:settings/v1";

/// The header a request through the door carries the site token in.
/// `Authorization: Bearer <token>` is accepted too, for a script.
pub const TOKEN_HEADER: &str = "X-LunaLux-Token";

/// How often every engine is asked what it is doing. The page polls the
/// list at about this cadence; an engine answers from memory.
const POLL: Duration = Duration::from_secs(3);

/// How often each node's `services` (and the registry's node list) are
/// read again. A node's services change when it restarts, not by the
/// second.
const SERVICES_EVERY: Duration = Duration::from_secs(15);

/// How patient one engine is allowed to be. Same reasoning as discovery's
/// peek: a machine that has gone away costs a second of a background
/// thread, never a page request.
const TIMEOUT: Duration = Duration::from_millis(1500);

/// How patient a request forwarded for the page is. Longer: a Save or an
/// Apply on the far machine can take a few seconds, and the operator is
/// waiting on that button either way.
pub const PROXY_TIMEOUT: Duration = Duration::from_secs(20);

/// Where this machine's walls may be serving their pages (MV-10): saved
/// walls from 7820 up, walls opened from the command line from 7840.
const WALL_PORTS: std::ops::RangeInclusive<u16> = 7820..=7859;

/// How patient a look at one of this machine's own app ports is. Loopback:
/// a closed port refuses at once, a live one answers in microseconds.
const LOCAL_TIMEOUT: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------- the door

/// This engine's Settings door as its node's `services` lists it —
/// `None` when `host` is not reachable from the network (loopback), which
/// is also when no door is opened.
pub fn settings_service(host: &str, port: u16) -> Option<NodeService> {
    crate::advertise::is_reachable_from_the_network(host).then(|| NodeService {
        href: format!("http://{host}:{port}/"),
        kind: SETTINGS_SERVICE.to_string(),
    })
}

/// The token a request presented, from [`TOKEN_HEADER`] or
/// `Authorization: Bearer`.
pub fn presented_token<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<String> {
    for (name, value) in headers {
        if name.eq_ignore_ascii_case(TOKEN_HEADER) {
            return Some(value.trim().to_string());
        }
        if name.eq_ignore_ascii_case("Authorization") {
            if let Some(token) = value.trim().strip_prefix("Bearer ") {
                return Some(token.trim().to_string());
            }
        }
    }
    None
}

/// Whether a request through the door may come in: `Err((status, why))`
/// when not. `configured` is this machine's site token (empty: none set).
pub fn admit(configured: &str, presented: Option<&str>) -> Result<(), (u16, String)> {
    if configured.is_empty() {
        return Err((
            403,
            "This machine has no site token set, so other machines cannot open its Settings.\n\
             Set one on its own Settings page, under Machines."
                .to_string(),
        ));
    }
    match presented {
        None | Some("") => Err((
            401,
            "Other machines need the site token to open this machine's Settings.".to_string(),
        )),
        Some(token) if same(token.as_bytes(), configured.as_bytes()) => Ok(()),
        Some(_) => Err((
            401,
            "This machine has a different site token.\n\
             Set the same one on every machine."
                .to_string(),
        )),
    }
}

/// Compares two secrets in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The token an operator's entry stores, or why it cannot be one: empty
/// (none), or one lowercase word of at least eight printable characters.
///
/// N-25: a token is said on a headset and typed on machines that share no
/// clipboard, so it is one word and case does not matter when it is
/// typed — the edges are trimmed and it is lowercased here, the same as
/// the page does before it sends it. A token stored before this rule is
/// still compared as stored ([`admit`]); only setting one goes through
/// here.
pub fn site_token_to_store(entered: &str) -> Result<String, String> {
    let token = entered.trim();
    if token.is_empty() {
        return Ok(String::new());
    }
    if token.chars().any(char::is_whitespace) {
        return Err("A site token is one word, with no spaces.".to_string());
    }
    if token.chars().count() < 8 {
        return Err("A site token needs at least 8 characters.".to_string());
    }
    if !token.chars().all(|c| c.is_ascii_graphic()) {
        return Err("A site token is letters, digits and punctuation, with no spaces.".to_string());
    }
    Ok(token.to_ascii_lowercase())
}

// ------------------------------------------------------------ HTTP client

/// One answer from another engine or app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

/// One HTTP/1.1 request, `Connection: close`, read to the end.
///
/// Small on purpose, like `lunalux_nmos::TcpTransport`, which cannot carry
/// a header of the caller's or a binary answer (a snapshot PNG): the
/// proxy needs both. `target` is the path and query.
#[allow(clippy::too_many_arguments)]
pub fn request(
    host: &str,
    port: u16,
    method: &str,
    target: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: &[u8],
    timeout: Duration,
) -> Result<Reply, String> {
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("{host} does not resolve: {e}"))?
        .next()
        .ok_or_else(|| format!("{host} does not resolve"))?;
    let mut stream = TcpStream::connect_timeout(&address, timeout).map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            format!("{host}:{port} is not answering")
        }
        _ => format!("{host}:{port} refused the connection ({e})"),
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut head = format!(
        "{method} {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        head.push_str(&format!("{TOKEN_HEADER}: {token}\r\n"));
    }
    if let Some(content_type) = content_type {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|e| format!("{host}:{port} stopped listening ({e})"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("{host}:{port} did not finish answering ({e})"))?;
    parse_reply(&raw).ok_or_else(|| format!("{host}:{port} answered in something other than HTTP"))
}

fn parse_reply(raw: &[u8]) -> Option<Reply> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let mut content_type = None;
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("Content-Type") {
            content_type = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        } else if name.eq_ignore_ascii_case("Content-Length") {
            length = value.parse::<usize>().ok();
        }
    }
    let rest = &raw[split + 4..];
    let body = if chunked {
        dechunk(rest)?
    } else {
        match length {
            Some(n) => rest.get(..n)?.to_vec(),
            None => rest.to_vec(),
        }
    };
    Some(Reply {
        status,
        content_type,
        body,
    })
}

fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = rest.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

/// `http://host:port/` → `(host, port)`.
fn host_and_port(href: &str) -> Option<(String, u16)> {
    let rest = href.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

// -------------------------------------------------- this machine's apps

/// A wall or LunaLux Viewer running on this machine, found at its page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalApp {
    /// `wall` or `viewer`.
    pub kind: &'static str,
    pub name: String,
    /// Its page and API, on loopback.
    pub port: u16,
}

impl LocalApp {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "name": self.name,
            "port": self.port,
            // Relative to this engine's page: through its own door.
            "page": format!("apps/{}/", self.port),
        })
    }
}

/// Every wall and Viewer answering on this machine's loopback, by asking
/// each port they may be on for the document it serves (MV-10, V-06).
fn find_local_apps(viewer_port: u16) -> Vec<LocalApp> {
    let mut apps = Vec::new();
    let ask = |port: u16, path: &str| -> Option<Value> {
        let reply = request(
            "127.0.0.1",
            port,
            "GET",
            path,
            None,
            None,
            &[],
            LOCAL_TIMEOUT,
        )
        .ok()?;
        (reply.status == 200).then(|| reply.json()).flatten()
    };
    if let Some(viewer) = ask(viewer_port, "/api/v1/viewer") {
        apps.push(LocalApp {
            kind: "viewer",
            name: viewer["name"]
                .as_str()
                .unwrap_or("LunaLux Viewer")
                .to_string(),
            port: viewer_port,
        });
    }
    for port in WALL_PORTS {
        if let Some(wall) = ask(port, "/api/v1/wall") {
            apps.push(LocalApp {
                kind: "wall",
                name: wall["wall"]["name"]
                    .as_str()
                    .unwrap_or("Multiview")
                    .to_string(),
                port,
            });
        }
    }
    apps
}

// ------------------------------------------------------ the engine document

/// What this engine says about itself at `GET /api/v1/engine`.
pub fn engine_json(app: &App, apps: &[LocalApp]) -> Value {
    let config = app.config();
    let on_air = app.on_air();
    let routing = app.routing();
    let node = routing.nodes.iter().find(|node| node.is_self);
    let ptp = app
        .node_service()
        .respond("GET", "/node-service/v1/ptp", None);
    json!({
        "machine": crate::node::tab_name(&config),
        "label": app.machine_label(),
        // N-28: the address a list shows beside the machine's name — the
        // NMOS link's, as its node publishes it.
        "address": crate::node::host(&config),
        "version": crate::VERSION,
        // MV-14: a machine with no desktop, whose walls are its outputs.
        "headless": crate::launcher::headless(),
        "node_id": own_node_id(app),
        "ptp": (ptp.status == 200).then_some(ptp.body),
        "on_air": { "sending": on_air.sending, "receiving": on_air.receiving },
        "senders": node.map(senders_json).unwrap_or_default(),
        "receivers": node.map(receivers_json).unwrap_or_default(),
        "apps": apps.iter().map(LocalApp::to_json).collect::<Vec<_>>(),
        // What is attached to this engine's node service — OBS, walls,
        // Viewer — and how many nodes each holds. OBS keeps its own UI
        // (ADR 0033); this is where it shows on the network.
        // Each says which build it is (N-18): `version` its own, `library`
        // the LunaLux Library it linked — `null` from an app that did not
        // say, which Machines reads as "unknown".
        "attached": app.node_service().attachments().iter().map(|a| json!({
            "app": a.app,
            "instance": a.instance,
            "nodes": a.resources.len(),
            "version": a.version,
            "library": a.library,
        })).collect::<Vec<_>>(),
        "utilization": app.node_service().utilization(),
        "site_token_set": !config.bench.site_token.is_empty(),
        // TR-08 / ADR 0035 decision 6: this machine's media interface's
        // own link MTU, read fresh on every request — `null` when no
        // interface is configured or its MTU cannot be read. Machines
        // (N-12) shows it per row; it is also what decision 4's receiver
        // cap is derived from.
        "media_interface_mtu": app.media_interface_mtu(),
        // LX-16: where this machine's receive work runs. Machines shows it
        // in the row's Load cell; `null` off Linux.
        "receive_cpus": app.receive_cpus().as_ref().map(receive_cpus_json),
    })
}

/// What `lunalux-receive-cpus` sets a media NIC's receive ring to (LX-17):
/// keep equal to the script's `RING_DEFAULT`.
const RECEIVE_RING_INSTALLED: u32 = 2048;

/// LX-16: a machine's receive CPUs as `/api/v1/engine` says them — kernel
/// CPU lists (`0-1,8-9`), what decided the readers' (`auto`,
/// `not_pinned`, `configured`, `off`), and one line for the operator when
/// readers can share a CPU with the network's receive work.
pub(crate) fn receive_cpus_json(cpus: &lunalux_net::ReceiveCpus) -> Value {
    use lunalux_net::ReaderCpusFrom;
    let from = match cpus.readers_from {
        ReaderCpusFrom::Auto => "auto",
        ReaderCpusFrom::NotPinned => "not_pinned",
        ReaderCpusFrom::Configured => "configured",
        ReaderCpusFrom::Off => "off",
    };
    // Only when the interrupts were read and are everywhere: a virtual
    // interface with none to read is not a fault.
    let warning = (cpus.readers_from == ReaderCpusFrom::NotPinned && !cpus.interrupts.is_empty())
        .then_some(
            "Network receive work runs on every CPU here.\n\
             A receiver can share a CPU with it and lose packets.\n\
             Installing LunaLux again gives it CPUs of its own.",
        );
    // LX-17: a ring shorter than the installer sets, on a card that could
    // take it: the card drops when its softirq CPU is held up a moment.
    let ring_warning = cpus
        .ring
        .filter(|ring| {
            *ring < RECEIVE_RING_INSTALLED && cpus.ring_max.is_some_and(|max| *ring < max)
        })
        .map(|ring| {
            format!(
                "The network card's receive ring is {ring}.\n\
                 A short pause on its CPU can lose packets.\n\
                 Installing LunaLux again deepens it."
            )
        });
    json!({
        "interrupts": lunalux_net::cpu_list(&cpus.interrupts),
        "readers": lunalux_net::cpu_list(&cpus.readers),
        "cpus": cpus.online.len(),
        "from": from,
        "warning": warning,
        "ring": cpus.ring,
        "ring_max": cpus.ring_max,
        "ring_warning": ring_warning,
    })
}

/// This machine's NMOS node id, as its own Node API says it — the key
/// every other engine's list names this one by.
pub fn own_node_id(app: &App) -> String {
    let resource = app.node().read("/x-nmos/node/v1.3/self");
    serde_json::from_str::<Value>(&resource.body)
        .ok()
        .and_then(|self_resource| self_resource["id"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn senders_json(node: &NodeView) -> Vec<Value> {
    node.devices
        .iter()
        .flat_map(|device| &device.sources)
        .map(|source| {
            json!({
                "id": source.id,
                "name": source.name,
                "essence": source.essence,
                "destination": source.destination,
                "sending": source.sending,
                "media_type": source.media_type,
                // N-20: what it is — the other engines' Connections read
                // this rather than guessing from a name.
                "kind": source.kind.as_str(),
                // ADR 0035: whether it sends large packets.
                "large_packets": crate::connections::is_large(source.max_udp),
            })
        })
        .collect()
}

fn receivers_json(node: &NodeView) -> Vec<Value> {
    node.devices
        .iter()
        .flat_map(|device| &device.destinations)
        .map(|destination| {
            json!({
                "id": destination.id,
                "name": destination.name,
                "essence": destination.essence,
                "receiving": destination.receiving,
                "listening_to": destination.listening_to,
                "source": destination.source,
                "signal": destination.signal,
                "broken": destination.broken,
            })
        })
        .collect()
}

// ------------------------------------------------------------ the machines

/// One LunaLux engine on the network, as the Machines page shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    /// Its NMOS node id — what `/machines/<key>/` names it by.
    pub key: String,
    pub label: String,
    /// Its door, as its node lists it.
    pub href: String,
    /// The name DNS-SD found its node under, when it did — the key the
    /// Connections list uses for the same node.
    pub nmos_name: Option<String>,
    /// `dns-sd`, `registry`, or both.
    pub found_by: Vec<&'static str>,
    pub is_self: bool,
    /// What it said at `/api/v1/engine`, the last time it answered.
    pub engine: Option<Value>,
    /// Why it did not answer the last time, in a sentence.
    pub problem: Option<String>,
    pub checked_at_unix_ms: u64,
}

impl Machine {
    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "label": self.label,
            // N-28: the address the Machines row shows beside its name —
            // its door's, which is its NMOS link.
            "address": host_and_port(&self.href).map(|(host, _)| host),
            "href": self.href,
            "nmos_name": self.nmos_name,
            "found_by": self.found_by,
            "is_self": self.is_self,
            "engine": self.engine,
            "problem": self.problem,
            "checked_at_unix_ms": self.checked_at_unix_ms,
        })
    }
}

/// A node found listing a Settings door.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    node_id: String,
    label: String,
    href: String,
    nmos_name: Option<String>,
    found_by: &'static str,
}

/// The engines in a node resource's `services`, or in a registry's list of
/// them: `(node id, label, href)` for each that lists a door.
fn settings_doors(nodes: &[Value]) -> Vec<(String, String, String)> {
    nodes
        .iter()
        .filter_map(|node| {
            let href = node["services"]
                .as_array()?
                .iter()
                .find(|service| service["type"] == SETTINGS_SERVICE)?["href"]
                .as_str()?
                .to_string();
            Some((
                node["id"].as_str()?.to_string(),
                node["label"].as_str().unwrap_or_default().to_string(),
                href,
            ))
        })
        .collect()
}

#[derive(Debug, Default)]
struct Shared {
    machines: Mutex<Vec<Machine>>,
    apps: Mutex<Vec<LocalApp>>,
    stop: AtomicBool,
}

/// The live list of engines on this network, kept by a worker.
#[derive(Debug)]
pub struct Machines {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Machines {
    /// Starts looking. Weak so the worker never keeps the App alive.
    pub fn start(app: Weak<App>) -> Machines {
        let shared = Arc::new(Shared::default());
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("bench-machines".into())
                .spawn(move || run(&shared, &app))
                .ok()
        };
        Machines { shared, thread }
    }

    /// A list that is not looked for: exactly `machines` and `apps`, for a
    /// test (or an embedder) that stands engines up by hand.
    pub fn fixed(machines: Vec<Machine>, apps: Vec<LocalApp>) -> Machines {
        let shared = Arc::new(Shared::default());
        *shared
            .machines
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = machines;
        *shared.apps.lock().unwrap_or_else(PoisonError::into_inner) = apps;
        Machines {
            shared,
            thread: None,
        }
    }

    /// Every other engine found, as last asked.
    pub fn machines(&self) -> Vec<Machine> {
        self.shared
            .machines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The engine `key` names, for the proxy.
    pub fn machine(&self, key: &str) -> Option<Machine> {
        self.machines().into_iter().find(|m| m.key == key)
    }

    /// This machine's walls and Viewer, as last found.
    pub fn local_apps(&self) -> Vec<LocalApp> {
        self.shared
            .apps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Machines {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Arc<Shared>, app: &Weak<App>) {
    // Each candidate's last reading of `services`, by where it came from.
    let mut doors: HashMap<String, (Instant, Vec<Candidate>)> = HashMap::new();
    while !shared.stop.load(Ordering::Relaxed) {
        let Some(app) = app.upgrade() else {
            return;
        };
        let viewer_port = crate::viewer_app::page_port(&app.config_path());
        let apps = find_local_apps(viewer_port);
        *shared.apps.lock().unwrap_or_else(PoisonError::into_inner) = apps;

        let token = app.config().bench.site_token;
        let own_id = own_node_id(&app);
        let candidates = find_candidates(&app, &mut doors);
        drop(app);

        let machines = ask_each(candidates, &own_id, &token);
        *shared
            .machines
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = machines;

        let until = Instant::now() + POLL;
        while Instant::now() < until && !shared.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Every node listing a Settings door: each DNS-SD node's own `services`,
/// and the registry's node list when this machine is on one. Re-read every
/// [`SERVICES_EVERY`]; merged by node id.
fn find_candidates(
    app: &App,
    doors: &mut HashMap<String, (Instant, Vec<Candidate>)>,
) -> Vec<Candidate> {
    let now = Instant::now();
    let stale = |doors: &HashMap<String, (Instant, Vec<Candidate>)>, key: &str| {
        doors
            .get(key)
            .is_none_or(|(at, _)| now.duration_since(*at) >= SERVICES_EVERY)
    };
    let mut live = Vec::new();
    for node in app.discovered_nodes() {
        let key = format!("dns-sd:{}", node.name);
        live.push(key.clone());
        if !stale(doors, &key) {
            continue;
        }
        let host = node
            .address
            .map(|a| a.to_string())
            .unwrap_or_else(|| node.host.clone());
        let version = node
            .api_versions
            .iter()
            .max()
            .map_or("v1.3".to_string(), |v| v.to_string());
        let found = request(
            &host,
            node.port,
            "GET",
            &format!("/x-nmos/node/{version}/self"),
            None,
            None,
            &[],
            TIMEOUT,
        )
        .ok()
        .and_then(|reply| reply.json())
        .map(|resource| {
            settings_doors(&[resource])
                .into_iter()
                .map(|(node_id, label, href)| Candidate {
                    node_id,
                    label,
                    href,
                    nmos_name: Some(node.name.clone()),
                    found_by: "dns-sd",
                })
                .collect()
        })
        .unwrap_or_default();
        doors.insert(key, (now, found));
    }
    if let Some(registry) = app.registration_status().active {
        let key = format!("registry:{}", registry.endpoint());
        live.push(key.clone());
        if stale(doors, &key) {
            let found = request(
                &registry.host,
                registry.port,
                "GET",
                "/x-nmos/query/v1.3/nodes?paging.limit=1000",
                None,
                None,
                &[],
                TIMEOUT,
            )
            .ok()
            .and_then(|reply| reply.json())
            .and_then(|list| list.as_array().cloned())
            .map(|nodes| {
                settings_doors(&nodes)
                    .into_iter()
                    .map(|(node_id, label, href)| Candidate {
                        node_id,
                        label,
                        href,
                        nmos_name: None,
                        found_by: "registry",
                    })
                    .collect()
            })
            .unwrap_or_default();
            doors.insert(key, (now, found));
        }
    }
    doors.retain(|key, _| live.contains(key));
    let mut all: Vec<Candidate> = doors.values().flat_map(|(_, c)| c.clone()).collect();
    all.sort_by(|a, b| a.node_id.cmp(&b.node_id).then(a.found_by.cmp(b.found_by)));
    all
}

/// Asks every engine (but this one) for its `/api/v1/engine`, in parallel,
/// and folds the answers into the list.
fn ask_each(candidates: Vec<Candidate>, own_id: &str, token: &str) -> Vec<Machine> {
    let mut machines: Vec<Machine> = Vec::new();
    for candidate in candidates {
        if let Some(machine) = machines.iter_mut().find(|m| m.key == candidate.node_id) {
            if !machine.found_by.contains(&candidate.found_by) {
                machine.found_by.push(candidate.found_by);
            }
            if machine.nmos_name.is_none() {
                machine.nmos_name = candidate.nmos_name;
            }
            continue;
        }
        machines.push(Machine {
            is_self: candidate.node_id == own_id,
            key: candidate.node_id,
            label: candidate.label,
            href: candidate.href,
            nmos_name: candidate.nmos_name,
            found_by: vec![candidate.found_by],
            engine: None,
            problem: None,
            checked_at_unix_ms: 0,
        });
    }
    std::thread::scope(|scope| {
        for machine in machines.iter_mut().filter(|m| !m.is_self) {
            scope.spawn(move || ask(machine, token));
        }
    });
    machines.sort_by(|a, b| b.is_self.cmp(&a.is_self).then(a.label.cmp(&b.label)));
    machines
}

fn ask(machine: &mut Machine, token: &str) {
    machine.checked_at_unix_ms = crate::clock::unix_ms();
    if token.is_empty() {
        machine.problem = Some(
            "Set the site token on this machine to open the others.\n\
             Use the same token on every machine."
                .to_string(),
        );
        return;
    }
    let Some((host, port)) = host_and_port(&machine.href) else {
        machine.problem = Some(format!(
            "It lists its Settings as {}, which is not an address.",
            machine.href
        ));
        return;
    };
    match request(
        &host,
        port,
        "GET",
        "/api/v1/engine",
        Some(token),
        None,
        &[],
        TIMEOUT,
    ) {
        Ok(reply) if reply.status == 200 => match reply.json() {
            Some(engine) => {
                if let Some(label) = engine["label"].as_str() {
                    machine.label = label.to_string();
                }
                machine.engine = Some(engine);
                machine.problem = None;
            }
            None => machine.problem = Some("It answered with something unreadable.".to_string()),
        },
        Ok(reply) => {
            machine.problem = Some(
                reply
                    .json()
                    .and_then(|v| v["error"].as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("It answered {}.", reply.status)),
            );
        }
        Err(why) => machine.problem = Some(format!("Not answering: {why}.")),
    }
}

// ------------------------------------------------------------ groups in use

/// One sender on the network and where it sends (N-12, N-29).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnNetwork {
    /// Its destination, port and all.
    pub group: std::net::SocketAddrV4,
    /// The node it is on, as the network names it.
    pub node: String,
    /// Its own label.
    pub sender: String,
    pub essence: String,
    /// Whether it says it is sending; `None` when it cannot say.
    pub sending: Option<bool>,
    /// Whether its node is a LunaLux engine.
    pub lunalux: bool,
    pub large_packets: bool,
}

impl OnNetwork {
    /// What a person calls it: `studio-mac · Pattern 1`, `BMD Unit A · SDI 1`.
    pub fn name(&self) -> String {
        crate::connections::called(&self.node, &self.sender)
    }

    /// The source it belongs to: a sender and its own `/Audio` are one
    /// source, on one group (ADR 0037 §3), the way a converter's
    /// `SDI 1/Audio` is `SDI 1`'s.
    fn source(&self) -> (String, String) {
        (self.node.clone(), source_of(&self.name()))
    }
}

/// `studio-mac · Pattern 1/Audio` → `studio-mac · pattern 1`.
fn source_of(name: &str) -> String {
    name.split('/').next().unwrap_or(name).trim().to_lowercase()
}

/// Every sender on this network with a destination it said: every node
/// the Connections list sees — this machine's own (read live), every other
/// LunaLux engine's, and every other IS-04 device's (the converters) — and
/// every engine found only on the registry, by its own document. A sender
/// that is off still has its group: a controller can switch it on at any
/// moment (P-08).
///
/// `machines` says which nodes are LunaLux engines; a node whose device is
/// called "LunaLux" is one too (an engine older than N-12 lists no
/// Settings door).
pub fn senders_on_network(routing: &Routing, machines: &[Machine]) -> Vec<OnNetwork> {
    let mut found: Vec<OnNetwork> = Vec::new();
    for node in &routing.nodes {
        let lunalux = node.is_self
            || machines
                .iter()
                .any(|m| m.nmos_name.as_deref() == Some(node.key.as_str()))
            || node.devices.iter().any(|d| d.name == "LunaLux");
        for source in node.devices.iter().flat_map(|d| &d.sources) {
            let Some(group) = source.destination.as_deref().and_then(|g| g.parse().ok()) else {
                continue;
            };
            found.push(OnNetwork {
                group,
                node: node.label.clone(),
                sender: source.name.clone(),
                essence: source.essence.clone(),
                sending: source.sending,
                lunalux,
                large_packets: crate::connections::is_large(source.max_udp),
            });
        }
    }
    // An engine found only on the registry is not in the Connections list;
    // its own word for its senders is.
    for machine in machines.iter().filter(|m| {
        !m.is_self
            && m.nmos_name
                .as_deref()
                .is_none_or(|name| !routing.nodes.iter().any(|n| n.key == name))
    }) {
        let Some(senders) = machine
            .engine
            .as_ref()
            .and_then(|e| e["senders"].as_array())
        else {
            continue;
        };
        for sender in senders {
            let Some(group) = sender["destination"].as_str().and_then(|g| g.parse().ok()) else {
                continue;
            };
            found.push(OnNetwork {
                group,
                node: machine.label.clone(),
                sender: sender["name"].as_str().unwrap_or_default().to_string(),
                essence: sender["essence"].as_str().unwrap_or_default().to_string(),
                sending: sender["sending"].as_bool(),
                lunalux: true,
                large_packets: sender["large_packets"].as_bool().unwrap_or(false),
            });
        }
    }
    found
}

/// Every multicast group on the network, by node, with the shared ones
/// marked (N-12, UI-05), and the site's reserved groups listed as in use
/// (ADR 0037).
///
/// **Shared** means two different senders on one group — any port of it,
/// sending or not (ADR 0037 §4, N-29). A group is one source: a sender's
/// own sound beside it is not a second. Bench day 3: prawnstar and
/// the-brain both on `239.21.10.1` and `.2`, and nothing was red, because
/// a sender that said it was off did not count. Now every sender has a
/// group of its own, chosen and checked, so two on one is always worth a
/// red line — even while one is off, because a controller can switch it
/// on.
pub fn groups_in_use(
    senders: Vec<OnNetwork>,
    reserved: &[lunalux_config::GroupSpan],
) -> Vec<Value> {
    let mut rows = senders;
    rows.sort_by(|a, b| {
        (u32::from(*a.group.ip()), a.group.port())
            .cmp(&(u32::from(*b.group.ip()), b.group.port()))
            .then(a.node.cmp(&b.node))
            .then(a.sender.cmp(&b.sender))
    });
    let mut listed: Vec<Value> = rows
        .iter()
        .map(|row| {
            let shared = rows
                .iter()
                .any(|other| other.group.ip() == row.group.ip() && other.source() != row.source());
            json!({
                "group": row.group.to_string(),
                "node": row.node,
                "sender": row.sender,
                "essence": row.essence,
                "sending": row.sending,
                "lunalux": row.lunalux,
                // N-20: a large-packet sender, marked in Groups in use.
                "large_packets": row.large_packets,
                "shared": shared || reserved.iter().any(|span| span.contains(*row.group.ip())),
            })
        })
        .collect();
    // ADR 0037: what the site keeps for senders that do not advertise.
    for span in reserved {
        let shared = rows.iter().any(|row| span.contains(*row.group.ip()));
        listed.push(json!({
            "group": span.to_string(),
            "node": "Reserved",
            "sender": "Settings → Sending",
            "essence": "",
            "sending": null,
            "lunalux": true,
            "large_packets": false,
            "reserved": true,
            "shared": shared,
        }));
    }
    listed
}

/// The other sources already on `group` — any port of it — for the sender
/// called `asking` (ADR 0037, N-29): each named once (a picture and its
/// `/Audio` are one source), `asking`'s own left out.
pub fn holders_of(senders: &[OnNetwork], group: std::net::Ipv4Addr, asking: &str) -> Vec<String> {
    let mine = source_of(asking);
    let mut names: Vec<String> = senders
        .iter()
        .filter(|sender| *sender.group.ip() == group)
        .filter(|sender| source_of(&sender.name()) != mine && source_of(&sender.sender) != mine)
        .map(|sender| {
            let name = sender.name();
            name.split('/').next().unwrap_or(&name).trim().to_string()
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    /// LX-16: the-brain pinned (interrupts on two cores, readers on the
    /// rest), and the-brain before (a queue's interrupt on every CPU).
    #[test]
    fn receive_cpus_say_where_the_interrupts_and_readers_are() {
        use lunalux_net::{ReaderCpusFrom, ReceiveCpus};
        let all: Vec<u32> = (0..16).collect();
        let pinned = super::receive_cpus_json(&ReceiveCpus {
            online: all.clone(),
            interrupts: vec![0, 1, 8, 9],
            readers: vec![2, 3, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15],
            readers_from: ReaderCpusFrom::Auto,
            ring: Some(4096),
            ring_max: Some(8192),
        });
        assert_eq!(pinned["ring"], 4096);
        assert!(pinned["ring_warning"].is_null());
        assert_eq!(pinned["interrupts"], "0-1,8-9");
        assert_eq!(pinned["readers"], "2-7,10-15");
        assert_eq!(pinned["from"], "auto");
        assert_eq!(pinned["cpus"], 16);
        assert!(pinned["warning"].is_null());

        let spread = super::receive_cpus_json(&ReceiveCpus {
            online: all.clone(),
            interrupts: all.clone(),
            readers: all.clone(),
            readers_from: ReaderCpusFrom::NotPinned,
            ring: Some(512),
            ring_max: Some(8192),
        });
        // LX-17: the X540's 512 out of the box, where it allows 8,192.
        assert!(spread["ring_warning"]
            .as_str()
            .unwrap()
            .contains("receive ring is 512"));
        assert_eq!(spread["from"], "not_pinned");
        assert!(spread["warning"]
            .as_str()
            .unwrap()
            .contains("Installing LunaLux again"));

        // Nothing to read (no device under the interface): no warning.
        let unknown = super::receive_cpus_json(&ReceiveCpus {
            online: all.clone(),
            interrupts: Vec::new(),
            readers: all,
            readers_from: ReaderCpusFrom::NotPinned,
            ring: None,
            ring_max: None,
        });
        assert!(unknown["warning"].is_null());
        assert!(unknown["ring_warning"].is_null());
        // A card whose largest ring is what it has: nothing to deepen.
        let small = super::receive_cpus_json(&ReceiveCpus {
            online: (0..4).collect(),
            interrupts: vec![0],
            readers: vec![1, 2, 3],
            readers_from: ReaderCpusFrom::Auto,
            ring: Some(256),
            ring_max: Some(256),
        });
        assert!(small["ring_warning"].is_null());
    }

    use super::*;
    use crate::connections::{DeviceView, SourceView};

    #[test]
    fn the_door_needs_a_token_set_here_and_the_same_one_presented() {
        let (status, why) = admit("", Some("anything")).unwrap_err();
        assert_eq!(status, 403);
        assert!(why.contains("no site token set"), "{why}");

        assert_eq!(admit("studio-b-7f3a", None).unwrap_err().0, 401);
        let (status, why) = admit("studio-b-7f3a", Some("studio-b-0000")).unwrap_err();
        assert_eq!(status, 401);
        assert!(why.contains("different site token"), "{why}");
        assert_eq!(admit("studio-b-7f3a", Some("studio-b-7f3a")), Ok(()));
        assert_eq!(
            admit("studio-b-7f3a", Some("studio-b-7f3")).unwrap_err().0,
            401
        );
    }

    #[test]
    fn the_token_is_read_from_its_header_or_a_bearer_authorization() {
        assert_eq!(
            presented_token([("x-lunalux-token", " abc12345 ")]),
            Some("abc12345".into())
        );
        assert_eq!(
            presented_token([("Authorization", "Bearer abc12345")]),
            Some("abc12345".into())
        );
        assert_eq!(presented_token([("Authorization", "Basic xyz")]), None);
        assert_eq!(presented_token([("Host", "x")]), None);
    }

    #[test]
    fn a_token_is_one_lowercase_word_of_eight_characters_or_none() {
        assert_eq!(site_token_to_store(""), Ok(String::new()));
        assert_eq!(site_token_to_store("   "), Ok(String::new()));
        assert!(site_token_to_store("short").is_err());
        assert!(site_token_to_store("café-mocha").is_err());
        assert_eq!(
            site_token_to_store("brave fox"),
            Err("A site token is one word, with no spaces.".to_string())
        );
        assert_eq!(
            site_token_to_store("studio-b-7f3a"),
            Ok("studio-b-7f3a".to_string())
        );
        // Trimmed and lowercased, the same as the page sends it.
        assert_eq!(
            site_token_to_store("  QuietOtter \n"),
            Ok("quietotter".to_string())
        );
        // N-12's tokens are hex: already one lowercase word, unchanged.
        assert_eq!(
            site_token_to_store("3fa9c01b7d2e44a8b6c5e0f1"),
            Ok("3fa9c01b7d2e44a8b6c5e0f1".to_string())
        );
    }

    #[test]
    fn a_token_stored_before_the_rule_is_still_compared_as_stored() {
        // A mixed-case token saved before N-25 is never rewritten: the door
        // compares what is stored, so every machine that has it agrees.
        assert_eq!(admit("Studio-B-7F3A", Some("Studio-B-7F3A")), Ok(()));
    }

    #[test]
    fn only_a_machine_reachable_from_the_network_lists_a_door() {
        assert_eq!(settings_service("127.0.0.1", 7810), None);
        let service = settings_service("10.0.0.99", 7810).expect("a door");
        assert_eq!(service.href, "http://10.0.0.99:7810/");
        assert_eq!(service.kind, SETTINGS_SERVICE);
    }

    #[test]
    fn engines_are_the_nodes_that_list_a_settings_door() {
        let nodes = vec![
            json!({"id": "n1", "label": "lab-brat", "services": [
                {"type": "urn:x-nmos:service:other", "href": "http://x/"},
                {"type": SETTINGS_SERVICE, "href": "http://10.0.0.99:7810/"}]}),
            json!({"id": "n2", "label": "BMD converter", "services": []}),
            json!({"id": "n3", "label": "no services"}),
        ];
        assert_eq!(
            settings_doors(&nodes),
            vec![(
                "n1".to_string(),
                "lab-brat".to_string(),
                "http://10.0.0.99:7810/".to_string()
            )]
        );
        assert_eq!(
            host_and_port("http://10.0.0.99:7810/"),
            Some(("10.0.0.99".into(), 7810))
        );
    }

    #[test]
    fn a_reply_is_read_by_length_or_in_chunks() {
        let plain =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let reply = parse_reply(plain).unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.content_type.as_deref(), Some("application/json"));
        assert_eq!(reply.body, b"{}");

        let chunked =
            b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nnot\r\n6\r\n found\r\n0\r\n\r\n";
        let reply = parse_reply(chunked).unwrap();
        assert_eq!(reply.status, 404);
        assert_eq!(reply.body, b"not found");
    }

    fn source(name: &str, destination: Option<&str>) -> SourceView {
        SourceView {
            id: name.into(),
            name: name.into(),
            also_called: None,
            essence: "video".into(),
            format: None,
            destination: destination.map(str::to_string),
            note: None,
            media_type: None,
            sending: Some(true),
            signal_in: Some(true),
            received_by: Vec::new(),
            kind: crate::connections::SourceKind::ThirdParty,
            max_udp: None,
        }
    }

    fn node(key: &str, label: &str, is_self: bool, sources: Vec<SourceView>) -> NodeView {
        NodeView {
            key: key.into(),
            label: label.into(),
            endpoint: String::new(),
            is_self,
            reachable: true,
            can_be_routed: true,
            note: None,
            detail: None,
            devices: vec![DeviceView {
                id: "d".into(),
                name: "d".into(),
                sources,
                destinations: Vec::new(),
            }],
        }
    }

    /// The owner: "the lunalux network view must show ALL multicast source
    /// groups by node, all in one place … to prevent us from patching over
    /// something important." Converters' IS-04 senders included, LunaLux
    /// nodes told apart, a group two senders share marked — and since N-29
    /// (ADR 0037 §4) marked whether or not they are sending: bench day 3's
    /// two machines on the same two groups showed nothing red.
    #[test]
    fn groups_in_use_lists_every_senders_group_by_node_and_marks_the_shared_ones() {
        let mut idle = source("Pattern 2", Some("239.21.10.2:5004"));
        idle.sending = Some(false);
        // A row's own sound beside it on its group is one source, not two.
        let sound = source("prawnstar · Pattern 1/Audio", Some("239.21.10.1:5006"));
        // An engine older than N-12 lists no Settings door; its device's
        // name still says it is LunaLux.
        let mut older = node(
            "old-mac",
            "the-brain",
            false,
            vec![idle.clone(), source("Pattern 3", Some("239.21.10.3:5004"))],
        );
        older.devices[0].name = "LunaLux".into();
        let routing = Routing {
            nodes: vec![
                older,
                node(
                    "prawnstar",
                    "prawnstar",
                    true,
                    vec![
                        source("prawnstar · Pattern 1", Some("239.21.10.1:5004")),
                        sound,
                        idle,
                    ],
                ),
                node(
                    "lab-brat",
                    "lab-brat",
                    false,
                    vec![source("Wall out", Some("239.21.99.1:5004"))],
                ),
                node(
                    "bmd",
                    "BMD Converter",
                    false,
                    vec![
                        // Another port of prawnstar's Pattern 1 group: the
                        // same group, so the same clash.
                        source("SDI 1", Some("239.21.10.1:5010")),
                        source("SDI 2", None),
                    ],
                ),
            ],
            ..Routing::default()
        };
        let machines = vec![Machine {
            key: "n-lab".into(),
            label: "lab-brat".into(),
            href: "http://10.0.0.99:7810/".into(),
            nmos_name: Some("lab-brat".into()),
            found_by: vec!["dns-sd"],
            is_self: false,
            engine: None,
            problem: None,
            checked_at_unix_ms: 0,
        }];
        let reserved = lunalux_config::parse_reserved_list("239.21.99.0/24, 239.30.0.1").unwrap();
        let rows = groups_in_use(senders_on_network(&routing, &machines), &reserved);
        let summary: Vec<(String, String, bool, bool)> = rows
            .iter()
            .map(|r| {
                (
                    r["group"].as_str().unwrap().to_string(),
                    r["node"].as_str().unwrap().to_string(),
                    r["lunalux"].as_bool().unwrap(),
                    r["shared"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("239.21.10.1:5004".into(), "prawnstar".into(), true, true),
                ("239.21.10.1:5006".into(), "prawnstar".into(), true, true),
                (
                    "239.21.10.1:5010".into(),
                    "BMD Converter".into(),
                    false,
                    true
                ),
                // Two machines' rows on one group: red, even while off.
                ("239.21.10.2:5004".into(), "prawnstar".into(), true, true),
                ("239.21.10.2:5004".into(), "the-brain".into(), true, true),
                ("239.21.10.3:5004".into(), "the-brain".into(), true, false),
                // On a reserved group: the site said something else is there.
                ("239.21.99.1:5004".into(), "lab-brat".into(), true, true),
                (
                    "239.21.99.0-239.21.99.255".into(),
                    "Reserved".into(),
                    true,
                    true
                ),
                ("239.30.0.1".into(), "Reserved".into(), true, false),
            ]
        );

        // Who has a group, for the sender asking: any port of it, its own
        // source left out.
        let senders = senders_on_network(&routing, &machines);
        assert_eq!(
            holders_of(
                &senders,
                "239.21.10.1".parse().unwrap(),
                "prawnstar · Pattern 1"
            ),
            vec!["BMD Converter · SDI 1".to_string()]
        );
        assert_eq!(
            holders_of(
                &senders,
                "239.21.10.1".parse().unwrap(),
                "prawnstar · Pattern 3"
            ),
            vec![
                "BMD Converter · SDI 1".to_string(),
                "prawnstar · Pattern 1".to_string(),
            ]
        );
        assert_eq!(
            holders_of(
                &senders,
                "239.21.10.3".parse().unwrap(),
                "prawnstar · Pattern 3"
            ),
            vec!["the-brain · Pattern 3".to_string()],
            "another machine's row of the same name is another source"
        );
        assert!(holders_of(&senders, "239.21.10.9".parse().unwrap(), "x").is_empty());
    }
}
