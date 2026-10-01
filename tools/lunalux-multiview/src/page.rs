//! The wall's settings page and its automation API (MV-10).
//!
//! ```text
//!   GET   /                         the settings page
//!   GET   /api/v1/wall              the wall: settings, tiles, outputs, choices
//!   PATCH /api/v1/wall              change any part of it (POST is the same)
//!   POST  /api/v1/wall/restart      close and reopen, for what applies at open
//!   GET   /api/v1/wall/sdp/resend   a running output's SDP (and /resend20)
//! ```
//!
//! **The page is the API's first client and has no private one** (ADR
//! 0033 §4): everything a person can do on the page, a studio automation
//! system can do with the same request. A change answers `200` with the
//! wall as it now is, or `400` with a sentence saying what was refused
//! and why — never a half-applied change.
//!
//! The same shape as Bench's server, on purpose: `tiny_http`, a few worker
//! threads, nothing slow on a request. Loopback only, like Bench (ADR 0020
//! §4): another machine reaches it once N-12 opens `/api/v1` with the site
//! token, through the same routes.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::control::Handle;

/// The page itself — one file, no build step, like Bench's.
const PAGE: &str = include_str!("ui/wall.html");

/// How many ports past the one asked for are tried when it is taken.
const PORT_TRIES: u16 = 20;

/// Requests are handled on a few threads so one slow client cannot stall
/// the page: an output starting takes a moment.
const WORKERS: usize = 3;

/// The running page.
pub struct Page {
    server: Arc<Server>,
    port: u16,
    workers: Vec<JoinHandle<()>>,
}

impl Page {
    /// Serve on `port`, or the next free one. `wait` is how long to keep
    /// trying `port` itself first — a wall restarting itself waits for the
    /// one it is replacing to let go.
    pub fn serve(handle: Handle, port: u16, wait: Duration) -> Result<Self, String> {
        let (server, port) = bind(port, wait)?;
        let server = Arc::new(server);
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let server = Arc::clone(&server);
            let handle = handle.clone();
            workers.push(
                std::thread::Builder::new()
                    .name("lunalux-multiview-page".into())
                    .spawn(move || {
                        for request in server.incoming_requests() {
                            respond(&handle, request);
                        }
                    })
                    .map_err(|e| format!("starting the settings page: {e}"))?,
            );
        }
        lunalux_log::say!("lunalux-multiview: settings at http://127.0.0.1:{port}/");
        Ok(Self {
            server,
            port,
            workers,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Page {
    /// Stop serving, and wait for the workers to finish what they have.
    ///
    /// One `unblock` per worker: `tiny_http` wakes exactly one waiting
    /// thread per call, so a single call left two of three workers parked
    /// for ever and the join below never returned — a wall whose window
    /// had closed stayed running, holding its port and its tiles.
    fn drop(&mut self) {
        for _ in 0..self.workers.len() {
            self.server.unblock();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn bind(port: u16, wait: Duration) -> Result<(Server, u16), String> {
    let at = |port: u16| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let until = Instant::now() + wait;
    loop {
        match Server::http(at(port)) {
            Ok(server) => return Ok((server, port)),
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break,
        }
    }
    for next in (1..=PORT_TRIES).filter_map(|n| port.checked_add(n)) {
        if let Ok(server) = Server::http(at(next)) {
            lunalux_log::say!(
                "lunalux-multiview: port {port} is taken, so the settings page is on {next}"
            );
            return Ok((server, next));
        }
    }
    Err(format!(
        "no free port for the settings page between {port} and {}",
        port.saturating_add(PORT_TRIES)
    ))
}

fn respond(handle: &Handle, mut request: Request) {
    let path = request
        .url()
        .split_once('?')
        .map_or(request.url(), |(path, _)| path)
        .to_string();
    let method = request.method().clone();
    match (method, path.as_str()) {
        (Method::Get, "/" | "/index.html") => html(request),
        (Method::Get, "/api/v1/wall") => match handle.describe() {
            Some(wall) => json_reply(request, 200, &wall),
            None => json_reply(request, 503, &json!({ "error": "the wall is closing" })),
        },
        (Method::Patch | Method::Post, "/api/v1/wall") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let answer = match serde_json::from_str::<Value>(&body) {
                Ok(patch) => handle.apply(patch),
                Err(e) => Err(format!("that is not JSON: {e}")),
            };
            match answer {
                Ok(wall) => json_reply(request, 200, &wall),
                Err(problem) => json_reply(request, 400, &json!({ "error": problem })),
            }
        }
        (Method::Post, "/api/v1/wall/restart") => match handle.restart() {
            Ok(wall) => json_reply(request, 200, &wall),
            Err(problem) => json_reply(request, 400, &json!({ "error": problem })),
        },
        (Method::Get, "/api/v1/wall/snapshot") => snapshot(request, handle.snapshot()),
        (Method::Get, "/api/v1/wall/sdp/resend") => sdp(request, handle.sdp("resend")),
        (Method::Get, "/api/v1/wall/sdp/resend20") => sdp(request, handle.sdp("resend20")),
        (Method::Get, "/api/v1/wall/sdp/resend30") => sdp(request, handle.sdp("resend30")),
        (_, "/api/v1/wall" | "/api/v1/wall/restart") => json_reply(
            request,
            405,
            &json!({ "error": "GET reads the wall, PATCH changes it, POST /restart reopens it" }),
        ),
        _ => {
            let _ = request.respond(Response::from_string("not here").with_status_code(404));
        }
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a valid header")
}

fn html(request: Request) {
    // Never from a cache: a page showing a wall that has since changed or
    // gone is the one thing a settings page must not do (R-02's rule for
    // Bench's page).
    let response = Response::from_string(PAGE)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"));
    let _ = request.respond(response);
}

fn json_reply(request: Request, status: u16, value: &Value) {
    let response = Response::from_string(value.to_string())
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
        .with_status_code(status);
    let _ = request.respond(response);
}

/// What the wall shows, as a PNG (MV-14) — or why not, as JSON.
fn snapshot(request: Request, png: Result<Vec<u8>, String>) {
    match png {
        Ok(png) => {
            let _ = request.respond(
                Response::from_data(png)
                    .with_header(header("Content-Type", "image/png"))
                    .with_header(header("Cache-Control", "no-store")),
            );
        }
        Err(problem) => json_reply(request, 503, &json!({ "error": problem })),
    }
}

fn sdp(request: Request, sdp: Option<String>) {
    let response = match sdp {
        Some(sdp) => {
            Response::from_string(sdp).with_header(header("Content-Type", "application/sdp"))
        }
        None => Response::from_string("that output is not running").with_status_code(404),
    };
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wall's page must let go the moment the wall closes. With one
    /// `unblock` for three workers the drop never returned, and a wall
    /// whose window had closed kept running (MV-10's own restart found it).
    #[test]
    fn a_page_closes_promptly() {
        let (handle, _control) = Handle::detached();
        let page = Page::serve(handle, 0, Duration::ZERO).expect("serves");
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(page);
            let _ = done_tx.send(());
        });
        assert!(
            done.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the page did not close"
        );
    }
}
