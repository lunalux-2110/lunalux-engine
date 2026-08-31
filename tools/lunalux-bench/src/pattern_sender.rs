//! The Test Pattern Sender as a **standing** NMOS sender: something a
//! controller can find on this machine and switch on, whether or not
//! anybody has opened the page.
//!
//! The owner, at the bench (2026-08-30): *"why do i have to click start
//! sending? shouldnt a patch event start a source sending as soon as its
//! needed?"* — asked about a third-party box, but the same question lands
//! on us. A LunaLux sender that only exists while a person is holding the
//! Start button is a source nobody else can route from.
//!
//! So this machine declares **one** sender, up front, under a key that
//! survives restarts, and both doors drive it:
//!
//! - a controller PATCHing `master_enable: true` over IS-05 starts the
//!   pattern generator (`lunalux-pattern`) with this machine's configured
//!   group and a default picture, and stops it on disable;
//! - the page's own Start button starts it with whatever the operator
//!   picked and tells the node it is sending.
//!
//! One sender either way, because two would be a lie about how many
//! streams this machine has.
//!
//! # The transport file before there is a stream
//!
//! A sender has to describe itself before a controller can route from it,
//! and this one is declared before it has ever sent a packet. So the SDP
//! it is registered with is **generated from the same
//! [`SenderConfig`](lunalux_stream::SenderConfig) the real sender will
//! use** — the configured group, this machine's address, the default
//! geometry — rather than invented here. It is a prediction, and it is
//! replaced by the stream's own transport file the moment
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

/// The key this machine's node knows its pattern sender by.
///
/// Fixed rather than per-run: it is what makes the sender keep one UUID
/// across restarts and across being stopped and started, so a controller
/// that has routed something from it does not have to be told about a new
/// sender every time (ADR 0018).
pub const KEY: &str = "pattern";

/// What a controller reads in its list of sources.
pub const LABEL: &str = "Pattern";

/// The picture a controller gets when it switches this sender on without
/// anybody having chosen one — 1080p60 colour bars, this project's default
/// everywhere else it has a default.
const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;
const DEFAULT_RATE: u32 = 60;

/// What a controller's `master_enable: true` starts.
///
/// The Test Pattern Sender panel's path minus the box-patch (M6-07): an empty `channel`
/// means no third-party receiver is patched, which is right — the
/// controller has already decided where this stream is going, and patching
/// a box behind its back would be this machine routing on its own account.
pub fn request() -> DemoRequest {
    DemoRequest {
        pattern: PatternRequest::Bars { level: 100 },
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        rate: DEFAULT_RATE,
        moving: false,
        group_index: 0,
        channel: String::new(),
        watch: false,
        // A controller asked for this machine's pattern, not for an
        // experiment: the default budget is the one every MTU on the
        // network can carry.
        payload_budget: None,
    }
}

/// The sender this machine offers, described before it is sending.
///
/// `Err` is a configuration this machine could not send at all — no group,
/// or a geometry `lunalux-stream` declines — which is worth saying rather
/// than advertising a sender that could never start.
pub fn registration(config: &Config, node: &Node) -> Result<SenderRegistration, String> {
    let destination = config.send_destination(None);
    let interface = config.interface(None);
    let found = interface
        .as_deref()
        .and_then(|name| lunalux_net::find_interface(name).ok().flatten());
    let origin = found
        .as_ref()
        .and_then(|interface| interface.primary_ipv4())
        .unwrap_or(Ipv4Addr::UNSPECIFIED);

    let mut sender = SenderConfig::new(
        destination,
        VideoFormat::ycbcr422_10(Colorimetry::Bt709),
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        lunalux_sdp::model::Rational::new(DEFAULT_RATE, 1),
    )
    .map_err(|e| e.to_string())?
    .with_name(LABEL)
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
        key: KEY.to_string(),
        label: LABEL.to_string(),
        description: format!(
            "LunaLux test pattern from this machine, on {destination} — \
             {DEFAULT_WIDTH}x{DEFAULT_HEIGHT}@{DEFAULT_RATE} unless started from the page"
        ),
        sdp: sender.to_sdp_string(origin, &clock),
        interface_bindings: node.interface_names(),
        // The whole point: a controller may start and stop this one.
        controllable: true,
    })
}

/// Declares this machine's pattern sender on its node.
///
/// Idempotent, like every other registration here, so it is safe on every
/// launch and again after every Save. A sender that is currently sending
/// keeps sending; only its description follows the new settings.
///
/// A failure is reported and nothing else: a bench that cannot advertise a
/// pattern sender is still a bench, and every manual path still works.
pub fn declare(node: &Node, config: &Config) {
    match registration(config, node) {
        Ok(registration) => {
            if let Err(e) = node.register_sender(&registration) {
                eprintln!("lunalux-bench: cannot offer {LABEL}: {e}");
            }
        }
        Err(problem) => {
            eprintln!("lunalux-bench: cannot offer {LABEL}: {problem}");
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

    /// A controller has to be able to read what this sender will put on the
    /// wire before it has put anything there — that is what makes routing
    /// from it one gesture.
    #[test]
    fn a_sender_that_is_not_sending_yet_still_says_what_it_will_send() {
        let config = Config::default();
        let registration = registration(&config, &node()).expect("the default settings can send");
        assert_eq!(registration.key, KEY);
        assert_eq!(registration.label, LABEL);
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

    /// A controller's enable starts a stream and patches nothing: where it
    /// goes is the controller's decision, already made.
    #[test]
    fn a_controllers_enable_starts_a_stream_and_patches_no_box() {
        let request = request();
        assert!(
            request.channel.is_empty(),
            "a controller-started pattern must not patch a box behind its back"
        );
        assert!(!request.watch);
        assert_eq!(request.group_index, 0);
    }
}
