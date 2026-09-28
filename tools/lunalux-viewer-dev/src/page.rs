//! LunaLux Viewer's settings page and its automation API (V-06).
//!
//! ```text
//!   GET    /                              the settings page
//!   GET    /api/v1/viewer                 every window: its settings, and what it is doing
//!   PATCH  /api/v1/viewer                 Viewer's own settings (sound, open at login)
//!   POST   /api/v1/viewer/windows         a new window: {"name": "Program"}
//!   PATCH  /api/v1/viewer/windows/<id>    change one: name, open, fullscreen, labels,
//!                                         stats, open_on_route, pair, sdp
//!   DELETE /api/v1/viewer/windows/<id>    remove one
//!   POST   /api/v1/viewer/raise           bring the windows to the front
//!   POST   /api/v1/viewer/quit            quit, keeping every window as it is
//! ```
//!
//! **The page is the API's first client and has no private one** (ADR
//! 0033 §4), exactly as the wall's (MV-10): a change answers `200` with
//! Viewer as it now is, or `400` with a sentence saying what was refused —
//! never a half-applied change. `tiny_http`, a few workers, loopback only.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Method, Response, Server};

use crate::viewer::{Command, Request};

/// The page itself — one file, no build step, like Bench's and the wall's.
const PAGE: &str = include_str!("ui/viewer.html");

/// How many ports past the one asked for are tried when it is taken.
const PORT_TRIES: u16 = 20;

/// A few workers, so one slow request cannot stall the page: opening a
/// window takes a moment.
const WORKERS: usize = 3;

/// How long a request waits for Viewer to answer. Opening a window and
/// joining its stream are the slow things, and neither takes this long.
const PATIENCE: Duration = Duration::from_secs(10);

/// The running page.
pub struct Page {
    server: Arc<Server>,
    port: u16,
    workers: Vec<JoinHandle<()>>,
}

impl Page {
    /// Serve on `port`, or the next free one, handing every request to
    /// Viewer's control thread through `control`.
    pub fn serve(control: Sender<Command>, port: u16) -> Result<Self, String> {
        let (server, port) = bind(port)?;
        let server = Arc::new(server);
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let server = Arc::clone(&server);
            let control = control.clone();
            workers.push(
                std::thread::Builder::new()
                    .name("lunalux-viewer-page".into())
                    .spawn(move || {
                        for request in server.incoming_requests() {
                            respond(&control, request);
                        }
                    })
                    .map_err(|e| format!("starting the settings page: {e}"))?,
            );
        }
        lunalux_log::say!("viewer-dev: settings at http://127.0.0.1:{port}/");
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
    /// Stop serving, and wait for the workers. One `unblock` per worker:
    /// `tiny_http` wakes one waiting thread per call (MV-10 found the
    /// page that never closed).
    fn drop(&mut self) {
        for _ in 0..self.workers.len() {
            self.server.unblock();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn bind(port: u16) -> Result<(Server, u16), String> {
    let at = |port: u16| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    if let Ok(server) = Server::http(at(port)) {
        // Port 0 asks the system for one; this is the one it gave.
        let bound = server
            .server_addr()
            .to_ip()
            .map_or(port, |address| address.port());
        return Ok((server, bound));
    }
    for next in (1..=PORT_TRIES).filter_map(|n| port.checked_add(n)) {
        if let Ok(server) = Server::http(at(next)) {
            lunalux_log::say!(
                "viewer-dev: port {port} is taken, so the settings page is on {next}"
            );
            return Ok((server, next));
        }
    }
    Err(format!(
        "no free port for the settings page between {port} and {}",
        port.saturating_add(PORT_TRIES)
    ))
}

/// Ask the control thread, and wait for its answer.
fn ask(control: &Sender<Command>, request: Request) -> Result<Value, String> {
    let (reply, answer) = mpsc::channel();
    control
        .send(Command::Page(request, reply))
        .map_err(|_| "LunaLux Viewer is closing.".to_string())?;
    answer
        .recv_timeout(PATIENCE)
        .map_err(|_| "LunaLux Viewer did not answer in time.".to_string())?
}

fn respond(control: &Sender<Command>, mut request: tiny_http::Request) {
    let path = request
        .url()
        .split_once('?')
        .map_or(request.url(), |(path, _)| path)
        .to_string();
    let method = request.method().clone();
    let window = path
        .strip_prefix("/api/v1/viewer/windows/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .map(str::to_string);
    let body = |request: &mut tiny_http::Request| -> Result<Value, String> {
        let mut text = String::new();
        let _ = request.as_reader().read_to_string(&mut text);
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str(&text).map_err(|e| format!("That is not JSON: {e}"))
    };
    let answer = match (&method, path.as_str(), window) {
        (Method::Get, "/" | "/index.html", _) => return html(request),
        (Method::Get, "/api/v1/viewer", _) => ask(control, Request::Describe),
        (Method::Patch | Method::Post, "/api/v1/viewer", _) => {
            body(&mut request).and_then(|patch| ask(control, Request::Viewer(patch)))
        }
        (Method::Post, "/api/v1/viewer/windows", _) => {
            body(&mut request).and_then(|new| ask(control, Request::Create(new)))
        }
        (Method::Post, "/api/v1/viewer/raise", _) => ask(control, Request::Raise),
        (Method::Post, "/api/v1/viewer/quit", _) => ask(control, Request::Quit),
        (Method::Patch | Method::Post, _, Some(id)) => {
            body(&mut request).and_then(|patch| ask(control, Request::Window(id, patch)))
        }
        (Method::Delete, _, Some(id)) => ask(control, Request::Remove(id)),
        (Method::Get, _, Some(_)) => ask(control, Request::Describe),
        (_, "/api/v1/viewer" | "/api/v1/viewer/windows" | "/api/v1/viewer/raise", _) => {
            return json_reply(
                request,
                405,
                &json!({ "error": "GET reads Viewer, PATCH changes it, POST /windows makes a window" }),
            )
        }
        _ => {
            let _ = request.respond(Response::from_string("not here").with_status_code(404));
            return;
        }
    };
    match answer {
        Ok(viewer) => json_reply(request, 200, &viewer),
        Err(problem) => json_reply(request, 400, &json!({ "error": problem })),
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("a valid header")
}

fn html(request: tiny_http::Request) {
    // Never from a cache: a page showing windows that have since changed
    // is the one thing a settings page must not do.
    let response = Response::from_string(PAGE)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"));
    let _ = request.respond(response);
}

fn json_reply(request: tiny_http::Request, status: u16, value: &Value) {
    let response = Response::from_string(value.to_string())
        .with_header(header("Content-Type", "application/json"))
        .with_header(header("Cache-Control", "no-store"))
        .with_status_code(status);
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page lets go the moment Viewer quits (MV-10's lesson).
    #[test]
    fn a_page_closes_promptly() {
        let (control, _commands) = mpsc::channel();
        let page = Page::serve(control, 0).expect("serves");
        let (done_tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            drop(page);
            let _ = done_tx.send(());
        });
        assert!(
            done.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the page did not close"
        );
    }

    /// Requests reach the control thread as the requests they are, and its
    /// answers — refusals included — go back as JSON.
    #[test]
    fn a_request_is_asked_of_viewer_and_answered() {
        let (control, commands) = mpsc::channel::<Command>();
        let page = Page::serve(control, 0).expect("serves");
        let port = page.port();
        std::thread::spawn(move || {
            for command in commands {
                if let Command::Page(request, reply) = command {
                    let _ = reply.send(match request {
                        Request::Create(new) => Ok(json!({ "made": new["name"] })),
                        Request::Remove(id) => Err(format!("no {id}")),
                        _ => Ok(json!({})),
                    });
                }
            }
        });
        let made = crate::report::request(
            port,
            "POST",
            "/api/v1/viewer/windows",
            &json!({"name": "Program"}).to_string(),
        )
        .expect("answered");
        assert_eq!(made["made"], "Program");
        let refused = crate::report::request(port, "DELETE", "/api/v1/viewer/windows/7", "")
            .expect("answered");
        assert_eq!(refused["error"], "no 7");
    }
}
