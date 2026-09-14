//! The whole of N-05's acceptance, at the crate's own seam: **a node we
//! did not write registers, is served, and expires when it stops.**
//!
//! The resources here are the AMWA NMOS Testing tool's own v1.3 test data
//! — a node, device, source, flow, sender and receiver as a conformant
//! third-party node registers them — because a registry proved only
//! against resources this project generates is a matched pair, which ADR
//! 0021 forbids. The same acceptance was also driven over real HTTP
//! against `nmos-cpp`'s virtual node and the AMWA IS-04-02 suite; this is
//! that run made repeatable, so a later change cannot quietly undo it.
//!
//! The paging assertions are worth reading as a group. They do not check
//! absolute timestamps — those belong to whichever machine is running the
//! test — but the **contiguity property** a controller actually depends
//! on: the cursor a page reports is the cursor that fetches the page
//! beside it, with nothing dropped between them and nothing served twice.

use std::time::Duration;

use lunalux_nmos_registry::{ApiRequest, ApiResponse, Registry, RegistryConfig};
use serde_json::{json, Value};

const NODE: &str = "aad9ed36-bfb9-400a-9890-a85da2e5842b";
const DEVICE: &str = "3f30d310-681f-4533-b919-18b000de7716";
const SOURCE: &str = "2ed8d1cb-8af4-3fd5-aa6e-b7f6c00c263d";
const FLOW: &str = "19aa36aa-0018-3e9e-8faf-56fd45a0ee1f";
const SENDER: &str = "414b3f12-fa4d-4af4-abaa-1fb2beeed59a";
const RECEIVER: &str = "d51d7cc7-9a84-4e5b-a2a3-49d5db61a67a";

const HOST: &str = "10.0.0.5:8235";

fn registry() -> Registry {
    Registry::new(RegistryConfig::default())
}

fn request(registry: &Registry, method: &str, url: &str, body: Option<&str>) -> ApiResponse {
    registry.respond(&ApiRequest {
        method,
        url,
        body,
        host: HOST,
    })
}

fn get(registry: &Registry, url: &str) -> ApiResponse {
    request(registry, "GET", url, None)
}

fn register(registry: &Registry, kind: &str, data: &Value) -> ApiResponse {
    let body = json!({ "type": kind, "data": data }).to_string();
    request(
        registry,
        "POST",
        "/x-nmos/registration/v1.3/resource",
        Some(&body),
    )
}

fn body_of(answer: &ApiResponse) -> Value {
    serde_json::from_str(&answer.body).expect("every answer is JSON")
}

fn header<'a>(answer: &'a ApiResponse, name: &str) -> &'a str {
    answer
        .headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .unwrap_or_else(|| panic!("no {name} header in {:?}", answer.headers))
}

fn ids(answer: &ApiResponse) -> Vec<String> {
    body_of(answer)
        .as_array()
        .expect("a collection is an array")
        .iter()
        .map(|resource| resource["id"].as_str().unwrap_or_default().to_string())
        .collect()
}

// ---------------------------------------------------------------- data

fn node(id: &str, label: &str) -> Value {
    json!({
        "id": id, "version": "1539092520:12286989", "label": label,
        "description": "AMWA Test Suite Node", "tags": {},
        "href": "http://172.29.80.65/", "hostname": "amwa-test-node", "caps": {},
        "api": {
            "versions": ["v1.0", "v1.1", "v1.2", "v1.3"],
            "endpoints": [{ "host": "172.29.80.65", "port": 80, "protocol": "http", "authorization": false }]
        },
        "services": [],
        "clocks": [{ "name": "clk0", "ref_type": "internal" }],
        "interfaces": [{ "name": "eno1", "port_id": "6c-3b-e5-14-48-7f", "chassis_id": null }]
    })
}

fn device() -> Value {
    json!({
        "id": DEVICE, "version": "1539094460:322882347", "label": "pipeline default device",
        "description": "pipeline default device", "tags": {},
        "type": "urn:x-nmos:device:pipeline", "node_id": NODE,
        "senders": [SENDER], "receivers": [RECEIVER],
        "controls": [{ "href": "http://172.29.80.65/x-nmos/connection/v1.0/", "type": "urn:x-nmos:control:sr-ctrl/v1.0", "authorization": true }]
    })
}

fn source() -> Value {
    json!({
        "id": SOURCE, "version": "1539094457:613614390", "label": "CaptureCardSourceVideo",
        "description": "Capture Card Source Video", "tags": { "host": ["ap-z220-0"] },
        "device_id": DEVICE, "format": "urn:x-nmos:format:video", "caps": {},
        "parents": [], "clock_name": "clk1"
    })
}

fn flow() -> Value {
    json!({
        "id": FLOW, "version": "1539094460:257325706", "label": "", "description": "", "tags": {},
        "device_id": DEVICE, "source_id": SOURCE, "format": "urn:x-nmos:format:video",
        "parents": [], "media_type": "video/raw", "frame_width": 1920, "frame_height": 1080,
        "colorspace": "BT709", "interlace_mode": "interlaced_tff", "transfer_characteristic": "SDR",
        "grain_rate": { "numerator": 25000, "denominator": 1000 },
        "components": [{ "name": "Y", "width": 1920, "height": 1080, "bit_depth": 10 }]
    })
}

fn sender() -> Value {
    json!({
        "id": SENDER, "version": "1539094460:303320729", "label": "AMWA Test Node RTPTx",
        "description": "", "tags": {}, "device_id": DEVICE, "flow_id": FLOW,
        "transport": "urn:x-nmos:transport:rtp.mcast",
        "manifest_href": "http://172.29.80.65/x-api/sdp.sdp",
        "interface_bindings": ["ens1f0"],
        "subscription": { "active": true, "receiver_id": null }
    })
}

fn receiver() -> Value {
    json!({
        "id": RECEIVER, "version": "1539094459:773471072", "label": "AMWA Test Node RTPRx",
        "description": "", "tags": {}, "device_id": DEVICE,
        "transport": "urn:x-nmos:transport:rtp", "format": "urn:x-nmos:format:video",
        "caps": { "media_types": ["video/raw"] }, "interface_bindings": ["ens1f0"],
        "subscription": { "active": false, "sender_id": null }
    })
}

/// Everything a node registers, in the order IS-04 requires: a parent
/// before anything that names it.
fn whole_node() -> Vec<(&'static str, Value)> {
    vec![
        ("node", node(NODE, "AMWA Test Suite Node")),
        ("device", device()),
        ("source", source()),
        ("flow", flow()),
        ("sender", sender()),
        ("receiver", receiver()),
    ]
}

fn a_registered_node(registry: &Registry) {
    for (kind, data) in whole_node() {
        let answer = register(registry, kind, &data);
        assert_eq!(answer.status, 201, "registering a {kind}: {}", answer.body);
    }
}

// ------------------------------------------------------- registration

#[test]
fn a_third_party_node_registers_and_is_served_back_exactly_as_it_registered() {
    let registry = registry();

    for (kind, data) in whole_node() {
        let answer = register(&registry, kind, &data);
        assert_eq!(answer.status, 201, "registering a {kind}");
        assert_eq!(
            header(&answer, "Location"),
            format!(
                "/x-nmos/registration/v1.3/resource/{kind}s/{}",
                data["id"].as_str().unwrap()
            ),
            "a 201 says where the resource now lives"
        );
        // Verbatim, down to the attributes this registry has no opinion
        // about: a controller reading a flow's `components` is reading
        // what the node said, not what we could think of to keep.
        let read = get(
            &registry,
            &format!(
                "/x-nmos/query/v1.3/{kind}s/{}",
                data["id"].as_str().unwrap()
            ),
        );
        assert_eq!(read.status, 200);
        assert_eq!(body_of(&read), data, "a {kind} came back changed");
    }

    for kind in ["node", "device", "source", "flow", "sender", "receiver"] {
        let listed = get(&registry, &format!("/x-nmos/query/v1.3/{kind}s"));
        assert_eq!(listed.status, 200);
        assert_eq!(ids(&listed).len(), 1, "the {kind} collection");
    }
}

#[test]
fn registering_the_same_resource_again_updates_it_rather_than_duplicating_it() {
    let registry = registry();
    a_registered_node(&registry);

    let mut renamed = node(NODE, "Renamed by its owner");
    renamed["version"] = json!("1539092521:0");
    let answer = register(&registry, "node", &renamed);
    assert_eq!(answer.status, 200, "an update, not a creation");

    let listed = get(&registry, "/x-nmos/query/v1.3/nodes");
    assert_eq!(ids(&listed), vec![NODE], "one node, not two");
    assert_eq!(body_of(&listed)[0]["label"], "Renamed by its owner");
}

#[test]
fn a_resource_whose_parent_is_not_registered_is_refused_with_the_reason() {
    let registry = registry();
    // Every child type, with nothing registered at all.
    for (kind, data) in whole_node().into_iter().skip(1) {
        let answer = register(&registry, kind, &data);
        assert_eq!(answer.status, 400, "an orphan {kind} was accepted");
        let refusal = body_of(&answer);
        assert_eq!(refusal["code"], 400);
        let debug = refusal["debug"].as_str().unwrap_or_default();
        assert!(debug.contains("is no"), "{debug}");
    }
}

#[test]
fn a_resource_that_is_not_a_resource_is_refused_by_attribute() {
    let registry = registry();
    let mut broken = node(NODE, "no label");
    broken.as_object_mut().unwrap().remove("label");
    let answer = register(&registry, "node", &broken);
    assert_eq!(answer.status, 400);
    assert!(
        body_of(&answer)["debug"]
            .as_str()
            .unwrap_or_default()
            .contains("label"),
        "{}",
        answer.body
    );

    let answer = request(
        &registry,
        "POST",
        "/x-nmos/registration/v1.3/resource",
        Some("{ not json"),
    );
    assert_eq!(answer.status, 400);
}

#[test]
fn an_id_already_held_by_something_else_is_a_conflict_that_says_where_it_is() {
    let registry = registry();
    a_registered_node(&registry);

    // A second node claiming the device's id.
    let answer = register(&registry, "node", &node(DEVICE, "an impostor"));
    assert_eq!(answer.status, 409);
    assert_eq!(
        header(&answer, "Location"),
        format!("/x-nmos/registration/v1.3/resource/devices/{DEVICE}"),
        "the conflict says which resource holds the id"
    );
    // …and the device it collided with is untouched.
    assert_eq!(
        get(&registry, &format!("/x-nmos/query/v1.3/devices/{DEVICE}")).status,
        200
    );
}

/// The R-35 lesson in a new place: a registry full of resources whose node
/// is gone is worse than an empty one, because a controller believes it.
#[test]
fn unregistering_a_node_takes_everything_it_registered_with_it() {
    let registry = registry();
    a_registered_node(&registry);

    let answer = request(
        &registry,
        "DELETE",
        &format!("/x-nmos/registration/v1.3/resource/nodes/{NODE}"),
        None,
    );
    assert_eq!(answer.status, 204);

    for (kind, data) in whole_node() {
        let id = data["id"].as_str().unwrap();
        let read = get(&registry, &format!("/x-nmos/query/v1.3/{kind}s/{id}"));
        assert_eq!(read.status, 404, "a {kind} survived its node");
    }

    // And deleting it again is a 404 rather than a second success.
    let answer = request(
        &registry,
        "DELETE",
        &format!("/x-nmos/registration/v1.3/resource/nodes/{NODE}"),
        None,
    );
    assert_eq!(answer.status, 404);
}

// ------------------------------------------------------------- health

#[test]
fn a_heartbeat_is_only_accepted_for_a_node_that_is_registered() {
    let registry = registry();
    a_registered_node(&registry);

    let beat = request(
        &registry,
        "POST",
        &format!("/x-nmos/registration/v1.3/health/nodes/{NODE}"),
        None,
    );
    assert_eq!(beat.status, 200);
    let health = body_of(&beat)["health"].as_str().unwrap().to_string();
    assert!(
        health.bytes().all(|b| b.is_ascii_digit()),
        "health is a count of seconds, as a string: {health}"
    );

    // A device is not a node, and an id nobody registered is nobody.
    for id in [DEVICE, "00000000-0000-4000-8000-000000000000"] {
        let beat = request(
            &registry,
            "POST",
            &format!("/x-nmos/registration/v1.3/health/nodes/{id}"),
            None,
        );
        assert_eq!(beat.status, 404, "a heartbeat created something");
    }
}

/// The acceptance criterion: a node that stops is removed with all its
/// resources, and a controller reading the Query API sees it go.
///
/// One second of expiry and a little over one second of waiting — the
/// shortest honest form of "its heartbeats lapsed", and far inside the
/// project's 45-second cap on anything timed.
#[test]
fn a_node_that_stops_heartbeating_is_collected_with_everything_it_registered() {
    let registry = Registry::new(RegistryConfig {
        expiry_seconds: 1,
        ..RegistryConfig::default()
    });
    a_registered_node(&registry);

    assert_eq!(ids(&get(&registry, "/x-nmos/query/v1.3/senders")).len(), 1);
    std::thread::sleep(Duration::from_millis(1_200));

    for kind in ["node", "device", "source", "flow", "sender", "receiver"] {
        let listed = get(&registry, &format!("/x-nmos/query/v1.3/{kind}s"));
        assert_eq!(
            ids(&listed),
            Vec::<String>::new(),
            "a {kind} outlived the node that registered it"
        );
    }
    assert_eq!(
        get(&registry, &format!("/x-nmos/query/v1.3/nodes/{NODE}")).status,
        404
    );

    // And the node can come back under the same id, without duplication.
    a_registered_node(&registry);
    assert_eq!(ids(&get(&registry, "/x-nmos/query/v1.3/nodes")), vec![NODE]);
}

// -------------------------------------------------------------- query

#[test]
fn a_basic_filter_selects_and_a_filter_that_matches_nothing_says_so() {
    let registry = registry();
    a_registered_node(&registry);

    let matched = get(
        &registry,
        "/x-nmos/query/v1.3/senders?transport=urn:x-nmos:transport:rtp.mcast",
    );
    assert_eq!(ids(&matched), vec![SENDER]);

    let nested = get(&registry, "/x-nmos/query/v1.3/sources?tags.host=ap-z220-0");
    assert_eq!(ids(&nested), vec![SOURCE], "a filter descends into tags");

    let unmatched = get(
        &registry,
        "/x-nmos/query/v1.3/senders?label=Something%20else",
    );
    assert_eq!(unmatched.status, 200);
    assert_eq!(ids(&unmatched), Vec::<String>::new());
}

/// The optional query features, each answered the way IS-04 says to.
#[test]
fn the_query_languages_this_registry_has_not_built_say_so_with_501() {
    let registry = registry();
    a_registered_node(&registry);

    for url in [
        "/x-nmos/query/v1.3/nodes?query.rql=eq(label,x)",
        "/x-nmos/query/v1.3/sources?query.ancestry_id=2ed8d1cb-8af4-3fd5-aa6e-b7f6c00c263d&query.ancestry_type=children",
        "/x-nmos/query/v1.3/nodes?query.downgrade=v1.1",
    ] {
        assert_eq!(get(&registry, url).status, 501, "{url}");
    }
    // A downgrade to the version we serve asks for nothing, so it is not
    // a refusal.
    assert_eq!(
        get(&registry, "/x-nmos/query/v1.3/nodes?query.downgrade=v1.3").status,
        200
    );
    // Crossing a major version is a bad request, not an unbuilt feature.
    assert_eq!(
        get(&registry, "/x-nmos/query/v1.3/nodes?query.downgrade=v2.0").status,
        400
    );
}

/// Out of N-05's scope, and the difference between the two answers is the
/// point: the path is real and holds nothing; only *creating* one is
/// unimplemented.
#[test]
fn subscriptions_are_an_empty_collection_rather_than_a_refusal_to_look() {
    let registry = registry();
    let listed = get(&registry, "/x-nmos/query/v1.3/subscriptions");
    assert_eq!(listed.status, 200);
    assert_eq!(listed.body, "[]");
    assert_eq!(header(&listed, "X-Paging-Limit"), "10");

    assert_eq!(
        get(
            &registry,
            "/x-nmos/query/v1.3/subscriptions/7c903667-7113-4a8f-8865-1c63f9070a9e"
        )
        .status,
        404
    );
    let created = request(
        &registry,
        "POST",
        "/x-nmos/query/v1.3/subscriptions",
        Some("{}"),
    );
    assert_eq!(created.status, 501);

    // The base resource still lists all seven paths the specification
    // says it has.
    let base = get(&registry, "/x-nmos/query/v1.3/");
    assert_eq!(
        body_of(&base),
        json!([
            "devices/",
            "flows/",
            "nodes/",
            "receivers/",
            "senders/",
            "sources/",
            "subscriptions/"
        ])
    );
}

// ------------------------------------------------------------- paging

/// Registers `count` nodes and returns their ids in registration order.
fn many_nodes(registry: &Registry, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| {
            let id = format!("00000000-0000-4000-8000-{index:012}");
            let answer = register(registry, "node", &node(&id, &format!("node {index}")));
            assert_eq!(answer.status, 201, "{}", answer.body);
            id
        })
        .collect()
}

#[test]
fn a_page_is_the_newest_resources_and_says_which_window_it_covers() {
    let registry = registry();
    let registered = many_nodes(&registry, 20);

    let page = get(&registry, "/x-nmos/query/v1.3/nodes?paging.limit=10");
    assert_eq!(header(&page, "X-Paging-Limit"), "10");
    // Newest first, and the newest ten of twenty.
    let expected: Vec<String> = registered[10..].iter().rev().cloned().collect();
    assert_eq!(ids(&page), expected);

    let link = header(&page, "Link");
    for rel in ["prev", "next", "first", "last"] {
        assert!(
            link.contains(&format!("rel=\"{rel}\"")),
            "no {rel} cursor: {link}"
        );
        assert!(
            link.contains(&format!("http://{HOST}/x-nmos/query/v1.3/nodes?")),
            "a cursor must be an absolute URL a controller can store: {link}"
        );
    }
}

/// The property a controller depends on, and the reason the two ends of a
/// page are cut differently: following `prev` and `next` covers
/// everything, exactly once.
#[test]
fn the_cursor_a_page_reports_fetches_the_page_beside_it() {
    let registry = registry();
    let registered = many_nodes(&registry, 20);

    let newest = get(&registry, "/x-nmos/query/v1.3/nodes?paging.limit=10");
    let boundary = header(&newest, "X-Paging-Since").to_string();

    // `prev`: everything up to where this page began.
    let older = get(
        &registry,
        &format!("/x-nmos/query/v1.3/nodes?paging.limit=10&paging.until={boundary}"),
    );
    let expected: Vec<String> = registered[..10].iter().rev().cloned().collect();
    assert_eq!(ids(&older), expected, "the previous page");

    // …and the two pages together are everything, with nothing served
    // twice.
    let mut all = ids(&newest);
    all.extend(ids(&older));
    all.sort();
    let mut every = registered.clone();
    every.sort();
    assert_eq!(all, every);

    // `next`: nothing has been registered since, so it is empty — and the
    // window it reports is still open at the top.
    let newer = get(
        &registry,
        &format!(
            "/x-nmos/query/v1.3/nodes?paging.limit=10&paging.since={}",
            header(&newest, "X-Paging-Until")
        ),
    );
    assert_eq!(ids(&newer), Vec::<String>::new());
}

#[test]
fn a_cursor_pinned_at_the_older_end_is_read_forwards_from_there() {
    let registry = registry();
    let registered = many_nodes(&registry, 20);

    // Find the boundary just below the newest five.
    let newest_five = get(&registry, "/x-nmos/query/v1.3/nodes?paging.limit=5");
    let boundary = header(&newest_five, "X-Paging-Since").to_string();

    // Reading forwards from it with room for ten returns the five that
    // exist, not a window that steps over them.
    let forwards = get(
        &registry,
        &format!("/x-nmos/query/v1.3/nodes?paging.limit=10&paging.since={boundary}"),
    );
    let expected: Vec<String> = registered[15..].iter().rev().cloned().collect();
    assert_eq!(ids(&forwards), expected);
    assert_eq!(
        header(&forwards, "X-Paging-Since"),
        boundary,
        "a cursor the client pinned is reported back unchanged"
    );
}

/// The two ways a client asks for nothing, and the window each reports.
#[test]
fn an_empty_page_collapses_its_window_to_the_end_the_client_asked_for() {
    let registry = registry();
    many_nodes(&registry, 20);

    let boundary = header(
        &get(&registry, "/x-nmos/query/v1.3/nodes?paging.limit=10"),
        "X-Paging-Since",
    )
    .to_string();

    let none = get(
        &registry,
        &format!("/x-nmos/query/v1.3/nodes?paging.limit=0&paging.until={boundary}"),
    );
    assert_eq!(ids(&none), Vec::<String>::new());
    assert_eq!(header(&none, "X-Paging-Limit"), "0");
    assert_eq!(header(&none, "X-Paging-Since"), boundary);
    assert_eq!(header(&none, "X-Paging-Until"), boundary);

    let none = get(
        &registry,
        &format!("/x-nmos/query/v1.3/nodes?paging.limit=0&paging.since={boundary}"),
    );
    assert_eq!(ids(&none), Vec::<String>::new());
    assert_eq!(header(&none, "X-Paging-Since"), boundary);
    assert_eq!(header(&none, "X-Paging-Until"), boundary);
}

/// A cursor ahead of the present is what a client that has paged to the
/// end is holding. Only pinning both ends the wrong way round is a
/// mistake.
#[test]
fn a_cursor_in_the_future_is_an_empty_page_and_not_a_bad_request() {
    let registry = registry();
    many_nodes(&registry, 3);

    let future = get(
        &registry,
        "/x-nmos/query/v1.3/nodes?paging.since=9999999999:0",
    );
    assert_eq!(future.status, 200);
    assert_eq!(ids(&future), Vec::<String>::new());
    assert_eq!(header(&future, "X-Paging-Since"), "9999999999:0");
    assert_eq!(
        header(&future, "X-Paging-Until"),
        "9999999999:0",
        "the window has collapsed to the point the client pinned"
    );

    let backwards = get(
        &registry,
        "/x-nmos/query/v1.3/nodes?paging.since=200:0&paging.until=100:0",
    );
    assert_eq!(backwards.status, 400);

    for bad in [
        "paging.limit=lots",
        "paging.since=yesterday",
        "paging.order=sideways",
    ] {
        assert_eq!(
            get(&registry, &format!("/x-nmos/query/v1.3/nodes?{bad}")).status,
            400,
            "{bad}"
        );
    }
}

/// A filter survives paging, and the page links carry it, or a controller
/// following them silently widens its own query.
#[test]
fn a_page_link_asks_the_same_question_the_page_did() {
    let registry = registry();
    many_nodes(&registry, 20);
    // One more, with a label nothing else has.
    register(
        &registry,
        "node",
        &node("11111111-0000-4000-8000-111111111111", "the odd one out"),
    );

    let page = get(
        &registry,
        "/x-nmos/query/v1.3/nodes?label=the%20odd%20one%20out&paging.limit=5",
    );
    assert_eq!(ids(&page), vec!["11111111-0000-4000-8000-111111111111"]);
    let link = header(&page, "Link");
    assert!(
        link.matches("label=the%20odd%20one%20out").count() == 4,
        "every cursor carries the filter, still encoded as it arrived: {link}"
    );
}

// -------------------------------------------------------------- shape

#[test]
fn the_base_resources_say_what_this_registry_serves() {
    let registry = registry();
    assert_eq!(
        body_of(&get(&registry, "/x-nmos")),
        json!(["query/", "registration/"])
    );
    assert_eq!(
        body_of(&get(&registry, "/x-nmos/registration")),
        json!(["v1.3/"])
    );
    assert_eq!(body_of(&get(&registry, "/x-nmos/query")), json!(["v1.3/"]));
    assert_eq!(
        body_of(&get(&registry, "/x-nmos/registration/v1.3")),
        json!(["health/", "resource/"])
    );

    // …and the person who turned it on gets a page rather than JSON.
    let page = get(&registry, "/");
    assert_eq!(page.status, 200);
    assert_eq!(header(&page, "Content-Type"), "text/html; charset=utf-8");
    assert!(
        page.body.contains("No nodes are registered."),
        "{}",
        page.body
    );
}

#[test]
fn a_browser_based_controller_is_told_what_it_may_do_before_it_does_it() {
    let registry = registry();
    for (url, expected) in [
        ("/x-nmos/registration/v1.3/resource", "POST, OPTIONS"),
        (
            "/x-nmos/registration/v1.3/resource/nodes/aad9ed36-bfb9-400a-9890-a85da2e5842b",
            "GET, DELETE, OPTIONS",
        ),
        ("/x-nmos/query/v1.3/nodes", "GET, OPTIONS"),
        ("/x-nmos/query/v1.3/subscriptions", "GET, POST, OPTIONS"),
    ] {
        let answer = request(&registry, "OPTIONS", url, None);
        assert_eq!(answer.status, 200, "{url}");
        assert_eq!(
            header(&answer, "Access-Control-Allow-Methods"),
            expected,
            "{url}"
        );
    }

    // Every answer is reachable from a controller served from somewhere
    // else, which is where controllers are served from.
    let listed = get(&registry, "/x-nmos/query/v1.3/nodes");
    assert_eq!(header(&listed, "Access-Control-Allow-Origin"), "*");
}

#[test]
fn a_method_a_route_does_not_have_says_which_ones_it_does() {
    let registry = registry();
    let answer = request(&registry, "PUT", "/x-nmos/registration/v1.3/resource", None);
    assert_eq!(answer.status, 405);
    assert_eq!(header(&answer, "Allow"), "POST, OPTIONS");

    let answer = request(&registry, "DELETE", "/x-nmos/query/v1.3/nodes", None);
    assert_eq!(answer.status, 405);
}

#[test]
fn the_snapshot_a_host_shows_is_the_same_registry_the_apis_answer_from() {
    let registry = registry();
    a_registered_node(&registry);

    let snapshot = registry.snapshot();
    assert_eq!(snapshot.nodes.len(), 1);
    let node = &snapshot.nodes[0];
    assert_eq!(node.id, NODE);
    assert_eq!(node.label, "AMWA Test Suite Node");
    assert_eq!(node.href, "http://172.29.80.65/");
    assert_eq!(
        node.resources.len(),
        5,
        "the device, source, flow, sender and receiver under it"
    );
    assert!(
        node.seconds_until_removal <= snapshot.expiry_seconds,
        "a node that has just registered has its whole window left"
    );

    let page = registry.page();
    assert!(page.contains("One node is registered."), "{page}");
    assert!(page.contains("AMWA Test Node RTPTx"), "{page}");
}
