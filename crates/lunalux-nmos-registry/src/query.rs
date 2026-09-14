//! The IS-04 Query API: how a controller reads a registry.
//!
//! Read-only, and REST only. The six resource collections, the single
//! resource under each, and the three things IS-04 lets a client ask of a
//! collection: **filter** it, **page** through it, and ask for it at an
//! older API version.
//!
//! # Paging, which is the part with a shape
//!
//! Resources are ordered by the moment *this registry* accepted them, and
//! a page is a half-open window over that order: `(paging.since,
//! paging.until]`. Responses are newest-first. Every answer carries the
//! window it actually used — `X-Paging-Since`, `X-Paging-Until`,
//! `X-Paging-Limit` — and a `Link` header with `prev`, `next`, `first` and
//! `last` cursors built from it, so a client pages by following links
//! rather than by doing timestamp arithmetic.
//!
//! When more resources match than the limit allows, **which end gets cut
//! depends on which end the client pinned**:
//!
//! - client gave `paging.since` → it is reading *forwards*, so the oldest
//!   `limit` matches are returned and `X-Paging-Until` moves down to the
//!   newest one returned;
//! - client gave only `paging.until`, or neither → it is reading
//!   *backwards* from the present, so the newest `limit` matches are
//!   returned and `X-Paging-Since` moves up to just below the oldest one.
//!
//! That asymmetry is the whole of it: it is what makes `next` and `prev`
//! land on contiguous, non-overlapping pages even while resources are
//! being registered underneath a client that is halfway through reading.
//!
//! # What is answered with 501, and why that is an answer
//!
//! IS-04 marks RQL, ancestry queries and downgrade queries optional, and
//! gives **501** as the way an implementation says it has not built one.
//! This registry says 501 to all three:
//!
//! - **RQL** and **ancestry** are query languages; basic filters cover
//!   what a controller needs to find things, and a half-implemented query
//!   language is worse than an absent one because a client cannot tell
//!   which half it got.
//! - **Downgrade** asks for resources registered at *older API versions*.
//!   This registry serves v1.3 and only v1.3, so there are no older
//!   resources to downgrade to and nothing this could honestly return.
//!
//! **Query WebSocket subscriptions are not implemented** and are scoped
//! out of the brief that built this (N-05). The `subscriptions/` path is
//! listed at the base, because the specification's base resource lists all
//! seven paths, and answers 501: the path exists, the push channel behind
//! it does not. A controller that needs one polls, which is what REST
//! Query is for.

use serde_json::{json, Value};

use crate::api::{ApiRequest, ApiResponse};
use crate::store::{Entry, Kind, Store};
use crate::timestamp::Timestamp;

/// Where the Query API lives.
pub const PREFIX: &str = "/x-nmos/query/v1.3";

/// How many resources a page holds when the client does not say.
pub const DEFAULT_LIMIT: usize = 10;

/// The largest page this registry will build, however large a limit is
/// asked for. IS-04: "Implementations may specify their own default and
/// maximum for the limit", and report the one they used.
pub const MAX_LIMIT: usize = 100;

/// Answers a request whose path is inside [`PREFIX`].
pub(crate) fn respond(store: &Store, request: &ApiRequest<'_>, rest: &str) -> ApiResponse {
    let method = request.method.to_ascii_uppercase();
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, query),
        None => (rest, ""),
    };
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();

    if method == "OPTIONS" {
        // The pre-flight advertises what the *path* accepts, not what
        // this implementation has built: a browser-based controller has
        // to be allowed to POST a subscription in order to be told 501.
        return preflight(match segments.as_slice() {
            ["subscriptions"] => "GET, POST, OPTIONS",
            ["subscriptions", _] => "GET, DELETE, OPTIONS",
            _ => "GET, OPTIONS",
        });
    }
    if method != "GET"
        && !matches!(
            segments.as_slice(),
            ["subscriptions"] | ["subscriptions", _]
        )
    {
        return ApiResponse::method_not_allowed("GET, OPTIONS");
    }

    match segments.as_slice() {
        [] => ApiResponse::json(&json!([
            "devices/",
            "flows/",
            "nodes/",
            "receivers/",
            "senders/",
            "sources/",
            "subscriptions/",
        ])),

        // There are none, and there never will be while this registry has
        // no WebSocket half — so listing them is an empty list rather
        // than a refusal, and asking for one by id is a 404. **Creating**
        // one is the only thing here that is not implemented, and it says
        // so with the code IS-04 defines for exactly that.
        ["subscriptions"] if method == "GET" => {
            empty_page(request, "subscriptions", &Parameters::read(query))
        }
        ["subscriptions"] => ApiResponse::not_implemented(
            "this registry does not implement Query API WebSocket subscriptions; poll the \
             resource collections instead",
        ),
        ["subscriptions", id] => {
            ApiResponse::not_found(format!("no subscription is registered with id {id}"))
        }

        [plural] => match Kind::from_plural(plural) {
            Some(kind) => collection(store, request, kind, query),
            None => ApiResponse::not_found(format!("'{plural}' is not an IS-04 resource type")),
        },

        [plural, id] => match Kind::from_plural(plural) {
            Some(kind) => match unsupported(&Parameters::read(query)) {
                Some(refusal) => refusal,
                None => match store.get(kind, id) {
                    Some(entry) => ApiResponse::json(&entry.data),
                    None => ApiResponse::not_found(format!(
                        "no {} is registered with id {id}",
                        kind.singular()
                    )),
                },
            },
            None => ApiResponse::not_found(format!("'{plural}' is not an IS-04 resource type")),
        },

        _ => ApiResponse::not_found(format!("the Query API has no {path}")),
    }
}

/// `GET /{resourceType}` — filtered, paged, newest first.
fn collection(store: &Store, request: &ApiRequest<'_>, kind: Kind, query: &str) -> ApiResponse {
    let parameters = Parameters::read(query);
    if let Some(refusal) = unsupported(&parameters) {
        return refusal;
    }
    let paging = match Paging::read(&parameters) {
        Ok(paging) => paging,
        Err(why) => return ApiResponse::bad_request(why),
    };

    let window = match Window::of(&paging, store.most_recent_update()) {
        Ok(window) => window,
        Err(why) => return ApiResponse::bad_request(why),
    };

    let matching: Vec<&Entry> = store
        .list(kind)
        .into_iter()
        .filter(|entry| parameters.matches(&entry.data))
        .filter(|entry| entry.updated > window.since && entry.updated <= window.until)
        .collect();

    let (page, since, until) = window.page(&matching, &paging);
    let body: Vec<&Value> = page.iter().rev().map(|entry| &entry.data).collect();
    ApiResponse::json(&json!(body))
        .with_header("X-Paging-Limit", paging.limit.to_string())
        .with_header("X-Paging-Since", since.to_string())
        .with_header("X-Paging-Until", until.to_string())
        .with_header(
            "Link",
            links(
                request.host,
                kind.plural(),
                &parameters,
                paging.limit,
                since,
                until,
            ),
        )
}

/// A paged answer over a collection this registry holds nothing in.
///
/// `subscriptions/` is the only one: the path is real and paged, and the
/// honest answer to "list them" is an empty list with the window it was
/// asked for — not a refusal, which would be a statement about the path
/// rather than about its contents.
fn empty_page(request: &ApiRequest<'_>, collection: &str, parameters: &Parameters) -> ApiResponse {
    let paging = match Paging::read(parameters) {
        Ok(paging) => paging,
        Err(why) => return ApiResponse::bad_request(why),
    };
    let window = match Window::of(&paging, Timestamp::EPOCH) {
        Ok(window) => window,
        Err(why) => return ApiResponse::bad_request(why),
    };
    let (_, since, until) = window.page(&[], &paging);
    ApiResponse::json(&json!([]))
        .with_header("X-Paging-Limit", paging.limit.to_string())
        .with_header("X-Paging-Since", since.to_string())
        .with_header("X-Paging-Until", until.to_string())
        .with_header(
            "Link",
            links(
                request.host,
                collection,
                parameters,
                paging.limit,
                since,
                until,
            ),
        )
}

/// The half-open span of update times a page is cut from: `(since,
/// until]`.
#[derive(Debug, Clone, Copy)]
struct Window {
    since: Timestamp,
    until: Timestamp,
}

impl Window {
    /// The window a client's cursors describe, with the ends it left open
    /// filled in.
    ///
    /// An unspecified `until` means **now** — and never less than the
    /// client's own `since`, because a cursor pointing at a moment this
    /// registry has not reached yet is an ordinary thing for a client that
    /// has paged to the end to be holding, not a bad request. Only a
    /// client that pinned *both* ends the wrong way round has asked for
    /// something impossible.
    fn of(paging: &Paging, most_recent: Timestamp) -> Result<Window, String> {
        let since = paging.since.unwrap_or(Timestamp::EPOCH);
        match (paging.since, paging.until) {
            (Some(since), Some(until)) if since > until => Err(format!(
                "paging.since ({since}) is after paging.until ({until})"
            )),
            (_, Some(until)) => Ok(Window { since, until }),
            // The floor of the present is the newest resource: a client
            // that pages to the end must not be handed a cursor that has
            // moved backwards under it.
            (_, None) => Ok(Window {
                since,
                until: Timestamp::now().max(most_recent).max(since),
            }),
        }
    }

    /// Cuts one page out of `matching`, and reports the window that page
    /// actually covers.
    ///
    /// Which end is cut depends on which end the client pinned — see this
    /// module's header. When nothing survives the cut the window has
    /// collapsed to a point, and both ends report the end the client
    /// asked for: there is no resource left to name a boundary with.
    fn page<'a>(
        &self,
        matching: &'a [&'a Entry],
        paging: &Paging,
    ) -> (&'a [&'a Entry], Timestamp, Timestamp) {
        if matching.len() <= paging.limit {
            return (matching, self.since, self.until);
        }
        if paging.since.is_some() {
            // Reading forwards from a cursor the client pinned: keep the
            // oldest, and bring the far end of the window down to them.
            let page = &matching[..paging.limit];
            let until = page.last().map_or(self.since, |entry| entry.updated);
            (page, self.since, until)
        } else {
            // Reading backwards from the present: keep the newest, and
            // raise the near end of the window to just below them.
            let first = matching.len() - paging.limit;
            let page = &matching[first..];
            let since = match first.checked_sub(1) {
                Some(below) if !page.is_empty() => matching[below].updated,
                _ => self.until,
            };
            (page, since, self.until)
        }
    }
}

/// The four cursors a client pages by, as one `Link` header.
///
/// Absolute URLs, because IS-04 says so and because a controller may be
/// storing them. Everything the client filtered by is carried through
/// **exactly as it was received** — percent-encoding and all — so that
/// following a link reproduces the query rather than a re-encoded guess
/// at it.
fn links(
    host: &str,
    collection: &str,
    parameters: &Parameters,
    limit: usize,
    since: Timestamp,
    until: Timestamp,
) -> String {
    let base = format!("http://{host}{PREFIX}/{collection}");
    let carried = parameters.carried_forward();
    let url = |cursor: String| {
        let mut url = format!("{base}?paging.order=update&paging.limit={limit}");
        for (name, value) in &carried {
            url.push('&');
            url.push_str(name);
            url.push('=');
            url.push_str(value);
        }
        if !cursor.is_empty() {
            url.push('&');
            url.push_str(&cursor);
        }
        url
    };
    // 'prev' ends where this page began; 'next' begins where it ended;
    // 'first' is the oldest page there is; 'last' is whatever is newest
    // at the moment it is followed, which is why it pins neither end.
    format!(
        "<{}>; rel=\"prev\", <{}>; rel=\"next\", <{}>; rel=\"first\", <{}>; rel=\"last\"",
        url(format!("paging.until={since}")),
        url(format!("paging.since={until}")),
        url(format!("paging.since={}", Timestamp::EPOCH)),
        url(String::new()),
    )
}

/// The optional query features this registry has not built, each answered
/// the way IS-04 says to answer them.
fn unsupported(parameters: &Parameters) -> Option<ApiResponse> {
    if parameters.get("query.rql").is_some() {
        return Some(ApiResponse::not_implemented(
            "this registry does not implement RQL; use basic query parameters",
        ));
    }
    for name in [
        "query.ancestry_id",
        "query.ancestry_type",
        "query.ancestry_generations",
    ] {
        if parameters.get(name).is_some() {
            return Some(ApiResponse::not_implemented(
                "this registry does not implement ancestry queries",
            ));
        }
    }
    if let Some(version) = parameters.get("query.downgrade") {
        if !crate::validate::is_api_version(&version) {
            return Some(ApiResponse::bad_request(format!(
                "query.downgrade is not an API version: {version}"
            )));
        }
        if !version.starts_with("v1.") {
            return Some(ApiResponse::bad_request(
                "a downgrade query may not move between major API versions",
            ));
        }
        if version != crate::registration::API_VERSION {
            return Some(ApiResponse::not_implemented(format!(
                "this registry holds {} resources only, so there is nothing to downgrade to {version}",
                crate::registration::API_VERSION
            )));
        }
    }
    None
}

/// What a client asked for, both as received and as read.
struct Parameters {
    /// Name and value exactly as they arrived, still encoded.
    raw: Vec<(String, String)>,
    /// Name and value with any percent-encoding resolved.
    decoded: Vec<(String, String)>,
}

impl Parameters {
    fn read(query: &str) -> Parameters {
        let mut raw = Vec::new();
        let mut decoded = Vec::new();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            raw.push((name.to_string(), value.to_string()));
            decoded.push((percent_decode(name), percent_decode(value)));
        }
        Parameters { raw, decoded }
    }

    fn get(&self, name: &str) -> Option<String> {
        self.decoded
            .iter()
            .find(|(parameter, _)| parameter == name)
            .map(|(_, value)| value.clone())
    }

    /// Everything that is not a paging cursor, as received — what a page
    /// link has to carry so that following it asks the same question.
    ///
    /// `paging.limit` and the cursors are added by whoever builds the
    /// link; carrying the client's own copies too would put two of each
    /// in the URL.
    fn carried_forward(&self) -> Vec<(&str, &str)> {
        self.raw
            .iter()
            .filter(|(name, _)| !name.starts_with("paging."))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    /// Whether a resource satisfies every basic filter.
    ///
    /// A basic filter is any parameter that is not a `paging.` cursor or a
    /// `query.` directive: its name is an attribute path with `.` for
    /// nesting (`tags.location`), and its value is compared as text. An
    /// attribute holding an array matches when any of its elements does,
    /// which is what makes `tags.location=London` useful.
    fn matches(&self, data: &Value) -> bool {
        self.decoded
            .iter()
            .filter(|(name, _)| !name.starts_with("paging.") && !name.starts_with("query."))
            .all(|(name, wanted)| match attribute(data, name) {
                Some(Value::Array(items)) => items.iter().any(|item| is_text(item, wanted)),
                Some(value) => is_text(value, wanted),
                None => false,
            })
    }
}

/// Follows a dotted attribute path into a resource.
fn attribute<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    let mut value = data;
    for step in path.split('.') {
        value = value.get(step)?;
    }
    Some(value)
}

/// Whether a JSON value reads as `wanted`.
///
/// A filter value arrives as text, and most of them are text: `?label=`,
/// `?transport=`, `?format=`. Anything that is not compared against a
/// string is read **as JSON** and compared as a value, so `?active=true`,
/// `?frame_width=1920` and `?sender_id=null` all mean what they look like
/// rather than matching the characters an implementation happened to
/// serialise.
fn is_text(value: &Value, wanted: &str) -> bool {
    match value {
        Value::String(text) => text == wanted,
        other => serde_json::from_str::<Value>(wanted)
            .map(|parsed| &parsed == other)
            .unwrap_or(false),
    }
}

/// The page a client asked for.
#[derive(Debug)]
struct Paging {
    limit: usize,
    since: Option<Timestamp>,
    until: Option<Timestamp>,
}

impl Paging {
    fn read(parameters: &Parameters) -> Result<Paging, String> {
        let cursor = |name: &str| match parameters.get(name) {
            None => Ok(None),
            Some(value) => Timestamp::parse(&value).map(Some).ok_or_else(|| {
                format!("{name} is not a <seconds>:<nanoseconds> timestamp: {value}")
            }),
        };

        let limit = match parameters.get("paging.limit") {
            None => DEFAULT_LIMIT,
            Some(value) => value
                .parse::<usize>()
                .map_err(|_| format!("paging.limit is not a whole number: {value}"))?
                .min(MAX_LIMIT),
        };

        // "create" would order by when a resource first appeared rather
        // than when it last changed. This registry keeps one timestamp per
        // resource and restamps it on update, so the two orders genuinely
        // differ and only one of them exists here.
        match parameters.get("paging.order").as_deref() {
            None | Some("update") => {}
            Some("create") => {
                return Err(
                    "this registry pages in update order only; paging.order=create is not \
                     implemented"
                        .to_string(),
                )
            }
            Some(other) => {
                return Err(format!("paging.order is not 'create' or 'update': {other}"))
            }
        }

        Ok(Paging {
            limit,
            since: cursor("paging.since")?,
            until: cursor("paging.until")?,
        })
    }
}

/// Resolves `%XX` escapes; leaves everything else, `+` included, alone.
///
/// `+` is HTML form encoding, not URL encoding, and an IS-04 filter value
/// is far more likely to be something like a `urn:` with real characters
/// in it than a form field. Anything that is not a valid escape is kept as
/// written rather than dropped: a filter that does not match is a better
/// answer than one that silently matches something else.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The CORS pre-flight a browser-based controller sends first.
fn preflight(allowed: &'static str) -> ApiResponse {
    ApiResponse::new(200, crate::api::JSON, String::new())
        .with_header("Access-Control-Allow-Methods", allowed)
        .with_header("Access-Control-Allow-Headers", "Content-Type")
        .with_header("Allow", allowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_escapes_are_resolved_and_nothing_else_is() {
        assert_eq!(percent_decode("foo%26bar"), "foo&bar");
        assert_eq!(
            percent_decode("urn:x-nmos:format:video"),
            "urn:x-nmos:format:video"
        );
        assert_eq!(
            percent_decode("a+b"),
            "a+b",
            "'+' is form encoding, not URL"
        );
        assert_eq!(percent_decode("%e2%9c%93"), "\u{2713}");
        assert_eq!(percent_decode("100%"), "100%", "a trailing stray escape");
        assert_eq!(percent_decode("%zz"), "%zz", "not an escape at all");
    }

    #[test]
    fn an_attribute_path_descends_the_resource() {
        let data = json!({ "tags": { "location": ["London", "Salford"] }, "caps": {} });
        assert_eq!(
            attribute(&data, "tags.location"),
            Some(&json!(["London", "Salford"]))
        );
        assert_eq!(attribute(&data, "tags.missing"), None);
        assert_eq!(attribute(&data, "caps"), Some(&json!({})));
    }

    #[test]
    fn a_basic_filter_matches_text_numbers_and_any_element_of_an_array() {
        let data = json!({
            "label": "Camera 1",
            "frame_width": 1920,
            "subscription": { "active": true, "sender_id": null },
            "tags": { "location": ["London", "Salford"] }
        });
        for query in [
            "label=Camera%201",
            "frame_width=1920",
            "subscription.active=true",
            "subscription.sender_id=null",
            "tags.location=Salford",
            "label=Camera%201&frame_width=1920",
        ] {
            assert!(Parameters::read(query).matches(&data), "{query}");
        }
        for query in [
            "label=Camera%202",
            "frame_width=1280",
            "tags.location=Cardiff",
            "nothing_like_this=1",
            "label=Camera%201&frame_width=1280",
        ] {
            assert!(!Parameters::read(query).matches(&data), "{query}");
        }
    }

    /// Paging cursors are the client's, not the filter's: a page link
    /// carries the filter and rewrites the cursor.
    #[test]
    fn only_the_filter_is_carried_into_a_page_link() {
        let parameters = Parameters::read("label=foo%26bar&paging.limit=5&paging.since=1:2");
        assert_eq!(parameters.carried_forward(), vec![("label", "foo%26bar")]);
    }

    #[test]
    fn a_page_link_repeats_the_filter_exactly_as_it_arrived() {
        let parameters = Parameters::read("label=foo%26bar&paging.limit=5");
        let header = links(
            "10.0.0.5:8235",
            "nodes",
            &parameters,
            5,
            Timestamp::parse("100:0").unwrap(),
            Timestamp::parse("200:0").unwrap(),
        );
        assert!(header.contains("label=foo%26bar"), "{header}");
        assert!(
            header.contains("http://10.0.0.5:8235/x-nmos/query/v1.3/nodes?"),
            "{header}"
        );
        // prev ends where this page began; next starts where it ended.
        assert!(
            header.contains("paging.until=100:0>; rel=\"prev\""),
            "{header}"
        );
        assert!(
            header.contains("paging.since=200:0>; rel=\"next\""),
            "{header}"
        );
        assert!(
            header.contains("paging.since=0:0>; rel=\"first\""),
            "{header}"
        );
        // …and 'last' pins neither end, so it always means "the newest".
        let last = header.split("rel=\"first\"").nth(1).unwrap();
        assert!(!last.contains("paging.since="), "{header}");
        assert!(!last.contains("paging.until="), "{header}");
    }

    #[test]
    fn a_paging_parameter_that_is_not_one_is_refused_by_name() {
        for (query, expected) in [
            ("paging.limit=lots", "paging.limit"),
            ("paging.limit=-1", "paging.limit"),
            ("paging.since=yesterday", "paging.since"),
            ("paging.until=1", "paging.until"),
            ("paging.order=sideways", "paging.order"),
        ] {
            let refusal = Paging::read(&Parameters::read(query)).expect_err(query);
            assert!(refusal.contains(expected), "{query}: {refusal}");
        }
    }

    #[test]
    fn a_limit_larger_than_this_registry_builds_is_brought_down_to_what_it_does() {
        let paging = Paging::read(&Parameters::read("paging.limit=100000")).unwrap();
        assert_eq!(paging.limit, MAX_LIMIT);
        let paging = Paging::read(&Parameters::read("paging.limit=0")).unwrap();
        assert_eq!(paging.limit, 0, "zero is a page a client may ask for");
        let paging = Paging::read(&Parameters::read("")).unwrap();
        assert_eq!(paging.limit, DEFAULT_LIMIT);
    }
}
