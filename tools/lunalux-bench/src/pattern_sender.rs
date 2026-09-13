//! The Test Pattern Senders as **standing** NMOS senders: sources a
//! controller can find on this machine and switch on, whether or not
//! anybody has opened the page.
//!
//! The owner, at the bench (2026-08-30): *"why do i have to click start
//! sending? shouldnt a patch event start a source sending as soon as its
//! needed?"* — asked about a third-party box, but the same question lands
//! on us. A LunaLux sender that only exists while a person is holding the
//! Start button is a source nobody else can route from.
//!
//! So this machine declares its senders up front, under keys that survive
//! restarts, and both doors drive each of them:
//!
//! - a controller PATCHing `master_enable: true` over IS-05 starts that
//!   row's pattern generator (`lunalux-pattern`) with that row's
//!   configured group and a default picture, and stops it on disable;
//! - the page's own Start button starts it with whatever the operator
//!   picked and tells the node it is sending.
//!
//! One sender per row either way, because two would be a lie about how
//! many streams this machine has.
//!
//! # How many, and what they are called
//!
//! [`COUNT`] of them (G-02: *"the ability to send both of those to the
//! different boxes"*), each on its **own multicast group** — row `n`
//! defaults to group `n` of `send.groups`, so two rows started with the
//! page's defaults cannot land on one address and interleave their
//! packets.
//!
//! The first row keeps the key `pattern`, which is the key this machine's
//! single sender has always had: keys are what the identity file remembers
//! UUIDs against (ADR 0018), so a controller that has a saved route from
//! this machine still has it. Later rows are `pattern-2`, `pattern-3`, …
//! Labels are `Pattern 1`, `Pattern 2`, … — the first row's label does
//! change, from `Pattern`, because two sources called the same thing in a
//! controller's list is the problem this brief exists to not have.
//!
//! [`COUNT`] is compiled in, the way `Viewer 1`–`Viewer 4` were until
//! M6-08 made the slots an operator setting. Everything here is written
//! over `0..COUNT` rather than over the number two, so the day it becomes
//! a setting is a day this file reads it from `Config` instead.
//!
//! # The transport file before there is a stream
//!
//! A sender has to describe itself before a controller can route from it,
//! and these are declared before they have ever sent a packet. So the SDP
//! each is registered with is **generated from the same
//! [`SenderConfig`](lunalux_stream::SenderConfig) the real sender will
//! use** — that row's configured group, this machine's address, the
//! default geometry — rather than invented here. It is a prediction, and
//! it is replaced by the stream's own transport file the moment
//! `lunalux-pattern` writes one ([`crate::demo`] re-registers under the
//! same key, and the node moves the sender's active document to follow the
//! wire).
//!
//! This deliberately amends M6-04's "senders are not controller-stageable"
//! — see that crate's `is05` docs for why the reason survives the change.

use std::net::Ipv4Addr;

use lunalux_config::Config;
use lunalux_net::InterfaceSelector;
use lunalux_nmos_node::{Node, SenderRegistration};
use lunalux_stream::SenderConfig;
use lunalux_timebase::{SystemTimeBase, TimeBase};
use st2110_core::format::{Colorimetry, VideoFormat};

use crate::demo::{DemoRequest, PatternRequest};

/// How many test-pattern senders this machine offers.
///
/// Two is the bench that exists — two converters, a pattern each (G-02).
/// Nothing here is written against the number itself, so raising it is a
/// one-line change plus as many groups in `send.groups` (16 by default).
pub const COUNT: usize = 2;

/// The key this machine's node knows its first pattern sender by.
///
/// Fixed rather than per-run: it is what makes the sender keep one UUID
/// across restarts and across being stopped and started, so a controller
/// that has routed something from it does not have to be told about a new
/// sender every time (ADR 0018). Unchanged from when there was only one,
/// for that reason exactly.
pub const KEY: &str = "pattern";

/// What this machine's senders are called in a controller's list.
const LABEL_PREFIX: &str = "Pattern";

/// The node resource key row `index` is remembered under.
///
/// Row 0 is [`KEY`] — see there. The rest are suffixed with the number a
/// person sees, not with the index, so `pattern-2` and `Pattern 2` are
/// obviously the same thing when one turns up in a log and the other on a
/// screen.
pub fn key_for(index: usize) -> String {
    match index {
        0 => KEY.to_string(),
        n => format!("{KEY}-{}", n + 1),
    }
}

/// Which row a node resource key belongs to, or `None` for a key this
/// module did not write — a sender some other feature registers on the
/// same node is not a pattern row and must never be started as one.
pub fn index_of_key(key: &str) -> Option<usize> {
    if key == KEY {
        return Some(0);
    }
    let number: usize = key.strip_prefix(KEY)?.strip_prefix('-')?.parse().ok()?;
    // `pattern-1` is not a spelling of row 0: one key, one row, or the
    // identity file could end up with two UUIDs for one sender.
    (number >= 2 && number <= COUNT).then_some(number - 1)
}

/// What a person sees in a controller for row `index`.
pub fn label_for(index: usize) -> String {
    format!("{LABEL_PREFIX} {}", index + 1)
}

/// The picture a controller gets when it switches a sender on without
/// anybody having chosen one — 1080p60 colour bars, this project's default
/// everywhere else it has a default.
const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;
const DEFAULT_RATE: u32 = 60;

/// What a controller's `master_enable: true` starts on row `index`.
///
/// The Test Pattern Sender panel's path minus the box-patch (M6-07): an empty `channel`
/// means no third-party receiver is patched, which is right — the
/// controller has already decided where this stream is going, and patching
/// a box behind its back would be this machine routing on its own account.
///
/// The group is the row's own, matching what the row's registration
/// promised a controller it would send on.
pub fn request(index: usize) -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Bars { level: 100 },
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        rate: DEFAULT_RATE,
        moving: false,
        group_index: index as u32,
        channel: String::new(),
        watch: false,
        // A controller asked for this machine's pattern, not for an
        // experiment: the default budget is the one every MTU on the
        // network can carry.
        payload_budget: None,
    }
}

/// The group row `index` sends on unless the operator picks another.
///
/// One row, one group. Falling back to the first group when the range is
/// too short is deliberate — it is what the operator configured, and a
/// row advertising an address outside their own range would be this
/// machine inventing one.
pub fn destination(config: &Config, index: usize) -> std::net::SocketAddrV4 {
    config
        .send
        .groups
        .socket(index as u32)
        .unwrap_or_else(|| config.send_destination(None))
}

/// One of the senders this machine offers, described before it is sending.
///
/// `Err` is a configuration this machine could not send at all — no group,
/// or a geometry `lunalux-stream` declines — which is worth saying rather
/// than advertising a sender that could never start.
pub fn registration(
    config: &Config,
    node: &Node,
    index: usize,
) -> Result<SenderRegistration, String> {
    let destination = destination(config, index);
    let interface = config.interface(None);
    let found = interface
        .as_deref()
        .and_then(|name| lunalux_net::find_interface(name).ok().flatten());
    let origin = found
        .as_ref()
        .and_then(|interface| interface.primary_ipv4())
        .unwrap_or(Ipv4Addr::UNSPECIFIED);

    let label = label_for(index);
    let mut sender = SenderConfig::new(
        destination,
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        lunalux_sdp::model::Rational::new(DEFAULT_RATE, 1),
    )
    .map_err(|e| e.to_string())?
    .with_name(&label)
    .with_ttl(config.send_ttl(None))
    .with_local_mac(found.as_ref().and_then(|interface| interface.mac));
    if let Some(name) = interface {
        sender = sender.with_interface(InterfaceSelector::Name(name));
    }

    // The clock this machine's real sender will declare, asked of the same
    // timebase it will use — a predicted SDP that guessed at `ts-refclk`
    // would be a claim about timing, which is the one thing this project
    // does not guess at.
    let clock = SystemTimeBase::new().quality();
    Ok(SenderRegistration {
        key: key_for(index),
        label: label.clone(),
        description: format!(
            "LunaLux test pattern from this machine, on {destination} — \
             {DEFAULT_WIDTH}x{DEFAULT_HEIGHT}@{DEFAULT_RATE} unless started from the page"
        ),
        sdp: sender.to_sdp_string(origin, &clock),
        interface_bindings: node.interface_names(),
        // The whole point: a controller may start and stop these.
        controllable: true,
    })
}

/// Declares this machine's pattern senders on its node.
///
/// Idempotent, like every other registration here, so it is safe on every
/// launch and again after every Save. A sender that is currently sending
/// keeps sending; only its description follows the new settings.
///
/// A failure is reported and nothing else: a bench that cannot advertise a
/// pattern sender is still a bench, and every manual path still works.
/// Reported per row, too — one row with an impossible group must not take
/// the others off the network with it.
pub fn declare(node: &Node, config: &Config) {
    for index in 0..COUNT {
        let label = label_for(index);
        match registration(config, node, index) {
            Ok(registration) => {
                if let Err(e) = node.register_sender(&registration) {
                    eprintln!("lunalux-bench: cannot offer {label}: {e}");
                }
            }
            Err(problem) => {
                eprintln!("lunalux-bench: cannot offer {label}: {problem}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_nmos_node::{Identity, NodeConfig};

    fn node() -> Node {
        Node::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "127.0.0.1".into(),
                port: 7811,
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        )
    }

    /// A controller has to be able to read what a sender will put on the
    /// wire before it has put anything there — that is what makes routing
    /// from it one gesture.
    #[test]
    fn a_sender_that_is_not_sending_yet_still_says_what_it_will_send() {
        let config = Config::default();
        let registration =
            registration(&config, &node(), 0).expect("the default settings can send");
        assert_eq!(registration.key, KEY);
        assert_eq!(registration.label, "Pattern 1");
        assert!(registration.controllable);

        let parsed = lunalux_sdp::parse(&registration.sdp).expect("a readable transport file");
        let video = parsed
            .description
            .media
            .iter()
            .find(|media| media.media_type == lunalux_sdp::model::MediaType::Video)
            .expect("it describes video");
        let format = video.video_format.as_ref().expect("with a declared format");
        assert_eq!(
            (format.width, format.height),
            (DEFAULT_WIDTH, DEFAULT_HEIGHT)
        );
        let destination = config.send_destination(None);
        assert_eq!(video.port, destination.port());
        assert_eq!(
            video.connection.as_ref().map(|c| c.address.as_str()),
            Some(destination.ip().to_string().as_str()),
            "it declares the group this machine is configured to send on"
        );
    }

    /// G-02's acceptance, at the level this file is responsible for: two
    /// sources, two names, two addresses. Two senders sharing a group
    /// would interleave their packets into one stream, and two sharing a
    /// name would be indistinguishable in the list an operator routes
    /// from.
    #[test]
    fn every_row_is_its_own_source_with_its_own_name_and_its_own_group() {
        let config = Config::default();
        let node = node();
        let registrations: Vec<_> = (0..COUNT)
            .map(|index| registration(&config, &node, index).expect("the defaults can send"))
            .collect();

        let mut keys: Vec<&str> = registrations.iter().map(|r| r.key.as_str()).collect();
        let named = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), named, "two rows share a node resource key");

        let mut labels: Vec<&str> = registrations.iter().map(|r| r.label.as_str()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), named, "two rows are called the same thing");

        let addresses: Vec<String> = registrations
            .iter()
            .map(|r| {
                let parsed = lunalux_sdp::parse(&r.sdp).expect("a readable transport file");
                let video = parsed
                    .description
                    .media
                    .iter()
                    .find(|m| m.media_type == lunalux_sdp::model::MediaType::Video)
                    .expect("it describes video");
                format!(
                    "{}:{}",
                    video
                        .connection
                        .as_ref()
                        .map(|c| c.address.clone())
                        .unwrap_or_default(),
                    video.port
                )
            })
            .collect();
        let mut unique = addresses.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            named,
            "two rows advertise the same destination: {addresses:?}"
        );
    }

    /// Keys are what the identity file remembers UUIDs against, so the
    /// first row's key must be exactly what it always was — and the
    /// round trip has to be exact in both directions, because a key read
    /// back as the wrong row starts the wrong generator.
    #[test]
    fn a_key_round_trips_to_the_row_it_names_and_nothing_else_does() {
        assert_eq!(key_for(0), "pattern", "row 0 keeps the original key");
        for index in 0..COUNT {
            assert_eq!(index_of_key(&key_for(index)), Some(index));
        }
        // Not everything on this node is a pattern sender, and nothing
        // else may be started as one.
        assert_eq!(index_of_key("viewer:Left"), None);
        assert_eq!(index_of_key("pattern-"), None);
        assert_eq!(index_of_key("patternish"), None);
        // One row, one key: `pattern-1` would be a second spelling of row
        // 0, and a second spelling is a second UUID.
        assert_eq!(index_of_key("pattern-1"), None);
        // A row this machine does not offer is not a row.
        assert_eq!(index_of_key(&format!("pattern-{}", COUNT + 1)), None);
    }

    /// A controller's enable starts a stream and patches nothing: where it
    /// goes is the controller's decision, already made. And it starts on
    /// the group that row's registration promised, not on the first one.
    #[test]
    fn a_controllers_enable_starts_a_stream_on_that_rows_group_and_patches_no_box() {
        let config = Config::default();
        for index in 0..COUNT {
            let request = request(index);
            assert!(
                request.channel.is_empty(),
                "a controller-started pattern must not patch a box behind its back"
            );
            assert!(!request.watch);
            assert_eq!(request.group_index, index as u32);
            assert_eq!(
                config.send.groups.socket(request.group_index),
                Some(destination(&config, index)),
                "row {index} would send somewhere other than where it said it would"
            );
        }
    }
}
