//! The bench at a glance: is the device there, what are its channels doing,
//! and is video actually on the wire?
//!
//! The diagnosis this module exists for is the one that wasted bench
//! sessions before the tool existed: **a device can report a channel as
//! transmitting while nothing is arriving**, because the test-pattern
//! generator feeding that input is off or unplugged. "On, but nothing
//! arriving" has to be one glance, not one deduction (goal doc), so it is
//! a state of its own here rather than something a reader infers from two
//! numbers.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use lunalux_net::find_interface;
use lunalux_nmos::{HttpTransport, NmosClient, NmosError, NodeCondition};

use crate::arrival;
use crate::catalog;

/// How long to listen when checking a channel for arriving video.
///
/// Short, deliberately: this poll repeats every few seconds for as long as
/// the tool runs, and `arrival::sample` reads every packet in its window
/// rather than an interface counter (its own docs explain why).
/// M4-08 measured that recurring cost at **92% of a core with three
/// channels live** at the previous 600 ms window — a full-rate second
/// receiver competing for exactly the dispatch capacity a real measurement
/// needs. 150 ms still comfortably separates "nothing" from "something" at
/// the rates this bench cares about (over the `ARRIVING_THRESHOLD` even a
/// standard-definition stream clears it hundreds of times over in 150 ms),
/// and is now only the *ceiling*: `arrival::ENOUGH_PACKETS` stops a live
/// channel's sample within a millisecond or two, so 150 ms is only ever
/// spent on a channel that turns out to have nothing arriving (M4-16).
/// A Run's own measurement, and a Watch's viewer, additionally pause this
/// poll outright (`crate::receiving::Receiving`, taken by both — M4-16
/// fixed Watch, which used to be missed); this is what keeps the idle cost
/// down the rest of the time.
const ARRIVAL_SAMPLE: Duration = Duration::from_millis(150);

/// What one channel is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelState {
    /// Transmitting, and video is arriving here.
    Live,
    /// Transmitting as far as the device is concerned, but nothing is
    /// arriving — the generator feeding it is off, or the cable is out.
    SendingNothing,
    /// Not transmitting. Normal: a channel we have not asked for.
    Idle,
    /// Transmitting or not, the device cannot describe a stream for it —
    /// nothing is plugged into that input.
    NoSignal,
    /// We could not find out.
    Unknown,
}

impl ChannelState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChannelState::Live => "live",
            ChannelState::SendingNothing => "sending-nothing",
            ChannelState::Idle => "idle",
            ChannelState::NoSignal => "no-signal",
            ChannelState::Unknown => "unknown",
        }
    }
}

/// One channel, as the panel shows it.
#[derive(Debug, Clone)]
pub struct ChannelStatus {
    /// The device's name for it, e.g. `SDI 1`.
    pub name: String,
    pub sender_id: String,
    pub state: ChannelState,
    pub transmitting: bool,
    /// `1920x1080p60`, when the device is describing a stream.
    pub format: Option<String>,
    /// Where it is sending, as `address:port`.
    pub destination: Option<String>,
    /// Packets a second this format implies on the wire.
    pub expected_packet_rate: u32,
    /// Packets a second actually seen. `None` when not sampled (the
    /// channel is idle, or a run is in progress).
    pub arriving_packet_rate: Option<u32>,
    /// One sentence about this channel, for a person.
    pub note: String,
}

/// The whole bench, as of one poll.
#[derive(Debug, Clone)]
pub struct BenchStatus {
    pub checked_at_unix_ms: u64,
    pub endpoint: String,
    pub interface_name: String,
    /// The bench interface's address, when it has one. `None` means the
    /// cable is out or the interface does not exist.
    pub interface_address: Option<String>,
    pub device_reachable: bool,
    /// Is a device control address set at all? False on a fresh install:
    /// the Tests list uses this to say, up front, which entries a device-
    /// free machine can actually run (R-18), rather than letting the
    /// operator find out by pressing Run.
    pub device_configured: bool,
    pub channels: Vec<ChannelStatus>,
    /// The one line at the top of the page.
    pub headline: String,
    /// What to do about it, when something needs doing.
    pub advice: Option<String>,
    /// Developer detail behind a failure, for the log.
    pub detail: Option<String>,
    /// True when arrival sampling was skipped because a run is measuring —
    /// the panel says so rather than showing stale or missing rates.
    pub arrival_paused: bool,
}

impl BenchStatus {
    /// Is everything a test needs in place: device reachable, a channel
    /// live, an interface to receive on?
    pub fn ready_to_test(&self) -> bool {
        self.device_reachable
            && self.interface_address.is_some()
            && self.channels.iter().any(|c| c.state == ChannelState::Live)
    }
}

/// Polls the device and (unless `sample_arrival` is false) the wire.
///
/// Arrival sampling is skipped while a measurement is running: joining the
/// same groups from a second socket is extra work for a kernel that is,
/// at the rates this bench cares about, the thing under test.
///
/// `send_destination` and `receive_source` are this machine's configured
/// groups — the addresses that actually carry video, independent of
/// whether a device control address is set (R-17). They are only used to
/// name what a no-device first run can still do; the rest of a poll never
/// touches them.
pub fn poll<T: HttpTransport>(
    device: &NmosClient<T>,
    interface_name: &str,
    sample_arrival: bool,
    send_destination: SocketAddrV4,
    receive_source: SocketAddrV4,
) -> BenchStatus {
    let interface = find_interface(interface_name).ok().flatten();
    let interface_address = interface.as_ref().and_then(|i| i.primary_ipv4());
    let endpoint = device.endpoint();
    let device_configured = names_a_device(&endpoint);

    let mut status = BenchStatus {
        checked_at_unix_ms: crate::clock::unix_ms(),
        endpoint,
        interface_name: interface_name.to_string(),
        interface_address: interface_address.map(|a| a.to_string()),
        device_reachable: false,
        device_configured,
        channels: Vec::new(),
        headline: String::new(),
        advice: None,
        detail: None,
        arrival_paused: !sample_arrival,
    };

    // A *named* interface with no address outranks even "no device
    // configured" below (R-28): the operator chose a real network and
    // nothing can be sent, received, or looped back until it has an
    // address. The old order let this hide behind "sending, receiving,
    // and loopback all still work" — true only when the interface
    // actually has an address, which that headline never checked before
    // saying it. No interface *chosen* at all is not this case — R-18's
    // loopback check needs none, so that stays behind "no device
    // configured" exactly as before.
    if let Some((headline, advice)) = addressless_interface_headline(&status) {
        status.headline = headline;
        status.advice = advice;
        return status;
    }

    // Before anything is asked of a device, check there is one to ask.
    // A fresh install has no device control address in its settings, and
    // polling that produces a connection error about an address that is
    // only a port — which used to read like a fault rather than like "you
    // have not told me what to talk to yet" (R-01). The device control
    // address only drives a third-party converter; it is not needed to
    // send, receive, or loop a stream back to yourself, so a machine with
    // none set is told what it can do right now rather than what is
    // missing (R-17).
    if !status.device_configured {
        status.headline =
            "No device control address is set — sending, receiving, and loopback all still \
             work."
                .to_string();
        // R-18: this used to name lunalux-pattern/lunalux-viewer-dev as the
        // interim way to prove that — the honest answer at the time, since
        // the Bench page itself had no device-free path through its own
        // Test list. Now it does, so the advice points at the click instead
        // of the command line: R2 says the operator path is double-
        // clickable, and printing terminal invocations here would teach the
        // habit that requirement exists to remove.
        let test_name = catalog::find("loopback").map_or("the loopback test", |t| t.name);
        status.advice = Some(format!(
            "This machine sends on {send_destination} and listens on {}:{}. A control address \
             is only for driving a converter's channels for you — click \"{test_name}\" in the \
             Tests tab to send and receive a stream on this machine alone.",
            receive_source.ip(),
            receive_source.port()
        ));
        return status;
    }

    let senders = match device.video_senders() {
        Ok(senders) => senders,
        Err(error) => {
            let (headline, advice, detail) = describe_device_failure(&error, &status.endpoint);
            status.headline = headline;
            status.advice = Some(advice);
            status.detail = Some(detail);
            return status;
        }
    };
    status.device_reachable = true;

    for sender in &senders {
        let mut channel = ChannelStatus {
            name: sender.display_name().to_string(),
            sender_id: sender.id.clone(),
            state: ChannelState::Unknown,
            transmitting: false,
            format: None,
            destination: None,
            expected_packet_rate: 0,
            arriving_packet_rate: None,
            note: String::new(),
        };

        match device.active(sender) {
            Ok(state) => {
                channel.transmitting = state.transmitting;
                channel.destination = state.destination.map(|d| d.to_string());
            }
            Err(error) => {
                channel.note = capitalize(&error.to_string());
                status.channels.push(channel);
                continue;
            }
        }

        match device.stream_format(sender) {
            Ok(format) => {
                channel.expected_packet_rate = format.expected_packet_rate();
                channel.destination = format
                    .destination
                    .as_ref()
                    .map(|d| d.to_string())
                    .or(channel.destination);
                let group = format.destination.clone();
                channel.format = Some(format.label());

                if !channel.transmitting {
                    channel.state = ChannelState::Idle;
                    channel.note = format!("Off. It has {} ready to send.", format.label());
                } else if !sample_arrival {
                    channel.state = ChannelState::Live;
                    channel.note = format!("Sending {}.", format.label());
                } else {
                    let sampled = group.and_then(|d| {
                        let group: Ipv4Addr = d.ip.parse().ok()?;
                        let local = interface_address?;
                        arrival::sample(group, d.port, local, ARRIVAL_SAMPLE).ok()
                    });
                    channel.arriving_packet_rate = sampled.map(|a| a.packets_per_second);
                    match sampled {
                        Some(a) if a.is_arriving() => {
                            channel.state = ChannelState::Live;
                            channel.note =
                                format!("Sending {} — and video is arriving here.", format.label());
                        }
                        Some(_) => {
                            channel.state = ChannelState::SendingNothing;
                            channel.note = format!(
                                "Switched on, but no video is arriving. The picture source \
                                 feeding {} is probably off, or its cable is out.",
                                channel.name
                            );
                        }
                        None => {
                            channel.state = ChannelState::Unknown;
                            channel.note = format!(
                                "Sending {}, but this machine could not listen for it.",
                                format.label()
                            );
                        }
                    }
                }
            }
            Err(error) => {
                channel.state = ChannelState::NoSignal;
                channel.note = format!("{} {}", capitalize(&error.to_string()), error.what_to_do());
            }
        }
        status.channels.push(channel);
    }

    let (headline, advice) = summarize(&status);
    status.headline = headline;
    status.advice = advice;
    status
}

/// What to say when the configured device would not answer.
///
/// R-25 task 4: a typed-in `device.address` that answers 500 is the same
/// fault as a discovered node that does, and manual paths are first-class
/// here — so it gets the same three lines, in the same words, rather than
/// the generic "the video device refused a request (500)" that sent the
/// owner looking at LunaLux's own code for twenty minutes. Everything
/// else keeps the client's wording, which is already written for a person.
///
/// The name is `None` because there is nothing to call it but its address:
/// nobody typed a label into Settings, only a host and a port.
fn describe_device_failure(error: &NmosError, endpoint: &str) -> (String, String, String) {
    if let NmosError::Refused { status, detail, .. } = error {
        if (500..600).contains(status) {
            let condition = NodeCondition::ServiceFailing {
                status: *status,
                detail: detail.clone(),
            };
            return (
                capitalize(&condition.say(None, endpoint)),
                condition.what_to_do(None, endpoint),
                condition.detail(),
            );
        }
    }
    (
        capitalize(&error.to_string()),
        error.what_to_do(),
        error.detail(),
    )
}

/// Whether `endpoint` names a device at all.
///
/// An unconfigured install has no device address, so its client's endpoint
/// renders as `:8090` — a port and nothing else. Checking the host half is
/// how the panel tells "not set up yet" from "set up, and broken".
pub(crate) fn names_a_device(endpoint: &str) -> bool {
    !endpoint
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(endpoint)
        .trim()
        .is_empty()
}

/// The headline for a *named* interface with no address. `None` when no
/// interface is named at all (R-18's loopback check needs none — that is
/// [`summarize`]'s "no interface chosen" case, not this one) or the named
/// interface has an address.
///
/// Checked by [`poll`] before anything else can hide behind it (R-28), and
/// by [`interface_headline`] as the second of its two cases.
fn addressless_interface_headline(status: &BenchStatus) -> Option<(String, Option<String>)> {
    if status.interface_name.is_empty() || status.interface_address.is_some() {
        return None;
    }
    Some((
        format!(
            "This machine has no network address on {}.{}",
            status.interface_name,
            lunalux_config::bridge0_caveat(&status.interface_name)
        ),
        Some(format!(
            "Plug the bench network cable into {}, or choose the interface the video is on in \
             Settings.",
            status.interface_name
        )),
    ))
}

/// The headline for a bench interface that cannot carry anything: none
/// chosen, or chosen but addressless. `None` when the interface is fine
/// and something else has to be checked.
///
/// Only used by [`summarize`], which checks it first among everything that
/// can go wrong once a device is being asked something — unlike
/// [`addressless_interface_headline`], "no interface chosen" belongs here
/// and nowhere earlier, since loopback testing does not need one.
fn interface_headline(status: &BenchStatus) -> Option<(String, Option<String>)> {
    if status.interface_name.is_empty() {
        return Some((
            "No network interface has been chosen for this machine.".to_string(),
            Some(
                "Open the Settings tab and pick the interface the video arrives on — the list \
                 there is this machine's own."
                    .to_string(),
            ),
        ));
    }
    addressless_interface_headline(status)
}

/// The one line at the top, and the fix under it.
fn summarize(status: &BenchStatus) -> (String, Option<String>) {
    if let Some(result) = interface_headline(status) {
        return result;
    }
    if status.channels.is_empty() {
        return (
            "The video device is answering but showing no video outputs.".to_string(),
            Some("Check that it has finished starting up.".to_string()),
        );
    }

    let live: Vec<&ChannelStatus> = status
        .channels
        .iter()
        .filter(|c| c.state == ChannelState::Live)
        .collect();
    let sending_nothing: Vec<&ChannelStatus> = status
        .channels
        .iter()
        .filter(|c| c.state == ChannelState::SendingNothing)
        .collect();

    if let Some(channel) = sending_nothing.first() {
        // The diagnosis the goal doc asks for by name.
        return (
            format!(
                "{} is switched on, but no video is arriving here.",
                channel.name
            ),
            Some(format!(
                "Switch on the picture source feeding {}, and check its cable — the device is \
                 sending an empty stream until then.",
                channel.name
            )),
        );
    }
    if let Some(channel) = live.first() {
        let formats = live
            .iter()
            .filter_map(|c| c.format.clone())
            .collect::<Vec<_>>()
            .join(", ");
        return (
            if live.len() == 1 {
                format!(
                    "{} is sending {} and it is arriving here. Ready to test.",
                    channel.name, formats
                )
            } else {
                format!(
                    "{} channels are sending ({}) and arriving here. Ready to test.",
                    live.len(),
                    formats
                )
            },
            None,
        );
    }
    if status
        .channels
        .iter()
        .all(|c| c.state == ChannelState::NoSignal)
    {
        return (
            "The video device has no picture on any input.".to_string(),
            Some(
                "Switch on the picture source and plug it into one of the device's inputs."
                    .to_string(),
            ),
        );
    }
    (
        "Nothing is transmitting.".to_string(),
        Some(
            "Start a test and it will switch a channel on for you, or press Start on a channel."
                .to_string(),
        ),
    )
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let rest: String = chars.collect();
            let mut out = first.to_uppercase().to_string();
            out.push_str(&rest);
            if !out.ends_with('.') {
                out.push('.');
            }
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real interface with a real address, for tests that need `poll`
    /// to see the interface as usable rather than exercising R-28's
    /// addressless-interface headline. Loopback always qualifies, on
    /// every machine `cargo test` runs on.
    fn an_addressed_interface() -> String {
        lunalux_net::list_interfaces()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.primary_ipv4().is_some())
            .map(|i| i.name)
            .expect("every machine running this test has at least loopback")
    }

    fn status_with(channels: Vec<ChannelStatus>) -> BenchStatus {
        BenchStatus {
            checked_at_unix_ms: 0,
            endpoint: "10.0.0.2:8090".into(),
            interface_name: "en5".into(),
            interface_address: Some("10.0.0.100".into()),
            device_reachable: true,
            device_configured: true,
            channels,
            headline: String::new(),
            advice: None,
            detail: None,
            arrival_paused: false,
        }
    }

    fn channel(name: &str, state: ChannelState) -> ChannelStatus {
        ChannelStatus {
            name: name.into(),
            sender_id: "id".into(),
            state,
            transmitting: !matches!(state, ChannelState::Idle),
            format: Some("1920x1080p60".into()),
            destination: Some("239.10.10.1:5004".into()),
            expected_packet_rate: 254_950,
            arriving_packet_rate: match state {
                ChannelState::Live => Some(125_000),
                ChannelState::SendingNothing => Some(0),
                _ => None,
            },
            note: String::new(),
        }
    }

    #[test]
    fn on_but_nothing_arriving_is_the_headline_not_a_deduction() {
        let status = status_with(vec![
            channel("SDI 1", ChannelState::SendingNothing),
            channel("SDI 2", ChannelState::Idle),
        ]);
        let (headline, advice) = summarize(&status);
        assert_eq!(
            headline,
            "SDI 1 is switched on, but no video is arriving here."
        );
        assert!(advice.unwrap().contains("Switch on the picture source"));
        assert!(!status.ready_to_test());
    }

    #[test]
    fn a_live_channel_says_ready_to_test_with_no_advice() {
        let status = status_with(vec![
            channel("SDI 1", ChannelState::Live),
            channel("SDI 2", ChannelState::Idle),
        ]);
        let (headline, advice) = summarize(&status);
        assert_eq!(
            headline,
            "SDI 1 is sending 1920x1080p60 and it is arriving here. Ready to test."
        );
        assert!(advice.is_none());
        assert!(status.ready_to_test());
    }

    #[test]
    fn several_live_channels_are_counted_rather_than_listed_one_by_one() {
        let status = status_with(vec![
            channel("SDI 1", ChannelState::Live),
            channel("SDI 2", ChannelState::Live),
        ]);
        assert!(summarize(&status).0.starts_with("2 channels are sending"));
    }

    #[test]
    fn everything_off_tells_the_operator_the_tool_will_do_it() {
        let status = status_with(vec![channel("SDI 1", ChannelState::Idle)]);
        let (headline, advice) = summarize(&status);
        assert_eq!(headline, "Nothing is transmitting.");
        assert!(advice.unwrap().contains("switch a channel on for you"));
    }

    /// R-25 task 4: the manual path is first-class. A converter typed
    /// into Settings that answers 500 is the same fault as a discovered
    /// one, and must not read as "cannot reach the device" — that is the
    /// twenty minutes of 2026-08-31 spent suspecting our own code.
    #[test]
    fn a_typed_in_device_answering_500_is_told_to_be_power_cycled() {
        let (headline, advice, detail) = describe_device_failure(
            &NmosError::Refused {
                status: 500,
                path: "/x-nmos/node/v1.3/senders".into(),
                detail: "internal error".into(),
            },
            "10.0.0.2:8090",
        );

        assert!(
            headline.contains("10.0.0.2:8090") && headline.contains("answering"),
            "it has to say the box is answering, which is what makes it different \
             from an absent one: {headline}"
        );
        assert!(advice.starts_with("Power-cycle"), "{advice}");
        assert!(detail.contains("500"), "{detail}");
    }

    /// And nothing else changes: every other failure keeps the client's
    /// own wording.
    #[test]
    fn other_device_failures_keep_the_words_they_had() {
        let error = NmosError::Unreachable {
            endpoint: "10.0.0.2:8090".into(),
            detail: "connection refused".into(),
        };
        let (headline, advice, _) = describe_device_failure(&error, "10.0.0.2:8090");
        assert_eq!(headline, capitalize(&error.to_string()));
        assert_eq!(advice, error.what_to_do());

        // A 404 is not a sick service — it is a device that does not have
        // the thing we asked for, and says so in its own words.
        let (headline, _, _) = describe_device_failure(
            &NmosError::Refused {
                status: 404,
                path: "/x-nmos/node/v1.3/senders".into(),
                detail: String::new(),
            },
            "10.0.0.2:8090",
        );
        assert!(!headline.contains("answering"), "{headline}");
    }

    #[test]
    fn a_machine_that_has_not_been_set_up_is_told_so_not_shown_a_fault() {
        // What an install with no settings yet looks like: a client whose
        // endpoint is a port and nothing else.
        assert!(!names_a_device(":8090"));
        assert!(!names_a_device("   :8090"));
        assert!(names_a_device("10.9.9.2:8090"));
        assert!(names_a_device("box.local:8090"));

        let mut status = status_with(vec![]);
        status.interface_name = String::new();
        let (headline, advice) = summarize(&status);
        assert_eq!(
            headline,
            "No network interface has been chosen for this machine."
        );
        assert!(advice.unwrap().contains("Settings"));
    }

    #[test]
    fn no_device_control_address_says_what_still_works_rather_than_whats_missing() {
        // R-17: an unconfigured control address is a normal state, not a
        // fault, and the operator is told what already works without one —
        // which needs a real, addressed interface (R-28 made an addressless
        // one outrank this), so this asks the machine running the test for
        // one rather than naming a NIC that may not exist here.
        use lunalux_nmos::TcpTransport;
        let device: NmosClient<TcpTransport> = NmosClient::connect("", 8090);
        let send = SocketAddrV4::new(Ipv4Addr::new(239, 21, 10, 1), 5004);
        let receive = SocketAddrV4::new(Ipv4Addr::new(239, 21, 10, 2), 5004);
        let status = poll(&device, &an_addressed_interface(), false, send, receive);

        assert!(!status.device_configured);
        assert!(
            !status.headline.to_lowercase().contains("video device"),
            "{}",
            status.headline
        );
        assert!(
            status.headline.contains("still work"),
            "{}",
            status.headline
        );
        let advice = status.advice.expect("a no-device poll explains itself");
        // Names both configured groups — the addresses that actually carry
        // video — so the operator learns what this machine is set up to do
        // rather than what it lacks.
        assert!(advice.contains(&send.to_string()), "{advice}");
        assert!(advice.contains(&receive.ip().to_string()), "{advice}");
        assert!(!advice.to_lowercase().contains("video device"), "{advice}");
        // Deliberately *not* asserting a command line. An earlier version
        // of this test required the string "--synthetic", which pinned the
        // page to teaching terminal flags — the habit R2 exists to remove.
        // Naming the tools is allowed; requiring an invocation is not.
        assert!(
            !advice.contains("--addr") && !advice.contains("--port"),
            "the operator surface should not be handing out command lines: {advice}"
        );
        // R-18: the interim "use the CLI tools" wording is gone. The advice
        // now points at the catalog entry that needs no device instead.
        assert!(!advice.contains("lunalux-pattern"), "{advice}");
        assert!(!advice.contains("lunalux-viewer-dev"), "{advice}");
        assert!(advice.contains("Loopback check"), "{advice}");
        assert!(advice.to_lowercase().contains("click"), "{advice}");
    }

    #[test]
    fn no_address_on_the_bench_interface_is_reported_before_anything_else() {
        let mut status = status_with(vec![channel("SDI 1", ChannelState::Live)]);
        status.interface_address = None;
        let (headline, advice) = summarize(&status);
        assert!(headline.contains("no network address on en5"));
        assert!(advice.unwrap().contains("bench network cable"));
        assert!(!status.ready_to_test());
    }

    /// R-28: this is the bug itself. `bridge0` always exists on macOS, so
    /// a machine with no address on it still names an interface — and the
    /// old headline check ran *after* "is a device configured", so this
    /// blocking problem hid behind "sending, receiving, and loopback all
    /// still work", which is false the moment nothing has an address.
    #[test]
    fn an_addressless_configured_interface_outranks_no_device_configured() {
        use lunalux_nmos::TcpTransport;
        let device: NmosClient<TcpTransport> = NmosClient::connect("", 8090);
        let send = SocketAddrV4::new(Ipv4Addr::new(239, 21, 10, 1), 5004);
        let receive = SocketAddrV4::new(Ipv4Addr::new(239, 21, 10, 2), 5004);
        // Not a real interface, so it resolves with no address — the same
        // shape as bridge0 with nothing plugged into Thunderbolt.
        let status = poll(&device, "bridge0", false, send, receive);

        assert!(!status.device_configured, "the bug needs both true at once");
        assert!(
            status.headline.contains("no network address on bridge0"),
            "{}",
            status.headline
        );
        assert!(
            !status.headline.contains("still work"),
            "an addressless interface makes that claim false: {}",
            status.headline
        );
        assert!(
            status.headline.contains("Thunderbolt Bridge"),
            "bridge0 earns its own sentence: {}",
            status.headline
        );
    }

    #[test]
    fn an_input_with_no_picture_is_a_cabling_message() {
        let status = status_with(vec![channel("SDI 1", ChannelState::NoSignal)]);
        let (headline, advice) = summarize(&status);
        assert_eq!(headline, "The video device has no picture on any input.");
        assert!(advice
            .unwrap()
            .contains("plug it into one of the device's inputs"));
    }
}
