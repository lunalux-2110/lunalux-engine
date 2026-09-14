//! Checking that a registration is an IS-04 v1.3 resource before it is
//! stored.
//!
//! # Why a registry validates at all
//!
//! Because everything downstream believes it. A controller reads the Query
//! API and acts on what it finds; a resource stored without a `label` or
//! with an id that is not a UUID is a resource that will break something
//! else later, a long way from the node that sent it. IS-04 puts the
//! refusal here, at the door, as a **400** with a sentence saying which
//! attribute was wrong — and the AMWA test suite checks exactly that, for
//! every one of the six types.
//!
//! # How deep this goes, and where it stops
//!
//! This is a **hand-written check against the v1.3 schemas**, not a JSON
//! Schema engine. It enforces:
//!
//! - the attributes every resource must carry (`id`, `version`, `label`,
//!   `description`, `tags`) and their spellings — a UUID is the RFC 4122
//!   form the schemas' pattern requires, a version is `<seconds>:<nanos>`;
//! - the attributes each type must carry, and the JSON type of each;
//! - the shape of the few nested objects a controller routes on:
//!   `api.endpoints`, `subscription`, `interface_bindings`.
//!
//! It deliberately does **not** reach into format-specific detail — a raw
//! video flow's `components`, an audio source's `channels`. A registry that
//! second-guessed those would reject nodes for describing essence in ways
//! it had not been taught, which is the opposite of the point: the registry
//! holds what nodes say about themselves. Where this stops, it stops by
//! accepting.
//!
//! The alternative was a JSON Schema validator and the AMWA schema files as
//! data. That is a dependency and a vendored copy of someone else's
//! specification to keep in step, for a gain — catching a malformed
//! `components` array — that no controller is waiting on.

use serde_json::Value;

/// Reads a registration body, returning the type and id it is for.
///
/// The error is the sentence that goes in the 400's `debug` field, so it
/// names the attribute rather than describing the failure in general.
pub fn registration(body: &Value) -> Result<(crate::store::Kind, String), String> {
    let object = body
        .as_object()
        .ok_or_else(|| "the request body is not a JSON object".to_string())?;
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "the request body has no 'type'".to_string())?;
    let kind = crate::store::Kind::from_singular(kind)
        .ok_or_else(|| format!("'{kind}' is not an IS-04 resource type"))?;
    let data = object
        .get("data")
        .ok_or_else(|| "the request body has no 'data'".to_string())?;
    resource(kind, data)?;
    let id = data["id"].as_str().unwrap_or_default().to_string();
    Ok((kind, id))
}

/// Checks one resource of `kind`.
fn resource(kind: crate::store::Kind, data: &Value) -> Result<(), String> {
    use crate::store::Kind;

    let object = data
        .as_object()
        .ok_or_else(|| format!("the {} in 'data' is not a JSON object", kind.singular()))?;
    let get = |name: &str| object.get(name);

    // Core: every resource, every version, since v1.0.
    uuid(get("id"), "id")?;
    version(get("version"))?;
    string(get("label"), "label")?;
    string(get("description"), "description")?;
    tags(get("tags"))?;

    match kind {
        Kind::Node => {
            string(get("href"), "href")?;
            object_attribute(get("caps"), "caps")?;
            api(get("api"))?;
            array_of(get("services"), "services", |item| {
                string(item.get("href"), "services[].href")?;
                string(item.get("type"), "services[].type")
            })?;
            array_of(get("clocks"), "clocks", |item| {
                string(item.get("name"), "clocks[].name")?;
                string(item.get("ref_type"), "clocks[].ref_type")
            })?;
            array_of(get("interfaces"), "interfaces", |item| {
                string(item.get("name"), "interfaces[].name")?;
                string(item.get("port_id"), "interfaces[].port_id")?;
                nullable_string(item.get("chassis_id"), "interfaces[].chassis_id")
            })?;
            if let Some(hostname) = get("hostname").filter(|value| !value.is_null()) {
                string(Some(hostname), "hostname")?;
            }
        }
        Kind::Device => {
            string(get("type"), "type")?;
            uuid(get("node_id"), "node_id")?;
            array_of_uuids(get("senders"), "senders")?;
            array_of_uuids(get("receivers"), "receivers")?;
            array_of(get("controls"), "controls", |item| {
                string(item.get("href"), "controls[].href")?;
                string(item.get("type"), "controls[].type")
            })?;
        }
        Kind::Source => {
            uuid(get("device_id"), "device_id")?;
            string(get("format"), "format")?;
            object_attribute(get("caps"), "caps")?;
            array_of_uuids(get("parents"), "parents")?;
        }
        Kind::Flow => {
            uuid(get("device_id"), "device_id")?;
            uuid(get("source_id"), "source_id")?;
            string(get("format"), "format")?;
            array_of_uuids(get("parents"), "parents")?;
        }
        Kind::Sender => {
            uuid(get("device_id"), "device_id")?;
            string(get("transport"), "transport")?;
            // v1.1 made this nullable "to permit Senders without attached
            // Flows to model a Device before internal routing has been
            // performed" — so null is a statement, not a missing value.
            nullable_uuid(get("flow_id"), "flow_id")?;
            nullable_string(get("manifest_href"), "manifest_href")?;
            array_of(get("interface_bindings"), "interface_bindings", |item| {
                string(Some(item), "interface_bindings[]")
            })?;
            subscription(get("subscription"), "receiver_id")?;
        }
        Kind::Receiver => {
            uuid(get("device_id"), "device_id")?;
            string(get("transport"), "transport")?;
            string(get("format"), "format")?;
            object_attribute(get("caps"), "caps")?;
            array_of(get("interface_bindings"), "interface_bindings", |item| {
                string(Some(item), "interface_bindings[]")
            })?;
            subscription(get("subscription"), "sender_id")?;
        }
    }
    Ok(())
}

/// The RFC 4122 spelling the IS-04 schemas require: lower case, with the
/// version and variant nibbles in range.
///
/// Strict on purpose. A registry is where a plant's resource ids become
/// everybody's, and "nearly a UUID" is how two devices end up sharing one.
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    if groups.len() != 5 {
        return false;
    }
    let lengths = [8, 4, 4, 4, 12];
    if groups
        .iter()
        .zip(lengths)
        .any(|(group, length)| group.len() != length)
    {
        return false;
    }
    if !text
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
    {
        return false;
    }
    let version = groups[2].as_bytes()[0];
    let variant = groups[3].as_bytes()[0];
    (b'1'..=b'5').contains(&version) && matches!(variant, b'8' | b'9' | b'a' | b'b')
}

fn uuid(value: Option<&Value>, name: &str) -> Result<(), String> {
    match value.and_then(Value::as_str) {
        Some(text) if is_uuid(text) => Ok(()),
        Some(text) => Err(format!("'{name}' is not a UUID: {text}")),
        None => Err(format!("'{name}' is missing, or is not a string")),
    }
}

fn nullable_uuid(value: Option<&Value>, name: &str) -> Result<(), String> {
    match value {
        Some(Value::Null) => Ok(()),
        Some(_) => uuid(value, name),
        None => Err(format!("'{name}' is missing")),
    }
}

fn version(value: Option<&Value>) -> Result<(), String> {
    match value.and_then(Value::as_str) {
        Some(text) if crate::timestamp::Timestamp::parse(text).is_some() => Ok(()),
        Some(text) => Err(format!(
            "'version' is not a <seconds>:<nanoseconds> TAI timestamp: {text}"
        )),
        None => Err("'version' is missing, or is not a string".to_string()),
    }
}

fn string(value: Option<&Value>, name: &str) -> Result<(), String> {
    match value {
        Some(Value::String(_)) => Ok(()),
        _ => Err(format!("'{name}' is missing, or is not a string")),
    }
}

fn nullable_string(value: Option<&Value>, name: &str) -> Result<(), String> {
    match value {
        Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        _ => Err(format!("'{name}' is missing, or is not a string or null")),
    }
}

fn object_attribute(value: Option<&Value>, name: &str) -> Result<(), String> {
    match value {
        Some(Value::Object(_)) => Ok(()),
        _ => Err(format!("'{name}' is missing, or is not an object")),
    }
}

/// `tags` is an object whose every value is an array of strings — the one
/// core attribute with a shape rather than a type.
fn tags(value: Option<&Value>) -> Result<(), String> {
    let object = match value {
        Some(Value::Object(object)) => object,
        _ => return Err("'tags' is missing, or is not an object".to_string()),
    };
    for (name, value) in object {
        match value {
            Value::Array(items) if items.iter().all(Value::is_string) => {}
            _ => return Err(format!("tag '{name}' is not an array of strings")),
        }
    }
    Ok(())
}

fn array_of(
    value: Option<&Value>,
    name: &str,
    mut item: impl FnMut(&Value) -> Result<(), String>,
) -> Result<(), String> {
    let items = match value {
        Some(Value::Array(items)) => items,
        _ => return Err(format!("'{name}' is missing, or is not an array")),
    };
    items.iter().try_for_each(&mut item)
}

fn array_of_uuids(value: Option<&Value>, name: &str) -> Result<(), String> {
    array_of(value, name, |item| match item.as_str() {
        Some(text) if is_uuid(text) => Ok(()),
        _ => Err(format!("'{name}' contains something that is not a UUID")),
    })
}

/// A sender's or receiver's `subscription`: what it is connected to, and
/// whether that connection is live. The id attribute is named differently
/// on each side, which is the only difference between them.
fn subscription(value: Option<&Value>, id_attribute: &str) -> Result<(), String> {
    let object = match value {
        Some(Value::Object(object)) => object,
        _ => return Err("'subscription' is missing, or is not an object".to_string()),
    };
    match object.get("active") {
        Some(Value::Bool(_)) => {}
        _ => return Err("'subscription.active' is missing, or is not a boolean".to_string()),
    }
    nullable_uuid(
        object.get(id_attribute),
        &format!("subscription.{id_attribute}"),
    )
}

/// A node's `api`: where its Node API is, which is the whole reason a
/// controller reads a registry.
fn api(value: Option<&Value>) -> Result<(), String> {
    let object = match value {
        Some(Value::Object(object)) => object,
        _ => return Err("'api' is missing, or is not an object".to_string()),
    };
    array_of(object.get("versions"), "api.versions", |item| {
        match item.as_str() {
            Some(text) if is_api_version(text) => Ok(()),
            _ => Err("'api.versions' contains something that is not a vX.Y version".to_string()),
        }
    })?;
    array_of(object.get("endpoints"), "api.endpoints", |item| {
        string(item.get("host"), "api.endpoints[].host")?;
        match item.get("port").and_then(Value::as_u64) {
            Some(port) if (1..=65535).contains(&port) => {}
            _ => return Err("'api.endpoints[].port' is not a port number".to_string()),
        }
        match item.get("protocol").and_then(Value::as_str) {
            Some("http") | Some("https") => Ok(()),
            _ => Err("'api.endpoints[].protocol' is not 'http' or 'https'".to_string()),
        }
    })
}

/// `vX.Y`, the spelling IS-04 uses for an API version everywhere.
pub fn is_api_version(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('v') else {
        return false;
    };
    let Some((major, minor)) = rest.split_once('.') else {
        return false;
    };
    !major.is_empty()
        && !minor.is_empty()
        && major.bytes().all(|b| b.is_ascii_digit())
        && minor.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Kind;
    use serde_json::json;

    /// The AMWA test suite's own v1.3 resources, which is the point: these
    /// are what a conformant node sends, so anything this refuses here it
    /// would refuse on the wire.
    fn amwa_node() -> Value {
        json!({
            "id": "aad9ed36-bfb9-400a-9890-a85da2e5842b",
            "version": "1539092520:12286989",
            "label": "AMWA Test Suite Node",
            "description": "AMWA Test Suite Node",
            "tags": {},
            "href": "http://172.29.80.65/",
            "hostname": "amwa-test-node",
            "caps": {},
            "api": {
                "versions": ["v1.0", "v1.1", "v1.2"],
                "endpoints": [
                    { "host": "172.29.80.65", "port": 80, "protocol": "http", "authorization": false }
                ]
            },
            "services": [
                { "href": "http://172.29.80.65/my-api/", "type": "urn:x-manufacturer:my-api/v1.0", "authorization": false }
            ],
            "clocks": [
                { "name": "clk0", "ref_type": "internal" },
                { "name": "clk1", "ref_type": "ptp", "gmid": "ec-46-70-ff-fe-00-ce-de", "locked": true, "traceable": true, "version": "IEEE1588-2008" }
            ],
            "interfaces": [
                { "name": "eno1", "port_id": "6c-3b-e5-14-48-7f", "chassis_id": null },
                { "name": "ens1f0", "port_id": "a0-36-9f-2c-0b-d0", "chassis_id": "a0-36-9f-2c-0b-d0",
                  "attached_network_device": { "chassis_id": "ab-cd-ef-00-01-02", "port_id": "ab-cd-ef-03-04-05" } }
            ]
        })
    }

    fn amwa_device() -> Value {
        json!({
            "id": "3f30d310-681f-4533-b919-18b000de7716",
            "version": "1539094460:322882347",
            "label": "pipeline default device",
            "description": "pipeline default device",
            "tags": {},
            "type": "urn:x-nmos:device:pipeline",
            "node_id": "aad9ed36-bfb9-400a-9890-a85da2e5842b",
            "senders": ["414b3f12-fa4d-4af4-abaa-1fb2beeed59a"],
            "receivers": ["d51d7cc7-9a84-4e5b-a2a3-49d5db61a67a"],
            "controls": [
                { "href": "http://172.29.80.65/x-nmos/connection/v1.0/", "type": "urn:x-nmos:control:sr-ctrl/v1.0", "authorization": true }
            ]
        })
    }

    fn amwa_source() -> Value {
        json!({
            "id": "2ed8d1cb-8af4-3fd5-aa6e-b7f6c00c263d",
            "version": "1539094457:613614390",
            "label": "CaptureCardSourceVideo",
            "description": "Capture Card Source Video",
            "tags": { "host": ["ap-z220-0"] },
            "device_id": "3f30d310-681f-4533-b919-18b000de7716",
            "format": "urn:x-nmos:format:video",
            "caps": {},
            "parents": [],
            "clock_name": "clk1"
        })
    }

    fn amwa_flow() -> Value {
        json!({
            "id": "19aa36aa-0018-3e9e-8faf-56fd45a0ee1f",
            "version": "1539094460:257325706",
            "label": "",
            "description": "",
            "tags": {},
            "device_id": "3f30d310-681f-4533-b919-18b000de7716",
            "source_id": "2ed8d1cb-8af4-3fd5-aa6e-b7f6c00c263d",
            "format": "urn:x-nmos:format:video",
            "parents": [],
            "media_type": "video/raw",
            "frame_width": 1920,
            "frame_height": 1080,
            "colorspace": "BT709",
            "interlace_mode": "interlaced_tff",
            "transfer_characteristic": "SDR",
            "grain_rate": { "numerator": 25000, "denominator": 1000 },
            "components": [
                { "name": "Y", "width": 1920, "height": 1080, "bit_depth": 10 },
                { "name": "Cb", "width": 960, "height": 1080, "bit_depth": 10 },
                { "name": "Cr", "width": 960, "height": 1080, "bit_depth": 10 }
            ]
        })
    }

    fn amwa_sender() -> Value {
        json!({
            "id": "414b3f12-fa4d-4af4-abaa-1fb2beeed59a",
            "version": "1539094460:303320729",
            "label": "AMWA Test Node RTPTx",
            "description": "",
            "tags": {},
            "device_id": "3f30d310-681f-4533-b919-18b000de7716",
            "flow_id": "19aa36aa-0018-3e9e-8faf-56fd45a0ee1f",
            "transport": "urn:x-nmos:transport:rtp.mcast",
            "manifest_href": "http://172.29.80.65/x-api/sdp.sdp",
            "interface_bindings": ["ens1f0"],
            "subscription": { "active": true, "receiver_id": null }
        })
    }

    fn amwa_receiver() -> Value {
        json!({
            "id": "d51d7cc7-9a84-4e5b-a2a3-49d5db61a67a",
            "version": "1539094459:773471072",
            "label": "AMWA Test Node RTPRx",
            "description": "",
            "tags": {},
            "device_id": "3f30d310-681f-4533-b919-18b000de7716",
            "transport": "urn:x-nmos:transport:rtp",
            "format": "urn:x-nmos:format:video",
            "caps": { "media_types": ["video/raw"] },
            "interface_bindings": ["ens1f0"],
            "subscription": { "active": false, "sender_id": null }
        })
    }

    fn every_kind() -> Vec<(Kind, Value)> {
        vec![
            (Kind::Node, amwa_node()),
            (Kind::Device, amwa_device()),
            (Kind::Source, amwa_source()),
            (Kind::Flow, amwa_flow()),
            (Kind::Sender, amwa_sender()),
            (Kind::Receiver, amwa_receiver()),
        ]
    }

    #[test]
    fn every_resource_a_conformant_node_registers_is_accepted() {
        for (kind, data) in every_kind() {
            let body = json!({ "type": kind.singular(), "data": data });
            let (read_kind, id) = registration(&body)
                .unwrap_or_else(|e| panic!("a valid {} was refused: {e}", kind.singular()));
            assert_eq!(read_kind, kind);
            assert_eq!(id, body["data"]["id"].as_str().unwrap());
        }
    }

    /// What the AMWA suite's own 400 check does, for all six types: remove
    /// `label`, which every resource has required since v1.0.
    #[test]
    fn a_resource_missing_a_required_attribute_is_refused_by_name() {
        for (kind, mut data) in every_kind() {
            data.as_object_mut().unwrap().remove("label");
            let refusal = registration(&json!({ "type": kind.singular(), "data": data }))
                .expect_err("a resource with no label");
            assert!(
                refusal.contains("label"),
                "the refusal of a {} does not name the attribute: {refusal}",
                kind.singular()
            );
        }
    }

    #[test]
    fn the_body_itself_has_to_be_a_registration() {
        for (body, expected) in [
            (json!("a string"), "not a JSON object"),
            (json!({ "data": {} }), "no 'type'"),
            (json!({ "type": "node" }), "no 'data'"),
            (
                json!({ "type": "subscription", "data": {} }),
                "not an IS-04",
            ),
            (json!({ "type": "node", "data": 7 }), "not a JSON object"),
        ] {
            let refusal = registration(&body).expect_err("not a registration");
            assert!(refusal.contains(expected), "{refusal}");
        }
    }

    #[test]
    fn an_id_that_is_not_a_uuid_is_refused() {
        for bad in [
            "not-a-uuid",
            "AAD9ED36-BFB9-400A-9890-A85DA2E5842B",
            "aad9ed36-bfb9-000a-9890-a85da2e5842b",
            "aad9ed36-bfb9-400a-0890-a85da2e5842b",
            "aad9ed36bfb9400a9890a85da2e5842b",
            "aad9ed36-bfb9-400a-9890-a85da2e5842",
            "aad9ed36-bfb9-400g-9890-a85da2e5842b",
        ] {
            let mut node = amwa_node();
            node["id"] = json!(bad);
            let refusal =
                registration(&json!({ "type": "node", "data": node })).expect_err("a malformed id");
            assert!(refusal.contains("id"), "{bad}: {refusal}");
        }
    }

    #[test]
    fn a_version_that_is_not_a_tai_timestamp_is_refused() {
        let mut node = amwa_node();
        node["version"] = json!("yesterday");
        let refusal =
            registration(&json!({ "type": "node", "data": node })).expect_err("a bad version");
        assert!(refusal.contains("version"), "{refusal}");
    }

    /// v1.1's "a sender before internal routing has been performed" — the
    /// AMWA suite tests this one on its own, and the null is a statement.
    #[test]
    fn a_sender_may_have_no_flow_yet() {
        let mut sender = amwa_sender();
        sender["flow_id"] = Value::Null;
        registration(&json!({ "type": "sender", "data": sender })).expect("a sender with no flow");
    }

    #[test]
    fn a_sender_whose_flow_id_is_neither_a_uuid_nor_null_is_refused() {
        let mut sender = amwa_sender();
        sender["flow_id"] = json!("");
        let refusal = registration(&json!({ "type": "sender", "data": sender }))
            .expect_err("an unusable flow_id");
        assert!(refusal.contains("flow_id"), "{refusal}");
    }

    #[test]
    fn a_subscription_without_its_active_flag_is_refused() {
        let mut receiver = amwa_receiver();
        receiver["subscription"] = json!({ "sender_id": null });
        let refusal = registration(&json!({ "type": "receiver", "data": receiver }))
            .expect_err("a subscription with no state");
        assert!(refusal.contains("subscription.active"), "{refusal}");
    }

    #[test]
    fn a_node_whose_api_endpoint_is_unusable_is_refused() {
        for (endpoint, expected) in [
            (json!({ "port": 80, "protocol": "http" }), "host"),
            (
                json!({ "host": "a", "port": 0, "protocol": "http" }),
                "port",
            ),
            (
                json!({ "host": "a", "port": 80, "protocol": "gopher" }),
                "protocol",
            ),
        ] {
            let mut node = amwa_node();
            node["api"]["endpoints"] = json!([endpoint]);
            let refusal = registration(&json!({ "type": "node", "data": node }))
                .expect_err("an unusable endpoint");
            assert!(refusal.contains(expected), "{refusal}");
        }
    }

    #[test]
    fn tags_are_arrays_of_strings_and_nothing_else() {
        let mut node = amwa_node();
        node["tags"] = json!({ "host": "a-string-not-an-array" });
        let refusal =
            registration(&json!({ "type": "node", "data": node })).expect_err("a scalar tag");
        assert!(refusal.contains("host"), "{refusal}");
    }

    #[test]
    fn api_versions_are_the_spelling_is04_uses() {
        assert!(is_api_version("v1.3"));
        assert!(is_api_version("v10.20"));
        assert!(!is_api_version("1.3"));
        assert!(!is_api_version("v1"));
        assert!(!is_api_version("v1."));
        assert!(!is_api_version("v.3"));
        assert!(!is_api_version("vX.Y"));
    }
}
