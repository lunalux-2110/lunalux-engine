//! Telling the network this machine is here.
//!
//! M6-02 built the Node API and deliberately left it unannounced: it had
//! no mDNS to announce with. This is the other half — a DNS-SD
//! registration for `_nmos-node._tcp` carrying the node's port, the API
//! versions it serves, and the `ver_*` counters
//! ([`lunalux_nmos_node::Node::counters`]) that let a controller notice a
//! change without re-reading anything.
//!
//! It is also, conveniently, what makes a second LunaLux machine the
//! second peer this sprint's multi-node criterion asks for: two Macs
//! running Bench find each other with nothing configured on either.
//!
//! # What is advertised, where, and what is not
//!
//! The registration says where this node is and how big its lists are. It
//! says nothing about what is on the wire — a controller that wants that
//! reads the Node API, which is the same unauthenticated read-only view
//! `crate::node` already serves to anything that can reach the port.
//!
//! **On one interface** (ADR 0020, R-30): the NMOS link the operator
//! chose, resolved by [`crate::node::nmos_link`]. Until R-30 this went out
//! on every interface the daemon had, so a Mac on office Wi-Fi announced
//! its name, its API endpoint and — to anything that followed the link —
//! its whole resource list to that network. Nobody chose that; it is the
//! value you write while getting the first version working.
//!
//! The name comes from `node.label` (or the generated `LunaLux
//! (<address>)`), taken once at startup. A node that renamed itself
//! mid-session would look to every controller like one node vanishing and
//! another appearing, which is exactly the churn the counters exist to
//! avoid — so a rename takes effect when Bench restarts, as
//! `interfaces/configuration.md` says.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_nmos::dnssd::{self, DnsSdError, InterfaceIndex, Registration, Txt};
use lunalux_nmos_node::{Counters, Node};

/// How often the advertiser looks at the node's counters, and how quickly
/// it notices it has been asked to stop.
///
/// A quarter of a second: a controller should see a sender appear about as
/// fast as a person watching the same screen does, and reading six
/// integers out of a mutex costs nothing.
const TICK: Duration = Duration::from_millis(250);

/// Whether a node reachable only at `host` may be announced to the network.
///
/// **A loopback-addressed node must not be advertised**, and this is the
/// architect's ruling on M6-05's finding rather than a preference. A
/// controller on another machine that finds an advertisement pointing at
/// `127.0.0.1` is handed an address that can only mean *its own machine*:
/// it will list this node, fail to read it, and — worse — a controller that
/// did reach something there would be reading a different node entirely.
/// One misleading entry in everybody's discovery is a higher price than
/// this machine going unlisted while it is set up for loopback testing.
///
/// The node itself keeps running and keeps answering on this machine.
/// Nothing about local work changes; only the announcement stops.
pub fn is_reachable_from_the_network(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return false;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(address) => !address.is_loopback() && !address.is_unspecified(),
        // A name this process cannot resolve without doing DNS. Names are
        // how the rest of the world addresses machines, so it is advertised
        // — the loopback trap is specifically about addresses that mean
        // "wherever you happen to be standing".
        Err(_) => true,
    }
}

/// Why this machine is not on the network, for a person reading Settings.
///
/// It is a normal state — every self-contained check this bench runs uses
/// loopback — so it is a note rather than an error, and it names the
/// setting that would change it.
///
/// UI-09: what it means and what changes it, in two short lines — never
/// "everything on this machine still works", which only a developer acts on.
pub const LOOPBACK_NOT_ADVERTISED: &str = concat!(
    "Not on the network: the NMOS link is loopback.\n",
    "Choose a real interface for the NMOS link in System.",
);

/// This machine's node, on the network, for as long as this value lives.
#[derive(Debug)]
pub struct Advertisement {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    name: Mutex<String>,
    stop: AtomicBool,
    fault: Mutex<Option<String>>,
}

impl Advertisement {
    /// Advertises `node` under `label`, on `interface` and nowhere else.
    ///
    /// Fails only when the machine has no DNS-SD at all, or the daemon
    /// refuses the registration outright. A name already taken on the
    /// network is *not* a failure: the daemon renames
    /// ([`Advertisement::advertised_name`] reports what it settled on),
    /// because two LunaLux machines being visible is the point.
    pub fn start(
        node: Arc<Node>,
        label: &str,
        interface: InterfaceIndex,
    ) -> Result<Advertisement, DnsSdError> {
        let shared = Arc::new(Shared {
            name: Mutex::new(label.to_string()),
            stop: AtomicBool::new(false),
            fault: Mutex::new(None),
        });
        let (ready, started) = mpsc::channel();
        let label = label.to_string();
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("bench-nmos-advertise".into())
                .spawn(move || run(&node, &label, interface, &shared, &ready))
                .map_err(|e| DnsSdError::Failed {
                    call: "thread::spawn",
                    code: 0,
                    detail: e.to_string(),
                })?
        };
        match started.recv() {
            Ok(Ok(())) => Ok(Advertisement {
                shared,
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

    /// The name the network knows this machine by — what was asked for
    /// until the daemon confirms it, and whatever it renamed to if the
    /// name was taken.
    pub fn advertised_name(&self) -> String {
        self.shared
            .name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why the advertisement stopped, if it did.
    pub fn fault(&self) -> Option<String> {
        self.shared
            .fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The TXT record for this node as it stands: what it is, and how many
/// times each of its lists has changed.
fn txt_for(node: &Node, counters: Counters) -> Txt {
    let mut txt = Txt::new();
    txt.set("txtvers", "1")
        .set("api_proto", "http")
        // BCP-003-01 authorization is an explicit v1 non-goal
        // (`goals/lunalux-nmos.md`), and saying so is more useful to a
        // controller than leaving the key out.
        .set("api_auth", "false")
        .set("api_ver", &node.api_versions().join(","))
        .set("ver_slf", &counters.node.to_string())
        .set("ver_dvc", &counters.device.to_string())
        .set("ver_src", &counters.source.to_string())
        .set("ver_flw", &counters.flow.to_string())
        .set("ver_snd", &counters.sender.to_string())
        .set("ver_rcv", &counters.receiver.to_string());
    txt
}

fn run(
    node: &Arc<Node>,
    label: &str,
    interface: InterfaceIndex,
    shared: &Arc<Shared>,
    ready: &mpsc::Sender<Result<(), DnsSdError>>,
) {
    let mut counters = node.counters();
    let mut registration = match Registration::start(
        label,
        lunalux_nmos::NODE_SERVICE,
        node.port(),
        &txt_for(node, counters),
        interface,
    ) {
        Ok(registration) => {
            let _ = ready.send(Ok(()));
            registration
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };

    while !shared.stop.load(Ordering::Acquire) {
        match dnssd::wait_readable(&[registration.fd()], TICK) {
            Ok(ready_fds) if ready_fds.first() == Some(&true) => {
                if let Err(error) = registration.read() {
                    fault(shared, format!("the node's advertisement stopped: {error}"));
                    return;
                }
                *shared.name.lock().unwrap_or_else(PoisonError::into_inner) =
                    registration.advertised_name().to_string();
            }
            Ok(_) => {}
            Err(error) => {
                fault(
                    shared,
                    format!("waiting on the mDNS daemon failed: {error}"),
                );
                return;
            }
        }

        // The whole reason the counters exist: a controller learns that
        // this machine's sender list changed without asking it anything.
        let now = node.counters();
        if now != counters {
            counters = now;
            if let Err(error) = registration.update_txt(&txt_for(node, counters)) {
                fault(
                    shared,
                    format!("this node's advertisement could not be updated: {error}"),
                );
                return;
            }
        }
    }
}

fn fault(shared: &Arc<Shared>, message: String) {
    *shared.fault.lock().unwrap_or_else(PoisonError::into_inner) = Some(message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos::discovery::NodeCounters;
    use lunalux_nmos_node::{Identity, NodeConfig};

    fn a_node() -> Arc<Node> {
        Arc::new(Node::new(
            NodeConfig {
                label: "LunaLux (10.9.9.5)".into(),
                host: "10.9.9.5".into(),
                port: 7811,
                ..NodeConfig::default()
            },
            // Nowhere to write: identity warnings are the host's business
            // and this test is about the TXT record.
            Identity::open(std::env::temp_dir().join("lunalux-advertise-test-state.txt")),
        ))
    }

    #[test]
    fn the_record_says_what_the_node_serves_and_how_far_its_lists_have_moved() {
        let node = a_node();
        let txt = txt_for(&node, node.counters());

        assert_eq!(txt.get("txtvers"), Some("1"));
        assert_eq!(txt.get("api_proto"), Some("http"));
        assert_eq!(txt.get("api_auth"), Some("false"));
        assert_eq!(
            txt.get("api_ver"),
            Some(node.api_versions().join(",").as_str()),
            "the versions the node itself says it serves, not a copy of them"
        );
        // The names a controller reads, spelled the way IS-04 spells them.
        for key in [
            "ver_slf", "ver_dvc", "ver_src", "ver_flw", "ver_snd", "ver_rcv",
        ] {
            assert!(txt.get(key).is_some(), "the record has no {key}");
        }
    }

    /// The two halves of this sprint meet here: what the advertiser writes
    /// is what the browser reads back.
    #[test]
    fn what_is_advertised_is_what_discovery_reads() {
        let node = a_node();
        let counters = node.counters();
        let read = NodeCounters::from_txt(&txt_for(&node, counters))
            .expect("a LunaLux node publishes its counters");
        assert_eq!(read.sender, counters.sender);
        assert_eq!(read.receiver, counters.receiver);
        assert_eq!(read.node, counters.node);
    }
}
