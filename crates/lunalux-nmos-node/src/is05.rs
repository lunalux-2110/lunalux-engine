//! The IS-05 Connection API, as a function from a request to a response.
//!
//! Same shape as [`crate::api`] and for the same reason (ADR 0018): this
//! answers requests, it does not accept them. A host reads a method, a path
//! and a body off whatever server it already has and writes back the
//! [`ApiResponse`].
//!
//! # What is here
//!
//! v1.1's single-resource surface for **receivers** —
//! `constraints`, `staged`, `active` — plus the bulk endpoint, the base
//! paths, and immediate and scheduled activations.
//!
//! # Why `single/senders/` is empty, and why that is not a hole
//!
//! LunaLux's senders are started and stopped by the thing that generates
//! their pictures — the Demo panel, a pattern process — not by a controller
//! staging transport parameters. A sender listed here would be one a
//! controller could PATCH and see nothing happen, which is a worse answer
//! than an honest empty list: IS-05 says a device advertises the resources
//! it will actually manage connections for, and today that is its
//! receivers. Our senders remain fully usable from IS-04, where a
//! controller reads `manifest_href` and gets the transport file — which is
//! exactly how M6-05's cross-node patch works today.

use serde_json::{json, Value};

use crate::api::ApiResponse;
use crate::connection::{self, ActivationMode, ConnectionState};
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
}

/// Whether `path` belongs to this API at all.
pub(crate) fn owns(path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or("");
    path == "/x-nmos/connection" || path.starts_with("/x-nmos/connection/")
}

/// One answer, and the change a host has to carry out because of it.
pub(crate) struct Answer {
    pub(crate) response: ApiResponse,
    pub(crate) change: Option<ReceiverChange>,
    /// Any further changes one request produced. Only a bulk change ever
    /// makes more than one, and none of them may be dropped.
    pub(crate) queued: Vec<ReceiverChange>,
}

impl Answer {
    fn plain(response: ApiResponse) -> Self {
        Self {
            response,
            change: None,
            queued: Vec::new(),
        }
    }

    /// Every change this answer produced, in order.
    pub(crate) fn changes(self) -> (ApiResponse, Vec<ReceiverChange>) {
        let mut changes: Vec<ReceiverChange> = self.change.into_iter().collect();
        changes.extend(self.queued);
        (self.response, changes)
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
        ["bulk", "senders"] => Answer::plain(bulk_senders(method)),
        ["bulk", "receivers"] => bulk_receivers(registry, method, body),
        ["single"] => Answer::plain(read_only(method, json!(["senders/", "receivers/"]))),
        // Honest and empty — see this module's own docs.
        ["single", "senders"] => Answer::plain(read_only(method, json!([]))),
        ["single", "senders", _, ..] => Answer::plain(ApiResponse::error(
            404,
            "This node does not manage connections for its senders.",
            Some(
                "Its senders publish a manifest_href in IS-04, which is where a controller \
                 reads what they are sending."
                    .into(),
            ),
        )),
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

    let staged = match connection::apply_patch(&registry.receivers[index].staged, &parsed) {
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
        let (response, produced) =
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
    }
}

fn bulk_senders(method: &str) -> ApiResponse {
    if method == "OPTIONS" {
        return preflight("OPTIONS, POST");
    }
    ApiResponse::error(
        405,
        "This node does not manage connections for its senders.",
        Some("Its receivers are at ../bulk/receivers.".into()),
    )
    .with_header("Allow", "OPTIONS, POST")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::resource::{NodeConfig, NodeInterface, ReceiverRegistration};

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
                })
                .unwrap();
        }
        registry
    }

    fn first_receiver(registry: &NodeRegistry) -> String {
        registry.receivers[0].receiver.core.id.to_string()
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
        let (_, changes) = answer.changes();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].key, "viewer-1");
        assert_eq!(changes[1].key, "viewer-2");
    }

    #[test]
    fn this_nodes_senders_are_an_honest_empty_list_rather_than_a_pretence() {
        let mut registry = node();
        assert_eq!(
            get(&mut registry, "/x-nmos/connection/v1.1/single/senders"),
            json!([])
        );
        // And asking for one by id says why rather than only 404-ing.
        let answer = respond(
            &mut registry,
            "GET",
            "/x-nmos/connection/v1.1/single/senders/anything/staged",
            None,
        );
        assert_eq!(answer.response.status, 404);
        let error: Value = serde_json::from_str(&answer.response.body).unwrap();
        assert!(error["debug"].as_str().unwrap().contains("manifest_href"));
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
