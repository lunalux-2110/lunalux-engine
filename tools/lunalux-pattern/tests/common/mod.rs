//! What the pattern's integration tests share: the binary, a settings
//! file that is not there, and a machine's node service hosted on loopback.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP — the
//! shape `lunalux-node-service`'s own `loopback.rs` and the multiviewer's
//! `resend_nmos.rs` use. Bench itself is not started: what is under test is
//! this tool's registration, not Bench's HTTP.

// Each test file uses its own part of this.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

pub fn pattern_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lunalux-pattern")
}

/// A settings file that does not exist, so the run takes the defaults and
/// never this machine's own.
pub fn no_settings_file() -> std::path::PathBuf {
    std::env::temp_dir().join("lunalux-tests-deliberately-absent-settings.toml")
}

pub struct Hosted {
    pub port: u16,
    pub service: Arc<Service>,
    /// What `GET /api/v1/engine` answers, when a test has set one (P-08):
    /// the engine document's `senders`, which a pattern reads to keep out
    /// of groups in use. Unset, the route is a 404, as on a host with no
    /// engine.
    pub engine: Arc<Mutex<Option<Value>>>,
}

impl Hosted {
    pub fn start() -> Hosted {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: "Rack 3 Mac".into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        ));
        let service = Arc::new(Service::new(Arc::clone(&node)));
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let listener = Arc::new(listener);
        let engine: Arc<Mutex<Option<Value>>> = Arc::default();
        for _ in 0..6 {
            let listener = Arc::clone(&listener);
            let service = Arc::clone(&service);
            let engine = Arc::clone(&engine);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    answer(&service, &engine, stream);
                }
            });
        }
        Hosted {
            port,
            service,
            engine,
        }
    }

    /// N-29: the engine's network view, as Bench's would answer it — the
    /// default pool (`239.21.10.1–.254`, port 5004) and `taken`, each a
    /// `(group, who)` on the network. A group is one source, whatever port.
    pub fn set_network(&self, taken: &[(&str, &str)]) {
        self.service.answer_groups(FakeNetwork(
            taken
                .iter()
                .map(|(group, who)| (group.parse().unwrap(), who.to_string()))
                .collect(),
        ));
    }

    /// Answers `GET /api/v1/engine` with `document` from now on.
    pub fn set_engine(&self, document: Value) {
        *self.engine.lock().unwrap() = Some(document);
    }

    pub fn senders(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/senders").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    pub fn sender(&self, label: &str) -> Option<Value> {
        self.senders()
            .into_iter()
            .find(|sender| sender["label"] == label)
    }

    /// The IS-04 format of the flow a sender carries:
    /// `urn:x-nmos:format:video` or `…:audio`.
    pub fn flow_format(&self, sender: &Value) -> String {
        let flow = sender["flow_id"].as_str().expect("a flow_id");
        let body = self
            .service
            .node()
            .read(&format!("/x-nmos/node/v1.3/flows/{flow}"))
            .body;
        serde_json::from_str::<Value>(&body).expect("IS-04 answers JSON")["format"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// What a controller reads at a sender's `manifest_href`.
    pub fn transport_file(&self, sender: &Value) -> String {
        let href = sender["manifest_href"].as_str().expect("a manifest_href");
        let path = &href[href.find("/x-manifest").expect("a manifest path")..];
        self.service.node().read(path).body
    }
}

pub fn answer(service: &Arc<Service>, engine: &Mutex<Option<Value>>, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => return,
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if raw.len() >= split + 4 + length {
            let body = String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string();
            break (head, body);
        }
    };
    let mut start = head.lines().next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let (status, payload) = match (method.as_str(), path.as_str()) {
        ("GET", "/api/v1/engine") => match engine.lock().unwrap().as_ref() {
            Some(document) => (200, document.to_string()),
            None => (404, "{}".to_string()),
        },
        _ => {
            let response = service.respond(&method, &path, Some(&body));
            (response.status, response.body.to_string())
        }
    };
    let out = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nConnection: close\r\n\
         Content-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

pub fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("waited ten seconds for {what}");
}

/// Spawns `command` the way the engine does: from a thread holding TERM,
/// INT and HUP (R-43), which a child inherits. Only this thread's mask
/// changes, and it is put back.
pub fn spawn_with_stops_held(command: &mut Command) -> Child {
    // SAFETY: a set initialised by `sigemptyset` and filled by
    // `sigaddset`; `pthread_sigmask` changes only the calling thread.
    unsafe {
        let mut held: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut held);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut held, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &held, &mut before);
        let child = command.spawn();
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        child.expect("spawn lunalux-pattern")
    }
}

/// [`Hosted::set_network`]'s engine.
struct FakeNetwork(Vec<(std::net::SocketAddrV4, String)>);

impl FakeNetwork {
    fn holders(&self, group: std::net::Ipv4Addr) -> Vec<String> {
        self.0
            .iter()
            .filter(|(taken, _)| *taken.ip() == group)
            .map(|(_, who)| who.clone())
            .collect()
    }
}

impl lunalux_node_service::GroupOracle for FakeNetwork {
    fn suggest(
        &self,
        _for: &str,
        count: usize,
    ) -> Result<lunalux_node_service::GroupSuggestion, String> {
        let pool = lunalux_config::MulticastRange::default();
        Ok(lunalux_node_service::GroupSuggestion {
            groups: pool
                .groups()
                .filter(|group| self.holders(*group).is_empty())
                .take(count)
                .map(|group| std::net::SocketAddrV4::new(group, pool.port))
                .collect(),
            pool: pool.describe(),
        })
    }

    fn check(&self, group: std::net::SocketAddrV4, _for: &str) -> lunalux_node_service::GroupCheck {
        lunalux_node_service::GroupCheck {
            group,
            in_use_by: self.holders(*group.ip()),
            reserved: None,
            unchecked: None,
        }
    }
}
