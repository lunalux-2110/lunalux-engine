//! Hosting a registry on this machine, for a plant that has none.
//!
//! **ADR 0021**, situation 2: *"sometimes we run the registry, sometimes
//! someone else does."* `lunalux-nmos-registry` is the registry — a crate
//! that knows nothing about Bench, exactly as the node crate does not — so
//! everything in this file is the *hosting*: an HTTP server, a DNS-SD
//! advertisement, and the few facts only this process knows.
//!
//! # This is off unless somebody switched it on
//!
//! A registry is infrastructure. A bench that started one by default would
//! put a second registry on every plant that already has one, which is the
//! opposite of ADR 0021's point — so it runs only when `--registry-port`
//! names a port, and says so when it does.
//!
//! The Settings file has no switch for it yet and this deliberately did
//! not invent one: `interfaces/configuration.md` is STABLE and says
//! nothing about hosting a registry. The flag delivers the whole feature
//! without writing a contract nobody ratified; N-05's SESSION-NOTES
//! proposes the settings half.
//!
//! # Where it listens, and where it does not
//!
//! The **NMOS link** ([`crate::node::nmos_link`]) and nowhere else, like
//! the node next to it (ADR 0020 §4). A registry answers an
//! unauthenticated POST that puts resources in front of every controller
//! on the network, and interface binding is LunaLux's whole security model
//! at this stage. It never binds `0.0.0.0`, and a machine set up for
//! loopback is not advertised.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_nmos::dnssd::{self, DnsSdError, InterfaceIndex, Registration, Txt};
use lunalux_nmos_registry::{ApiRequest, Registry};
use tiny_http::{Header, Response, Server};

/// A registry serves a heartbeat from every node on the network every few
/// seconds, plus whatever controllers are reading it. Four threads is
/// more than a plant this size needs and cheap enough not to think about.
const WORKERS: usize = 4;

/// How often the advertiser looks at whether it has been asked to stop,
/// and takes anything the mDNS daemon has to say.
const TICK: Duration = Duration::from_millis(250);

/// How often garbage is collected while nothing is asking.
///
/// Answering any request collects first, so this is not what makes the
/// APIs truthful — it is what makes the **browser view** tick down on its
/// own, and what makes a node's disappearance visible to a person who is
/// watching rather than only to a controller that polls.
const SWEEP: Duration = Duration::from_millis(500);

/// Serves the Registration and Query APIs until the process stops, and
/// reports the address it is actually on.
///
/// Actually, rather than as asked: a caller may hand in port 0 and let the
/// kernel choose, and everything downstream — the sentence an operator
/// reads, the DNS-SD advertisement — has to name the port a node will
/// really find.
pub fn serve(registry: Arc<Registry>, addr: SocketAddr) -> Result<SocketAddr, String> {
    let server = Arc::new(
        Server::http(addr).map_err(|e| format!("cannot serve the NMOS registry on {addr}: {e}"))?,
    );
    let bound = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| format!("the NMOS registry did not bind an IP address on {addr}"))?;
    for _ in 0..WORKERS {
        let server = Arc::clone(&server);
        let registry = Arc::clone(&registry);
        std::thread::Builder::new()
            .name("bench-nmos-registry".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    answer(&registry, request);
                }
            })
            .map_err(|e| format!("cannot start a thread for the NMOS registry: {e}"))?;
    }

    let sweeping = Arc::clone(&registry);
    std::thread::Builder::new()
        .name("bench-nmos-registry-gc".into())
        .spawn(move || loop {
            std::thread::sleep(SWEEP);
            for node in sweeping.collect_garbage() {
                lunalux_log::say!(
                    "lunalux-bench: node {node} stopped heartbeating and has been removed from \
                     the registry with everything it registered"
                );
            }
        })
        .map_err(|e| format!("cannot start the registry's collector: {e}"))?;
    Ok(bound)
}

/// Hands one request to the registry and writes back what it answered.
fn answer(registry: &Arc<Registry>, mut request: tiny_http::Request) {
    // Read the body first: a registration carries the whole point of the
    // request in it, and tiny_http will not hand it over once the response
    // has gone out.
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);

    // IS-04 paging links are absolute URLs, so the registry has to be told
    // the authority the client reached it by. Taking it from the request
    // rather than from the configuration is what makes the links work for
    // a controller that found us by hostname and for one that typed the
    // address.
    let host = request
        .headers()
        .iter()
        .find(|header| header.field.equiv("Host"))
        .map(|header| header.value.as_str().to_string())
        .unwrap_or_else(|| {
            request
                .remote_addr()
                .map(|a| a.to_string())
                .unwrap_or_default()
        });

    let answer = registry.respond(&ApiRequest {
        method: request.method().as_str(),
        url: request.url(),
        body: Some(&body),
        host: &host,
    });

    let mut response = Response::from_string(answer.body).with_status_code(answer.status);
    for (name, value) in &answer.headers {
        match Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            Ok(header) => response.add_header(header),
            // Unreachable with the headers the crate produces, and not
            // worth failing a response over if it ever were.
            Err(()) => continue,
        }
    }
    let _ = request.respond(response);
}

/// This machine's registry, on the network, for as long as this value
/// lives.
///
/// **Three advertisements, not two.** IS-04 v1.3 renamed the registration
/// service type from `_nmos-registration._tcp` to `_nmos-register._tcp`,
/// so a v1.3 node and a v1.2 node browse for different names for the same
/// thing. Advertising only the new one makes this registry invisible to
/// every node written before v1.3 — which is most of the ones in a plant
/// that has no registry, the exact situation this exists for. Both are
/// published, plus `_nmos-query._tcp` for controllers.
#[derive(Debug)]
pub struct Advertisement {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Advertisement {
    /// Advertises `registry` at `port`, on `interface` and nowhere else.
    pub fn start(
        registry: &Registry,
        port: u16,
        interface: InterfaceIndex,
    ) -> Result<Advertisement, DnsSdError> {
        let label = registry.config().label.clone();
        let mut txt = Txt::new();
        for (key, value) in registry.txt_records() {
            txt.set(key, &value);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let (ready, started) = mpsc::channel();
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("bench-nmos-registry-advertise".into())
                .spawn(move || run(&label, port, &txt, interface, &stop, &ready))
                .map_err(|e| DnsSdError::Failed {
                    call: "thread::spawn",
                    code: 0,
                    detail: e.to_string(),
                })?
        };
        match started.recv() {
            Ok(Ok(())) => Ok(Advertisement {
                stop,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(DnsSdError::Failed {
                call: "DNSServiceRegister",
                code: 0,
                detail: "the advertising thread stopped before it registered".to_string(),
            }),
        }
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The service types this registry is published under, newest name first.
fn service_types() -> [&'static str; 3] {
    [
        lunalux_nmos_registry::REGISTRATION_SERVICE,
        lunalux_nmos_registry::LEGACY_REGISTRATION_SERVICE,
        lunalux_nmos_registry::QUERY_SERVICE,
    ]
}

fn run(
    label: &str,
    port: u16,
    txt: &Txt,
    interface: InterfaceIndex,
    stop: &Arc<AtomicBool>,
    ready: &mpsc::Sender<Result<(), DnsSdError>>,
) {
    let mut registrations = Vec::with_capacity(3);
    for service_type in service_types() {
        match Registration::start(label, service_type, port, txt, interface) {
            Ok(registration) => registrations.push(registration),
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        }
    }
    let _ = ready.send(Ok(()));

    // Nothing this advertisement says ever changes — a registry publishes
    // its priority and its API version, and neither moves while it is
    // running — so this loop exists only to take what the daemon has to
    // say and to notice it has been asked to stop.
    while !stop.load(Ordering::Acquire) {
        let fds: Vec<_> = registrations
            .iter()
            .map(lunalux_nmos::dnssd::Registration::fd)
            .collect();
        match dnssd::wait_readable(&fds, TICK) {
            Ok(readable) => {
                for (registration, readable) in registrations.iter_mut().zip(readable) {
                    if readable && registration.read().is_err() {
                        return;
                    }
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_registry::RegistryConfig;

    /// The hosting itself, over a real socket: what the crate answers is
    /// what a client reads, headers and all.
    ///
    /// The `Link` header is the one worth a socket. Its URLs are absolute
    /// and are built from the **`Host` header of the request**, so a
    /// controller that reached this registry by one address is handed
    /// cursors on that address and not on whatever the server thinks it is
    /// called. Nothing below the HTTP layer can prove that.
    #[test]
    fn what_the_registry_answers_is_what_a_client_over_a_socket_reads() {
        let registry = Arc::new(Registry::new(RegistryConfig::default()));
        let bound = serve(Arc::clone(&registry), SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("the registry serves on loopback");

        let listed = fetch(bound, "GET /x-nmos/query/v1.3/nodes");
        assert!(listed.starts_with("HTTP/1.1 200"), "{listed}");
        assert!(
            listed.contains("Access-Control-Allow-Origin: *"),
            "{listed}"
        );
        assert!(
            listed.contains(&format!("<http://{bound}/x-nmos/query/v1.3/nodes?")),
            "the cursors name the address the client used: {listed}"
        );
        assert!(listed.trim_end().ends_with("[]"), "{listed}");

        // …and the browser view is served at the root, for the person who
        // switched the registry on.
        let page = fetch(bound, "GET /");
        assert!(page.contains("text/html"), "{page}");
        assert!(page.contains("No nodes are registered."), "{page}");
    }

    /// One request, one answer, in the smallest HTTP that will do — this
    /// crate has a client for talking to devices and no business growing
    /// one for talking to itself.
    fn fetch(addr: SocketAddr, request_line: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(addr).expect("nothing is listening");
        stream
            .write_all(
                format!("{request_line} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .expect("the request goes out");
        let mut answer = String::new();
        stream
            .read_to_string(&mut answer)
            .expect("an answer comes back");
        answer
    }

    /// The reason there are three of them, asserted where a future
    /// simplification would have to read it.
    #[test]
    fn both_spellings_of_the_registration_service_are_advertised() {
        let types = service_types();
        assert!(types.contains(&"_nmos-register._tcp"), "IS-04 v1.3's name");
        assert!(
            types.contains(&"_nmos-registration._tcp"),
            "what a node older than v1.3 browses for"
        );
        assert!(types.contains(&"_nmos-query._tcp"), "for controllers");
    }

    /// What a node reads before it decides to register here.
    #[test]
    fn the_advertisement_says_what_a_node_needs_to_choose_this_registry() {
        let registry = Registry::new(RegistryConfig::default());
        let records = registry.txt_records();
        let get = |key: &str| {
            records
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
        };
        // Priority is the one that decides anything: IS-04 nodes take the
        // lowest number they can reach, and 100 and above is a passive
        // backup nothing will choose while something else is there.
        let priority: u16 = get("pri")
            .expect("no priority")
            .parse()
            .expect("not a number");
        assert!(
            priority < 100,
            "a registry somebody switched on is not a passive backup"
        );
        assert_eq!(get("api_ver").as_deref(), Some("v1.3"));
        assert_eq!(get("api_proto").as_deref(), Some("http"));
        assert_eq!(get("api_auth").as_deref(), Some("false"));
    }
}
