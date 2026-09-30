//! The IS-05 Connection API, as a function from a request to a response.
//!
//! Same shape as [`crate::api`] and for the same reason (ADR 0018): this
//! answers requests, it does not accept them. A host reads a method, a path
//! and a body off whatever server it already has and writes back the
//! [`ApiResponse`].
//!
//! # What is here
//!
//! v1.1's single-resource surface for **receivers and senders** —
//! `constraints`, `staged`, `active`, plus `transportfile` on a sender —
//! the two bulk endpoints, the base paths, and immediate and scheduled
//! activations.
//!
//! # Which senders are listed, and why that changed
//!
//! Only the ones a controller can actually start
//! ([`crate::SenderRegistration::controllable`]). M6-04 listed none at all
//! and argued that LunaLux's senders are started by the thing generating
//! their pictures, so a sender here would be one a controller could PATCH
//! and watch do nothing.
//!
//! M6-07 keeps the *reason* and changes the fact: the owner asked why
//! routing does not start a source — *"shouldn't a patch event start a
//! source sending as soon as its needed?"* — and a host may now declare a
//! **standing** sender whose activation starts the generator. Such a PATCH
//! is not one a controller watches do nothing; it is the one that makes
//! the picture exist. A sender that is not controllable is still absent
//! from this API rather than present and refusing, because "not mine to
//! start" and "not there" are different answers and a controller has to be
//! able to tell them apart. Every sender, controllable or not, stays fully
//! usable from IS-04, where a controller reads `manifest_href` and gets the
//! transport file.

use serde_json::{json, Value};

use crate::api::ApiResponse;
use crate::connection::{self, ActivationMode, ConnectionState, SenderConnectionState};
use crate::registry::NodeRegistry;
use crate::resource::CONNECTION_API_VERSION;
use crate::resource::TRANSPORT_BASE;
use crate::version::ResourceVersion;

/// What a receiver's activation asks of the host: show this, or stop.
///
/// Handed out by [`crate::Node::respond`] so the host can open, retarget or
/// close whatever it uses to show a stream — a viewer window, in Bench's
/// case. The node has already recorded the change by the time a host sees
/// this; a host that cannot carry it out says so and the node puts the
/// receiver back (see [`crate::Node`]'s docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverChange {
    /// The key the host registered this receiver under.
    pub key: String,
    /// Its label, for anything the host says to a person about it.
    pub label: String,
    /// Whether it should now be receiving.
    pub receiving: bool,
    /// The stream's description, when a controller supplied one. `None`
    /// means the controller staged transport parameters only — enough to
    /// join a group, not enough to decode a picture.
    pub sdp: Option<String>,
    /// The group and port it has settled on, when it has one.
    pub destination: Option<(String, u16)>,
    /// The IS-04 id of the sender the controller patched in, when it
    /// named one (IS-05 `sender_id`).
    pub sender_id: Option<String>,
    /// What the network calls that sender — its node's label and its own,
    /// `BMD Unit A · SDI 1` — so a tile can say so (MV-18). The node
    /// cannot know it and leaves it `None`; the host fills it in from its
    /// routing view as the change is handed to an app.
    pub sender_name: Option<String>,
}

/// What a sender's activation asks of the host: start sending this, or
/// stop.
///
/// The sender half of [`ReceiverChange`], and the whole of M6-07's *"our
/// own senders start on demand"*: a host that registers a controllable
/// sender ([`crate::SenderRegistration::controllable`]) starts or stops
/// whatever generates the pictures when one of these arrives. The node has
/// already recorded the change by the time the host sees it; a host that
/// cannot carry it out says so with [`crate::Node::sender_transmitting`],
/// and the sender goes back to not sending rather than claiming to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderChange {
    /// The key the host registered this sender under.
    pub key: String,
    /// Its label, for anything the host says to a person about it.
    pub label: String,
    /// Whether it should now be transmitting.
    pub transmitting: bool,
    /// The group and port it sends to, from its own transport file.
    pub destination: Option<(String, u16)>,
}

/// Whether `path` belongs to this API at all.
pub(crate) fn owns(path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or("");
    path == "/x-nmos/connection" || path.starts_with("/x-nmos/connection/")
}

/// One answer, and the changes a host has to carry out because of it.
pub(crate) struct Answer {
    pub(crate) response: ApiResponse,
    pub(crate) change: Option<ReceiverChange>,
    /// Any further receiver changes one request produced. Only a bulk
    /// change ever makes more than one, and none of them may be dropped.
    pub(crate) queued: Vec<ReceiverChange>,
    /// The senders one request started or stopped, in the order it did.
    pub(crate) senders: Vec<SenderChange>,
}

impl Answer {
    fn plain(response: ApiResponse) -> Self {
        Self {
            response,
            change: None,
            queued: Vec::new(),
            senders: Vec::new(),
        }
    }

    /// Every change this answer produced, in order.
    pub(crate) fn changes(self) -> (ApiResponse, Vec<ReceiverChange>, Vec<SenderChange>) {
        let mut changes: Vec<ReceiverChange> = self.change.into_iter().collect();
        changes.extend(self.queued);
        (self.response, changes, self.senders)
    }
}

pub(crate) fn respond(
    registry: &mut NodeRegistry,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Answer {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let method = method.to_ascii_uppercase();
    let trimmed = path.trim_end_matches('/');
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();

    // Everything below /x-nmos/connection/<version>; the two shallower
    // paths are version discovery and answer on their own.
    match segments.as_slice() {
        ["x-nmos", "connection"] => {
            return Answer::plain(read_only(
                &method,
                json!([format!("{CONNECTION_API_VERSION}/")]),
            ))
        }
        ["x-nmos", "connection", version] if *version == CONNECTION_API_VERSION => {
            return Answer::plain(read_only(&method, json!(["bulk/", "single/"])))
        }
        ["x-nmos", "connection", version, rest @ ..] => {
            if *version != CONNECTION_API_VERSION {
                return Answer::plain(ApiResponse::error(
                    404,
                    format!("This node speaks connection management {CONNECTION_API_VERSION}, not {version}."),
                    Some("GET /x-nmos/connection/ for the versions this node serves.".into()),
                ));
            }
            return route(registry, &method, rest, body);
        }
        _ => {}
    }
    Answer::plain(ApiResponse::error(
        404,
        "There is nothing at that path on this node's connection API.",
        None,
    ))
}

fn route(registry: &mut NodeRegistry, method: &str, rest: &[&str], body: Option<&str>) -> Answer {
    match rest {
        ["bulk"] => Answer::plain(read_only(method, json!(["senders/", "receivers/"]))),
        ["bulk", "senders"] => bulk_senders(registry, method, body),
        ["bulk", "receivers"] => bulk_receivers(registry, method, body),
        ["single"] => Answer::plain(read_only(method, json!(["senders/", "receivers/"]))),
        // Only the senders a controller can start — see this module's
        // own docs for why the others are absent rather than refusing.
        ["single", "senders"] => Answer::plain(read_only(
            method,
            Value::Array(
                registry
                    .controllable_senders()
                    .map(|s| json!(format!("{}/", s.sender.core.id)))
                    .collect(),
            ),
        )),
        ["single", "senders", id] => match registry.sender_index(id) {
            Some(_) => Answer::plain(read_only(
                method,
                json!([
                    "constraints/",
                    "staged/",
                    "active/",
                    "transportfile/",
                    "transporttype/"
                ]),
            )),
            None => Answer::plain(no_such_sender()),
        },
        ["single", "senders", id, "transporttype"] => match registry.sender_index(id) {
            Some(_) => Answer::plain(read_only(method, json!(TRANSPORT_BASE))),
            None => Answer::plain(no_such_sender()),
        },
        // IS-05's own copy of what IS-04 serves at `manifest_href`. Both
        // are the same bytes; a controller that found this node through
        // its connection API should not have to go back to IS-04 for the
        // one document that says what the stream is.
        ["single", "senders", id, "transportfile"] => match registry.sender_index(id) {
            Some(index) => {
                Answer::plain(read_only_sdp(method, registry.senders[index].sdp.clone()))
            }
            None => Answer::plain(no_such_sender()),
        },
        ["single", "senders", id, "constraints"] => match registry.sender_index(id) {
            Some(index) => {
                let wire = registry.senders[index].wire();
                Answer::plain(read_only(method, connection::sender_constraints(&wire)))
            }
            None => Answer::plain(no_such_sender()),
        },
        ["single", "senders", id, "active"] => match registry.sender_index(id) {
            Some(index) => {
                Answer::plain(read_only(method, registry.senders[index].active.to_json()))
            }
            None => Answer::plain(no_such_sender()),
        },
        ["single", "senders", id, "staged"] => {
            let Some(index) = registry.sender_index(id) else {
                return Answer::plain(no_such_sender());
            };
            match method {
                "GET" | "HEAD" => {
                    Answer::plain(read_only(method, registry.senders[index].staged.to_json()))
                }
                "OPTIONS" => Answer::plain(preflight("GET, HEAD, OPTIONS, PATCH")),
                "PATCH" => patch_sender_staged(registry, index, body),
                _ => Answer::plain(
                    ApiResponse::error(
                        405,
                        "A sender is read, or PATCHed to start and stop it.",
                        None,
                    )
                    .with_header("Allow", "GET, HEAD, OPTIONS, PATCH"),
                ),
            }
        }
        ["single", "receivers"] => Answer::plain(read_only(
            method,
            Value::Array(
                registry
                    .receivers
                    .iter()
                    .map(|r| json!(format!("{}/", r.receiver.core.id)))
                    .collect(),
            ),
        )),
        ["single", "receivers", id] => match registry.receiver_index(id) {
            Some(_) => Answer::plain(read_only(
                method,
                json!(["constraints/", "staged/", "active/", "transporttype/"]),
            )),
            None => Answer::plain(no_such_receiver()),
        },
        // v1.1 added this: the transport a receiver speaks, which a
        // controller needs before it can know which transport parameters
        // the constraints above are even about. Answered without the
        // `.mcast` IS-04 uses — see [`TRANSPORT_BASE`].
        ["single", "receivers", id, "transporttype"] => match registry.receiver_index(id) {
            Some(_) => Answer::plain(read_only(method, json!(TRANSPORT_BASE))),
            None => Answer::plain(no_such_receiver()),
        },
        ["single", "receivers", id, "constraints"] => match registry.receiver_index(id) {
            Some(_) => {
                let address = registry.interface_address();
                Answer::plain(read_only(
                    method,
                    connection::receiver_constraints(&address),
                ))
            }
            None => Answer::plain(no_such_receiver()),
        },
        ["single", "receivers", id, "active"] => match registry.receiver_index(id) {
            Some(index) => Answer::plain(read_only(
                method,
                registry.receivers[index].active.to_json(),
            )),
            None => Answer::plain(no_such_receiver()),
        },
        ["single", "receivers", id, "staged"] => {
            let Some(index) = registry.receiver_index(id) else {
                return Answer::plain(no_such_receiver());
            };
            match method {
                "GET" | "HEAD" => Answer::plain(read_only(
                    method,
                    registry.receivers[index].staged.to_json(),
                )),
                "OPTIONS" => Answer::plain(preflight("GET, HEAD, OPTIONS, PATCH")),
                "PATCH" => patch_staged(registry, index, body),
                _ => Answer::plain(
                    ApiResponse::error(
                        405,
                        "A receiver is read, or PATCHed to change where it points.",
                        None,
                    )
                    .with_header("Allow", "GET, HEAD, OPTIONS, PATCH"),
                ),
            }
        }
        _ => Answer::plain(ApiResponse::error(
            404,
            "There is nothing at that path on this node's connection API.",
            None,
        )),
    }
}

/// A PATCH onto one receiver's staged document, and the activation it may
/// carry.
fn patch_staged(registry: &mut NodeRegistry, index: usize, body: Option<&str>) -> Answer {
    let body = body.unwrap_or_default();
    let parsed: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(e) => {
            return Answer::plain(ApiResponse::error(
                400,
                "That was not a document this receiver could read.",
                Some(e.to_string()),
            ))
        }
    };

    let staged = match connection::apply_patch(
        &registry.receivers[index].staged,
        &parsed,
        registry.receivers[index].receiver.essence(),
    ) {
        Ok(staged) => staged,
        Err(detail) => {
            return Answer::plain(ApiResponse::error(
                400,
                "This receiver cannot be set up that way.",
                Some(detail),
            ))
        }
    };

    match staged.requested {
        // Nothing to switch over: the receiver has only been told what it
        // would do, which is the whole point of a staged document.
        None => {
            registry.stage(index, staged.state);
            Answer::plain(ApiResponse::json(
                &registry.receivers[index].staged.to_json(),
            ))
        }
        Some(ActivationMode::Immediate) => {
            registry.stage(index, staged.state);
            let now = ResourceVersion::now();
            let active = registry.activate(index, now);
            // The answer to an immediate activation is the document it
            // produced — mode, requested time and all — even though the
            // stored *staged* document has already gone back to having no
            // intention. A controller has to be able to see it landed.
            Answer {
                response: ApiResponse::json(&active.to_json()),
                change: Some(change_for(registry, index, &active)),
                queued: Vec::new(),
                senders: Vec::new(),
            }
        }
        Some(mode) => {
            let Some(at) = scheduled_time(mode, &staged.state) else {
                return Answer::plain(ApiResponse::error(
                    400,
                    "That switch-over time could not be read.",
                    Some("Times are written <seconds>:<nanoseconds> in TAI.".into()),
                ));
            };
            let mut state = staged.state;
            state.activation.activation_time = Some(at);
            registry.stage(index, state);
            // 202: accepted, and it has not happened yet.
            Answer::plain(ApiResponse::accepted(
                &registry.receivers[index].staged.to_json(),
            ))
        }
    }
}

/// A PATCH onto one sender's staged document, and the activation it may
/// carry.
///
/// The shape is the receiver's, and deliberately so — the difference is
/// entirely in what the activation *means*: a receiver's opens a window,
/// a sender's starts the thing generating the pictures.
fn patch_sender_staged(registry: &mut NodeRegistry, index: usize, body: Option<&str>) -> Answer {
    let body = body.unwrap_or_default();
    let parsed: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(e) => {
            return Answer::plain(ApiResponse::error(
                400,
                "That was not a document this sender could read.",
                Some(e.to_string()),
            ))
        }
    };

    let wire = registry.senders[index].wire();
    let staged =
        match connection::apply_sender_patch(&registry.senders[index].staged, &parsed, &wire) {
            Ok(staged) => staged,
            Err(detail) => {
                return Answer::plain(ApiResponse::error(
                    400,
                    "This sender cannot be set up that way.",
                    Some(detail),
                ))
            }
        };

    match staged.requested {
        None => {
            registry.stage_sender(index, staged.state);
            Answer::plain(ApiResponse::json(&registry.senders[index].staged.to_json()))
        }
        Some(ActivationMode::Immediate) => {
            registry.stage_sender(index, staged.state);
            let now = ResourceVersion::now();
            let active = registry.activate_sender(index, now);
            Answer {
                response: ApiResponse::json(&active.to_json()),
                change: None,
                queued: Vec::new(),
                senders: vec![sender_change_for(registry, index, &active)],
            }
        }
        Some(mode) => {
            let Some(at) = sender_scheduled_time(mode, &staged.state) else {
                return Answer::plain(ApiResponse::error(
                    400,
                    "That switch-over time could not be read.",
                    Some("Times are written <seconds>:<nanoseconds> in TAI.".into()),
                ));
            };
            let mut state = staged.state;
            state.activation.activation_time = Some(at);
            registry.stage_sender(index, state);
            Answer::plain(ApiResponse::accepted(
                &registry.senders[index].staged.to_json(),
            ))
        }
    }
}

/// What the host has to do about a sender that just changed.
pub(crate) fn sender_change_for(
    registry: &NodeRegistry,
    index: usize,
    active: &SenderConnectionState,
) -> SenderChange {
    let entry = &registry.senders[index];
    SenderChange {
        key: entry.key.clone(),
        label: entry.sender.core.label.clone(),
        transmitting: active.master_enable,
        destination: active.destination(),
    }
}

/// `POST /bulk/senders` — several senders started or stopped at once.
fn bulk_senders(registry: &mut NodeRegistry, method: &str, body: Option<&str>) -> Answer {
    if method == "OPTIONS" {
        return Answer::plain(preflight("OPTIONS, POST"));
    }
    if method != "POST" {
        return Answer::plain(
            ApiResponse::error(405, "Several senders are changed by POSTing to this.", None)
                .with_header("Allow", "OPTIONS, POST"),
        );
    }
    let parsed: Value = match serde_json::from_str(body.unwrap_or_default()) {
        Ok(value) => value,
        Err(e) => {
            return Answer::plain(ApiResponse::error(
                400,
                "That was not a document these senders could read.",
                Some(e.to_string()),
            ))
        }
    };
    let Some(entries) = parsed.as_array() else {
        return Answer::plain(ApiResponse::error(
            400,
            "A bulk change is a list of senders to change.",
            None,
        ));
    };

    let mut results = Vec::with_capacity(entries.len());
    let mut senders = Vec::new();
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let params = entry.get("params").cloned().unwrap_or(Value::Null);
        let Some(index) = registry.sender_index(id) else {
            results.push(json!({ "id": id, "code": 404 }));
            continue;
        };
        let (response, _, produced) =
            patch_sender_staged(registry, index, Some(&params.to_string())).changes();
        results.push(json!({ "id": id, "code": response.status }));
        senders.extend(produced);
    }
    Answer {
        response: ApiResponse::json(&Value::Array(results)),
        change: None,
        queued: Vec::new(),
        senders,
    }
}

/// When a sender's scheduled activation is due.
fn sender_scheduled_time(
    mode: ActivationMode,
    state: &SenderConnectionState,
) -> Option<ResourceVersion> {
    let requested = ResourceVersion::parse(state.activation.requested_time.as_deref()?)?;
    Some(match mode {
        ActivationMode::ScheduledAbsolute => requested,
        ActivationMode::ScheduledRelative => ResourceVersion::now().plus(requested),
        ActivationMode::Immediate => ResourceVersion::now(),
    })
}

/// A transport file, served with its own content type rather than as JSON.
fn read_only_sdp(method: &str, sdp: String) -> ApiResponse {
    match method {
        "GET" => ApiResponse::new(200, "application/sdp", sdp),
        "HEAD" => ApiResponse::new(200, "application/sdp", String::new()),
        "OPTIONS" => preflight("GET, HEAD, OPTIONS"),
        _ => ApiResponse::error(405, "There is nothing to change at that path.", None)
            .with_header("Allow", "GET, HEAD, OPTIONS"),
    }
}

/// When a scheduled activation is due.
fn scheduled_time(mode: ActivationMode, state: &ConnectionState) -> Option<ResourceVersion> {
    let requested = ResourceVersion::parse(state.activation.requested_time.as_deref()?)?;
    Some(match mode {
        ActivationMode::ScheduledAbsolute => requested,
        ActivationMode::ScheduledRelative => ResourceVersion::now().plus(requested),
        ActivationMode::Immediate => ResourceVersion::now(),
    })
}

/// What the host has to do about a receiver that just changed.
pub(crate) fn change_for(
    registry: &NodeRegistry,
    index: usize,
    active: &ConnectionState,
) -> ReceiverChange {
    let entry = &registry.receivers[index];
    ReceiverChange {
        key: entry.key.clone(),
        label: entry.receiver.core.label.clone(),
        receiving: active.master_enable,
        sdp: active.sdp().map(str::to_string),
        destination: active.destination(),
        sender_id: active.sender_id.map(|id| id.to_string()),
        sender_name: None,
    }
}

/// `POST /bulk/receivers` — several receivers changed in one request.
///
/// IS-05 defines the answer as one status per id rather than one for the
/// request, because the whole point is that some may work and some may not.
fn bulk_receivers(registry: &mut NodeRegistry, method: &str, body: Option<&str>) -> Answer {
    if method == "OPTIONS" {
        return Answer::plain(preflight("OPTIONS, POST"));
    }
    if method != "POST" {
        return Answer::plain(
            ApiResponse::error(
                405,
                "Several receivers are changed by POSTing to this.",
                None,
            )
            .with_header("Allow", "OPTIONS, POST"),
        );
    }
    let parsed: Value = match serde_json::from_str(body.unwrap_or_default()) {
        Ok(value) => value,
        Err(e) => {
            return Answer::plain(ApiResponse::error(
                400,
                "That was not a document these receivers could read.",
                Some(e.to_string()),
            ))
        }
    };
    let Some(entries) = parsed.as_array() else {
        return Answer::plain(ApiResponse::error(
            400,
            "A bulk change is a list of receivers to change.",
            None,
        ));
    };

    let mut results = Vec::with_capacity(entries.len());
    let mut changes = Vec::new();
    for entry in entries {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or_default();
        let params = entry.get("params").cloned().unwrap_or(Value::Null);
        let Some(index) = registry.receiver_index(id) else {
            results.push(json!({ "id": id, "code": 404 }));
            continue;
        };
        let (response, produced, _) =
            patch_staged(registry, index, Some(&params.to_string())).changes();
        results.push(json!({ "id": id, "code": response.status }));
        changes.extend(produced);
    }
    // One request, one change to hand back — the host is given the last
    // one and asked for the rest through `pending_changes`, which keeps
    // `respond`'s contract to a single change without dropping any.
    let mut changes = changes.into_iter();
    Answer {
        response: ApiResponse::json(&Value::Array(results)),
        change: changes.next(),
        queued: changes.collect(),
        senders: Vec::new(),
    }
}

fn read_only(method: &str, value: Value) -> ApiResponse {
    match method {
        "GET" => ApiResponse::json(&value),
        "HEAD" => {
            let mut response = ApiResponse::json(&value);
            response.body.clear();
            response
        }
        "OPTIONS" => preflight("GET, HEAD, OPTIONS"),
        _ => ApiResponse::error(405, "There is nothing to change at that path.", None)
            .with_header("Allow", "GET, HEAD, OPTIONS"),
    }
}

fn preflight(methods: &str) -> ApiResponse {
    ApiResponse::new(200, "application/json", String::new())
        .with_header("Access-Control-Allow-Methods", methods.to_string())
        .with_header(
            "Access-Control-Allow-Headers",
            "Content-Type, Authorization",
        )
        .with_header("Access-Control-Max-Age", "3600")
}

fn no_such_receiver() -> ApiResponse {
    ApiResponse::error(404, "This node has no receiver with that id.", None)
}

/// Absent, rather than present and refusing — a sender this node will not
/// start is not one this API has, and a controller has to be able to tell
/// that from a sender it simply cannot manage.
fn no_such_sender() -> ApiResponse {
    ApiResponse::error(
        404,
        "This node has no sender it manages connections for with that id.",
        Some(
            "Every sender on this node publishes a manifest_href in IS-04, which is where a \
             controller reads what it is sending."
                .into(),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::resource::{NodeConfig, NodeInterface, ReceiverRegistration, SenderRegistration};

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.2\r\n\
        s=SDI 1\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.10.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn node() -> NodeRegistry {
        let mut registry = NodeRegistry::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "10.0.0.100".into(),
                port: 7811,
                interfaces: vec![NodeInterface::from_mac("en7", [1, 2, 3, 4, 5, 6])],
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        );
        for slot in 1..=2 {
            registry
                .register_receiver(&ReceiverRegistration {
                    key: format!("viewer-{slot}"),
                    label: format!("Viewer {slot}"),
                    description: "A window on this machine".into(),
                    interface_bindings: vec!["en7".into()],
                    media_types: Vec::new(),
                    max_udp: None,
                })
                .unwrap();
        }
        registry
    }

    fn first_receiver(registry: &NodeRegistry) -> String {
        registry.receivers[0].receiver.core.id.to_string()
    }

    /// A node with M6-07's standing Pattern sender on it: declared before
    /// it is sending anything, which is the whole point of one.
    fn node_with_a_standing_sender() -> (NodeRegistry, String) {
        let mut registry = node();
        registry
            .register_sender(&SenderRegistration {
                key: "pattern".into(),
                label: "Pattern".into(),
                description: "Test pattern from this machine".into(),
                sdp: SDP.to_string(),
                interface_bindings: vec!["en7".into()],
                controllable: true,
            })
            .unwrap();
        let id = registry.senders[0].sender.core.id.to_string();
        (registry, id)
    }

    fn get(registry: &mut NodeRegistry, path: &str) -> Value {
        let answer = respond(registry, "GET", path, None);
        assert_eq!(answer.response.status, 200, "{path}");
        serde_json::from_str(&answer.response.body).expect("every answer is JSON")
    }

    #[test]
    fn the_base_paths_walk_a_controller_down_to_the_receivers() {
        let mut registry = node();
        assert_eq!(get(&mut registry, "/x-nmos/connection"), json!(["v1.1/"]));
        assert_eq!(
            get(&mut registry, "/x-nmos/connection/v1.1"),
            json!(["bulk/", "single/"])
        );
        assert_eq!(
            get(&mut registry, "/x-nmos/connection/v1.1/single"),
            json!(["senders/", "receivers/"])
        );
        let listed = get(&mut registry, "/x-nmos/connection/v1.1/single/receivers");
        assert_eq!(listed.as_array().unwrap().len(), 2);
        let id = first_receiver(&registry);
        assert!(listed
            .as_array()
            .unwrap()
            .contains(&json!(format!("{id}/"))));
        assert_eq!(
            get(
                &mut registry,
                &format!("/x-nmos/connection/v1.1/single/receivers/{id}")
            ),
            json!(["constraints/", "staged/", "active/", "transporttype/"])
        );
        assert_eq!(
            get(
                &mut registry,
                &format!("/x-nmos/connection/v1.1/single/receivers/{id}/transporttype")
            ),
            json!("urn:x-nmos:transport:rtp"),
            "IS-05 names the transport without IS-04's subclassification"
        );
    }

    /// N-10: an OBS source's sound is a receiver of its own. It says it is
    /// audio in IS-04, takes a converter's audio-only transport file, hands
    /// the host that file, and reads back the group it joined.
    #[test]
    fn an_audio_receiver_is_routed_by_an_audio_only_transport_file() {
        const AUDIO: &str = "v=0\r\n\
            o=- 2 1 IN IP4 10.0.0.2\r\n\
            s=SDI 1/Audio\r\n\
            t=0 0\r\n\
            m=audio 5004 RTP/AVP 97\r\n\
            c=IN IP4 239.10.10.2/64\r\n\
            a=rtpmap:97 L24/48000/16\r\n\
            a=ptime:0.125\r\n\
            a=mediaclk:direct=0\r\n";
        let mut registry = node();
        registry
            .register_receiver(&ReceiverRegistration {
                key: "obs-source-audio".into(),
                label: "Cam 1/Audio".into(),
                description: "Cam 1/Audio".into(),
                interface_bindings: vec!["en7".into()],
                media_types: vec!["audio/L24".into(), "audio/L16".into()],
                max_udp: None,
            })
            .unwrap();
        let entry = registry.receivers.last().unwrap();
        let listed = entry.receiver.to_json();
        assert_eq!(listed["format"], "urn:x-nmos:format:audio");
        assert_eq!(
            listed["caps"]["media_types"],
            json!(["audio/L24", "audio/L16"])
        );
        assert_eq!(
            registry.receivers[0].receiver.to_json()["format"],
            "urn:x-nmos:format:video",
            "a receiver that declared nothing is still video"
        );

        let id = entry.receiver.core.id.to_string();
        let body = json!({
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": AUDIO },
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();
        let answer = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            Some(&body),
        );
        assert_eq!(answer.response.status, 200);
        let change = answer.change.expect("an activation asks the host to act");
        assert_eq!(change.key, "obs-source-audio");
        assert!(change.receiving);
        assert_eq!(change.destination, Some(("239.10.10.2".into(), 5004)));
        assert_eq!(change.sdp.as_deref(), Some(AUDIO));

        let active = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/active"),
        );
        assert_eq!(active["transport_params"][0]["multicast_ip"], "239.10.10.2");
        assert_eq!(active["transport_params"][0]["destination_port"], 5004);
    }

    /// The whole point, in one test: our own client's PATCH — the one that
    /// has driven the bench converter since M4-05 — pointed at us.
    #[test]
    fn the_patch_our_own_client_sends_routes_a_stream_here() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let body = json!({
            "sender_id": Value::Null,
            "master_enable": true,
            "transport_file": { "type": "application/sdp", "data": SDP },
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();

        let answer = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            Some(&body),
        );
        assert_eq!(answer.response.status, 200);
        let document: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert_eq!(document["activation"]["mode"], "activate_immediate");
        assert!(
            document["activation"]["activation_time"].is_string(),
            "an immediate activation says when it happened"
        );

        // The host is told to open a window, and given what it needs to.
        let change = answer.change.expect("an activation asks the host to act");
        assert_eq!(change.key, "viewer-1");
        assert_eq!(change.label, "Viewer 1");
        assert!(change.receiving);
        assert_eq!(change.destination, Some(("239.10.10.1".into(), 5004)));
        assert_eq!(change.sdp.as_deref(), Some(SDP));

        // And the active document reads back what a controller expects.
        let active = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/active"),
        );
        assert_eq!(active["master_enable"], true);
        assert_eq!(active["transport_params"][0]["multicast_ip"], "239.10.10.1");
        assert_eq!(active["transport_params"][0]["destination_port"], 5004);
        assert_eq!(active["transport_params"][0]["interface_ip"], "10.0.0.100");
        // The active document records how it came to be doing this.
        assert_eq!(active["activation"]["mode"], "activate_immediate");
        // …and the staged one has gone back to having no intention.
        let staged = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
        );
        assert!(staged["activation"]["mode"].is_null());

        // IS-04 shows it too, for a controller reading only the Node API.
        assert!(registry.receivers[0].receiver.active);
    }

    #[test]
    fn staging_without_an_activation_changes_nothing_that_is_running() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let answer = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            Some(&json!({ "master_enable": true }).to_string()),
        );
        assert_eq!(answer.response.status, 200);
        assert!(answer.change.is_none(), "nothing was switched over");
        assert!(!registry.receivers[0].active.master_enable);

        let staged = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
        );
        assert_eq!(staged["master_enable"], true, "the intention was kept");
    }

    #[test]
    fn a_scheduled_activation_is_accepted_now_and_happens_later() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let answer = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            Some(
                &json!({
                    "master_enable": true,
                    "transport_file": { "type": "application/sdp", "data": SDP },
                    "activation": {
                        "mode": "activate_scheduled_relative",
                        "requested_time": "0:0",
                    },
                })
                .to_string(),
            ),
        );
        assert_eq!(answer.response.status, 202, "accepted, not done");
        assert!(answer.change.is_none());
        assert!(!registry.receivers[0].active.master_enable);

        let staged: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert_eq!(staged["activation"]["mode"], "activate_scheduled_relative");
        assert!(staged["activation"]["activation_time"].is_string());

        // A relative activation of zero is due immediately.
        assert!(registry.receivers[0]
            .staged
            .activation
            .is_due(ResourceVersion::now()));
    }

    #[test]
    fn a_receiver_that_is_not_there_is_a_404_wherever_it_is_asked_for() {
        let mut registry = node();
        for suffix in ["", "/staged", "/active", "/constraints"] {
            let answer = respond(
                &mut registry,
                "GET",
                &format!("/x-nmos/connection/v1.1/single/receivers/nope{suffix}"),
                None,
            );
            assert_eq!(answer.response.status, 404, "{suffix}");
        }
    }

    #[test]
    fn the_constraints_name_the_one_interface_this_node_has() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let constraints = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/constraints"),
        );
        assert_eq!(constraints.as_array().unwrap().len(), 1, "one leg");
        assert_eq!(
            constraints[0]["interface_ip"]["enum"],
            json!(["10.0.0.100"])
        );
        for parameter in [
            "source_ip",
            "multicast_ip",
            "interface_ip",
            "destination_port",
            "rtp_enabled",
        ] {
            assert!(
                constraints[0].get(parameter).is_some(),
                "no constraint for {parameter}"
            );
        }
    }

    #[test]
    fn a_patch_this_receiver_cannot_honour_is_refused_with_the_reason() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let path = format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged");

        for (body, expected) in [
            ("not json at all", "not a document this receiver could read"),
            (r#"{"flow_id": "x"}"#, "flow_id"),
            (
                r#"{"activation": {"mode": "activate_scheduled_absolute"}}"#,
                "needs the time",
            ),
        ] {
            let answer = respond(&mut registry, "PATCH", &path, Some(body));
            assert_eq!(answer.response.status, 400, "{body}");
            let error: Value = serde_json::from_str(&answer.response.body).unwrap();
            let said = format!("{} {}", error["error"], error["debug"]);
            assert!(said.contains(expected), "{said} does not say {expected:?}");
        }
        assert!(!registry.receivers[0].active.master_enable);
    }

    #[test]
    fn several_receivers_are_switched_over_in_one_request() {
        let mut registry = node();
        let ids: Vec<String> = registry
            .receivers
            .iter()
            .map(|r| r.receiver.core.id.to_string())
            .collect();
        let body = json!([
            {
                "id": ids[0],
                "params": {
                    "master_enable": true,
                    "transport_file": { "type": "application/sdp", "data": SDP },
                    "activation": { "mode": "activate_immediate" },
                },
            },
            {
                "id": ids[1],
                "params": {
                    "master_enable": true,
                    "transport_file": { "type": "application/sdp", "data": SDP },
                    "activation": { "mode": "activate_immediate" },
                },
            },
            { "id": "not-a-receiver", "params": {} },
        ])
        .to_string();

        let answer = respond(
            &mut registry,
            "POST",
            "/x-nmos/connection/v1.1/bulk/receivers",
            Some(&body),
        );
        assert_eq!(answer.response.status, 200);
        let results: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert_eq!(results[0]["code"], 200);
        assert_eq!(results[1]["code"], 200);
        assert_eq!(results[2]["code"], 404, "an id nobody has is said so");

        // Both changes reach the host — neither may be dropped.
        let (_, changes, _) = answer.changes();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].key, "viewer-1");
        assert_eq!(changes[1].key, "viewer-2");
    }

    /// A sender the host did not declare as controllable is absent from
    /// this API rather than present and refusing — "not mine to start" and
    /// "not there" are different answers.
    #[test]
    fn a_sender_this_node_will_not_start_is_absent_rather_than_refusing() {
        let mut registry = node();
        registry
            .register_sender(&SenderRegistration {
                key: "demo".into(),
                label: "Demo".into(),
                description: "Started by hand".into(),
                sdp: SDP.to_string(),
                interface_bindings: vec!["en7".into()],
                controllable: false,
            })
            .unwrap();
        let id = registry.senders[0].sender.core.id.to_string();

        assert_eq!(
            get(&mut registry, "/x-nmos/connection/v1.1/single/senders"),
            json!([])
        );
        let answer = respond(
            &mut registry,
            "GET",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            None,
        );
        assert_eq!(answer.response.status, 404);
        let error: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert!(error["debug"].as_str().unwrap().contains("manifest_href"));
    }

    /// M6-07's acceptance, from the node's side: a controller enabling our
    /// standing sender produces the change that starts the generator, and
    /// disabling it produces the one that stops it. Nothing else clicked.
    #[test]
    fn enabling_a_standing_sender_is_what_asks_the_host_to_start_sending() {
        let (mut registry, id) = node_with_a_standing_sender();
        assert_eq!(
            get(&mut registry, "/x-nmos/connection/v1.1/single/senders"),
            json!([format!("{id}/")]),
            "a sender a controller can start is listed"
        );

        let (response, _, senders) = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({
                    "master_enable": true,
                    "activation": { "mode": "activate_immediate" },
                })
                .to_string(),
            ),
        )
        .changes();
        assert_eq!(response.status, 200);
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].key, "pattern");
        assert_eq!(senders[0].label, "Pattern");
        assert!(senders[0].transmitting);
        assert_eq!(
            senders[0].destination,
            Some(("239.10.10.1".to_string(), 5004)),
            "where it will send comes from its own transport file"
        );

        // And the device now says so from both APIs.
        let active = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/active"),
        );
        assert_eq!(active["master_enable"], json!(true));
        assert_eq!(
            active["transport_params"][0]["destination_ip"],
            json!("239.10.10.1"),
            "an active document carries no \"auto\" anywhere"
        );
        assert_eq!(
            active["transport_params"][0]["destination_port"],
            json!(5004)
        );
        assert!(registry.senders[0].sender.active);

        let (_, _, senders) = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({
                    "master_enable": false,
                    "activation": { "mode": "activate_immediate" },
                })
                .to_string(),
            ),
        )
        .changes();
        assert_eq!(senders.len(), 1);
        assert!(!senders[0].transmitting);
        assert!(!registry.senders[0].sender.active);
    }

    /// Where this sender sends is a setting on the machine generating the
    /// pictures. A controller that stages somewhere else is told so, rather
    /// than having its change accepted and then not done.
    #[test]
    fn a_controller_cannot_move_a_pattern_sender_to_another_group() {
        let (mut registry, id) = node_with_a_standing_sender();
        let answer = respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({
                    "transport_params": [{ "destination_ip": "239.99.99.9" }],
                    "activation": { "mode": "activate_immediate" },
                })
                .to_string(),
            ),
        );
        assert_eq!(answer.response.status, 400);
        let error: Value = serde_json::from_str(&answer.response.body).unwrap();
        let detail = error["debug"].as_str().unwrap();
        assert!(detail.contains("239.10.10.1"), "{detail}");
        assert!(detail.contains("LunaLux setting"), "{detail}");
        assert!(
            !registry.senders[0].active.master_enable,
            "a refused patch changes nothing"
        );

        // The constraints said as much before it tried.
        let constraints = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/constraints"),
        );
        assert_eq!(
            constraints[0]["destination_ip"]["enum"],
            json!(["239.10.10.1"])
        );
    }

    /// The transport file, served from the connection API as well as from
    /// IS-04's `manifest_href` — same bytes, and with its own content type.
    #[test]
    fn a_standing_senders_transport_file_is_served_from_its_connection_api() {
        let (mut registry, id) = node_with_a_standing_sender();
        let answer = respond(
            &mut registry,
            "GET",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/transportfile"),
            None,
        );
        assert_eq!(answer.response.status, 200);
        assert_eq!(answer.response.body, SDP);
        assert!(answer
            .response
            .headers
            .iter()
            .any(|(name, value)| *name == "Content-Type" && value == "application/sdp"));
    }

    /// The stream a standing sender actually produced is not always the one
    /// it was declared with — the host re-registers it with the real
    /// transport file once the generator is up. What a controller decided
    /// survives that; where it sends follows the wire.
    #[test]
    fn re_registering_a_running_sender_keeps_it_on_and_follows_its_new_stream() {
        let (mut registry, id) = node_with_a_standing_sender();
        respond(
            &mut registry,
            "PATCH",
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
            Some(
                &json!({
                    "master_enable": true,
                    "activation": { "mode": "activate_immediate" },
                })
                .to_string(),
            ),
        );

        let moved = SDP
            .replace("239.10.10.1", "239.21.10.4")
            .replace("m=video 5004", "m=video 6000");
        registry
            .register_sender(&SenderRegistration {
                key: "pattern".into(),
                label: "Pattern".into(),
                description: "Test pattern from this machine".into(),
                sdp: moved,
                interface_bindings: vec!["en7".into()],
                controllable: true,
            })
            .unwrap();

        let active = get(
            &mut registry,
            &format!("/x-nmos/connection/v1.1/single/senders/{id}/active"),
        );
        assert_eq!(
            active["master_enable"],
            json!(true),
            "a stream starting must not undo the activation that asked for it"
        );
        assert_eq!(
            active["transport_params"][0]["destination_ip"],
            json!("239.21.10.4")
        );
        assert_eq!(
            active["transport_params"][0]["destination_port"],
            json!(6000)
        );
    }

    #[test]
    fn a_version_this_node_does_not_speak_says_which_one_it_does() {
        let mut registry = node();
        let answer = respond(&mut registry, "GET", "/x-nmos/connection/v1.0/single", None);
        assert_eq!(answer.response.status, 404);
        let error: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert!(error["error"].as_str().unwrap().contains("v1.1"));
    }

    #[test]
    fn a_browser_can_reach_this_api_and_is_told_what_it_may_do() {
        let mut registry = node();
        let id = first_receiver(&registry);
        let answer = respond(
            &mut registry,
            "OPTIONS",
            &format!("/x-nmos/connection/v1.1/single/receivers/{id}/staged"),
            None,
        );
        assert_eq!(answer.response.status, 200);
        let methods = answer
            .response
            .headers
            .iter()
            .find(|(name, _)| *name == "Access-Control-Allow-Methods")
            .map(|(_, value)| value.clone())
            .expect("a pre-flight names the methods");
        assert!(methods.contains("PATCH"), "{methods}");
        assert!(answer
            .response
            .headers
            .iter()
            .any(|(name, value)| *name == "Access-Control-Allow-Origin" && value == "*"));
    }
}
