//! The IS-04 Registration API: how a node tells a registry it exists.
//!
//! Three routes and one rule between them. The routes are `POST /resource`
//! (register or update), `DELETE /resource/{type}/{id}` (unregister), and
//! `/health/nodes/{id}` (the heartbeat). The rule is that **a registration
//! is a claim the registry has to be able to believe** — so a resource is
//! checked before it is stored ([`crate::validate`]), a child is refused
//! until its parent is registered, and a node that stops heartbeating is
//! collected along with everything it registered.
//!
//! # The codes, and what each one means to the node reading them
//!
//! - **201** — created, with a `Location` header naming where it now
//!   lives. A node that gets this has just appeared on the network.
//! - **200** — updated. Same resource, new contents; a controller watching
//!   sees a change rather than a new arrival.
//! - **400** — the registration is not a resource this registry can hold:
//!   a missing attribute, an id that is not a UUID, or a parent that is
//!   not registered. The body names which.
//! - **409** — the id is taken. IS-04 defines this for an id registered at
//!   a *different API version*, which cannot happen here (this registry
//!   serves one version), and the same reasoning covers the case that can:
//!   an id already held by a resource of a different **type**. Either way
//!   the answer is "that identity is not yours", and the `Location` header
//!   says where the resource holding it can be read.
//! - **404** — on delete or heartbeat, there is no such resource. A
//!   heartbeat never creates anything: it carries no resource to create.

use serde_json::{json, Value};

use crate::api::{ApiRequest, ApiResponse};
use crate::store::{Kind, Registered, Store, StoreError};

/// The only API version this registry serves.
pub const API_VERSION: &str = "v1.3";

/// Where the Registration API lives.
pub const PREFIX: &str = "/x-nmos/registration/v1.3";

/// Answers a request whose path is inside [`PREFIX`].
///
/// `rest` is what follows the prefix, with any leading slash removed and
/// any query string already taken off — the Registration API defines no
/// query parameters.
pub(crate) fn respond(store: &mut Store, request: &ApiRequest<'_>, rest: &str) -> ApiResponse {
    let method = request.method.to_ascii_uppercase();
    let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();

    match segments.as_slice() {
        [] => match method.as_str() {
            "GET" => ApiResponse::json(&json!(["health/", "resource/"])),
            "OPTIONS" => preflight("GET, OPTIONS"),
            _ => ApiResponse::method_not_allowed("GET, OPTIONS"),
        },

        ["resource"] => match method.as_str() {
            "POST" => register(store, request.body.unwrap_or_default()),
            "OPTIONS" => preflight("POST, OPTIONS"),
            _ => ApiResponse::method_not_allowed("POST, OPTIONS"),
        },

        ["resource", plural, id] => {
            let Some(kind) = Kind::from_plural(plural) else {
                return ApiResponse::not_found(format!("'{plural}' is not an IS-04 resource type"));
            };
            match method.as_str() {
                // "For debug use only", says the specification, and this
                // is why it is here: a node that has just registered can
                // read back exactly what the registry kept.
                "GET" => match store.get(kind, id) {
                    Some(entry) => ApiResponse::json(&entry.data),
                    None => ApiResponse::not_found(missing(kind, id)),
                },
                "DELETE" => {
                    if store.remove(kind, id) {
                        ApiResponse::no_content()
                    } else {
                        ApiResponse::not_found(missing(kind, id))
                    }
                }
                "OPTIONS" => preflight("GET, DELETE, OPTIONS"),
                _ => ApiResponse::method_not_allowed("GET, DELETE, OPTIONS"),
            }
        }

        ["health", "nodes", id] => match method.as_str() {
            // The heartbeat. Every registered node sends one of these
            // every few seconds for as long as it is on the network, and
            // the moment they stop is the moment it starts being removed.
            "POST" => match store.heartbeat(id) {
                Some(health) => ApiResponse::json(&json!({ "health": health.to_string() })),
                None => ApiResponse::not_found(missing(Kind::Node, id)),
            },
            "GET" => match store.health(id) {
                Some(health) => ApiResponse::json(&json!({ "health": health.to_string() })),
                None => ApiResponse::not_found(missing(Kind::Node, id)),
            },
            "OPTIONS" => preflight("GET, POST, OPTIONS"),
            _ => ApiResponse::method_not_allowed("GET, POST, OPTIONS"),
        },

        _ => ApiResponse::not_found(format!("the Registration API has no {rest}")),
    }
}

/// `POST /resource` — the whole of registration.
fn register(store: &mut Store, body: &str) -> ApiResponse {
    let body: Value = match serde_json::from_str(body) {
        Ok(body) => body,
        Err(e) => return ApiResponse::bad_request(format!("the request body is not JSON: {e}")),
    };
    let (kind, id) = match crate::validate::registration(&body) {
        Ok(registration) => registration,
        Err(why) => return ApiResponse::bad_request(why),
    };
    // Checked by `validate::registration`, which will not return a kind
    // and an id for a body that has no `data`.
    let data = body["data"].clone();

    match store.register(kind, &id, data.clone()) {
        Ok(Registered::Created) => ApiResponse::new(201, crate::api::JSON, data.to_string())
            .with_header("Location", location(kind, &id)),
        Ok(Registered::Updated) => ApiResponse::new(200, crate::api::JSON, data.to_string())
            .with_header("Location", location(kind, &id)),
        // A node registering a child before its parent is the one mistake
        // every new node implementation makes, so the sentence says which
        // parent and which id rather than "bad request".
        Err(error @ StoreError::MissingParent { .. }) => ApiResponse::bad_request(format!(
            "cannot register this {}: {error}",
            kind.singular()
        )),
        Err(error @ StoreError::TypeConflict { existing, .. }) => ApiResponse::error(
            409,
            "Conflict",
            Some(format!(
                "cannot register this {}: {error}",
                kind.singular()
            )),
        )
        .with_header(
            "Location",
            location(
                Kind::from_singular(existing).unwrap_or(Kind::Node),
                &id,
            ),
        ),
    }
}

/// Where a registered resource can be read, as the `Location` header
/// spells it: a path on this registry, not an absolute URL, so it stays
/// right however the client reached us.
fn location(kind: Kind, id: &str) -> String {
    format!("{PREFIX}/resource/{}/{id}", kind.plural())
}

fn missing(kind: Kind, id: &str) -> String {
    format!("no {} is registered with id {id}", kind.singular())
}

/// The CORS pre-flight every browser-based controller sends first.
fn preflight(allowed: &'static str) -> ApiResponse {
    ApiResponse::new(200, crate::api::JSON, String::new())
        .with_header("Access-Control-Allow-Methods", allowed)
        .with_header("Access-Control-Allow-Headers", "Content-Type")
        .with_header("Allow", allowed)
}
