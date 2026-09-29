//! The IS-04 Node API, as a function from a request to a response.
//!
//! # Why there is no server in this crate
//!
//! The whole point of building the node as a crate (ADR 0018,
//! `goals/app-family.md` invariant 1) is that the *host* is replaceable:
//! LunaLux Bench hosts it today, a standalone Viewer or a machine daemon
//! hosts the same crate unchanged tomorrow. A server baked in here would
//! make that a lie — every host would inherit this crate's choice of HTTP
//! stack, its threading model and its shutdown behaviour whether they
//! suited or not.
//!
//! So this answers requests and does not accept them. A host reads a method
//! and a path off whatever HTTP server it already has, calls
//! [`crate::Node::respond`], and writes the [`ApiResponse`] back. That is
//! also the seam the tests use: every route in this file is exercised
//! without a socket.
//!
//! # What is implemented
//!
//! IS-04 v1.3's read side: the base paths, `self/`, and the five resource
//! collections with their individual resources. Plus one route that is not
//! IS-04's — `/x-manifest/<id>.sdp`, where a sender's transport file is
//! served. Its URL is only ever reached through the sender's own
//! `manifest_href`, and it is deliberately outside `/x-nmos/` so that
//! nothing mistakes it for part of the specified API surface.
//!
//! `receivers/` lists this machine's viewer destinations (M6-04). They are
//! standing resources whose *activation* opens a window, not resources that
//! appear when one does — ADR 0018's reason being that a controller cannot
//! route to a destination that does not exist yet.
//!
//! The one route here that is not a read is `PUT
//! .../receivers/{id}/target`, IS-04's own pre-IS-05 way of pointing a
//! receiver at a stream. It answers **501**, which the specification allows
//! and which is the honest answer: this node does connection management,
//! and does it in [`crate::is05`] where a controller can stage a change and
//! read back what happened.
//!
//! Not implemented at all: any form of authorization (a v1 non-goal,
//! `goals/lunalux-nmos.md`).

use serde_json::{json, Value};

use crate::registry::NodeRegistry;
use crate::resource::{API_VERSION, CONNECTION_API_VERSION, SR_CTRL_URN};

/// The `Content-Type` of every IS-04 answer.
///
/// Exactly `application/json`, with no `charset` parameter: the character
/// encoding of JSON is already fixed by its own specification, and the AMWA
/// test suite reports the redundant parameter.
const JSON: &str = "application/json";
/// The `Content-Type` a transport file is served with.
const SDP: &str = "application/sdp";

/// One answer, ready for a host to write to its HTTP client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    /// Every header the response needs, `Content-Type` and CORS included.
    /// A host writes these verbatim and adds nothing of its own.
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
}

impl ApiResponse {
    pub(crate) fn new(status: u16, content_type: &'static str, body: String) -> Self {
        Self {
            status,
            // NMOS APIs are read by browser-based controllers served from
            // somewhere else entirely, so every response is cross-origin.
            // The API is unauthenticated and read-only in this version, so
            // there is nothing here a permissive origin puts at risk that
            // reaching the port at all does not.
            headers: vec![
                ("Content-Type", content_type.to_string()),
                ("Access-Control-Allow-Origin", "*".to_string()),
            ],
            body,
        }
    }

    pub(crate) fn json(value: &Value) -> Self {
        Self::new(200, JSON, value.to_string())
    }

    /// 202: a scheduled activation has been taken, and has not happened.
    pub(crate) fn accepted(value: &Value) -> Self {
        Self::new(202, JSON, value.to_string())
    }

    /// The error body IS-04 defines for every 4xx and 5xx: a code, a
    /// sentence for a person, and a debug field for a programmer.
    pub(crate) fn error(status: u16, message: impl Into<String>, debug: Option<String>) -> Self {
        Self::new(
            status,
            JSON,
            json!({
                "code": status,
                "error": message.into(),
                "debug": debug,
            })
            .to_string(),
        )
    }

    pub(crate) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// Answers one request against `registry`.
///
/// `method` is matched case-insensitively; `path` may carry a query string,
/// which is ignored — the Node API defines no query parameters, and
/// silently ignoring one is friendlier than 400-ing a controller that
/// appended a cache-buster.
pub(crate) fn respond(registry: &NodeRegistry, method: &str, path: &str) -> ApiResponse {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let method = method.to_ascii_uppercase();

    match method.as_str() {
        // A pre-flight: the browser is asking what it may do here.
        "OPTIONS" => ApiResponse::new(200, JSON, String::new())
            .with_header("Access-Control-Allow-Methods", allowed_methods(path))
            .with_header(
                "Access-Control-Allow-Headers",
                "Content-Type, Authorization",
            )
            .with_header("Access-Control-Max-Age", "3600"),
        "GET" => get(registry, path),
        // The body is the only difference, and dropping it is the host's
        // job — but answering the right status and headers is ours.
        "HEAD" => {
            let mut response = get(registry, path);
            response.body.clear();
            response
        }
        // The one write IS-04 defines: the legacy way of pointing a
        // receiver at a stream, from before IS-05 existed.
        "PUT" if is_receiver_target(path) => legacy_target(),
        other => ApiResponse::error(
            405,
            "This is a read-only NMOS Node API.",
            Some(format!("{other} is not supported; use GET.")),
        )
        .with_header("Allow", allowed_methods(path)),
    }
}

/// `…/receivers/<id>/target` — IS-04's own connection route, superseded by
/// IS-05.
fn is_receiver_target(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    matches!(
        segments.as_slice(),
        ["x-nmos", "node", _, "receivers", _, "target"]
    )
}

/// What may be done at `path`. Everything here is read except the one
/// legacy route below, and a browser has to be told which is which.
fn allowed_methods(path: &str) -> &'static str {
    if is_receiver_target(path) {
        "GET, HEAD, OPTIONS, PUT"
    } else {
        "GET, HEAD, OPTIONS"
    }
}

/// The answer to IS-04's legacy `PUT .../receivers/<id>/target`.
///
/// **501, deliberately, and the specification allows exactly this**: the
/// route is the pre-IS-05 way of pointing a receiver at a stream, and this
/// node serves IS-05 ([`crate::is05`]), which the device's `controls` list
/// advertises. Implementing it as well would be a second door onto the same
/// machinery with none of IS-05's staging — a controller could not stage a
/// change, could not schedule one, and could not read back what happened.
///
/// The debug line says where to go instead, because a controller old enough
/// to try this route is exactly the one that needs telling.
fn legacy_target() -> ApiResponse {
    ApiResponse::error(
        501,
        "This node points its receivers with connection management, not with this.",
        Some(format!(
            "Use the {SR_CTRL_URN}/{CONNECTION_API_VERSION} control this node's device \
             advertises."
        )),
    )
    .with_header("Allow", "GET, HEAD, OPTIONS, PUT")
}

fn get(registry: &NodeRegistry, path: &str) -> ApiResponse {
    // Trailing slashes are optional throughout: the specification writes
    // the container paths with one and controllers are inconsistent about
    // sending it, so both spellings answer rather than one redirecting.
    let trimmed = path.trim_end_matches('/');
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();

    match segments.as_slice() {
        [] => ApiResponse::json(&json!(["x-nmos/"])),
        // Both APIs this node serves. A controller walks down from here,
        // and one that only found `node/` would conclude this machine does
        // no connection management (AMWA IS-05-01 `auto_connection_1`).
        ["x-nmos"] => ApiResponse::json(&json!(["connection/", "node/",])),
        ["x-nmos", "node"] => ApiResponse::json(&json!([format!("{API_VERSION}/")])),
        ["x-nmos", "node", version] => {
            if *version != API_VERSION {
                return unsupported_version(version);
            }
            ApiResponse::json(&json!([
                "self/",
                "devices/",
                "sources/",
                "flows/",
                "senders/",
                "receivers/",
            ]))
        }
        ["x-nmos", "node", version, rest @ ..] => {
            if *version != API_VERSION {
                return unsupported_version(version);
            }
            resource(registry, rest)
        }
        // A sender's transport file, reached through its `manifest_href`.
        ["x-manifest", file] => match file
            .strip_suffix(".sdp")
            .and_then(|id| registry.transport_file(id))
        {
            Some(sdp) => ApiResponse::new(200, SDP, sdp.to_string()),
            None => not_found("No sender on this node is sending that stream."),
        },
        _ => not_found("There is nothing at that path on this NMOS node."),
    }
}

fn resource(registry: &NodeRegistry, rest: &[&str]) -> ApiResponse {
    match rest {
        ["self"] => ApiResponse::json(&registry.node.to_json()),
        ["devices"] => ApiResponse::json(&json!([registry.device.to_json()])),
        ["devices", id] => one(
            (registry.device.core.id.to_string() == *id).then(|| registry.device.to_json()),
            "device",
        ),
        ["sources"] => ApiResponse::json(&collect(registry, |s| s.source.to_json())),
        ["sources", id] => one(
            registry
                .senders
                .iter()
                .find(|s| s.source.core.id.to_string() == *id)
                .map(|s| s.source.to_json()),
            "source",
        ),
        ["flows"] => ApiResponse::json(&collect(registry, |s| s.flow.to_json())),
        ["flows", id] => one(
            registry
                .senders
                .iter()
                .find(|s| s.flow.core.id.to_string() == *id)
                .map(|s| s.flow.to_json()),
            "flow",
        ),
        ["senders"] => ApiResponse::json(&collect(registry, |s| s.sender.to_json())),
        ["senders", id] => one(
            registry
                .senders
                .iter()
                .find(|s| s.sender.core.id.to_string() == *id)
                .map(|s| s.sender.to_json()),
            "sender",
        ),
        ["receivers"] => ApiResponse::json(&Value::Array(
            registry
                .receivers
                .iter()
                .map(|r| r.receiver.to_json())
                .collect(),
        )),
        ["receivers", id] => one(
            registry
                .receivers
                .iter()
                .find(|r| r.receiver.core.id.to_string() == *id)
                .map(|r| r.receiver.to_json()),
            "receiver",
        ),
        _ => not_found("There is nothing at that path on this NMOS node."),
    }
}

fn collect(
    registry: &NodeRegistry,
    mut of: impl FnMut(&crate::registry::RegisteredSender) -> Value,
) -> Value {
    Value::Array(registry.senders.iter().map(&mut of).collect())
}

fn one(found: Option<Value>, kind: &str) -> ApiResponse {
    match found {
        Some(value) => ApiResponse::json(&value),
        None => not_found(format!("This node has no {kind} with that id.")),
    }
}

fn not_found(message: impl Into<String>) -> ApiResponse {
    ApiResponse::error(404, message, None)
}

fn unsupported_version(asked: &str) -> ApiResponse {
    ApiResponse::error(
        404,
        format!("This node speaks IS-04 {API_VERSION}, not {asked}."),
        Some("GET /x-nmos/node/ for the versions this node serves.".to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::resource::{NodeConfig, NodeInterface, SenderRegistration};

    const SDP_TEXT: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.5\r\n\
        s=LunaLux demo\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.21.10.1/64\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn node() -> NodeRegistry {
        let mut registry = NodeRegistry::new(
            NodeConfig {
                label: "Test Mac".into(),
                host: "10.0.0.5".into(),
                port: 7811,
                interfaces: vec![NodeInterface::from_mac("en7", [1, 2, 3, 4, 5, 6])],
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        );
        registry
            .register_sender(&SenderRegistration {
                key: "demo".into(),
                label: "LunaLux demo".into(),
                description: "100% colour bars".into(),
                sdp: SDP_TEXT.to_string(),
                interface_bindings: vec!["en7".into()],
                controllable: false,
            })
            .unwrap();
        registry
    }

    fn get_json(registry: &NodeRegistry, path: &str) -> Value {
        let response = respond(registry, "GET", path);
        assert_eq!(response.status, 200, "{path} answered {}", response.status);
        assert_eq!(
            response.headers[0],
            ("Content-Type", JSON.to_string()),
            "{path}"
        );
        serde_json::from_str(&response.body).expect("every answer is JSON")
    }

    #[test]
    fn the_base_paths_walk_a_controller_down_to_the_api() {
        let registry = node();
        assert_eq!(get_json(&registry, "/"), json!(["x-nmos/"]));
        assert_eq!(
            get_json(&registry, "/x-nmos"),
            json!(["connection/", "node/"]),
            "a controller finds both of this node's APIs from here"
        );
        assert_eq!(
            get_json(&registry, "/x-nmos/"),
            json!(["connection/", "node/"])
        );
        assert_eq!(get_json(&registry, "/x-nmos/node/"), json!(["v1.3/"]));
        let base = get_json(&registry, "/x-nmos/node/v1.3/");
        assert_eq!(base.as_array().unwrap().len(), 6);
        for expected in [
            "self/",
            "devices/",
            "sources/",
            "flows/",
            "senders/",
            "receivers/",
        ] {
            assert!(
                base.as_array().unwrap().contains(&json!(expected)),
                "{expected}"
            );
        }
    }

    #[test]
    fn every_collection_answers_with_or_without_a_trailing_slash() {
        let registry = node();
        for collection in [
            "self",
            "devices",
            "sources",
            "flows",
            "senders",
            "receivers",
        ] {
            let bare = get_json(&registry, &format!("/x-nmos/node/v1.3/{collection}"));
            let slashed = get_json(&registry, &format!("/x-nmos/node/v1.3/{collection}/"));
            assert_eq!(bare, slashed, "{collection} answered two different things");
        }
    }

    #[test]
    fn the_self_resource_describes_this_machine_and_where_to_reach_it() {
        let registry = node();
        let self_resource = get_json(&registry, "/x-nmos/node/v1.3/self");
        assert_eq!(self_resource["label"], "Test Mac");
        assert_eq!(self_resource["href"], "http://10.0.0.5:7811/");
        assert_eq!(self_resource["api"]["versions"], json!(["v1.3"]));
        assert_eq!(self_resource["api"]["endpoints"][0]["host"], "10.0.0.5");
        assert_eq!(self_resource["api"]["endpoints"][0]["port"], 7811);
        assert_eq!(self_resource["api"]["endpoints"][0]["protocol"], "http");
        assert_eq!(self_resource["clocks"][0]["name"], "clk0");
        assert_eq!(self_resource["interfaces"][0]["name"], "en7");
    }

    /// N-12: the host's services are listed as IS-04 spells them; none is
    /// an empty array, which is what every node said before.
    #[test]
    fn the_self_resource_lists_the_hosts_services() {
        let registry = node();
        let self_resource = get_json(&registry, "/x-nmos/node/v1.3/self");
        assert_eq!(self_resource["services"], json!([]));

        let listed = NodeRegistry::new(
            NodeConfig {
                host: "10.0.0.5".into(),
                port: 7811,
                services: vec![crate::NodeService {
                    href: "http://10.0.0.5:7810/".into(),
                    kind: "urn:x-lunalux:service:settings/v1".into(),
                }],
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        );
        let self_resource = get_json(&listed, "/x-nmos/node/v1.3/self");
        assert_eq!(
            self_resource["services"],
            json!([{"href": "http://10.0.0.5:7810/", "type": "urn:x-lunalux:service:settings/v1"}])
        );
    }

    #[test]
    fn each_resource_can_be_fetched_by_the_id_its_collection_gave() {
        let registry = node();
        for collection in ["devices", "sources", "flows", "senders"] {
            let list = get_json(&registry, &format!("/x-nmos/node/v1.3/{collection}"));
            let entry = &list.as_array().unwrap()[0];
            let id = entry["id"].as_str().unwrap();
            let fetched = get_json(&registry, &format!("/x-nmos/node/v1.3/{collection}/{id}"));
            assert_eq!(&fetched, entry, "{collection}/{id}");
        }
    }

    #[test]
    fn receivers_are_an_empty_list_rather_than_a_missing_one() {
        let registry = node();
        assert_eq!(
            get_json(&registry, "/x-nmos/node/v1.3/receivers"),
            json!([])
        );
        let missing = respond(&registry, "GET", "/x-nmos/node/v1.3/receivers/whatever");
        assert_eq!(missing.status, 404);
    }

    #[test]
    fn a_path_that_is_not_there_is_a_404_in_the_shape_is04_defines() {
        let registry = node();
        for path in [
            "/x-nmos/node/v1.3/nonsense",
            "/x-nmos/node/v1.3/senders/6ba7b810-9dad-41d1-80b4-00c04fd430c8",
            "/x-nmos/node/v1.3/devices/not-an-id",
            "/x-manifest/6ba7b810-9dad-41d1-80b4-00c04fd430c8.sdp",
            "/somewhere/else",
        ] {
            let response = respond(&registry, "GET", path);
            assert_eq!(response.status, 404, "{path}");
            assert_eq!(response.headers[0].1, JSON, "{path}");
            let body: Value = serde_json::from_str(&response.body).unwrap();
            assert_eq!(body["code"], 404, "{path}");
            assert!(body["error"].is_string(), "{path}");
            assert!(
                body["debug"].is_null() || body["debug"].is_string(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_version_this_node_does_not_speak_says_which_one_it_does() {
        let registry = node();
        let response = respond(&registry, "GET", "/x-nmos/node/v1.0/self");
        assert_eq!(response.status, 404);
        let body: Value = serde_json::from_str(&response.body).unwrap();
        assert!(body["error"].as_str().unwrap().contains("v1.3"));
        assert_eq!(respond(&registry, "GET", "/x-nmos/node/v1.0").status, 404);
    }

    #[test]
    fn every_answer_carries_the_cross_origin_header_a_controller_needs() {
        let registry = node();
        for path in ["/", "/x-nmos/node/v1.3/self", "/x-nmos/node/v1.3/nope"] {
            let response = respond(&registry, "GET", path);
            assert!(
                response
                    .headers
                    .iter()
                    .any(|(name, value)| *name == "Access-Control-Allow-Origin" && value == "*"),
                "{path} was not answerable from a browser"
            );
        }
    }

    #[test]
    fn a_preflight_says_this_api_is_read_only() {
        let response = respond(&node(), "OPTIONS", "/x-nmos/node/v1.3/senders");
        assert_eq!(response.status, 200);
        let methods = response
            .headers
            .iter()
            .find(|(name, _)| *name == "Access-Control-Allow-Methods")
            .map(|(_, value)| value.clone())
            .expect("a pre-flight names the methods");
        assert!(methods.contains("GET"));
        assert!(!methods.contains("PUT"));
        assert!(!methods.contains("PATCH"));
    }

    #[test]
    fn a_write_is_refused_with_the_methods_that_would_have_worked() {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let response = respond(&node(), method, "/x-nmos/node/v1.3/senders");
            assert_eq!(response.status, 405, "{method}");
            assert!(response
                .headers
                .iter()
                .any(|(name, value)| *name == "Allow" && value.contains("GET")));
        }
    }

    /// IS-04's legacy connection route. A controller old enough to try it
    /// gets told where this node actually does connection management,
    /// rather than a bare refusal — and 501 is what the specification asks
    /// of a node that does not implement it.
    #[test]
    fn the_legacy_target_route_says_where_connection_management_really_is() {
        let registry = node();
        let path = "/x-nmos/node/v1.3/receivers/abc/target";
        let response = respond(&registry, "PUT", path);
        assert_eq!(response.status, 501);
        let body: Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(body["code"], 501);
        assert!(
            body["debug"].as_str().unwrap().contains("sr-ctrl/v1.1"),
            "{body}"
        );

        // And a browser is told it is a route that takes a write at all,
        // which is what the AMWA suite's `auto_node_10` checks.
        let preflight = respond(&registry, "OPTIONS", path);
        let methods = preflight
            .headers
            .iter()
            .find(|(name, _)| *name == "Access-Control-Allow-Methods")
            .map(|(_, value)| value.clone())
            .expect("a pre-flight names the methods");
        assert!(methods.contains("PUT"), "{methods}");

        // Everywhere else stays read-only.
        let elsewhere = respond(&registry, "OPTIONS", "/x-nmos/node/v1.3/senders");
        assert!(!elsewhere
            .headers
            .iter()
            .any(|(_, value)| value.contains("PUT")));
    }

    #[test]
    fn a_head_request_answers_the_same_status_with_no_body() {
        let registry = node();
        let head = respond(&registry, "HEAD", "/x-nmos/node/v1.3/self");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(respond(&registry, "HEAD", "/nope").status, 404);
    }

    #[test]
    fn the_method_and_a_query_string_do_not_change_which_resource_is_found() {
        let registry = node();
        assert_eq!(
            get_json(&registry, "/x-nmos/node/v1.3/senders?cachebust=1"),
            get_json(&registry, "/x-nmos/node/v1.3/senders")
        );
        assert_eq!(
            respond(&registry, "get", "/x-nmos/node/v1.3/self").status,
            200
        );
    }

    #[test]
    fn a_senders_manifest_href_serves_the_transport_file_it_points_at() {
        let registry = node();
        let senders = get_json(&registry, "/x-nmos/node/v1.3/senders");
        let href = senders[0]["manifest_href"].as_str().unwrap().to_string();
        let path = href.strip_prefix("http://10.0.0.5:7811").expect(&href);

        let response = respond(&registry, "GET", path);
        assert_eq!(response.status, 200);
        assert_eq!(response.headers[0], ("Content-Type", SDP.to_string()));
        assert_eq!(response.body, SDP_TEXT);
    }

    #[test]
    fn a_sender_refers_to_a_flow_that_refers_to_a_source_that_is_on_this_node() {
        let registry = node();
        let sender = &get_json(&registry, "/x-nmos/node/v1.3/senders")[0];
        let flow_id = sender["flow_id"].as_str().unwrap();
        let flow = get_json(&registry, &format!("/x-nmos/node/v1.3/flows/{flow_id}"));
        let source_id = flow["source_id"].as_str().unwrap();
        let source = get_json(&registry, &format!("/x-nmos/node/v1.3/sources/{source_id}"));

        let device = &get_json(&registry, "/x-nmos/node/v1.3/devices")[0];
        let self_resource = get_json(&registry, "/x-nmos/node/v1.3/self");
        assert_eq!(device["node_id"], self_resource["id"]);
        for resource in [sender, &flow, &source] {
            assert_eq!(resource["device_id"], device["id"]);
        }
        assert!(device["senders"]
            .as_array()
            .unwrap()
            .contains(&sender["id"]));
        assert_eq!(source["clock_name"], "clk0");
        assert_eq!(source["format"], flow["format"]);
    }
}
