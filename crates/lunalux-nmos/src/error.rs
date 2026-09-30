//! What can go wrong talking to an NMOS device, named the way the person
//! at the bench would name it.
//!
//! The bench tool puts these straight in front of an operator who does not
//! know what IS-05 is, so the rule from the M2-08 brief applies here rather
//! than in the UI layer: **one sentence for what is wrong
//! ([`Display`](std::fmt::Display)), one sentence for what to do about it
//! ([`NmosError::what_to_do`])**. "Sender 709b6c4f… master_enable false" is
//! a bug; "SDI 1 is not transmitting" is the fix.
//!
//! HTTP status codes and JSON paths still appear — in the *detail* of a
//! variant, so a developer reading a log can find the endpoint — but never
//! as the whole message.

use std::fmt;

/// A failure talking to an NMOS node.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NmosError {
    /// The device did not answer at all: wrong address, powered off, cable
    /// out, or a firewall in between.
    #[error("cannot reach the video device at {endpoint}")]
    Unreachable {
        /// `host:port` we tried.
        endpoint: String,
        /// The underlying socket failure, for logs.
        detail: String,
    },

    /// Something answered, but not the API we expect at that address.
    #[error("the device at {endpoint} answered, but not like a video device we know")]
    NotAnNmosDevice {
        endpoint: String,
        /// What was wrong with the response, for logs.
        detail: String,
    },

    /// A request came back with a status we cannot use.
    #[error("the video device refused a request ({status})")]
    Refused {
        /// HTTP status code.
        status: u16,
        /// Request path, for logs.
        path: String,
        /// First line of the device's error body, if it sent one.
        detail: String,
    },

    /// A receiver refused a picture at a frame rate it does not take.
    ///
    /// A bare `400` to the device — "SDP format refused" — which the generic
    /// [`NmosError::Refused`] would answer with "try again, then
    /// power-cycle": the wrong advice, because no amount of retrying makes
    /// a converter take a rate it does not do. Raised only for the rate a
    /// converter has been *measured* refusing (30 fps, at 720p and 1080p
    /// alike, with 60 taken — NMOS-FIX-01 2026-09-21, again 2026-09-23):
    /// every other refusal stays generic rather than being guessed at.
    #[error("\"{name}\" would not take a {width}x{height} picture at {rate} frames per second")]
    RateRefused {
        /// The receiver's name, e.g. `SDI 1`.
        name: String,
        width: u32,
        height: u32,
        /// The refused rate as a person reads it: `30`, `29.97`.
        rate: String,
        /// Status, path and the device's own words, for logs.
        detail: String,
    },

    /// The device answered, but the body was not the shape the NMOS specs
    /// promise (missing field, wrong type).
    #[error("the video device sent an answer this tool could not read")]
    BadResponse {
        /// Request path, for logs.
        path: String,
        /// What was missing or wrong, for logs.
        detail: String,
    },

    /// No sender on the device carries that name.
    #[error("this device has no video output called \"{name}\"")]
    NoSuchSender {
        /// The channel name asked for, e.g. `SDI 1`.
        name: String,
        /// The video outputs it does have, in the device's own words.
        available: Vec<String>,
    },

    /// The device has no video senders at all — it answered IS-04, but
    /// nothing on it sends video.
    #[error("this device has no video outputs at all")]
    NoVideoSenders,

    /// No receiver on the device carries that name.
    #[error("this device has no video input called \"{name}\"")]
    NoSuchReceiver {
        /// The channel name asked for, e.g. `SDI 1`.
        name: String,
        /// The video inputs it does have, in the device's own words.
        available: Vec<String>,
    },

    /// The device has no video receivers at all — it answered IS-04, but
    /// nothing on it decodes video from the network.
    #[error("this device has no video inputs at all")]
    NoVideoReceivers,

    /// A discovered node advertises no version of the Node API this
    /// client can read. Found rather than configured (M6-03): the node is
    /// on the network and worth listing, it simply cannot be talked to.
    #[error("{node} speaks {offered} of the NMOS API, and this LunaLux speaks {supported}")]
    NoSharedApiVersion {
        /// The node's advertised name.
        node: String,
        /// What its TXT record offered.
        offered: String,
        /// What this client can read.
        supported: String,
    },

    /// A discovered node serves its API over something this client has no
    /// way to speak — in practice `https`, which BCP-003-01 defines and
    /// this project has as an explicit v1 non-goal (`goals/lunalux-nmos.md`).
    #[error("{node} serves its NMOS API over {protocol}, which this LunaLux cannot speak")]
    UnsupportedApiProtocol { node: String, protocol: String },

    /// The device answered IS-04 but lists no IS-05 Connection API this
    /// client can use, so nothing on it can be patched.
    ///
    /// Found rather than assumed since M6-05: this client used to build an
    /// IS-05 URL and hope, which turned "this device does not do
    /// connection management" into an indistinguishable 404. A device says
    /// where its connection API is in its `controls` list, and this is
    /// what a device that says nothing usable there gets.
    #[error("\"{device}\" on {node} cannot be patched from here")]
    NoConnectionApi {
        /// The node's label, as an operator picked it out of the list.
        node: String,
        /// The device's label on that node, e.g. `SDI 1`.
        device: String,
        /// Every control the device did list, verbatim — the brief's
        /// "name what it did list", kept exact because the next person to
        /// read it is comparing it against a spec.
        offered: String,
        /// Whether it has a connection API and merely wants a login for
        /// it. A different problem, and a different thing to do about it.
        needs_authorization: bool,
    },

    /// The sender exists but the device will not describe its stream —
    /// with this hardware that means nothing is plugged into that input.
    #[error("\"{name}\" is not describing a video stream")]
    NoTransportFile {
        /// The channel name, e.g. `SDI 1`.
        name: String,
        /// Why the SDP was unusable, for logs.
        detail: String,
    },

    /// The transport file arrived but would not parse as SDP.
    #[error("the stream description for \"{name}\" could not be understood")]
    BadTransportFile {
        /// The channel name, e.g. `SDI 1`.
        name: String,
        /// The SDP parse error, for logs.
        detail: String,
    },
}

impl NmosError {
    /// The operator's next physical or practical action, in one sentence.
    ///
    /// Every variant has one. A test that cannot run has to say why *and*
    /// what to do about it (M2-08 brief), and "what to do" is not something
    /// a UI layer can invent from an error code.
    pub fn what_to_do(&self) -> String {
        match self {
            NmosError::Unreachable { endpoint, .. } => format!(
                "Check that the device is powered on and its network cable is plugged in, \
                 then check that {endpoint} is the right address for it."
            ),
            NmosError::NotAnNmosDevice { endpoint, .. } => format!(
                "Something else is answering at {endpoint}. Check the address and port \
                 against the device's network settings."
            ),
            NmosError::Refused { .. } => {
                "The device is reachable but would not do this. Try again, and if it keeps \
                 refusing, power-cycle the device."
                    .to_string()
            }
            NmosError::RateRefused { rate, .. } => format!(
                "Converters like this one take 60 frames per second and refuse {rate}. Set \
                 the source to 60 (in OBS: Settings, Video, Common FPS Values) and patch \
                 again."
            ),
            NmosError::BadResponse { .. } => {
                "This is a fault in the device's answer, not something you did — report it \
                 with the log line next to this message."
                    .to_string()
            }
            NmosError::NoSuchSender { available, .. } => {
                if available.is_empty() {
                    "This device is showing no video outputs at all — check that it is the \
                     device you meant."
                        .to_string()
                } else {
                    format!(
                        "Pick one of the outputs this device does have: {}.",
                        available.join(", ")
                    )
                }
            }
            NmosError::NoSharedApiVersion { node, .. } => format!(
                "{node} is on the network but speaks a version of NMOS this LunaLux does not. \
                 Update LunaLux, or drive that device from its own web page."
            ),
            NmosError::UnsupportedApiProtocol { node, .. } => format!(
                "{node} wants a secure connection, which this LunaLux cannot make yet. Set that \
                 device to plain HTTP if it allows it, or drive it from its own web page."
            ),
            NmosError::NoVideoSenders => {
                "Check that this is the video device you meant, and that it has finished \
                 starting up."
                    .to_string()
            }
            NmosError::NoSuchReceiver { available, .. } => {
                if available.is_empty() {
                    "This device is showing no video inputs at all — check that it is the \
                     device you meant."
                        .to_string()
                } else {
                    format!(
                        "Pick one of the inputs this device does have: {}.",
                        available.join(", ")
                    )
                }
            }
            NmosError::NoVideoReceivers => {
                "Check that this is the video device you meant, and that it has finished \
                 starting up."
                    .to_string()
            }
            NmosError::NoConnectionApi {
                device,
                needs_authorization,
                ..
            } => {
                if *needs_authorization {
                    format!(
                        "{device} will only take routing changes from a signed-in controller, \
                         which this LunaLux cannot be yet — route it from the device's own web \
                         page."
                    )
                } else {
                    format!(
                        "{device} does not say where to send routing changes, so LunaLux will \
                         not guess at one. Check that connection management is switched on for \
                         it, or route it from the device's own web page."
                    )
                }
            }
            NmosError::NoTransportFile { name, .. } => format!(
                "Plug a video source into the {name} input and switch it on — the device \
                 only describes a stream once it has a signal to send."
            ),
            NmosError::BadTransportFile { .. } => {
                "The device described its stream in a way this tool does not understand yet \
                 — report it with the log line next to this message."
                    .to_string()
            }
        }
    }

    /// The developer-facing detail behind the plain-English message: the
    /// endpoint, status, or parse error. Empty when there is nothing to add.
    pub fn detail(&self) -> String {
        match self {
            NmosError::Unreachable { detail, .. } | NmosError::NotAnNmosDevice { detail, .. } => {
                detail.clone()
            }
            NmosError::Refused {
                status,
                path,
                detail,
            } => {
                if detail.is_empty() {
                    format!("HTTP {status} from {path}")
                } else {
                    format!("HTTP {status} from {path}: {detail}")
                }
            }
            NmosError::RateRefused { detail, .. } => detail.clone(),
            NmosError::BadResponse { path, detail } => format!("{path}: {detail}"),
            NmosError::NoSuchSender { available, .. } => {
                format!("device offers: [{}]", available.join(", "))
            }
            NmosError::NoVideoSenders => String::new(),
            NmosError::NoSuchReceiver { available, .. } => {
                format!("device offers: [{}]", available.join(", "))
            }
            NmosError::NoVideoReceivers => String::new(),
            // The brief's "name what it did list", kept verbatim and kept
            // here: the next person to read it is holding a spec, and this
            // is where this crate puts text written for them rather than
            // for the operator.
            NmosError::NoConnectionApi { offered, .. } => format!("device lists: [{offered}]"),
            NmosError::NoTransportFile { detail, .. }
            | NmosError::BadTransportFile { detail, .. } => detail.clone(),
            NmosError::NoSharedApiVersion {
                offered, supported, ..
            } => format!("node offers: [{offered}]; this client reads: [{supported}]"),
            NmosError::UnsupportedApiProtocol { protocol, .. } => format!("api_proto={protocol}"),
        }
    }
}

/// Both halves of an [`NmosError`] on one line, for logs and CLI output.
/// The UI shows the two sentences separately.
pub struct Explained<'a>(pub &'a NmosError);

impl fmt::Display for Explained<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} — {}", self.0, self.0.what_to_do())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_never_mention_the_protocol_to_the_operator() {
        // The brief's rule: no jargon in the sentence the operator reads.
        // (Statuses and paths live in `detail()`, which the UI logs.)
        let jargon = [
            "master_enable",
            "IS-05",
            "IS-04",
            "SDP",
            "NMOS",
            "PATCH",
            "HTTP",
            // R-49: nor a command to type.
            "sudo",
            "bash ",
            "systemctl",
        ];
        let errors = [
            NmosError::Unreachable {
                endpoint: "10.0.0.2:8090".into(),
                detail: "connection refused".into(),
            },
            NmosError::NotAnNmosDevice {
                endpoint: "10.0.0.2:8090".into(),
                detail: "not json".into(),
            },
            NmosError::Refused {
                status: 500,
                path: "/x-nmos/…".into(),
                detail: String::new(),
            },
            NmosError::RateRefused {
                name: "SDI 1".into(),
                width: 1280,
                height: 720,
                rate: "30".into(),
                detail: "HTTP 400 from /x-nmos/…: SDP format refused".into(),
            },
            NmosError::BadResponse {
                path: "/x-nmos/…".into(),
                detail: "no id".into(),
            },
            NmosError::NoSuchSender {
                name: "SDI 9".into(),
                available: vec!["SDI 1".into()],
            },
            NmosError::NoVideoSenders,
            NmosError::NoSuchReceiver {
                name: "SDI 9".into(),
                available: vec!["SDI 1".into()],
            },
            NmosError::NoVideoReceivers,
            NmosError::NoTransportFile {
                name: "SDI 2".into(),
                detail: "no m=video".into(),
            },
            NmosError::BadTransportFile {
                name: "SDI 2".into(),
                detail: "line 4".into(),
            },
            NmosError::NoConnectionApi {
                node: "Bench Mac".into(),
                device: "SDI 1".into(),
                offered: "urn:x-nmos:control:manifest-base/v1.0".into(),
                needs_authorization: false,
            },
            NmosError::NoConnectionApi {
                node: "Bench Mac".into(),
                device: "SDI 1".into(),
                offered: "urn:x-nmos:control:sr-ctrl/v1.1".into(),
                needs_authorization: true,
            },
        ];
        for error in errors {
            let sentence = format!("{error} {}", error.what_to_do());
            for word in jargon {
                assert!(
                    !sentence.contains(word),
                    "operator-facing text leaks {word:?}: {sentence}"
                );
            }
            assert!(!error.what_to_do().is_empty(), "{error} has no advice");
        }
    }

    #[test]
    fn no_such_sender_lists_what_the_device_does_have() {
        let error = NmosError::NoSuchSender {
            name: "SDI 4".into(),
            available: vec!["SDI 1".into(), "SDI 2".into()],
        };
        assert_eq!(
            error.to_string(),
            "this device has no video output called \"SDI 4\""
        );
        assert!(error.what_to_do().contains("SDI 1, SDI 2"));
    }

    #[test]
    fn no_such_receiver_lists_what_the_device_does_have() {
        let error = NmosError::NoSuchReceiver {
            name: "SDI 4".into(),
            available: vec!["SDI 1".into(), "SDI 2".into()],
        };
        assert_eq!(
            error.to_string(),
            "this device has no video input called \"SDI 4\""
        );
        assert!(error.what_to_do().contains("SDI 1, SDI 2"));
    }

    #[test]
    fn missing_transport_file_names_the_input_to_plug_into() {
        let error = NmosError::NoTransportFile {
            name: "SDI 2".into(),
            detail: "empty body".into(),
        };
        assert!(error.what_to_do().contains("SDI 2 input"));
    }
}
