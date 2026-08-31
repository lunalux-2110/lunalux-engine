//! Bringing this machine's NMOS presence up: the node, its advertisement,
//! and the search for everybody else's.
//!
//! This exists because it was written twice and only once — `main.rs` (the
//! CLI) did all three, and `bin/app_macos.rs` (the `.app` an operator
//! actually double-clicks) did none of them, so **every NMOS feature M6
//! built was absent from the shipped product** while passing every test,
//! because the tests and every session drove the CLI. The NMOS tab said
//! "not looking", nothing could route to the machine, and nothing on the
//! network could see it.
//!
//! The lesson is the same one R-19 taught about the viewer: a second entry
//! point is a second product. So there is one function, both callers use
//! it, and a test asserts the `.app` calls it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use lunalux_config::Config;

use crate::advertise::Advertisement;
use crate::app::App;

/// What came up, and anything worth telling the operator about it.
pub struct Nmos {
    /// Whether this machine is serving its Node API at all.
    pub serving: bool,
    /// Held for the life of the process — dropping it withdraws the
    /// service, so the caller must keep it.
    pub advertisement: Option<Arc<Advertisement>>,
    /// Sentences for a log or a console, in the order they happened.
    /// Never fatal: a bench with no NMOS is still a measurement tool.
    pub notes: Vec<String>,
}

/// Serves this machine's node, advertises it if the network can reach it,
/// and starts looking for other nodes. Nothing here is fatal — a port
/// already taken, or an interface that cannot be advertised on, costs the
/// NMOS features and leaves the rest of the bench working.
pub fn bring_up_nmos(app: &Arc<App>, config: &Config) -> Nmos {
    let mut notes = Vec::new();

    // Unlike the page, the node listens on every interface: a node nothing
    // else on the network can reach is not a node.
    let node_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.node.port);
    let serving = match crate::node::serve(app.node(), node_addr, {
        // ADR 0018: routing a stream to one of this machine's receivers is
        // what opens a viewer window for it. M6-07: switching on one of its
        // senders is what starts the pattern generator.
        let receiving = Arc::clone(app);
        let sending = Arc::clone(app);
        crate::node::Actions::receivers(Arc::new(move |change| {
            receiving.apply_receiver_change(change)
        }))
        .with_senders(Arc::new(move |change| sending.apply_sender_change(change)))
    }) {
        Ok(()) => true,
        Err(message) => {
            notes.push(message);
            false
        }
    };

    let host = crate::node::host(config);
    let advertisable = crate::advertise::is_reachable_from_the_network(&host);
    if serving && !advertisable {
        // Not an error, and said as such: loopback is how every
        // self-contained check on this bench runs (M6-04).
        notes.push(crate::advertise::LOOPBACK_NOT_ADVERTISED.to_string());
    }
    let advertisement = (serving && advertisable)
        .then(|| {
            Advertisement::start(app.node(), &config.node_label(&host))
                .map(Arc::new)
                .map_err(|error| {
                    notes.push(format!(
                        "this machine's node is not being advertised: {error} — {}",
                        error.what_to_do()
                    ));
                })
                .ok()
        })
        .flatten();

    app.spawn_discovery(advertisement.clone());

    // Every one of these means "this node's resources may come back with
    // different ids next time", which is exactly the sort of thing that is
    // invisible until a controller's routing mysteriously stops working.
    notes.extend(app.node().identity_warnings());

    Nmos {
        serving,
        advertisement,
        notes,
    }
}

#[cfg(test)]
mod tests {
    /// Both entry points must bring NMOS up, and the reason this is a test
    /// rather than a convention is that the convention failed: the `.app`
    /// shipped in v0.1.6 and v0.2.0 serving the page and nothing else,
    /// while every test and every session drove the CLI and saw a working
    /// node. A second entry point is a second product (R-19 taught the
    /// same lesson about the viewer); this asserts they agree.
    #[test]
    fn every_entry_point_brings_nmos_up() {
        for (what, source) in [
            ("the CLI", include_str!("main.rs")),
            ("the .app", include_str!("bin/app_macos.rs")),
        ] {
            assert!(
                source.contains("bring_up_nmos"),
                "{what} does not bring NMOS up, so everything M6 built is \
                 absent from it"
            );
        }
    }
}
