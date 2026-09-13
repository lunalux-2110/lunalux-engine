//! The HTTP this speaks to the loopback interface, hand-rolled.
//!
//! The same argument `lunalux-nmos/src/http.rs` makes, one notch stronger:
//! this client makes four request shapes (`GET` and `POST` of small JSON
//! bodies) against **127.0.0.1**, over plain HTTP, to a server in this
//! project. What an HTTP client crate would add is TLS, pooling,
//! redirects, proxies and compression, none of which a loopback socket
//! wants — and this code is linked into a GPLv2 OBS plugin through
//! `lunalux-ffi`, where every dependency is a licence to re-audit (ADR
//! 0003). `conventions.md`: when in doubt, build our own.
//!
//! Implemented: HTTP/1.1 request/response, status line, `Content-Length`,
//! `Connection: close`. Not implemented, and not wanted: TLS, keep-alive,
//! chunked responses (this service never sends one — every body is a
//! serialized `Value` written in one piece), redirects, authentication.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream};
use std::time::Duration;

use serde_json::Value;

/// Bodies larger than this are refused rather than buffered. The largest
/// thing this service ever sends is a resync carrying a handful of SDPs.
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// How long to wait for something to accept a connection on loopback.
///
/// Generous for a socket on this machine, and the difference between "Bench
/// is not running" (refused instantly) and "something is very wrong"
/// (silence) either way.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Why a request produced no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fault {
    /// Nothing is listening. On loopback this is the ordinary, expected
    /// case: the machine's node service is not running.
    #[error("{0}")]
    Unreachable(String),
    /// Something is listening and did not answer in time.
    #[error("{0}")]
    TimedOut(String),
    /// Something answered, but not in HTTP and JSON we can read.
    #[error("{0}")]
    Protocol(String),
}

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// The HTTP status.
    pub status: u16,
    /// The body, parsed. A body that was not JSON is [`Value::Null`]
    /// rather than a failure: the status is what a caller branches on.
    pub body: Value,
}

impl Reply {
    /// 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The sentence a refusal carried, for a caller that wants to say what
    /// went wrong.
    pub fn message(&self) -> String {
        self.body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the machine's node service refused this")
            .to_string()
    }
}

/// Makes one request to `127.0.0.1:port`.
///
/// `seen` is handed the connected socket before the request is written, so
/// a caller parked in a long poll can keep a clone and
/// [`shutdown`](TcpStream::shutdown) it to come back promptly when its
/// process is going away. Nothing else is done with it.
pub fn request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
    seen: impl FnOnce(&TcpStream),
) -> Result<Reply, Fault> {
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            Fault::TimedOut(format!(
                "{address} did not answer within {CONNECT_TIMEOUT:?}"
            ))
        } else {
            Fault::Unreachable(format!("nothing is listening on {address}: {e}"))
        }
    })?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(CONNECT_TIMEOUT)))
        .map_err(|e| Fault::Protocol(format!("cannot set a timeout on {address}: {e}")))?;
    seen(&stream);

    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Connection: close\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         \r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| fault_of(&e, address, "sending"))?;
    // Half-closing says "that is the whole request" to a server that would
    // otherwise wait for more, and costs nothing here: the answer comes
    // back on the same socket's read half.
    let _ = stream.shutdown(Shutdown::Write);

    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if raw.len() > MAX_BODY_BYTES {
                    return Err(Fault::Protocol(format!(
                        "{address} sent more than {MAX_BODY_BYTES} bytes"
                    )));
                }
                if let Some(reply) = complete(&raw) {
                    return Ok(reply);
                }
            }
            Err(e) => return Err(fault_of(&e, address, "reading")),
        }
    }
    // The socket closed. A `Content-Length` that never arrived in full is
    // a truncated answer; no `Content-Length` at all means the close *was*
    // the end of the body, which is HTTP/1.0's rule and worth honouring.
    finished(&raw).ok_or_else(|| {
        Fault::Protocol(format!(
            "{address} closed the connection before finishing its answer"
        ))
    })
}

fn fault_of(error: &std::io::Error, address: SocketAddr, doing: &str) -> Fault {
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            Fault::TimedOut(format!("{address} stopped answering while {doing}"))
        }
        // A socket shut down under us on the way out of the process, or a
        // server that went away mid-answer. Neither is worth a sentence to
        // a person; both mean "ask again later".
        _ => Fault::Unreachable(format!("{address} went away while {doing}: {error}")),
    }
}

/// The reply, if `raw` holds all of one.
fn complete(raw: &[u8]) -> Option<Reply> {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.lines();
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;

    let length = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())?
    });
    let body = &raw[split + 4..];
    match length {
        Some(length) if body.len() < length => None,
        Some(length) => Some(reply(status, &body[..length])),
        // No `Content-Length`: only complete once the socket closes, which
        // is what the caller's read loop discovers.
        None => None,
    }
}

/// The reply out of everything that arrived before the socket closed.
fn finished(raw: &[u8]) -> Option<Reply> {
    if let Some(reply) = complete(raw) {
        return Some(reply);
    }
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.lines();
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let announced = lines.any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
    });
    // An announced length that did not arrive is a truncated answer, not a
    // short one.
    (!announced).then(|| reply(status, &raw[split + 4..]))
}

fn reply(status: u16, body: &[u8]) -> Reply {
    Reply {
        status,
        body: std::str::from_utf8(body)
            .ok()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nothing_listening_is_unreachable_rather_than_a_wait() {
        // A port nothing is on. The answer must be immediate and must say
        // "nothing there", because that is the shape of the ordinary case
        // — the machine's node service is simply not running.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let started = std::time::Instant::now();
        let fault = request(
            port,
            "POST",
            "/node-service/v1/attach",
            Some("{}"),
            Duration::from_secs(5),
            |_| {},
        )
        .expect_err("nothing is listening there");
        assert!(matches!(fault, Fault::Unreachable(_)), "{fault:?}");
        assert!(started.elapsed() < Duration::from_secs(1), "it waited");
    }

    #[test]
    fn a_status_line_and_a_json_body_come_back_whole() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\n\r\n{\"token\":\"x\"}";
        let reply = complete(raw).expect("a complete reply");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, json!({ "token": "x" }));
        assert!(reply.is_success());
    }

    #[test]
    fn half_an_answer_is_not_an_answer() {
        assert_eq!(complete(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n"), None);
        assert_eq!(
            complete(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"short\":1}"),
            None
        );
    }

    #[test]
    fn a_body_ended_by_the_socket_closing_is_still_an_answer() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"token\":\"x\"}";
        assert_eq!(complete(raw), None, "it cannot be known complete yet");
        let reply = finished(raw).expect("the close ended it");
        assert_eq!(reply.body, json!({ "token": "x" }));
        // …but a length that was promised and not delivered is truncation.
        assert_eq!(
            finished(b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n{}"),
            None
        );
    }

    #[test]
    fn a_refusal_carries_its_sentence() {
        let raw = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 44\r\n\r\n{\"error\":\"attach again\",\"attach_again\":true}";
        let reply = complete(raw).expect("a complete reply");
        assert_eq!(reply.status, 401);
        assert!(!reply.is_success());
        assert_eq!(reply.message(), "attach again");
    }
}
