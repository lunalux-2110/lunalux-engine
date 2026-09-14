//! The HTTP the NMOS client speaks, behind a trait so tests can answer it.
//!
//! # Why this is hand-rolled rather than a crate
//!
//! This client makes a handful of request shapes (`GET` two JSON documents,
//! `GET` one text document, `PATCH` one small JSON body, and since N-04
//! `POST` and `DELETE` of registration documents) against one device or
//! registry on a directly-attached LAN, over plain HTTP — NMOS node APIs are
//! unencrypted by default and the bench link has no third party on it. What
//! an HTTP client crate would add on top of that is a TLS stack, connection
//! pooling, redirects, proxies and compression, none of which this uses,
//! and it would sit *below* [`HttpTransport`] anyway: the seam the fixture
//! tests need exists either way. `lunalux-nmos` is a library crate that M6
//! and, later, shipping products inherit, so its dependency list is worth
//! keeping to the ones that earn their place (conventions.md: "when in
//! doubt, build our own").
//!
//! The bench *server* went the other way and took a crate — see the
//! justification in the workspace `Cargo.toml`. Serving a browser means
//! accepting request shapes we do not control; talking to this device does
//! not.
//!
//! What is implemented, deliberately: HTTP/1.1 request/response, status
//! line, headers, `Content-Length` and `chunked` bodies, `Connection:
//! close`. What is not: TLS, keep-alive, redirects, content negotiation,
//! compression, authentication.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Bodies larger than this are refused rather than buffered. An IS-04
/// sender list from a big device is tens of kilobytes; a megabyte is
/// already a device fault, and this stops a broken one from filling memory.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// The HTTP methods this crate uses.
///
/// IS-05 activations are `PATCH` and reads are `GET`. `POST` and `DELETE`
/// arrived with the registration client (N-04), which is the first half of
/// this crate that *writes* to somebody else's API rather than reading it:
/// a registration is a POST of a resource document, a heartbeat is a POST
/// with no body at all, and a clean shutdown is a DELETE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Patch,
    Post,
    Delete,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Patch => "PATCH",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }
}

/// One HTTP response: the status code and the body as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    /// 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why a request did not produce a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    /// Nothing is there: the connection was refused, there is no route, or
    /// the name does not resolve. Something at the far end said "no".
    #[error("{0}")]
    Unreachable(String),
    /// Nothing said anything within this transport's patience — the
    /// connection attempt, or an answer to a request, never arrived.
    ///
    /// Split from [`TransportError::Unreachable`] in R-25 because the two
    /// are different faults with different fixes, and a controller that
    /// calls them both "cannot reach it" sends an operator to check a
    /// cable when the box is simply powered off. A refusal means a machine
    /// is up and nothing is listening on that port; silence means nothing
    /// answered at all.
    #[error("{0}")]
    TimedOut(String),
    /// Something answered but not in HTTP we can read.
    #[error("{0}")]
    Protocol(String),
}

/// Whether an [`io::Error`] is this transport's patience running out
/// rather than a refusal.
///
/// A connect that times out reports [`io::ErrorKind::TimedOut`]; a read or
/// write that hits the deadline set by `set_read_timeout` reports
/// `WouldBlock` on Unix and `TimedOut` on Windows, which is why both are
/// named here.
///
/// [`io::Error`]: std::io::Error
/// [`io::ErrorKind::TimedOut`]: std::io::ErrorKind::TimedOut
fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// The right variant for a socket failure: silence and refusal are
/// different answers (R-25).
fn reach_error(error: &std::io::Error, context: String) -> TransportError {
    if is_timeout(error) {
        TransportError::TimedOut(context)
    } else {
        TransportError::Unreachable(context)
    }
}

/// How the NMOS client reaches a device. Implemented by [`TcpTransport`]
/// for real hardware and by recorded-response fakes in tests — that seam is
/// what makes the client testable in CI without a device on the bench
/// (M2-08 Stage A).
pub trait HttpTransport: Send + Sync {
    /// `host:port`, for error messages that have to tell an operator which
    /// address did not answer.
    fn endpoint(&self) -> String;

    /// Performs one request. `json_body` is sent as `application/json` when
    /// present. A 4xx/5xx is a normal `Ok` — only "no usable response at
    /// all" is an `Err`.
    fn request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError>;

    /// Performs one request against an **absolute URL a device published**
    /// rather than a path this crate built.
    ///
    /// IS-04 publishes two such URLs and M6-05 made the client follow both
    /// instead of guessing at them: a sender's `manifest_href`, and the
    /// `href` of the connection API in a device's `controls` list. Neither
    /// is required to sit on the same host and port as the Node API — the
    /// specs allow a node to serve its manifests or its IS-05 from
    /// somewhere else entirely — so following them is a transport
    /// question, not a string one.
    ///
    /// The default answers only URLs on this transport's own endpoint and
    /// refuses the rest by naming both addresses, which is what a recorded
    /// transport in a test should do: a fake device that has never heard of
    /// another host must say so rather than quietly answer for it.
    /// [`TcpTransport`] overrides it and actually goes there.
    fn request_url(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        let target = Target::parse(url)?;
        if target.endpoint() != self.endpoint() {
            return Err(TransportError::Protocol(format!(
                "{url} is served by {}, and this connection only reaches {}",
                target.endpoint(),
                self.endpoint()
            )));
        }
        self.request(method, &target.path, json_body)
    }
}

/// Where an absolute URL points: what [`HttpTransport::request_url`] has to
/// take apart before it can go there.
///
/// Deliberately small — `http://host[:port][/path]`, with IPv6 literals in
/// the brackets RFC 3986 requires — because the only URLs this crate
/// follows are ones an NMOS device published about itself, and anything
/// with a query, a fragment or credentials in it is not one of those.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Target {
    pub(crate) fn parse(url: &str) -> Result<Target, TransportError> {
        let rest = match url.split_once("://") {
            Some(("http", rest)) => rest,
            // https is a stated v1 non-goal (goals/lunalux-nmos.md), and a
            // scheme we have never seen is worth naming rather than
            // guessing at.
            Some((scheme, _)) => {
                return Err(TransportError::Protocol(format!(
                    "{url} is served over {scheme}, which this LunaLux cannot speak"
                )))
            }
            None => {
                return Err(TransportError::Protocol(format!(
                    "{url} is not a whole address a device can be reached at"
                )))
            }
        };
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], &rest[at..]),
            None => (rest, "/"),
        };
        let (host, port) = split_authority(authority).ok_or_else(|| {
            TransportError::Protocol(format!("{url} does not name a host this tool can read"))
        })?;
        Ok(Target {
            host,
            port,
            path: path.to_string(),
        })
    }

    /// `host:port`, matching [`HttpTransport::endpoint`]'s spelling so the
    /// two can be compared.
    pub(crate) fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// `host`, `host:port`, `[::1]`, `[::1]:7811` — with 80 where a URL leaves
/// the port to the scheme.
fn split_authority(authority: &str) -> Option<(String, u16)> {
    const DEFAULT_HTTP_PORT: u16 = 80;
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None if rest.is_empty() => DEFAULT_HTTP_PORT,
            None => return None,
        };
        return (!host.is_empty()).then(|| (host.to_string(), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (authority, DEFAULT_HTTP_PORT),
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// Borrowing a transport is enough to drive a client with it: this is what
/// lets a test hold on to a recorded transport (to inspect the requests it
/// was given) while a [`crate::NmosClient`] uses it.
impl<T: HttpTransport + ?Sized> HttpTransport for &T {
    fn endpoint(&self) -> String {
        (**self).endpoint()
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        (**self).request(method, path, json_body)
    }

    fn request_url(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        (**self).request_url(method, url, json_body)
    }
}

/// A blocking HTTP/1.1 client over one TCP connection per request.
///
/// One connection per request (`Connection: close`) is deliberate: the
/// bench polls a device a few times a second, so pooling would buy nothing
/// measurable and cost the state machine that goes with it.
#[derive(Debug, Clone)]
pub struct TcpTransport {
    host: String,
    port: u16,
    timeout: Duration,
}

impl TcpTransport {
    /// Talks to `host:port`, giving up on connect, read or write after
    /// `timeout`. The bench UI polls on a timer, so this timeout is what
    /// keeps a dead device from stalling the poll thread.
    pub fn new(host: impl Into<String>, port: u16, timeout: Duration) -> Self {
        Self {
            host: host.into(),
            port,
            timeout,
        }
    }

    fn connect(&self) -> Result<TcpStream, TransportError> {
        let endpoint = format!("{}:{}", self.host, self.port);
        let mut last = TransportError::Unreachable(format!("no address found for {endpoint}"));
        let addrs = endpoint
            .to_socket_addrs()
            .map_err(|e| TransportError::Unreachable(format!("{endpoint}: {e}")))?;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(stream) => {
                    // Both directions need a deadline: a device that
                    // accepts the connection and then says nothing is a
                    // failure mode we have actually seen on this bench.
                    stream
                        .set_read_timeout(Some(self.timeout))
                        .and_then(|()| stream.set_write_timeout(Some(self.timeout)))
                        .map_err(|e| TransportError::Unreachable(format!("{endpoint}: {e}")))?;
                    return Ok(stream);
                }
                // Which failure it was survives the loop: a refusal and a
                // silence are two different things to tell an operator
                // (R-25), and they are indistinguishable once both have
                // been flattened into a string.
                Err(e) => last = reach_error(&e, format!("{endpoint}: {e}")),
            }
        }
        Err(last)
    }
}

impl HttpTransport for TcpTransport {
    fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        let mut stream = self.connect()?;
        let request = render_request(method, path, &self.endpoint(), json_body);
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| reach_error(&e, format!("sending {path}: {e}")))?;
        read_response(&mut stream)
    }

    /// Goes wherever the URL says, with this transport's patience.
    ///
    /// A node reached as `bench-mac.local:7811` publishes manifest hrefs
    /// spelling its own address as `10.0.0.100:7811` — the same machine,
    /// written two ways, because mDNS answers with a host name and the node
    /// writes the address of the interface it was configured on. Comparing
    /// the two as strings would refuse a URL that is perfectly reachable,
    /// so this does not compare them: it connects.
    fn request_url(
        &self,
        method: Method,
        url: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        let target = Target::parse(url)?;
        if target.host == self.host && target.port == self.port {
            return self.request(method, &target.path, json_body);
        }
        TcpTransport::new(target.host, target.port, self.timeout).request(
            method,
            &target.path,
            json_body,
        )
    }
}

/// The request bytes, split out so a test can read them without a socket.
fn render_request(method: Method, path: &str, endpoint: &str, json_body: Option<&str>) -> String {
    let mut request = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: lunalux-bench/{}\r\nAccept: */*\r\nConnection: close\r\n",
        method.as_str(),
        path,
        endpoint,
        env!("CARGO_PKG_VERSION"),
    );
    match json_body {
        Some(body) => {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
            request.push_str(body);
        }
        // A method that *may* carry a body and does not says so explicitly.
        // An IS-04 heartbeat is a `POST` with nothing in it, and a server
        // reading a bodiless POST that never says `Content-Length: 0` is
        // entitled to wait for one; saying zero costs a header and removes
        // the question.
        None if matches!(method, Method::Post | Method::Patch) => {
            request.push_str("Content-Length: 0\r\n\r\n");
        }
        None => request.push_str("\r\n"),
    }
    request
}

/// How the response body's end is signalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Length(usize),
    Chunked,
    /// No framing header: the body ends when the connection does. Legal in
    /// HTTP/1.1 responses and what `Connection: close` invites.
    UntilClose,
}

struct Head {
    status: u16,
    framing: Framing,
    body_at: usize,
}

fn read_response(stream: &mut impl Read) -> Result<HttpResponse, TransportError> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut scratch = [0u8; 8192];
    let mut head: Option<Head> = None;

    loop {
        if head.is_none() {
            if let Some(end) = find_header_end(&buf) {
                head = Some(parse_head(&buf[..end])?);
            }
        }
        if let Some(head) = &head {
            if body_complete(&buf[head.body_at..], head.framing) {
                break;
            }
        }

        let n = stream
            .read(&mut scratch)
            .map_err(|e| reach_error(&e, format!("reading the answer: {e}")))?;
        if n == 0 {
            break; // connection closed
        }
        buf.extend_from_slice(&scratch[..n]);
        if buf.len() > MAX_BODY_BYTES {
            return Err(TransportError::Protocol(format!(
                "the answer was larger than {MAX_BODY_BYTES} bytes"
            )));
        }
    }

    let head = head.ok_or_else(|| {
        TransportError::Protocol(format!(
            "the answer was not HTTP ({} bytes, no header end)",
            buf.len()
        ))
    })?;
    let raw = &buf[head.body_at..];
    let body = match head.framing {
        Framing::Length(n) => {
            if raw.len() < n {
                return Err(TransportError::Protocol(format!(
                    "the answer was cut short ({} of {n} bytes)",
                    raw.len()
                )));
            }
            String::from_utf8_lossy(&raw[..n]).into_owned()
        }
        Framing::Chunked => dechunk(raw)?,
        Framing::UntilClose => String::from_utf8_lossy(raw).into_owned(),
    };
    Ok(HttpResponse {
        status: head.status,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn parse_head(head: &[u8]) -> Result<Head, TransportError> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            TransportError::Protocol(format!("expected an HTTP status, got {status_line:?}"))
        })?;

    let mut framing = Framing::UntilClose;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            // Chunked wins over Content-Length if a device sends both
            // (RFC 9112 §6.1), which is exactly when Content-Length lies.
            framing = Framing::Chunked;
        } else if name.eq_ignore_ascii_case("content-length") && framing != Framing::Chunked {
            let n = value.parse::<usize>().map_err(|_| {
                TransportError::Protocol(format!("unreadable content length {value:?}"))
            })?;
            framing = Framing::Length(n);
        }
    }
    Ok(Head {
        status,
        framing,
        body_at: head.len(),
    })
}

fn body_complete(body: &[u8], framing: Framing) -> bool {
    match framing {
        Framing::Length(n) => body.len() >= n,
        // The terminal chunk. Trailers after it are not read: no NMOS
        // device sends them and ignoring them costs one closed connection.
        Framing::Chunked => body
            .windows(5)
            .any(|w| w == b"0\r\n\r\n" || w == b"\r\n0\r\n"),
        Framing::UntilClose => false,
    }
}

fn dechunk(mut raw: &[u8]) -> Result<String, TransportError> {
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    loop {
        let line_end = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| TransportError::Protocol("a chunk header never ended".into()))?;
        let header = String::from_utf8_lossy(&raw[..line_end]);
        // "1a3; ext=value" — the extension after ';' is ignorable.
        let size_text = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            TransportError::Protocol(format!("unreadable chunk size {size_text:?}"))
        })?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        if raw.len() < size {
            return Err(TransportError::Protocol(
                "a chunk was shorter than it claimed".into(),
            ));
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size..];
        if raw.starts_with(b"\r\n") {
            raw = &raw[2..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;

    fn read(bytes: &str) -> Result<HttpResponse, TransportError> {
        read_response(&mut Cursor::new(bytes.as_bytes().to_vec()))
    }

    #[test]
    fn content_length_body_is_read_exactly() {
        let response =
            read("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhellotrailing junk").unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "hello");
        assert!(response.is_success());
    }

    #[test]
    fn a_404_body_is_a_response_not_an_error() {
        // The device answers unknown sender ids with a JSON 404; the client
        // layer turns that into NoSuchSender, so the transport must not.
        let response = read(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 24\r\n\r\n{\"code\":404,\"error\":\"x\"}",
        )
        .unwrap();
        assert_eq!(response.status, 404);
        assert!(!response.is_success());
        assert!(response.body.contains("404"));
    }

    #[test]
    fn chunked_bodies_are_reassembled() {
        let response = read(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nv=0\n\r\n3\r\ns=x\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(response.body, "v=0\ns=x");
    }

    #[test]
    fn chunk_extensions_are_ignored() {
        let response = read(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2; ext=1\r\nok\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(response.body, "ok");
    }

    #[test]
    fn a_body_without_framing_ends_with_the_connection() {
        let response = read("HTTP/1.1 200 OK\r\nServer: odd\r\n\r\nwhatever").unwrap();
        assert_eq!(response.body, "whatever");
    }

    #[test]
    fn a_truncated_content_length_body_is_a_protocol_error() {
        let error = read("HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\nshort").unwrap_err();
        assert!(matches!(error, TransportError::Protocol(_)), "{error:?}");
    }

    #[test]
    fn something_that_is_not_http_is_a_protocol_error() {
        let error = read("hello?\r\n\r\n").unwrap_err();
        assert!(matches!(error, TransportError::Protocol(_)), "{error:?}");
        let error = read("").unwrap_err();
        assert!(matches!(error, TransportError::Protocol(_)), "{error:?}");
    }

    #[test]
    fn requests_carry_host_and_json_content_length() {
        let get = render_request(Method::Get, "/senders", "10.0.0.2:8090", None);
        assert!(get.starts_with("GET /senders HTTP/1.1\r\n"));
        assert!(get.contains("Host: 10.0.0.2:8090\r\n"));
        assert!(get.ends_with("\r\n\r\n"));

        let body = "{\"master_enable\":true}";
        let patch = render_request(Method::Patch, "/staged", "10.0.0.2:8090", Some(body));
        assert!(patch.starts_with("PATCH /staged HTTP/1.1\r\n"));
        assert!(patch.contains("Content-Type: application/json\r\n"));
        assert!(patch.contains(&format!("Content-Length: {}\r\n", body.len())));
        assert!(patch.ends_with(&format!("\r\n\r\n{body}")));
    }

    /// A real socket round trip: the transport is the one part of this
    /// crate a recorded fixture cannot exercise.
    #[test]
    fn tcp_transport_round_trips_against_a_local_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = [0u8; 1024];
            let n = stream.read(&mut seen).unwrap();
            let request = String::from_utf8_lossy(&seen[..n]).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi")
                .unwrap();
            request
        });

        let transport = TcpTransport::new("127.0.0.1", port, Duration::from_secs(5));
        let response = transport
            .request(Method::Patch, "/staged", Some("{\"a\":1}"))
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "hi");

        let request = server.join().unwrap();
        assert!(request.starts_with("PATCH /staged HTTP/1.1"), "{request}");
        assert!(request.ends_with("{\"a\":1}"), "{request}");
    }

    #[test]
    fn a_published_url_is_taken_apart_into_somewhere_to_connect() {
        let target = Target::parse("http://10.0.0.2:8090/x-manifest/senders/abc/manifest").unwrap();
        assert_eq!(target.endpoint(), "10.0.0.2:8090");
        assert_eq!(target.path, "/x-manifest/senders/abc/manifest");

        // No path, and no port: both have an answer, and neither is a
        // failure a device should be blamed for.
        let bare = Target::parse("http://node.local").unwrap();
        assert_eq!(bare.endpoint(), "node.local:80");
        assert_eq!(bare.path, "/");

        let v6 = Target::parse("http://[fe80::1]:7811/x-manifest/x.sdp").unwrap();
        assert_eq!(v6.host, "fe80::1");
        assert_eq!(v6.port, 7811);
    }

    #[test]
    fn a_url_this_tool_cannot_follow_says_which_part_it_could_not() {
        for (url, said) in [
            ("https://10.0.0.2:8090/x-manifest/", "https"),
            ("10.0.0.2:8090/x-manifest/", "whole address"),
            ("http://:8090/x-manifest/", "does not name a host"),
        ] {
            let error = Target::parse(url).unwrap_err();
            assert!(
                error.to_string().contains(said),
                "{url} was refused as {error}, which does not mention {said:?}"
            );
        }
    }

    /// The default `request_url` is what a *fake* transport gets, and its
    /// job is to be honest: a recorded device that has never heard of
    /// another host must say so rather than answer for it by path.
    #[test]
    fn the_default_url_request_refuses_a_url_on_someone_elses_host() {
        struct OnlyUs;
        impl HttpTransport for OnlyUs {
            fn endpoint(&self) -> String {
                "10.0.0.2:8090".into()
            }
            fn request(
                &self,
                _method: Method,
                path: &str,
                _json_body: Option<&str>,
            ) -> Result<HttpResponse, TransportError> {
                Ok(HttpResponse {
                    status: 200,
                    body: path.to_string(),
                })
            }
        }

        let ours = OnlyUs
            .request_url(Method::Get, "http://10.0.0.2:8090/x-manifest/a.sdp", None)
            .unwrap();
        assert_eq!(ours.body, "/x-manifest/a.sdp");

        let error = OnlyUs
            .request_url(Method::Get, "http://10.0.0.9:8090/x-manifest/a.sdp", None)
            .unwrap_err();
        assert!(error.to_string().contains("10.0.0.9:8090"), "{error}");
        assert!(error.to_string().contains("10.0.0.2:8090"), "{error}");
    }

    /// The real transport does not compare spellings, it connects: the
    /// same machine is `bench-mac.local` to mDNS and `10.0.0.100` to its
    /// own node, and a controller must not refuse one for the other.
    #[test]
    fn the_tcp_transport_follows_a_url_onto_another_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = [0u8; 1024];
            let n = stream.read(&mut seen).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nsdp")
                .unwrap();
            String::from_utf8_lossy(&seen[..n]).into_owned()
        });

        // A transport pointed at a port nothing is listening on, following
        // a URL to the one that is.
        let transport = TcpTransport::new("127.0.0.1", 1, Duration::from_secs(5));
        let response = transport
            .request_url(
                Method::Get,
                &format!("http://127.0.0.1:{port}/x-manifest/a.sdp"),
                None,
            )
            .unwrap();
        assert_eq!(response.body, "sdp");

        let request = server.join().unwrap();
        assert!(
            request.starts_with("GET /x-manifest/a.sdp HTTP/1.1"),
            "{request}"
        );
        assert!(
            request.contains(&format!("Host: 127.0.0.1:{port}")),
            "the Host header names where it went, not where it came from: {request}"
        );
    }

    #[test]
    fn nothing_listening_is_unreachable_not_a_panic() {
        // Port 1 on loopback: reserved, and nothing in CI binds it.
        let transport = TcpTransport::new("127.0.0.1", 1, Duration::from_millis(500));
        let error = transport.request(Method::Get, "/", None).unwrap_err();
        assert!(matches!(error, TransportError::Unreachable(_)), "{error:?}");
        assert_eq!(transport.endpoint(), "127.0.0.1:1");
    }
}
