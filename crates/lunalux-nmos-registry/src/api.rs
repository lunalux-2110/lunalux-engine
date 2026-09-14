//! One answer, and the request it answered.
//!
//! Same shape, and for the same reason, as `lunalux-nmos-node`'s: this
//! crate answers requests and does not accept them, so that the host — LunaLux
//! Bench today, a daemon later — keeps its own HTTP stack, threading model
//! and shutdown behaviour. Every route is exercised in tests without a
//! socket, which is the other half of the same seam.

/// What a client asked for.
///
/// `host` is the only field a host has to think about: it is the authority
/// the client reached this registry by (the `Host` header), and the Query
/// API needs it because IS-04 paging is done with **absolute** `Link` URLs.
/// A registry that guessed its own address would hand a controller links
/// that work from where the registry is standing and nowhere else.
#[derive(Debug, Clone, Copy)]
pub struct ApiRequest<'a> {
    /// `GET`, `POST`, `DELETE`; matched case-insensitively.
    pub method: &'a str,
    /// The path, with the query string still on it.
    pub url: &'a str,
    /// The request body, for the one route that has one.
    pub body: Option<&'a str>,
    /// `<host>:<port>`, from the `Host` header.
    pub host: &'a str,
}

/// One answer, ready for a host to write to its HTTP client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    /// The HTTP status.
    pub status: u16,
    /// Every header the response needs, `Content-Type` and CORS included.
    /// A host writes these verbatim and adds nothing of its own.
    pub headers: Vec<(&'static str, String)>,
    /// The body.
    pub body: String,
}

/// The `Content-Type` of every IS-04 answer.
///
/// Exactly `application/json`, with no `charset` parameter: the character
/// encoding of JSON is already fixed by its own specification, and the
/// AMWA test suite reports the redundant parameter.
pub(crate) const JSON: &str = "application/json";
/// The `Content-Type` the browser view is served with.
pub(crate) const HTML: &str = "text/html; charset=utf-8";

impl ApiResponse {
    pub(crate) fn new(status: u16, content_type: &'static str, body: String) -> ApiResponse {
        ApiResponse {
            status,
            // A registry is read by browser-based controllers served from
            // somewhere else entirely, so every response is cross-origin.
            headers: vec![
                ("Content-Type", content_type.to_string()),
                ("Access-Control-Allow-Origin", "*".to_string()),
            ],
            body,
        }
    }

    pub(crate) fn json(value: &serde_json::Value) -> ApiResponse {
        ApiResponse::new(200, JSON, value.to_string())
    }

    /// 204: it is gone, and there is nothing to say about it.
    pub(crate) fn no_content() -> ApiResponse {
        ApiResponse::new(204, JSON, String::new())
    }

    /// The error body IS-04 defines for every 4xx and 5xx: a code, a
    /// sentence for a person, and a debug field for a programmer.
    pub(crate) fn error(
        status: u16,
        message: impl Into<String>,
        debug: Option<String>,
    ) -> ApiResponse {
        ApiResponse::new(
            status,
            JSON,
            serde_json::json!({
                "code": status,
                "error": message.into(),
                "debug": debug,
            })
            .to_string(),
        )
    }

    /// 404, in the words IS-04's own examples use.
    pub(crate) fn not_found(debug: impl Into<String>) -> ApiResponse {
        ApiResponse::error(404, "Not Found", Some(debug.into()))
    }

    /// 400, naming the attribute or parameter that was wrong.
    pub(crate) fn bad_request(debug: impl Into<String>) -> ApiResponse {
        ApiResponse::error(400, "Bad Request", Some(debug.into()))
    }

    /// 501, which is how a Query API says it has not implemented an
    /// optional feature — the spec's own answer, and the one the AMWA
    /// suite reads as "not implemented" rather than "broken".
    pub(crate) fn not_implemented(debug: impl Into<String>) -> ApiResponse {
        ApiResponse::error(501, "Not Implemented", Some(debug.into()))
    }

    /// 405, with the `Allow` header that makes it useful.
    pub(crate) fn method_not_allowed(allowed: &'static str) -> ApiResponse {
        ApiResponse::error(
            405,
            "Method Not Allowed",
            Some(format!("this path accepts {allowed}")),
        )
        .with_header("Allow", allowed)
    }

    pub(crate) fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}
