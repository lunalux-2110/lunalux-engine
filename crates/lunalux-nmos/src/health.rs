//! Whether a node that ought to be there is working — and, when it is not,
//! which of the four failures it is.
//!
//! # Why this exists
//!
//! On 2026-08-31 the bench converter stopped appearing in the NMOS tab. It
//! was pingable at 0.46 ms, its port 8090 accepted TCP connections, and
//! every path on it answered `HTTP 500`: its control software had fallen
//! over inside a box that was otherwise perfectly alive. It had also
//! stopped advertising itself, so discovery — which only ever reports what
//! is on the network *now* — listed the local node and nothing else,
//! exactly as it would if the converter had never existed. Twenty minutes
//! went into suspecting LunaLux's own discovery code before a `dns-sd`
//! browse and a `curl` showed where the fault actually was.
//!
//! Everything needed to say so was already known: this machine had talked
//! to that node minutes earlier, the connection still opened, and the
//! error was explicit. Silence was the one answer not supported by the
//! evidence. So [`look`] goes and asks, once, and returns a
//! [`NodeCondition`] that names the box and says what to do about it.
//!
//! # The four answers
//!
//! They are four because they send an operator to four different places:
//!
//! | Condition | What it means | Where it sends you |
//! |---|---|---|
//! | [`NodeCondition::NothingListening`] | the machine is up and refused the connection | its software |
//! | [`NodeCondition::NotAnswering`] | nothing came back at all | its power and its cable |
//! | [`NodeCondition::ServiceFailing`] | it answers, with errors | power-cycle it |
//! | [`NodeCondition::NotNmos`] | something else is on that address | its address |
//!
//! Collapsing any of them into "cannot reach the device" is what made the
//! afternoon expensive.
//!
//! # One request
//!
//! A look is a single `GET` of one path, and it is asked through
//! [`HttpTransport`] rather than through [`crate::NmosClient`] on purpose:
//! the client retries reads three times (a busy device is worth a second
//! go), and a diagnosis must not multiply into three timeouts against a
//! box that is already known to be sick.
//!
//! Which path is the caller's choice, and it matters. [`NODE_API_ROOT`] is
//! the unversioned base every IS-04 node is meant to answer with the list
//! of versions it serves, and it is the right question for a node nothing
//! is known about. But a node this machine has *talked to* has already
//! said which version it serves, and the versioned root under it is a path
//! we have hardware evidence for — every peek at the bench converter since
//! M2-08 has gone through one. Asking a path a device might not implement
//! would turn a sick node into "something else took the port", which is
//! the wrong end of the room. So a caller that knows the version passes
//! `/x-nmos/node/v1.3/`, and only a caller that does not falls back to the
//! base.

use crate::http::{HttpTransport, Method, TransportError};

/// The unversioned Node API base, `/x-nmos/node/`.
///
/// IS-04 has every node answer this with the versions it serves, so it is
/// the one path that can be asked for without first knowing which version
/// the node speaks — which matters here, because a node worth probing is
/// usually one that has stopped saying anything about itself.
pub const NODE_API_ROOT: &str = "/x-nmos/node/";

/// The first line of a device's error body, trimmed, for a log.
fn first_line(body: &str) -> String {
    body.lines().next().unwrap_or("").trim().to_string()
}

/// How a sentence refers to the box when it has already named the address.
///
/// A discovered node is known by the name it advertised; a device somebody
/// typed into Settings is known only by where it is, and calling it "the
/// device" beats repeating its address twice in one sentence.
fn short(name: Option<&str>) -> String {
    name.unwrap_or("the device").to_string()
}

/// The longer form, for a sentence that has not named the address yet.
fn full(name: Option<&str>, endpoint: &str) -> String {
    match name {
        Some(name) => format!("{name} at {endpoint}"),
        None => format!("the device at {endpoint}"),
    }
}

/// What one look at a node found.
///
/// Every variant carries a `detail` for the log and answers [`say`] and
/// [`what_to_do`] for the person — the two-sentence rule this crate's
/// errors follow ([`crate::NmosError`]), applied to a node rather than to
/// a request.
///
/// [`say`]: NodeCondition::say
/// [`what_to_do`]: NodeCondition::what_to_do
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeCondition {
    /// It answered the way a node should. Nothing to report.
    Answering {
        /// The status it answered with, for a log.
        status: u16,
    },

    /// The connection was refused.
    ///
    /// This is a machine that is **up**: something has to be running to
    /// refuse a connection. What has stopped is whatever was listening on
    /// that port, which makes it a software fault and not a cabling one.
    NothingListening {
        /// The socket failure, for a log.
        detail: String,
    },

    /// Nothing came back within the time allowed — no refusal, no answer.
    ///
    /// Powered off, unplugged, on another network, or behind something
    /// that drops rather than rejects.
    NotAnswering { detail: String },

    /// It is answering, and every answer is an error.
    ///
    /// The fault that cost the afternoon this module was written for: the
    /// box is alive, its network is fine, and the service inside it has
    /// fallen over. Nothing short of restarting that service fixes it, and
    /// on a converter that means the power switch.
    ServiceFailing {
        /// The 5xx it gave, for a log.
        status: u16,
        detail: String,
    },

    /// Something is listening and answering, but it is not a node.
    ///
    /// A different box picked up that address from DHCP, or a web
    /// interface is on the port the API used to be on.
    NotNmos { detail: String },
}

impl NodeCondition {
    /// Whether the node is working. Everything else is worth telling
    /// somebody about.
    pub fn is_answering(&self) -> bool {
        matches!(self, NodeCondition::Answering { .. })
    }

    /// One sentence saying what is wrong, naming the box and the address.
    ///
    /// `name` is what the operator calls it — the name a node advertised
    /// itself under. `None` is the manual path: a device typed into
    /// Settings has no name but its address, and "10.0.0.2 at
    /// 10.0.0.2:8090" is not a sentence anybody wants to read. Both paths
    /// get the same words otherwise, because it is the same fault.
    pub fn say(&self, name: Option<&str>, endpoint: &str) -> String {
        match self {
            NodeCondition::Answering { .. } => format!("{} is answering normally.", short(name)),
            // A refusal takes a machine: something has to be up to send
            // one. That is the whole difference from the case below, and
            // it is the difference between checking software and checking
            // cables.
            NodeCondition::NothingListening { .. } => format!(
                "{} is still there, but nothing is listening on {endpoint} any more.",
                short(name)
            ),
            NodeCondition::NotAnswering { .. } => format!(
                "{} is not answering at {endpoint} — nothing came back at all.",
                short(name)
            ),
            NodeCondition::ServiceFailing { .. } => format!(
                "{} is answering, but everything LunaLux asks it comes back as an error.",
                full(name, endpoint)
            ),
            NodeCondition::NotNmos { .. } => format!(
                "Something is answering at {endpoint}, but not the way {} does — another \
                 device or program may have taken that address.",
                short(name)
            ),
        }
    }

    /// The operator's next physical or practical action, in one sentence.
    pub fn what_to_do(&self, name: Option<&str>, endpoint: &str) -> String {
        match self {
            NodeCondition::Answering { .. } => "Nothing — it is working.".to_string(),
            NodeCondition::NothingListening { .. } => format!(
                "The box is running, so this is its software and not its cabling: restart the \
                 control service on {}, or power-cycle it.",
                short(name)
            ),
            NodeCondition::NotAnswering { .. } => format!(
                "Check that {} is powered on and its network cable is plugged in at both ends.",
                short(name)
            ),
            // The sentence the whole task exists for. It has to name the
            // box and it has to say "power-cycle": an operator told only
            // that a device is "unavailable" goes and checks the cables on
            // a box whose cables are fine.
            NodeCondition::ServiceFailing { .. } => format!(
                "Power-cycle {}. The box is running and the part of it that answers LunaLux \
                 has stopped, which a restart is the only thing that fixes.",
                short(name)
            ),
            NodeCondition::NotNmos { .. } => format!(
                "Check that {endpoint} is still {}'s address — an address gets handed to a \
                 different box when one is switched off and another comes up.",
                short(name)
            ),
        }
    }

    /// The developer-facing detail behind the sentence: the status, the
    /// socket error, or what was wrong with the answer.
    pub fn detail(&self) -> String {
        match self {
            NodeCondition::Answering { status } => format!("HTTP {status} from {NODE_API_ROOT}"),
            NodeCondition::ServiceFailing { status, detail } => {
                if detail.is_empty() {
                    format!("HTTP {status} from {NODE_API_ROOT}")
                } else {
                    format!("HTTP {status} from {NODE_API_ROOT}: {detail}")
                }
            }
            NodeCondition::NothingListening { detail }
            | NodeCondition::NotAnswering { detail }
            | NodeCondition::NotNmos { detail } => detail.clone(),
        }
    }

    /// A short tag for a log line or a test, never shown to an operator.
    pub fn kind(&self) -> &'static str {
        match self {
            NodeCondition::Answering { .. } => "answering",
            NodeCondition::NothingListening { .. } => "nothing-listening",
            NodeCondition::NotAnswering { .. } => "not-answering",
            NodeCondition::ServiceFailing { .. } => "service-failing",
            NodeCondition::NotNmos { .. } => "not-nmos",
        }
    }
}

/// Asks a node once whether it is working, and classifies the answer.
///
/// One request, no retries — see the module docs. The transport's own
/// timeout is the whole budget, so a caller sweeping several nodes gives
/// it a short one. `path` is the node's versioned API root where that is
/// known and [`NODE_API_ROOT`] otherwise; see the module docs for why the
/// difference is worth caring about.
pub fn look<T: HttpTransport>(transport: &T, path: &str) -> NodeCondition {
    match transport.request(Method::Get, path, None) {
        // A refusal is a machine saying no, which means there is a machine.
        Err(TransportError::Unreachable(detail)) => NodeCondition::NothingListening { detail },
        Err(TransportError::TimedOut(detail)) => NodeCondition::NotAnswering { detail },
        // Bytes came back that were not HTTP we could read — that is
        // something else on the port, not a node having a bad day.
        Err(TransportError::Protocol(detail)) => NodeCondition::NotNmos { detail },
        Ok(response) if (500..600).contains(&response.status) => NodeCondition::ServiceFailing {
            status: response.status,
            detail: first_line(&response.body),
        },
        // A node answers its own base path. Anything that 404s or asks for
        // a login there is a web server, not the API we remember.
        Ok(response) if !response.is_success() => NodeCondition::NotNmos {
            detail: format!(
                "HTTP {} from {path}: {}",
                response.status,
                first_line(&response.body)
            ),
        },
        Ok(response) if looks_like_a_node(&response.body) => NodeCondition::Answering {
            status: response.status,
        },
        Ok(response) => NodeCondition::NotNmos {
            detail: format!(
                "{path} answered {} with {}",
                response.status,
                describe_body(&response.body)
            ),
        },
    }
}

/// Whether a body could plausibly have come from a Node API base path.
///
/// Deliberately lenient: IS-04 says this returns a JSON array of version
/// strings, but the question being asked is "is a node on this port or is
/// something else", and any JSON document is a better answer to that than
/// a login page. Being strict here would report a node with an unusual
/// base path as an impostor, which is a worse mistake than missing one.
fn looks_like_a_node(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body).is_ok()
}

/// What came back instead, short enough for a log line.
fn describe_body(body: &str) -> String {
    let start = first_line(body);
    let start: String = start.chars().take(60).collect();
    if start.is_empty() {
        format!("an empty body ({} bytes)", body.len())
    } else {
        format!("{start:?}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;

    /// A node in whatever state a test needs, without a socket.
    struct Fake(Result<HttpResponse, TransportError>);

    impl HttpTransport for Fake {
        fn endpoint(&self) -> String {
            "10.0.0.2:8090".into()
        }
        fn request(
            &self,
            _method: Method,
            _path: &str,
            _json_body: Option<&str>,
        ) -> Result<HttpResponse, TransportError> {
            self.0.clone()
        }
    }

    fn answering(status: u16, body: &str) -> NodeCondition {
        look(
            &Fake(Ok(HttpResponse {
                status,
                body: body.to_string(),
            })),
            NODE_API_ROOT,
        )
    }

    #[test]
    fn a_node_that_answers_its_base_path_is_working() {
        let condition = answering(200, r#"["v1.0/","v1.3/"]"#);
        assert!(condition.is_answering(), "{condition:?}");
    }

    /// The fault this module was written for.
    #[test]
    fn a_node_answering_500_is_answering_but_broken() {
        let condition = answering(500, "{\"code\":500,\"error\":\"internal\"}");
        assert_eq!(condition.kind(), "service-failing");
        assert!(!condition.is_answering());

        let said = condition.say(Some("IP-Video-Converter-3x3G"), "10.0.0.2:8090");
        assert!(said.contains("IP-Video-Converter-3x3G"), "{said}");
        assert!(said.contains("10.0.0.2:8090"), "{said}");
        assert!(said.contains("answering"), "{said}");

        let advice = condition.what_to_do(Some("IP-Video-Converter-3x3G"), "10.0.0.2:8090");
        assert!(advice.contains("Power-cycle"), "{advice}");
        assert!(advice.contains("IP-Video-Converter-3x3G"), "{advice}");
        assert!(condition.detail().contains("500"));
    }

    #[test]
    fn every_5xx_is_the_same_diagnosis() {
        for status in [500, 502, 503, 599] {
            assert_eq!(answering(status, "").kind(), "service-failing", "{status}");
        }
    }

    #[test]
    fn a_refused_connection_says_the_machine_is_there_and_the_service_is_not() {
        let condition = look(
            &Fake(Err(TransportError::Unreachable(
                "10.0.0.2:8090: Connection refused (os error 61)".into(),
            ))),
            NODE_API_ROOT,
        );
        assert_eq!(condition.kind(), "nothing-listening");
        let said = condition.say(Some("the converter"), "10.0.0.2:8090");
        assert!(
            said.contains("nothing is listening on 10.0.0.2:8090 any more"),
            "{said}"
        );
        assert!(condition.detail().contains("Connection refused"));
    }

    #[test]
    fn silence_asks_about_power_rather_than_about_software() {
        let condition = look(
            &Fake(Err(TransportError::TimedOut(
                "reading the answer: timed out".into(),
            ))),
            NODE_API_ROOT,
        );
        assert_eq!(condition.kind(), "not-answering");
        let said = condition.say(Some("the converter"), "10.0.0.2:8090");
        assert!(said.contains("not answering"), "{said}");
        let advice = condition.what_to_do(Some("the converter"), "10.0.0.2:8090");
        assert!(advice.contains("powered on"), "{advice}");
    }

    /// The two silences must not collapse into one another: this is the
    /// distinction the whole transport change was made for.
    #[test]
    fn a_refusal_and_a_silence_are_not_the_same_report() {
        let refused = look(
            &Fake(Err(TransportError::Unreachable("refused".into()))),
            NODE_API_ROOT,
        );
        let silent = look(
            &Fake(Err(TransportError::TimedOut("timed out".into()))),
            NODE_API_ROOT,
        );
        assert_ne!(refused.kind(), silent.kind());
        assert_ne!(
            refused.say(Some("box"), "10.0.0.2:8090"),
            silent.say(Some("box"), "10.0.0.2:8090")
        );
        assert_ne!(
            refused.what_to_do(Some("box"), "10.0.0.2:8090"),
            silent.what_to_do(Some("box"), "10.0.0.2:8090")
        );
    }

    #[test]
    fn a_web_page_on_the_port_is_something_else_not_a_sick_node() {
        let condition = answering(200, "<!doctype html><html><body>Login</body></html>");
        assert_eq!(condition.kind(), "not-nmos");
        let said = condition.say(Some("the converter"), "10.0.0.2:8090");
        assert!(said.contains("not the way the converter does"), "{said}");
        assert!(condition
            .what_to_do(Some("the converter"), "10.0.0.2:8090")
            .contains("still the converter's address"));
    }

    #[test]
    fn a_404_on_the_base_path_is_something_else_too() {
        assert_eq!(answering(404, "not found").kind(), "not-nmos");
    }

    #[test]
    fn bytes_that_were_not_http_are_something_else_on_the_port() {
        let condition = look(
            &Fake(Err(TransportError::Protocol(
                "expected an HTTP status, got \"SSH-2.0-OpenSSH\"".into(),
            ))),
            NODE_API_ROOT,
        );
        assert_eq!(condition.kind(), "not-nmos");
    }

    /// The house rule from `error.rs`, applied to this module's sentences:
    /// the operator's two lines say what is wrong and what to do, in words
    /// that need no specification to understand.
    #[test]
    fn nothing_an_operator_reads_mentions_the_protocol() {
        let jargon = [
            "NMOS", "IS-04", "IS-05", "HTTP", "5xx", "500", "JSON", "API", "TCP", "x-nmos",
        ];
        let conditions = [
            answering(200, "[]"),
            answering(500, "boom"),
            answering(404, ""),
            answering(200, "<html>"),
            look(
                &Fake(Err(TransportError::Unreachable("refused".into()))),
                NODE_API_ROOT,
            ),
            look(
                &Fake(Err(TransportError::TimedOut("timed out".into()))),
                NODE_API_ROOT,
            ),
            look(
                &Fake(Err(TransportError::Protocol("not http".into()))),
                NODE_API_ROOT,
            ),
        ];
        for condition in conditions {
            let sentence = format!(
                "{} {}",
                condition.say(Some("the converter"), "10.0.0.2:8090"),
                condition.what_to_do(Some("the converter"), "10.0.0.2:8090")
            );
            for word in jargon {
                assert!(
                    !sentence.contains(word),
                    "operator-facing text leaks {word:?}: {sentence}"
                );
            }
        }
    }

    /// The manual path (R-25 task 4): a device typed into Settings has no
    /// advertised name, so the sentence has to carry the whole story on
    /// the address alone — without saying it twice.
    #[test]
    fn a_typed_in_address_gets_the_same_words_without_a_name_to_repeat() {
        let condition = answering(500, "");
        let said = condition.say(None, "10.0.0.2:8090");
        assert_eq!(
            said,
            "the device at 10.0.0.2:8090 is answering, but everything LunaLux asks it comes \
             back as an error."
        );
        assert!(
            !said.contains("10.0.0.2:8090 at"),
            "the address must not be repeated: {said}"
        );

        let advice = condition.what_to_do(None, "10.0.0.2:8090");
        assert!(advice.starts_with("Power-cycle the device."), "{advice}");

        // Same fault, same diagnosis, whichever way the address arrived.
        assert_eq!(
            condition.kind(),
            answering(500, "").kind(),
            "a typed address and a discovered node are the same box"
        );
    }

    #[test]
    fn every_condition_names_the_box_it_is_about() {
        for condition in [
            answering(500, ""),
            answering(200, "<html>"),
            look(
                &Fake(Err(TransportError::Unreachable("refused".into()))),
                NODE_API_ROOT,
            ),
            look(
                &Fake(Err(TransportError::TimedOut("slow".into()))),
                NODE_API_ROOT,
            ),
        ] {
            let said = condition.say(Some("Converter 3"), "10.0.0.2:8090");
            assert!(
                said.contains("Converter 3") && said.contains("10.0.0.2:8090"),
                "{} does not name the box and the address: {said}",
                condition.kind()
            );
        }
    }
}
