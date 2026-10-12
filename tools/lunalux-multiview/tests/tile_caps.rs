//! A wall's tiles advertise what they can decode (MV-07).
//!
//! At the 2026-09-26 bench a wall on lab-brat, with PyroWave installed,
//! advertised every tile as `video/raw` alone, so Connections greyed out
//! the PyroWave sender the tile would have decoded. This registers a real
//! wall's tiles through the loopback registration service and reads them
//! back off the node's IS-04 API, which is what a controller's patch gate
//! reads: with a decoder in the wall's codec directory, every tile lists
//! its media type after `video/raw`; with none, `video/raw` alone.
//!
//! # The host
//!
//! A `Service` and a `Node` behind a few threads of loopback HTTP, as in
//! `resend_nmos.rs`. Nothing here is platform-specific: a tile's
//! registration is the same on every machine the wall runs on.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;
use lunalux_view::layout::Layout;

/// The machine the test node is, whose name leads every label (N-28).
const MACHINE: &str = "prawnstar";

// The tool's own module, compiled into this test binary: a binary crate has
// no library target, and copying the module would be testing a copy.
#[path = "../src/tiles.rs"]
#[allow(dead_code)]
mod tiles;

/// The description every tile is registered with starts with this.
const TILE: &str = "A tile of the LunaLux multiviewer";

/// A host: a node, the registration service, and enough HTTP to reach them.
struct Hosted {
    port: u16,
    service: Arc<Service>,
}

impl Hosted {
    fn start() -> Hosted {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: MACHINE.into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        ));
        let service = Arc::new(Service::new(Arc::clone(&node)));
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        let listener = Arc::new(listener);
        // Several, so a parked long poll never starves the rest.
        for _ in 0..6 {
            let listener = Arc::clone(&listener);
            let service = Arc::clone(&service);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    answer(&service, stream);
                }
            });
        }
        Hosted { port, service }
    }

    /// The wall's tiles as the node advertises them: IS-04 receivers.
    fn tiles(&self) -> Vec<Value> {
        let body = self.service.node().read("/x-nmos/node/v1.3/receivers").body;
        serde_json::from_str::<Value>(&body)
            .expect("IS-04 answers JSON")
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|receiver| {
                receiver["description"]
                    .as_str()
                    // A tile's picture; its sound (MV-11) says `/Audio`.
                    .is_some_and(|d| d.starts_with(TILE) && !d.ends_with("/Audio"))
            })
            .collect()
    }
}

fn answer(service: &Arc<Service>, mut stream: TcpStream) {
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
    let response = service.respond(&method, &path, Some(&body));
    let payload = response.body.to_string();
    let out = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: \
         {}\r\n\r\n{payload}",
        response.status,
        payload.len()
    );
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

/// A scratch codec directory, removed when it drops; holding the null
/// codec when `with_decoder`.
static NEXT_CODEC_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct CodecDir(PathBuf);

impl CodecDir {
    fn new(with_decoder: bool) -> Self {
        // A per-process counter as well as the kind: two tests asking for the
        // same kind at once got one directory, and each started by deleting
        // it (TEST-03).
        let dir = std::env::temp_dir().join(format!(
            "lunalux-mv07-{}-{}-{}",
            std::process::id(),
            if with_decoder { "decoder" } else { "empty" },
            NEXT_CODEC_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a codec directory");
        if with_decoder {
            let name = format!(
                "liblunalux_codec_null.{}",
                lunalux_codec_host::PLUGIN_EXTENSION
            );
            std::fs::copy(null_codec(&name), dir.join(&name)).expect("the null codec copies");
        }
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for CodecDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where cargo built the null codec for this run (a dev-dependency, so it
/// always is).
fn null_codec(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("a test executable path");
    let mut dir = exe.parent().expect("deps directory").to_path_buf();
    for _ in 0..3 {
        if dir.join(name).is_file() {
            return dir.join(name);
        }
        let Some(parent) = dir.parent() else { break };
        dir = parent.to_path_buf();
    }
    panic!("{name} was not built beside {}", exe.display());
}

/// Attach a 2×2 wall decoding from `codec_dir`, and the node's view of its
/// four tiles once they are all there.
fn advertised(codec_dir: &Path) -> Vec<Value> {
    let host = Hosted::start();
    let wall = tiles::Wall::new(
        Layout::preset("2x2").expect("a built-in layout"),
        None,
        Some(codec_dir.to_path_buf()),
    );
    let node = tiles::Node::attach(
        wall,
        host.port,
        vec![None; 4],
        Arc::default(),
        Arc::new(lunalux_view::chrome::ChromeState::default()),
        Arc::default(),
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    let found = loop {
        let found = host.tiles();
        if found.len() == 4 || Instant::now() > deadline {
            break found;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(node);
    assert_eq!(found.len(), 4, "every tile of the 2x2 is on the node");
    found
}

#[test]
fn with_a_decoder_installed_every_tile_advertises_its_media_type() {
    let codecs = CodecDir::new(true);
    for tile in advertised(codecs.path()) {
        assert_eq!(
            tile["caps"]["media_types"],
            serde_json::json!(["video/raw", "video/lunalux-null"]),
            "{} must be routable from a sender of any type it decodes",
            tile["label"]
        );
    }
}

#[test]
fn with_no_decoder_every_tile_advertises_uncompressed_alone() {
    let codecs = CodecDir::new(false);
    for tile in advertised(codecs.path()) {
        assert_eq!(
            tile["caps"]["media_types"],
            serde_json::json!(["video/raw"]),
            "{} must not be offered a stream it has no decoder for",
            tile["label"]
        );
    }
}
