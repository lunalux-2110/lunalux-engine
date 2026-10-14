//! The localhost web server and the JSON the page runs on.
//!
//! Every route is small and synchronous: the slow things (talking to the
//! device, listening to the wire, measuring) happen on their own threads,
//! and a request only ever reads what they published. That is what keeps
//! the page responsive while a 45-second measurement is going.
//!
//! It binds loopback and serves the operator at this machine with no
//! authentication. Since N-12 (ADR 0033 §4) the same routes also answer on
//! the NMOS link's address — **the door** — to another machine's Settings
//! presenting the site token; see [`crate::network`].

use std::net::SocketAddr;
use std::sync::Arc;

use lunalux_nmos::registration::RegistrationState;
use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server};

use crate::app::App;
use crate::catalog::{self, Requirement};
use crate::connections::Routing;
use crate::demo::{DemoRequest, DemoState};
use crate::discovery::Directory;
use crate::results::ResultsStore;
use crate::run::{RunRequest, RunState};
use crate::settings;
use crate::status::BenchStatus;
use crate::ui;
use crate::verdict::Verdict;
use crate::watch::WatchState;

/// How many free groups of the site's pool a row's destination box offers
/// (N-29): a few to pick from, not the pool.
const DEMO_SUGGESTIONS: usize = 4;

/// Browser requests are handled on a few threads so one slow client cannot
/// stall the page. Four is plenty for a single operator with one tab.
const PAGE_WORKERS: usize = 4;

/// …and one more for every long poll the node service may park at once
/// (ADR 0022).
///
/// The service's changes route holds a thread until an application's
/// resource changes or its patience runs out, which is what makes an IS-05
/// activation reach an OBS source in milliseconds instead of at the end of
/// a poll interval. The cost is a thread per attached application, and it
/// is paid **beside** the page's workers rather than out of them: a
/// machine running sixteen LunaLux applications must not be a machine whose
/// Bench page has stopped answering. `Service` caps how many it will park
/// at the same number, so the arithmetic here cannot be wrong in the
/// direction that matters.
const WORKERS: usize = PAGE_WORKERS + lunalux_node_service::DEFAULT_MAX_WAITERS;

/// What the door says to a capture setup asked for from another machine.
const CAPTURE_SETUP_IS_LOCAL: &str = "Set up capture at that machine's own screen. \
     macOS asks for the password there.";

/// Which listener a request came in on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Door {
    /// `127.0.0.1`: this machine's own operator. No token.
    Loopback,
    /// The NMOS link's address: another machine's Settings, with the site
    /// token (N-12).
    Network,
}

/// Serves until the process is stopped.
pub fn serve(app: Arc<App>, addr: SocketAddr) -> Result<(), String> {
    serve_on(app, addr, Door::Loopback)
}

/// Opens the door (N-12): the same routes on `addr`, the NMOS link's
/// address, for other machines presenting the site token. Returns once it
/// is listening; it serves for the life of the process.
pub fn open_network_door(app: Arc<App>, addr: SocketAddr) -> Result<(), String> {
    let server = Server::http(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    let server = Arc::new(server);
    for _ in 0..PAGE_WORKERS {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::Builder::new()
            .name("bench-door".into())
            .spawn(move || {
                for request in server.incoming_requests() {
                    handle(&app, request, Door::Network);
                }
            })
            .map_err(|e| format!("cannot start a server thread: {e}"))?;
    }
    Ok(())
}

fn serve_on(app: Arc<App>, addr: SocketAddr, door: Door) -> Result<(), String> {
    let server = Server::http(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    let server = Arc::new(server);
    let mut workers = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        workers.push(
            std::thread::Builder::new()
                .name("bench-http".into())
                .spawn(move || {
                    for request in server.incoming_requests() {
                        handle(&app, request, door);
                    }
                })
                .map_err(|e| format!("cannot start a server thread: {e}"))?,
        );
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

fn handle(app: &Arc<App>, mut request: Request, door: Door) {
    let url = request.url().to_string();
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        // Cloned rather than moved: the node service's routes below take
        // the whole URL, query and all, because its long poll carries its
        // token and its patience there.
        None => (url.clone(), String::new()),
    };
    // R-41 (ADR 0033 §4): every page route lives under `/api/v1/`. The
    // old `/api/…` path answers the same for one release, and says so in
    // its headers, so a script written against 0.3 keeps working while it
    // is moved.
    let path = match legacy_api_path(&path) {
        Some(current) => {
            deprecated_alias(&path, &current);
            current
        }
        None => {
            SUCCESSOR.with(|s| s.borrow_mut().take());
            path
        }
    };

    // N-12: the door lets in another machine's Settings with the site
    // token, and nothing else. The node service is this machine's alone
    // (ADR 0020 §4), and an engine is never a hop to a third one.
    if door == Door::Network {
        let presented = crate::network::presented_token(
            request
                .headers()
                .iter()
                .map(|h| (h.field.as_str().as_str(), h.value.as_str())),
        );
        if let Err((status, why)) =
            crate::network::admit(&app.config().bench.site_token, presented.as_deref())
        {
            return respond_json(request, status, &json!({ "error": why }));
        }
        if lunalux_node_service::wire::owns(&path) || path.starts_with("/machines/") {
            return respond_json(
                request,
                403,
                &json!({ "error": "That answers this machine only." }),
            );
        }
        // R-46 met N-12 at the merge: the capture setup raises macOS's
        // password dialog on *this* machine's screen, so it is only ever
        // asked for by the operator sitting at it.
        if path == "/api/v1/capture/setup" {
            return respond_json(request, 403, &json!({ "error": CAPTURE_SETUP_IS_LOCAL }));
        }
    }

    let body = read_body(&mut request);

    // N-12: another engine's page and API, through this one (the browser
    // only ever talks to its own engine), and this engine's own walls and
    // Viewer, whose pages listen on loopback.
    if let Some(rest) = path.strip_prefix("/machines/") {
        return proxy_machine(app, request, rest, &query, body);
    }
    if let Some(rest) = path.strip_prefix("/apps/") {
        return proxy_app(app, request, rest, &query, body, door);
    }

    // The machine node service (ADR 0022), under its own versioned prefix
    // so that the daemon which takes this over one day serves the same
    // paths and no client notices. Matched before the page's own routes
    // because it is not one of them: this is the API of the *node*, which
    // Bench merely hosts.
    if lunalux_node_service::wire::owns(&path) {
        let answer = app
            .node_service()
            .respond(request.method().as_str(), &url, Some(&body));
        return respond_json(request, answer.status, &answer.body);
    }

    let response = match path.as_str() {
        "/" | "/index.html" => return respond_html(request, ui::PAGE),
        "/api/v1/status" => Ok(status_json(&app.status(), &app.discovered(), app)),
        "/api/v1/catalog" => Ok(catalog_json()),
        "/api/v1/run" => Ok(match app.run_state() {
            Some(state) => run_json(&state, &app.results()),
            None => Value::Null,
        }),
        "/api/v1/run/start" => start_run(app, &body),
        "/api/v1/run/stop" => {
            app.stop_run();
            Ok(json!({ "ok": true }))
        }
        "/api/v1/run/continue" => {
            app.confirm_step();
            Ok(json!({ "ok": true }))
        }
        // A graceful stop for whatever is holding this port, used by
        // `lunalux-bench-app` before it starts a newer build in the same
        // place (R-02: "adopts it or says so" — this is the "or" a
        // Replace choice takes). Answered before the process exits, since a
        // response written after would race the socket closing.
        "/api/v1/shutdown" => {
            respond_json(request, 200, &json!({ "ok": true }));
            // Off the registry before the process goes (N-04). `exit` runs
            // no destructors, so without this the registrar's own `Drop`
            // never fires and a deliberate quit is indistinguishable to
            // every controller from this machine crashing — still listed,
            // still offering routes to an API that has gone, until the
            // registry's garbage collection catches up. Bounded inside the
            // registrar, so a registry that has itself gone away cannot
            // hold up the quit.
            // And the machine's clock, for the same reason and with the
            // same mechanism: `exit` runs no destructors, so the region
            // has to be taken down deliberately or a clean quit looks
            // like a crash to everything reading it (ADR 0030). Both in
            // `App::shut_down`, which every way of quitting shares (R-43).
            app.shut_down();
            std::process::exit(0);
        }
        "/api/v1/channel" => set_channel(app, &body),
        "/api/v1/receiver" => set_receiver(app, &body),
        "/api/v1/settings" => Ok(settings_json(app)),
        "/api/v1/settings/save" => save_settings(app, &body),
        // L-01. Separate from `/api/v1/settings/save` on purpose: that route
        // refuses while a test is running, because a save changes what
        // this machine *is* and a run filed against changed settings would
        // be evidence about neither. Turning the log on changes nothing
        // about the machine, and the run you most want logged is the one
        // already going wrong.
        "/api/v1/logging" => Ok(crate::runlog::status(&app.config())),
        "/api/v1/logging/set" => set_logging(app, &body),
        "/api/v1/logging/reveal" => {
            crate::runlog::reveal(&app.config()).map(|message| json!({ "message": message }))
        }
        "/api/v1/logging/download" => return respond_log(request, app),
        // TOOL-05: the logs the Timing page can draw, and one of them.
        "/api/v1/timing" => Ok(crate::timing::logs(&app.config().results_dir(None))),
        "/api/v1/timing/log" => return respond_timing_log(request, app, &query),
        "/api/v1/sdp/describe" => describe_sdp(&body),
        "/api/v1/streams" => Ok(streams_json(app)),
        "/api/v1/streams/save" => save_stream(app, &body),
        "/api/v1/streams/forget" => forget_stream(app, &body),
        // V-06: LunaLux Viewer is an application of its own; this page
        // links to its page and opens it, and nothing more.
        "/api/v1/viewer" => Ok(json!({ "page": app.viewer_page() })),
        "/api/v1/viewer/open" => app
            .open_viewer_app()
            .map(|message| json!({ "ok": true, "message": message })),
        "/api/v1/watch" => Ok(watch_json(&app.watch_states(), &app.results())),
        "/api/v1/watch/start" => start_watch(app, &body),
        "/api/v1/watch/stop" => stop_watch(app, &body),
        // N-14: a standalone Watch window's own half-second report of
        // what it is receiving — it already knows what to show.
        "/api/v1/watch/report" => report_watch(app, &body),
        "/api/v1/demo" => Ok(demo_json(app)),
        "/api/v1/demo/start" => start_demo(app, &body, &asker(&request)),
        "/api/v1/demo/stop" => stop_demo(app, &body),
        "/api/v1/demo/set" => set_demo(app, &body),
        // The controller (M6-05). Read from a view a worker keeps up to
        // date, so a browser request never waits on a device.
        "/api/v1/nodes/forget" => forget_node(app, &body),
        "/api/v1/connections" => {
            // N-26: a page is looking, so the poll keeps its 5 s pace.
            app.connections_watched();
            Ok(connections_json(&app.routing()))
        }
        "/api/v1/connections/patch" => patch_connection(app, &body),
        "/api/v1/connections/unpatch" => unpatch_connection(app, &body),
        "/api/v1/history" => Ok(history_json(app, &query)),
        "/api/v1/history/detail" => Ok(history_detail_json(app, &query)),
        "/api/v1/history/snapshot" => return respond_snapshot(request, app, &query),
        // P-03: every LunaLux process this machine's own process table
        // lists, not only what this Bench instance remembers spawning —
        // the ten-hour-ghost-sender case needs the whole machine, not this
        // process's memory of it.
        "/api/v1/ps" => Ok(crate::procs::page_json()),
        // R-24: and the one thing an operator can do about what they see
        // there. Still nothing automatic — this route exists only because
        // somebody pressed a button next to a row.
        "/api/v1/ps/stop" => stop_process(&body),
        // R-46: the capture warning's one action — the setup, through
        // macOS's own password dialog on this machine's screen (the page is
        // served on loopback only, so the dialog is always the operator's).
        // POST only: a link or an image elsewhere must not raise a dialog.
        "/api/v1/capture/setup" => match request.method() {
            tiny_http::Method::Post => set_up_capture(),
            _ => Err("Set up capture with a POST.".into()),
        },
        // N-12: what this engine is doing, for every other engine's
        // Machines page — and the list of them all, for this one's.
        "/api/v1/engine" => Ok(crate::network::engine_json(app, &app.local_apps())),
        "/api/v1/machines" => Ok(machines_json(app)),
        "/api/v1/site-token" => site_token(app, &request, &body),
        // N-21: a sender switched off (a power cycle does that) can be
        // switched on without patching it — from a source row, or by an
        // automation system (ADR 0033). Through the door, with the token,
        // like every route here.
        "/api/v1/connections/switch" | "/api/v1/connections/switch-all" => match request.method() {
            tiny_http::Method::Post => switch_senders(app, &path, &body),
            _ => Err("Turn a sender on or off with a POST.".into()),
        },
        // The node service's PTP document, readable through the door: the
        // PTP page reads this, so it works on another machine's page too.
        "/api/v1/ptp" | "/api/v1/ptp-scan" => {
            let service = format!(
                "/node-service/v1/{}{}{query}",
                &path["/api/v1/".len()..],
                if query.is_empty() { "" } else { "?" }
            );
            let answer = app.node_service().respond("GET", &service, None);
            return respond_json(request, answer.status, &answer.body);
        }
        // TOOL-09: what happened on this machine, newest first — System →
        // Events reads this machine's and, through `/machines/<key>/`,
        // every other's.
        "/api/v1/events" => Ok(events_json(app, &query)),
        // TOOL-06, and the first route under ADR 0033's documented
        // automation prefix: the same document the node service serves,
        // so the page, a controller and a script all read one thing.
        "/api/v1/utilization" => {
            return match app.node_service().utilization() {
                Some(document) => respond_json(request, 200, &document),
                None => respond_json(
                    request,
                    503,
                    &json!({ "error": "not measured yet — ask again in a second" }),
                ),
            };
        }
        _ => {
            let response = Response::from_string("not found").with_status_code(404);
            send(request, response);
            return;
        }
    };

    match response {
        Ok(value) => respond_json(request, 200, &value),
        // A refusal an operator caused (no such test, a run already going)
        // is a 400 with a sentence, not a stack trace.
        Err(message) => respond_json(request, 400, &json!({ "error": message })),
    }
}

/// `GET /api/v1/machines`: this engine and every other one found, and
/// every multicast group in use on the network (N-12).
fn machines_json(app: &Arc<App>) -> Value {
    let machines = app.machines();
    let list = machines.as_ref().map(|m| m.machines()).unwrap_or_default();
    let config = app.config();
    json!({
        "self_key": crate::network::own_node_id(app),
        "self": crate::network::engine_json(app, &app.local_apps()),
        "looking": machines.is_some(),
        "site_token": config.bench.site_token,
        "machines": list.iter().filter(|m| !m.is_self).map(|m| m.to_json()).collect::<Vec<_>>(),
        "groups": crate::network::groups_in_use(app.senders_on_network(), &config.send.reserved),
    })
}

/// `POST /api/v1/site-token {token}` sets it; empty clears it.
fn site_token(app: &Arc<App>, request: &Request, body: &str) -> Result<Value, String> {
    if *request.method() != tiny_http::Method::Post {
        return Ok(json!({ "set": !app.config().bench.site_token.is_empty() }));
    }
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let token = body
        .get("token")
        .and_then(Value::as_str)
        .ok_or("Say which token to set, or an empty one to clear it.")?;
    let message = app.set_site_token(token)?;
    Ok(json!({ "ok": true, "message": message }))
}

/// Forwards `/machines/<key>/<rest>` to that engine's door, with this
/// machine's site token, and hands its answer back as it came.
fn proxy_machine(app: &Arc<App>, request: Request, rest: &str, query: &str, body: String) {
    let (key, path) = match rest.split_once('/') {
        Some((key, path)) => (key, format!("/{path}")),
        // The page's URLs are relative, so it has to be served under a
        // trailing slash for them to land under it too. Relative, so it is
        // right however many proxies the browser came through.
        None => return redirect(request, &format!("{rest}/")),
    };
    let Some(machine) = app.machines().and_then(|m| m.machine(key)) else {
        return respond_json(
            request,
            404,
            &json!({ "error": "That machine is not on the network list any more." }),
        );
    };
    let Some((host, port)) = machine
        .href
        .strip_prefix("http://")
        .and_then(|rest| rest.split('/').next())
        .and_then(|authority| authority.rsplit_once(':'))
        .and_then(|(host, port)| Some((host.to_string(), port.parse::<u16>().ok()?)))
    else {
        return respond_json(
            request,
            502,
            &json!({ "error": "That machine lists no address." }),
        );
    };
    let token = app.config().bench.site_token;
    forward(
        request,
        &host,
        port,
        &path,
        query,
        Some(&token),
        body,
        &machine.label,
        None,
    );
}

/// Forwards `/apps/<port>/<rest>` to one of this machine's own walls or
/// its Viewer on loopback — only a port one of them is serving on. Its
/// page gets Settings' bar on top (R-51), so it can be left again.
fn proxy_app(app: &Arc<App>, request: Request, rest: &str, query: &str, body: String, door: Door) {
    let (port, path) = match rest.split_once('/') {
        Some((port, path)) => (port, format!("/{path}")),
        None => return redirect(request, &format!("{rest}/")),
    };
    let apps = app.local_apps();
    let Some(found) = port
        .parse::<u16>()
        .ok()
        .and_then(|port| apps.into_iter().find(|a| a.port == port))
    else {
        return respond_json(
            request,
            404,
            &json!({ "error": "No wall or Viewer is open on that port on this machine." }),
        );
    };
    let bar = app_bar(
        &crate::node::tab_name(&app.config()),
        &found.name,
        door == Door::Network,
    );
    forward(
        request,
        "127.0.0.1",
        found.port,
        &path,
        query,
        None,
        body,
        &found.name,
        Some(&bar),
    );
}

/// R-51: Settings' bar on a wall's or Viewer's page, opened from Machines.
/// The owner, bench day 3.5: "that page opens in settings and has no back
/// button so I cannot escape back to lunalux settings; im stuck in the
/// multiviewer." So the page says whose it is — the machine first, then
/// the app — in a bar that never scrolls away, with Back to the Machines
/// list of the engine the operator is using (`/` is always that one,
/// however many engines the page came through), and the window's title
/// says it too. Yellow when the page is another machine's (`remote`: it
/// came in through this engine's network door), as the engine's own page
/// is. Appended after the app's page rather than spliced into it: the
/// bar is fixed, so where it sits in the document does not matter, and
/// the app's page needs to know nothing about Settings.
pub(crate) fn app_bar(machine: &str, app: &str, remote: bool) -> String {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let title = format!("LunaLux Settings — {machine} · {app}");
    let (light, dark) = if remote {
        (
            "background:#a16207;color:#fff",
            "background:#fbbf24;color:#08121b",
        )
    } else {
        (
            "background:#fff;color:#131720;border-bottom:1px solid #d9dfeb",
            "background:#1c1f26;color:#e9edf5;border-bottom:1px solid #2b303b",
        )
    };
    format!(
        "\n<!-- R-51: LunaLux Settings' bar, added by the engine. -->\n\
         <div id=\"lunalux-settings-bar\"><button type=\"button\" \
         onclick=\"location.href='/#machines'\">Back</button>\
         <span><b>{machine}</b> · {app}</span></div>\n\
         <style>\
         #lunalux-settings-bar{{position:fixed;top:0;left:0;right:0;height:40px;\
         z-index:2147483647;box-sizing:border-box;display:flex;align-items:center;gap:12px;\
         padding:0 16px;font:600 14px/1 -apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;\
         {light}}}\
         @media (prefers-color-scheme:dark){{#lunalux-settings-bar{{{dark}}}}}\
         #lunalux-settings-bar button{{font:inherit;font-size:13px;padding:5px 14px;\
         border-radius:8px;border:1px solid currentColor;background:transparent;\
         color:inherit;cursor:pointer}}\
         #lunalux-settings-bar span{{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}\
         body{{padding-top:40px !important}}\
         </style>\n\
         <script>(function(){{var want={title};\
         function keep(){{if(document.title!==want)document.title=want;}}keep();\
         new MutationObserver(keep).observe(document.head||document.documentElement,\
         {{childList:true,subtree:true,characterData:true}});}})();</script>\n",
        machine = escape(machine),
        app = escape(app),
        // A script's text is not HTML: the title goes in as a JS string,
        // and `</` cannot end the script early.
        title = serde_json::to_string(&title)
            .unwrap_or_default()
            .replace("</", "<\\/"),
    )
}

#[allow(clippy::too_many_arguments)]
fn forward(
    request: Request,
    host: &str,
    port: u16,
    path: &str,
    query: &str,
    token: Option<&str>,
    body: String,
    name: &str,
    bar: Option<&str>,
) {
    let target = if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    };
    let content_type = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Content-Type"))
        .map(|h| h.value.as_str().to_string());
    let method = request.method().as_str().to_string();
    match crate::network::request(
        host,
        port,
        &method,
        &target,
        token,
        content_type.as_deref(),
        body.as_bytes(),
        crate::network::PROXY_TIMEOUT,
    ) {
        Ok(reply) => {
            let html = reply
                .content_type
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().starts_with("text/html"));
            let mut data = reply.body;
            if let Some(bar) = bar.filter(|_| html && reply.status == 200) {
                data.extend_from_slice(bar.as_bytes());
            }
            let mut response = Response::from_data(data).with_status_code(reply.status);
            if let Some(content_type) = reply.content_type {
                if let Ok(header) =
                    Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes())
                {
                    response = response.with_header(header);
                }
            }
            let no_cache = Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..])
                .expect("a valid header");
            send(request, response.with_header(no_cache));
        }
        Err(why) => respond_json(
            request,
            502,
            &json!({ "error": format!("{name} is not answering.\n{why}") }),
        ),
    }
}

thread_local! {
    /// The `/api/v1/` path this worker's current request was a legacy
    /// alias of, if it was one (R-41). Every response goes out through
    /// [`send`], which turns this into the deprecation headers. Per thread
    /// because each worker answers one request at a time, start to finish.
    static SUCCESSOR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The paths a 0.3 script was told about, already printed once each.
static ALIASES_NOTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `/api/<rest>` → `/api/v1/<rest>`: the path a pre-0.4 page route now
/// lives at (R-41). `None` for anything already under `/api/v1/`, and for
/// anything that is not an `/api/` route at all.
pub fn legacy_api_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/")?;
    if rest == "v1" || rest.starts_with("v1/") {
        return None;
    }
    Some(format!("/api/v1/{rest}"))
}

/// Marks this request as an old path's, and says so once per path on the
/// engine's own output.
fn deprecated_alias(old: &str, current: &str) {
    SUCCESSOR.with(|s| *s.borrow_mut() = Some(current.to_string()));
    let mut noted = ALIASES_NOTED.lock().unwrap_or_else(|e| e.into_inner());
    if !noted.iter().any(|n| n == old) {
        noted.push(old.to_string());
        lunalux_log::say!(
            "lunalux: {old} is an old name for {current}; it answers until the release after 0.4."
        );
    }
}

/// Every response this server writes, so an alias's carries its headers:
/// `Deprecation: true` and a `Link` to the route's own name.
fn send<R: std::io::Read>(request: Request, response: Response<R>) {
    let successor = SUCCESSOR.with(|s| s.borrow().clone());
    let response = match successor {
        Some(current) => response
            .with_header(
                Header::from_bytes(&b"Deprecation"[..], &b"true"[..]).expect("a valid header"),
            )
            .with_header(
                Header::from_bytes(
                    &b"Link"[..],
                    format!("<{current}>; rel=\"successor-version\"").as_bytes(),
                )
                .expect("a valid header"),
            ),
        None => response,
    };
    let _ = request.respond(response);
}

fn redirect(request: Request, to: &str) {
    let location = Header::from_bytes(&b"Location"[..], to.as_bytes()).expect("a valid header");
    send(
        request,
        Response::from_string("")
            .with_status_code(301)
            .with_header(location),
    );
}

fn read_body(request: &mut Request) -> String {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    body
}

fn respond_html(request: Request, page: &str) {
    let content_type = Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
        .expect("a valid header");
    // A stale tab must never be able to render this shell from cache with
    // the server gone (R-02): a cached "it looks fine" page next to a
    // heartbeat that never fires would look identical to a live one. The
    // page itself is cheap to regenerate, so there is no cost to asking
    // for a fresh copy every time.
    let no_cache = Header::from_bytes(
        &b"Cache-Control"[..],
        &b"no-store, no-cache, must-revalidate"[..],
    )
    .expect("a valid header");
    let response = Response::from_string(page)
        .with_header(content_type)
        .with_header(no_cache);
    send(request, response);
}

fn respond_json(request: Request, status: u16, value: &Value) {
    let header =
        Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).expect("a valid header");
    let response = Response::from_string(value.to_string())
        .with_header(header)
        .with_status_code(status);
    send(request, response);
}

/// The one binary route: a run or watch folder's `viewer-dev --snapshot`
/// PNG, served straight to an `<img>` tag (M4-04: "serve it inline").
fn respond_snapshot(request: Request, app: &Arc<App>, query: &str) {
    let Some(id) = query_value(query, "id") else {
        send(
            request,
            Response::from_string("no run id given").with_status_code(400),
        );
        return;
    };
    match app.results().snapshot_bytes(&id) {
        Some(bytes) => {
            let header = Header::from_bytes(&b"Content-Type"[..], &b"image/png"[..])
                .expect("a valid header");
            send(request, Response::from_data(bytes).with_header(header));
        }
        None => {
            let response = Response::from_string("no snapshot for this run").with_status_code(404);
            send(request, response);
        }
    }
}

/// Turns this launch's run log on or off, and remembers the choice.
///
/// It takes effect now — no restart, R2 — and it is written to the
/// settings file so an operator who turned logging on to catch something
/// intermittent does not have to remember again tomorrow. Off is still the
/// shipped default; this only persists a decision somebody made.
fn set_logging(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let on = body
        .get("on")
        .and_then(Value::as_bool)
        .ok_or("The System page did not say whether to turn logging on or off.")?;
    let message = app.set_logging(on)?;
    let mut status = crate::runlog::status(&app.config());
    status["message"] = json!(message);
    Ok(status)
}

/// The run log, downloaded through the browser the operator already has
/// open.
///
/// The second of L-01's two cheap affordances for getting a file off this
/// machine, and no new mechanism: the page is served on loopback only, so
/// this is reachable from this machine and nowhere else. R-30 has just
/// finished narrowing what this machine offers the network, and a file
/// full of interface names and addresses is exactly what must not be
/// added back to it.
fn respond_log(request: Request, app: &Arc<App>) {
    let Some(path) = crate::runlog::newest(&app.config()) else {
        let response = Response::from_string("no run has been logged on this machine yet")
            .with_status_code(404);
        send(request, response);
        return;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "lunalux.jsonl".to_string());
    match std::fs::read(&path) {
        Ok(bytes) => {
            // `application/x-ndjson` is what JSON Lines is served as, and
            // the `attachment` disposition is what makes a browser save it
            // under its own name instead of rendering a megabyte of JSON
            // into a tab.
            let content_type =
                Header::from_bytes(&b"Content-Type"[..], &b"application/x-ndjson"[..])
                    .expect("a valid header");
            let disposition = Header::from_bytes(
                &b"Content-Disposition"[..],
                format!("attachment; filename=\"{name}\"").as_bytes(),
            )
            .expect("a valid header");
            send(
                request,
                Response::from_data(bytes)
                    .with_header(content_type)
                    .with_header(disposition),
            );
        }
        Err(e) => {
            let response = Response::from_string(format!("cannot read {}: {e}", path.display()))
                .with_status_code(500);
            send(request, response);
        }
    }
}

/// One log for the Timing page, as text: a run log or a stage budget from
/// this machine's results folder, never anything outside it.
fn respond_timing_log(request: Request, app: &Arc<App>, query: &str) {
    let Some(id) = crate::timing::query_id(query) else {
        return respond_json(request, 400, &json!({ "error": "No log was named." }));
    };
    match crate::timing::read(&app.config().results_dir(None), &id) {
        Ok(bytes) => {
            let content_type =
                Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..])
                    .expect("a valid header");
            send(
                request,
                Response::from_data(bytes).with_header(content_type),
            );
        }
        Err(why) => respond_json(request, 404, &json!({ "error": why })),
    }
}

/// What the Settings panel draws itself from: the settings in use, the
/// machine's real interfaces, and everything wrong with the combination.
///
/// The file's own unknown-key warnings are re-read on every request rather
/// than remembered from startup, so a file someone hand-edited while the
/// tool was running shows up on the page instead of staying invisible
/// until the next restart.
fn settings_json(app: &Arc<App>) -> Value {
    let path = app.config_path();
    let warnings = match lunalux_config::Config::read(&path) {
        Ok(loaded) => loaded.warnings,
        Err(e) => vec![e.to_string()],
    };
    let interfaces = lunalux_net::list_interfaces().unwrap_or_default();
    let mut described = settings::describe(&app.config(), &path, &interfaces, &warnings);
    // R-33: the operator who just fixed the NMOS link is looking at this
    // dropdown, not the NMOS page — so the "restart to pick this up"
    // sentence rides beside it rather than only on the page they came
    // from. `None` renders as `null`, which the picker's JS treats as
    // nothing to show.
    described["settings"]["node"]["restart_note"] = json!(app.nmos_restart_note());
    // R-41 (R-45): the folder this build really writes to, which an
    // installed build reads differently from a file that names a checkout.
    // Shown under the field, never written back into the file.
    described["settings"]["bench"]["results_effective"] =
        json!(app.config().results_dir(None).to_string_lossy());
    // Which source these values came from, said rather than left to be
    // assumed (R-03). It rides on the settings answer because that is the
    // panel it labels, and because it is derived from the same settings.
    let mode = app.mode();
    described["mode"] = json!({
        "name": mode.name(),
        "explanation": mode.explanation(),
        "registry_configured": mode.registry_configured,
        "saved_streams": mode.saved_streams,
    });
    described
}

/// Saves what the panel sent. A refusal comes back as a 400 with the
/// sentence that says why, the same as every other operator-caused
/// refusal here.
fn save_settings(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The System page sent something unreadable.".to_string())?;
    let requested = settings::parse(&body, &app.config())?;
    let message = app.save_settings(requested)?;
    Ok(json!({ "ok": true, "message": message }))
}

fn start_run(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let test_id = body
        .get("test")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let request = RunRequest {
        test_id,
        channel: body
            .get("channel")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string),
        format_label: body
            .get("format")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
            .map(str::to_string),
        seconds: body.get("seconds").and_then(Value::as_u64),
        watch: body.get("watch").and_then(Value::as_bool).unwrap_or(false),
    };
    if lunalux_log::is_on() {
        lunalux_log::event("run_start")
            .about(&request.test_id)
            .message(format!("starting the \"{}\" test", request.test_id))
            .field("channel", request.channel.clone())
            .field("format", request.format_label.clone())
            .field("seconds", request.seconds)
            .field("watch", request.watch)
            .emit();
    }
    app.start_run(request)?;
    Ok(json!({ "ok": true }))
}

fn set_channel(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .ok_or("No channel was named.")?;
    let on = body.get("on").and_then(Value::as_bool).unwrap_or(false);
    app.set_channel(channel, on)?;
    Ok(json!({ "ok": true }))
}

/// Points a receiver at a stream, or switches it off — the M4 demo's
/// "patch the box" step, without curl. `on: false` disconnects.
///
/// Three ways to say which stream, and they are equal citizens (R-03):
/// `sdp` is the transport file's text, pasted from wherever the operator
/// was handed it; `stream` is the name of one this machine has saved;
/// `sdp_path` is a file on disk (what `lunalux-pattern --sdp-out <path>`
/// writes). Naming none of them is the only refusal, and it names all
/// three.
fn set_receiver(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .ok_or("No channel was named.")?;
    if body.get("on").and_then(Value::as_bool) == Some(false) {
        let message = app.disconnect_receiver(channel)?;
        return Ok(json!({ "ok": true, "message": message }));
    }
    if let Some(sdp) = text_field(&body, "sdp") {
        let message = app.patch_receiver(channel, "The pasted SDP", &sdp)?;
        return Ok(json!({ "ok": true, "message": message }));
    }
    if let Some(name) = text_field(&body, "stream") {
        let saved = app.streams().load(&name)?;
        let message = app.patch_receiver(channel, &format!("\"{}\"", saved.name), &saved.sdp)?;
        return Ok(json!({ "ok": true, "message": message }));
    }
    let sdp_path = body
        .get("sdp_path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .ok_or("No stream was given — paste an SDP, pick a saved stream, or name an SDP file.")?;
    let message = app.patch_receiver_from_file(channel, sdp_path)?;
    Ok(json!({ "ok": true, "message": message }))
}

/// What LunaLux makes of some pasted SDP, without touching a device.
///
/// The panel calls this as the operator types, so it is deliberately the
/// cheapest route here: a parse and nothing else — no socket, no device,
/// no file written. A refusal comes back as the same 400-with-a-sentence
/// every other operator-caused refusal does, which is what puts it in the
/// panel's error line.
fn describe_sdp(body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The page sent something unreadable.".to_string())?;
    let text = body
        .get("sdp")
        .and_then(Value::as_str)
        .ok_or("No SDP text was sent.")?;
    Ok(crate::sdp_paste::understand("The pasted SDP", text)?.to_json())
}

/// The streams this machine has saved, each described the same way a
/// freshly pasted one is — a name alone is not enough to pick from a list
/// with confidence.
fn streams_json(app: &Arc<App>) -> Value {
    let streams = app.saved_streams();
    json!({
        "directory": app.streams().directory().display().to_string(),
        "streams": streams.iter().map(|(saved, understood)| {
            let mut row = json!({
                "name": saved.name,
                "path": saved.path.display().to_string(),
                "sdp": saved.sdp,
            });
            match understood {
                Ok(understood) => row["understood"] = understood.to_json(),
                // A saved file that no longer parses stays in the list
                // with the reason in place of its description: a name the
                // operator saved and cannot find would be worse.
                Err(problem) => row["problem"] = json!(problem),
            }
            row
        }).collect::<Vec<_>>(),
    })
}

fn save_stream(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The page sent something unreadable.".to_string())?;
    let name = text_field(&body, "name").ok_or("Give the stream a name to save it under.")?;
    let sdp = text_field(&body, "sdp").ok_or("There is no SDP to save.")?;
    let message = app.save_stream(&name, &sdp)?;
    Ok(json!({ "ok": true, "message": message }))
}

/// Dismisses a node that has gone quiet, so it stops being probed and
/// stops being shown (R-25).
fn forget_node(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The page sent something unreadable.".to_string())?;
    let name = text_field(&body, "name").ok_or("No device was named.")?;
    let message = app.forget_node(&name)?;
    Ok(json!({ "ok": true, "message": message }))
}

fn forget_stream(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The page sent something unreadable.".to_string())?;
    let name = text_field(&body, "name").ok_or("No stream was named.")?;
    let message = app.forget_stream(&name)?;
    Ok(json!({ "ok": true, "message": message }))
}

/// A string field the page sent, trimmed, treating an empty box as "not
/// given" — the same rule `settings::string_field` follows, so an operator
/// who clears a box does not get a refusal about a field they are not
/// using.
fn text_field(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// `{channel}` watches one of the box's channels (resolved over IS-04);
/// `{sdp, name?}` watches SDP text directly, touching no device — the
/// receiving half of a two-machine test (TR-04).
fn start_watch(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if let Some(sdp) = body.get("sdp").and_then(Value::as_str) {
        let name = body.get("name").and_then(Value::as_str);
        app.start_watch_sdp(name, sdp)?;
        return Ok(json!({ "ok": true }));
    }
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .ok_or("No channel was named, and no SDP was sent.")?;
    app.start_watch(channel)?;
    Ok(json!({ "ok": true }))
}

/// Stops one LunaLux process by pid (R-24).
///
/// The pid is checked against this machine's own process table by
/// [`crate::procs::stop`], not here: whoever asked can only stop something
/// this page would have listed.
fn stop_process(body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let pid = body
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or("No process was named.")?;
    Ok(json!({ "ok": true, "message": crate::procs::stop(pid)? }))
}

fn stop_watch(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .ok_or("No channel was named.")?;
    app.stop_watch(channel)?;
    Ok(json!({ "ok": true }))
}

/// Which sender row a request is about.
///
/// Absent means the first, so that anything written against the one-sender
/// API this panel had before G-02 still means what it meant. The page
/// always sends it.
///
/// Checked against the rows this machine offers *now* (ADR 0024) rather
/// than against a constant: the list is an operator setting, so a page
/// that has not polled since the last Save can name a row that no longer
/// exists, and it should be told so in a sentence.
fn sender_row(app: &Arc<App>, body: &Value) -> Result<usize, String> {
    let row = body.get("sender").and_then(Value::as_u64).unwrap_or(0) as usize;
    if app.sender_row(row).is_none() {
        return Err(format!("This machine has no sender {}.", row + 1));
    }
    Ok(row)
}

fn stop_demo(app: &Arc<App>, body: &str) -> Result<Value, String> {
    // A stop with no body at all is a stop of the first sender, for the
    // same reason a start with no `sender` is.
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    app.stop_demo(sender_row(app, &body)?);
    Ok(json!({ "ok": true }))
}

/// Reads the Test Pattern Sender panel's request out of the posted body: which
/// sender row, which pattern (with the one extra field that pattern
/// needs), geometry, rate, whether to move, which configured send group,
/// and which of the box's receivers to patch onto it.
fn start_demo(app: &Arc<App>, body: &str, by: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The Test Pattern Sender panel sent something unreadable.".to_string())?;
    let row = sender_row(app, &body)?;
    let request = DemoRequest::from_page_on(&body, app.config().send.groups.port)?;
    // N-29 (ADR 0037): a group someone else has is refused naming them,
    // and the page offers "Use it anyway" — which sends `use_anyway`.
    if let Some(this) = app.sender_row(row) {
        if let Some(check) = app.group_refusal(&this, &request) {
            return Ok(json!({
                "ok": false,
                "error": crate::app::group_refused(&check),
                "group": lunalux_node_service::groups::check_json(&check),
                "use_anyway": true,
            }));
        }
    }
    // On a row that is already sending, this is the page's Apply: a new
    // format is a new stream, and its routes are put back (UI-04).
    let message = app.apply_demo_by(row, request, by)?;
    Ok(json!({ "ok": true, "message": message }))
}

/// What an idle row is set to, kept without starting it (R-41, UI-05): the
/// card as the operator left it, its typed destination among it, so the
/// row shows the same after a reload and a restart. Nothing is sent and
/// nothing is checked against the network — that is Start's, which checks
/// a destination that is not yet the row's own.
fn set_demo(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The Test Pattern Sender panel sent something unreadable.".to_string())?;
    let row = sender_row(app, &body)?;
    let request = DemoRequest::from_page_on(&body, app.config().send.groups.port)?;
    app.set_demo(row, request)?;
    Ok(json!({ "ok": true }))
}

/// Who is asking, as a row's start is logged (N-22): the page and the API
/// are one route, so it names the route and the address it came from — a
/// loopback address is this machine's own page or a script on it; another
/// engine's address is its Settings page driving this one (N-12).
fn asker(request: &Request) -> String {
    match request.remote_addr() {
        Some(from) => format!("the Settings page or the API, from {}", from.ip()),
        None => "the Settings page or the API".to_string(),
    }
}

/// Below this many usable BPF devices, a busy bench runs out (R-40). One
/// number, shared with the utilization document another machine reads it
/// from (N-13).
use crate::utilization::BPF_DEVICES_WANTED;

/// This machine's BPF capture devices, and the one warning line the PTP
/// page and this machine's Connections row show when there are too few.
/// `usable` is `None` off Darwin, which has no BPF path to warn about.
/// Below this capture-buffer ceiling a wall outruns its tap (R-44): 16 MiB
/// is ~24 ms of the 5.5 Gb/s the 2026-09-27 bench wall carried, where
/// macOS's out-of-the-box 512 KiB held ~0.76 ms. The setup's boot daemon
/// raises it to the kernel's cap, 32 MiB.
const BPF_BUFFER_WANTED: usize = 16 * 1024 * 1024;

/// `provisioned` counts the devices set up for the `access_bpf` group, so a
/// machine whose setup has run but whose login cannot open them yet is told
/// to log out, not asked for the password again (R-46). `fix` is what the
/// page offers: `"set_up"` (the *Set up capture…* button, which runs the
/// setup through macOS's own password dialog) or `"log_in_again"`. No
/// terminal command reaches an operator; `dev-update.sh` prints one for
/// developers.
fn bpf_json(usable: Option<u32>, provisioned: u32, max_buffer: Option<usize>) -> Value {
    let few = usable.filter(|n| *n < BPF_DEVICES_WANTED);
    let needs_login = few.is_some() && provisioned >= BPF_DEVICES_WANTED;
    let few_devices = few.filter(|_| !needs_login).map(|n| {
        let few = match n {
            0 => "No BPF capture devices are usable on this machine.".to_string(),
            1 => "Only 1 BPF capture device is usable on this machine.".to_string(),
            n => format!("Only {n} BPF capture devices are usable on this machine."),
        };
        format!("{few} Receivers past that fall back to the socket path and lose packets.")
    });
    let small_buffer = max_buffer.filter(|b| *b < BPF_BUFFER_WANTED).map(|b| {
        format!(
            "Capture buffers are capped at {} KiB on this machine. \
             A busy wall has little room to ride out a stall.",
            b / 1024
        )
    });
    let fix = if few_devices.is_some() || small_buffer.is_some() {
        Some("set_up")
    } else if needs_login {
        Some("log_in_again")
    } else {
        None
    };
    let lines: Vec<String> = [
        few_devices,
        small_buffer,
        needs_login.then(|| crate::capture_setup::NEEDS_LOGIN.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let warning = (!lines.is_empty()).then(|| lines.join(" "));
    json!({
        "usable": usable,
        "provisioned": usable.map(|_| provisioned),
        "max_buffer_bytes": max_buffer,
        "warning": warning,
        "fix": fix,
    })
}

/// What `net.core.rmem_max` must at least be for a receive socket to get
/// the buffer it asks for (LX-13): Linux clamps an `SO_RCVBUF` request to
/// it, and Ubuntu ships 208 KiB (the-brain had been raised to 4 MiB).
/// LunaLux asks for `DEFAULT_RECV_BUFFER_BYTES` (8 MiB) and Linux doubles
/// what it grants, so a ceiling of at least that gives each stream 16 MiB:
/// ~28 ms of a 1080p60 flow, against ~14 ms at 4 MiB.
const RECEIVE_BUFFER_WANTED: usize = lunalux_net::DEFAULT_RECV_BUFFER_BYTES;

/// What the `.deb` and `linux-dev-update.sh` set it to
/// (`scripts/deb/60-lunalux.conf`), and what LX-13 measured with.
const RECEIVE_BUFFER_INSTALLED: usize = 16 * 1024 * 1024;

/// This machine's receive-buffer ceiling, and the one warning line this
/// machine's Connections row shows when it is too low for a busy wall
/// (LX-13). `ceiling` is `None` where there is no such knob to read (off
/// Linux: the Mac's streams arrive through BPF, whose buffer is `bpf`'s).
///
/// Installing LunaLux sets it, so the warning appears only on a machine
/// where that did not happen or something lowered it since. No terminal
/// command reaches an operator.
fn receive_json(ceiling: Option<usize>) -> Value {
    let warning = ceiling.filter(|c| *c < RECEIVE_BUFFER_WANTED).map(|c| {
        format!(
            "Receive buffers are capped at {} on this machine. \
             A busy wall has little room to ride out a stall. \
             Installing LunaLux again raises it to {}.",
            megabytes(c),
            megabytes(RECEIVE_BUFFER_INSTALLED)
        )
    });
    json!({
        "buffer_ceiling_bytes": ceiling,
        "wanted_bytes": RECEIVE_BUFFER_WANTED,
        "warning": warning,
    })
}

/// A size the way the page says it: whole megabytes, or kilobytes below one.
fn megabytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MB", bytes / (1024 * 1024))
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// `net.core.rmem_max`, read from `/proc`. `None` off Linux, or if it
/// cannot be read.
fn receive_buffer_ceiling() -> Option<usize> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    std::fs::read_to_string("/proc/sys/net/core/rmem_max")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// R-46: the warning's button. Blocks until the operator answers macOS's
/// password dialog; the next status poll then clears the warning.
fn set_up_capture() -> Result<Value, String> {
    Ok(json!({ "ok": true, "message": crate::capture_setup::run()? }))
}

/// UI-09: what this machine's own node is sending on and receiving on —
/// each group with what is using it. A machine sends on a group only while
/// a sender of its is on, and receives on one only while a receiver of its
/// is patched; nothing configured counts.
fn groups_json(routing: &Routing) -> Value {
    let devices = routing
        .nodes
        .iter()
        .filter(|node| node.is_self)
        .flat_map(|node| &node.devices);
    let sending: Vec<Value> = devices
        .clone()
        .flat_map(|device| &device.sources)
        .filter(|source| source.sending == Some(true))
        .filter_map(|source| {
            let group = source.destination.as_ref()?;
            Some(json!({ "group": group, "name": source.name }))
        })
        .collect();
    let receiving: Vec<Value> = devices
        .flat_map(|device| &device.destinations)
        .filter(|destination| destination.receiving)
        .filter_map(|destination| {
            let group = destination.listening_to.as_ref()?;
            Some(json!({ "group": group, "name": destination.name }))
        })
        .collect();
    json!({ "sending": sending, "receiving": receiving })
}

fn status_json(status: &BenchStatus, discovered: &Directory, app: &Arc<App>) -> Value {
    // One reading of it, so every field below describes the same moment —
    // and one pass over the registrar's lock rather than seven.
    let registration = app.registration_status();
    let on_air = app.on_air();
    json!({
        "checked_at": status.checked_at_unix_ms,
        // The running build, not the crate version: two builds a week
        // apart share a Cargo.toml version, and telling them apart is the
        // whole point (R-02, M4-10's stale-bench bug).
        "version": crate::VERSION,
        // LX-07: which machine this page is, for its tab title.
        "machine": crate::node::tab_name(&app.config()),
        // LX-07: whether a viewer window could open here. The app-grid
        // launcher reads it to replace a Bench started outside the desktop
        // session (`scripts/assets/linux/lunalux-bench-open`).
        "has_display": crate::launcher::no_display().is_none(),
        // MV-14: no display on purpose — a headless engine, whose walls
        // start with the machine. The launcher leaves such an engine be,
        // and Settings says so rather than calling it a mistake.
        "headless": crate::launcher::headless(),
        // R-43: what quitting this engine would take off the air, for the
        // question "Quit LunaLux" asks first (the Mac's menu-bar item and
        // LunaLux Settings' own Quit LunaLux…, and the Linux window's).
        "on_air": { "sending": on_air.sending, "receiving": on_air.receiving },
        // UI-09: the groups this machine is sending on and receiving on
        // now, for the page's "Sending on" and "Receiving on".
        "groups": groups_json(&app.routing()),
        "endpoint": status.endpoint,
        "interface": {
            "name": status.interface_name,
            "address": status.interface_address,
        },
        "device_reachable": status.device_reachable,
        "device_configured": status.device_configured,
        "ready_to_test": status.ready_to_test(),
        "headline": status.headline,
        "advice": status.advice,
        "detail": status.detail,
        "arrival_paused": status.arrival_paused,
        // R-40: capture devices this machine may open, busy or not. 256
        // access(2) calls, no opens: counting takes no device from anyone.
        "receive": receive_json(receive_buffer_ceiling()),
        "bpf": bpf_json(
            lunalux_net::bpf_devices_usable(),
            crate::capture_setup::provisioned_devices(),
            lunalux_net::bpf_max_buffer_bytes(),
        ),
        "channels": status.channels.iter().map(|c| json!({
            "name": c.name,
            "sender_id": c.sender_id,
            "state": c.state.as_str(),
            "transmitting": c.transmitting,
            "format": c.format,
            "destination": c.destination,
            "expected_packet_rate": c.expected_packet_rate,
            "arriving_packet_rate": c.arriving_packet_rate,
            "note": c.note,
        })).collect::<Vec<_>>(),
        // Whether this machine is on an NMOS registry, and which one
        // (N-04). Said rather than left to be inferred from the node list:
        // a registered machine and a peer-to-peer one look identical from
        // here, and which of the two it is decides whether a controller
        // that cannot browse can find it at all.
        "registry": {
            "state": match registration.state {
                RegistrationState::NoRegistry => "no-registry",
                RegistrationState::Registering => "registering",
                RegistrationState::Registered => "registered",
                RegistrationState::FailingOver => "failing-over",
            },
            "line": registration.line(),
            "active": registration.active.as_ref().map(|registry| json!({
                "name": registry.name,
                "endpoint": registry.endpoint(),
                // Discovered or configured: the operator's own question
                // when a machine is on a registry they did not expect.
                "source": registry.source.to_string(),
                "priority": registry.priority,
                "api_version": registry.api_version.to_string(),
            })),
            // Every registry this machine can see, in failover order, so
            // the panel can say what it would move to.
            "known": registration.known.iter().map(|registry| json!({
                "name": registry.name,
                "endpoint": registry.endpoint(),
                "source": registry.source.to_string(),
                "priority": registry.priority,
            })).collect::<Vec<_>>(),
            "resources": registration.registered,
            "fault": registration.fault,
            // Whether the registry this machine talks about is this
            // machine's own (ADR 0023). An operator reading the page should
            // not have to work that out from a port number, and the two
            // cases need different things done about them: a registry that
            // has gone quiet is somebody else's problem unless it is yours.
            "hosted": app.hosted_registry().map(|address| json!({
                "endpoint": address.to_string(),
                "page": format!("http://{address}/"),
            })),
        },
        // Everything on this network that answers to NMOS, found rather
        // than configured (M6-03). `supported` is the difference between
        // "nothing is there" and "this machine cannot look", which are
        // very different things to show an operator. The controller that
        // renders this is M6-05; nothing on the page reads it yet.
        "nodes": {
            "supported": discovered.supported,
            // R-24: whether it is looking *now*, which an empty `found`
            // cannot say on its own.
            "running": discovered.running,
            "message": discovered.message,
            "found": discovered.nodes.iter().map(|node| json!({
                "name": node.name,
                "endpoint": node.endpoint,
                "host": node.host,
                "port": node.port,
                "api_versions": node.api_versions,
                "api_version": node.api_version,
                "interfaces": node.interfaces,
                "is_self": node.is_self,
                "reachable": node.reachable,
                "senders": node.senders,
                "receivers": node.receivers,
                "publishes_counters": node.publishes_counters,
                "note": node.note,
            })).collect::<Vec<_>>(),
            // R-25: nodes this session has seen and can no longer see, and
            // what they said when asked directly. Normally empty — this is
            // the exception list, and the page draws nothing for it until
            // there is something in it. A node that is merely absent is
            // still not the same as one that never existed, and a node
            // answering 500 is neither.
            "missing": missing_json(&discovered.missing),
        },
    })
}

/// The rows for nodes this session has seen and can no longer see (R-25).
///
/// Split out from [`status_json`] so it can be checked without standing up
/// an `App` — building one polls a device, and the shape of a JSON object
/// should not cost a network round trip to assert.
fn missing_json(missing: &[crate::discovery::MissingNode]) -> Value {
    Value::Array(
        missing
            .iter()
            .map(|node| {
                json!({
                    "name": node.name,
                    "endpoint": node.endpoint,
                    "was": node.was,
                    "last_seen_seconds_ago": node.last_seen_seconds_ago,
                    "note": node.note,
                    "advice": node.advice,
                    "detail": node.detail,
                    "kind": node.kind,
                })
            })
            .collect(),
    )
}

/// What is routed where, for the Connections panel.
///
/// Nested the way the panel reads it — node, then device, then the things
/// on it — because that is how the devices themselves are organised and
/// flattening it would lose which box a name like `SDI 1` belongs to.
/// Three boxes on one bench all have an `SDI 1`.
fn connections_json(routing: &Routing) -> Value {
    json!({
        "supported": routing.supported,
        "running": routing.running,
        "message": routing.message,
        // R-24: what is wrong with this machine's own presence on the
        // network, as opposed to what it can see of everybody else's.
        "self_note": routing.self_note,
        // R-26: which network carries NMOS and which carries video, said
        // once for the panel when an operator has set them apart.
        "network_note": routing.network_note,
        "nodes": routing.nodes.iter().map(|node| json!({
            "key": node.key,
            "label": node.label,
            "endpoint": node.endpoint,
            "is_self": node.is_self,
            "reachable": node.reachable,
            "can_be_routed": node.can_be_routed,
            "note": node.note,
            "detail": node.detail,
            "devices": node.devices.iter().map(|device| json!({
                "id": device.id,
                "name": device.name,
                "sources": device.sources.iter().map(|source| json!({
                    "id": source.id,
                    "name": source.name,
                    "also_called": source.also_called,
                    "essence": source.essence,
                    "format": source.format,
                    "destination": source.destination,
                    "note": source.note,
                    // OBS-10: what it sends, beside what each destination
                    // takes, so the page never offers a compressed flow to
                    // a receiver that cannot decode it.
                    "media_type": source.media_type,
                    // N-11: `true` sending, `false` off, `null` cannot say.
                    "sending": source.sending,
                    // N-27: `false` is on, no signal in; `null` while off
                    // or when it cannot say.
                    "signal_in": source.signal_in,
                    // N-21: every destination receiving it, by name.
                    "received_by": source.received_by,
                    // N-20: pattern, wall, obs, viewer or third-party —
                    // where it is started, and whether this panel may
                    // switch it.
                    "kind": source.kind.as_str(),
                    // ADR 0035: its declared MAXUDP, and whether that makes
                    // it a large-packet sender.
                    "max_udp": source.max_udp,
                    "large_packets": crate::connections::is_large(source.max_udp),
                })).collect::<Vec<_>>(),
                "destinations": device.destinations.iter().map(|destination| json!({
                    "id": destination.id,
                    "name": destination.name,
                    "also_called": destination.also_called,
                    "essence": destination.essence,
                    "receiving": destination.receiving,
                    "listening_to": destination.listening_to,
                    "source": destination.source,
                    // UI-03: who that source *is*, so the page can ask
                    // "is this row carrying the source I picked?" as an
                    // identity check instead of rebuilding the sentence
                    // above and comparing strings.
                    "source_node": destination.source_node,
                    "source_id": destination.source_id,
                    // N-11: `false` is no signal — patched, and its source
                    // says it is not sending. `null` is not judged.
                    "signal": destination.signal,
                    // N-13: which end said so — the receiver's own frames,
                    // or the sender's word.
                    "signal_by": destination.signal_by.map(|by| by.as_str()),
                    // MV-16: why, when the receiver knows — its stream is
                    // smaller than its description.
                    "signal_reason": destination.signal_reason,
                    "two_senders": destination.two_senders,
                    // N-12 (MV-07): patched to something it can no longer
                    // decode. The page reads this instead of receiving.
                    "broken": destination.broken,
                    "note": destination.note,
                    "media_types": destination.media_types,
                    // ADR 0035 decision 4: the largest datagram it takes;
                    // `null` is the standard 1460.
                    "max_udp": destination.max_udp,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// Patches one node's receiver onto another node's sender. Every field is
/// an id the page read out of `/api/v1/connections`; nothing here is typed.
fn patch_connection(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The Connections panel sent something unreadable.".to_string())?;
    let field = |name: &str, missing: &str| -> Result<String, String> {
        body.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| missing.to_string())
    };
    let from_node = field("from_node", "Pick something to send.")?;
    let sender = field("sender", "Pick something to send.")?;
    let to_node = field("to_node", "Pick where to send it.")?;
    let receiver = field("receiver", "Pick where to send it.")?;
    // UI-06: absent means yes — audio follows video unless the page (or a
    // script) is routing pictures only.
    let follow_audio = body
        .get("follow_audio")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    // ADR 0036: scheduled routing ("patch at") is not this page's. A
    // script still asking for a time is refused rather than patched now —
    // now is not what it asked for.
    if body.get("at_unix_ms").is_some_and(|at| !at.is_null()) {
        return Err("Patching at a time is gone from LunaLux. Patch without one.".to_string());
    }
    let outcome = app.patch_connection(&from_node, &sender, &to_node, &receiver, follow_audio);
    // L-01 asks for "patches made and refused with their reasons". A
    // refusal is the more interesting of the two — it is the one somebody
    // will want explained on another machine — so both go in, told apart
    // by `made` rather than by one being silent.
    if lunalux_log::is_on() {
        let event = lunalux_log::event("patch")
            .about(&receiver)
            .field("from_node", from_node.as_str())
            .field("sender", sender.as_str())
            .field("to_node", to_node.as_str())
            .field("receiver", receiver.as_str())
            .field("follow_audio", follow_audio);
        match &outcome {
            Ok(message) => event.field("made", true).message(message.clone()).emit(),
            Err(reason) => event.field("made", false).message(reason.clone()).emit(),
        }
    }
    note_patch(
        app,
        &receiver,
        "Patched from here",
        "Patch refused",
        &outcome,
    );
    let message = outcome?;
    Ok(json!({ "ok": true, "message": message }))
}

/// TOOL-09: a route this page made or broke, on whatever device, is an
/// event on this machine — the device may be a converter with no Events
/// of its own. Refused ones too, with the reason as the cause.
fn note_patch(
    app: &Arc<App>,
    receiver: &str,
    made: &str,
    refused: &str,
    outcome: &Result<String, String>,
) {
    let stream = app.receiver_name(receiver).unwrap_or_default();
    match outcome {
        Ok(message) => lunalux_log::happened(made, stream, None, message.clone()),
        Err(reason) => lunalux_log::happened(refused, stream, Some(reason.clone()), ""),
    };
}

/// Switches a receiver off.
fn unpatch_connection(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body)
        .map_err(|_| "The Connections panel sent something unreadable.".to_string())?;
    let node = body
        .get("node")
        .and_then(Value::as_str)
        .ok_or("No device was named.")?;
    let receiver = body
        .get("receiver")
        .and_then(Value::as_str)
        .ok_or("No input was named.")?;
    let outcome = app.unpatch_connection(node, receiver);
    note_patch(
        app,
        receiver,
        "Unpatched from here",
        "Unpatch refused",
        &outcome,
    );
    if lunalux_log::is_on() {
        let event = lunalux_log::event("unpatch")
            .about(receiver)
            .field("node", node)
            .field("receiver", receiver);
        match &outcome {
            Ok(message) => event.field("made", true).message(message.clone()).emit(),
            Err(reason) => event.field("made", false).message(reason.clone()).emit(),
        }
    }
    let message = outcome?;
    Ok(json!({ "ok": true, "message": message }))
}

/// `POST /api/v1/connections/switch` `{node, sender, on}` turns one sender
/// on or off; `POST /api/v1/connections/switch-all` `{node, device}` turns
/// on every sender of that device that is off (N-21). `node` is the key
/// `/api/v1/connections` lists; `sender` and `device` are the ids under it.
fn switch_senders(app: &Arc<App>, path: &str, body: &str) -> Result<Value, String> {
    let body: Value =
        serde_json::from_str(body).map_err(|_| "The request is not readable JSON.".to_string())?;
    let field = |name: &str, missing: &str| -> Result<String, String> {
        body.get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| missing.to_string())
    };
    let node = field("node", "No device was named.")?;
    let (outcome, about, what) = if path.ends_with("/switch-all") {
        let device = field("device", "No device was named.")?;
        (app.switch_all_on(&node, &device), device, "all on")
    } else {
        let sender = field("sender", "No sender was named.")?;
        let on = body
            .get("on")
            .and_then(Value::as_bool)
            .ok_or("Say \"on\": true or false.")?;
        let what = if on { "on" } else { "off" };
        (app.switch_sender(&node, &sender, on), sender, what)
    };
    // L-01, as for a patch: made or refused, with the sentence.
    if lunalux_log::is_on() {
        let event = lunalux_log::event("switch")
            .about(&about)
            .field("node", node.as_str())
            .field("switch", what);
        match &outcome {
            Ok(message) => event.field("made", true).message(message.clone()).emit(),
            Err(reason) => event.field("made", false).message(reason.clone()).emit(),
        }
    }
    let message = outcome?;
    Ok(json!({ "ok": true, "message": message }))
}

fn catalog_json() -> Value {
    json!({
        "tests": catalog::catalog().iter().map(|test| json!({
            "id": test.id,
            "name": test.name,
            "question": test.question,
            "detail": test.detail,
            "default_seconds": test.default_duration.as_secs(),
            "max_seconds": test.max_duration.as_secs(),
            "picks_channel": test.picks_channel,
            "picks_format": test.picks_format,
            "requires_device": test.requires_device,
            "watch": test.watch.as_str(),
            "formats": if test.picks_format {
                let mut formats = vec![Requirement::WhateverIsPresent.label().to_string()];
                formats.extend(Requirement::OFFERED.iter().map(|r| r.label().to_string()));
                formats
            } else {
                Vec::new()
            },
            "steps": test.sweep.iter().map(|s| format!("{}={}", s.setting, s.value))
                .collect::<Vec<_>>(),
            "duration_presets": test.duration_presets.iter().map(|p| json!({
                "label": p.label, "seconds": p.seconds,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// The id a run/watch folder path was created with, for the snapshot URL —
/// `results.rs` keys everything by this id, never by the full path.
fn folder_id(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn run_json(state: &RunState, results: &ResultsStore) -> Value {
    let snapshot_url = state.folders.last().and_then(|f| {
        let id = folder_id(f);
        results
            .has_snapshot(&id)
            .then(|| format!("api/history/snapshot?id={id}"))
    });
    json!({
        "test": { "id": state.test_id, "name": state.test_name },
        "channels": state.channels,
        "format": state.format,
        "requested_format": state.requested_format,
        "phase": state.phase.as_str(),
        "finished": state.phase.is_finished(),
        "message": state.message,
        "advice": state.advice,
        "detail": state.detail,
        "waiting": state.waiting.as_ref().map(|w| json!({
            "instruction": w.instruction,
            "command": w.command,
            "self_verifying": w.self_verifying,
        })),
        "progress": state.progress.map(|p| json!({
            "seconds_done": p.seconds_done,
            "seconds_total": p.seconds_total,
            "loss_percent": p.loss_percent,
            "packets_received": p.packets_received,
            "packets_lost": p.packets_lost,
        })),
        "ticks": state.ticks.iter().map(|t| json!({
            "seconds": t.seconds, "loss_percent": t.loss_percent,
        })).collect::<Vec<_>>(),
        "log": state.log,
        "highlights": state.highlights.iter().map(|(k, v)| json!([k, v]))
            .collect::<Vec<_>>(),
        "folders": state.folders,
        "verdict": state.verdict.as_ref().map(verdict_json),
        "started_at": state.started_unix_ms,
        "snapshot_url": snapshot_url,
        // The loopback check's own generated stream description (R-20);
        // null for a device-backed run, which measures someone else's.
        "sdp": state.sdp,
    })
}

fn watch_json(states: &[WatchState], results: &ResultsStore) -> Value {
    json!({
        "channels": states.iter().map(|s| {
            let snapshot_url = s.run_id.as_ref().and_then(|id| {
                results.has_snapshot(id).then(|| format!("api/history/snapshot?id={id}"))
            });
            json!({
                "channel": s.channel,
                "phase": s.phase.as_str(),
                "finished": s.phase.is_finished(),
                "message": s.message,
                "advice": s.advice,
                "started_at": s.started_unix_ms,
                "snapshot_url": snapshot_url,
            })
        }).collect::<Vec<_>>(),
    })
}

/// A standalone Watch window's own half-second report (N-14), one-way — a
/// Watch window already knows what to show, so there is nothing to answer.
/// Every channel the window's process is showing goes in one request, the
/// way `lunalux-viewer-dev` sends one window's counters.
///
/// A key this machine's Watch session is not currently showing is quietly
/// ignored (`App::report_watch`): a channel just dropped from the set, or
/// a stray process left over from an earlier one.
fn report_watch(app: &Arc<App>, body: &str) -> Result<Value, String> {
    let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    for entry in body
        .get("reports")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(key) = entry.get("key").and_then(Value::as_str) else {
            continue;
        };
        let counters = entry.get("counters").and_then(counters_of);
        app.report_watch(key, counters);
    }
    Ok(json!({}))
}

/// A window's running totals, as `viewer-dev`'s `counters_json` spells
/// them — the node service's `Counters`, field for field. `None` for
/// `null`, or for anything that is not an object: a window that cannot say
/// what it is receiving is receiving nothing anyone can vouch for.
fn counters_of(value: &Value) -> Option<lunalux_node_service::Counters> {
    let object = value.as_object()?;
    let count = |field: &str| object.get(field).and_then(Value::as_u64).unwrap_or(0);
    Some(lunalux_node_service::Counters {
        payload_bytes: count("payload_bytes"),
        packets: count("packets"),
        frames: count("frames"),
        packets_lost: count("packets_lost"),
        frames_damaged: count("frames_damaged"),
        // MV-16: what the stream is really sending, when it is smaller
        // than its description.
        raster_mismatch: object.get("raster_mismatch").and_then(|raster| {
            let side = |field: &str| {
                raster
                    .get(field)
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
            };
            Some((side("width")?, side("height")?))
        }),
        // N-31: two senders heard on its group, `["first", "other"]`.
        two_senders: object.get("two_senders").and_then(|pair| {
            let address = |n: usize| pair.get(n)?.as_str()?.parse().ok();
            Some((address(0)?, address(1)?))
        }),
        // TOOL-09: the window's dropouts, as its screen counted them.
        picture: object
            .get("picture")
            .filter(|p| p.is_object())
            .map(|picture| {
                let count = |field: &str| picture.get(field).and_then(Value::as_u64).unwrap_or(0);
                lunalux_node_service::Picture {
                    dropouts: count("dropouts"),
                    not_drawn: count("not_drawn"),
                    black_ms: count("black_ms"),
                    black_now: picture
                        .get("black_now_ms")
                        .and_then(Value::as_u64)
                        .map(std::time::Duration::from_millis),
                }
            }),
    })
}

/// The Test Pattern Sender panel's state, plus a few free groups it can
/// offer — computed fresh on every request, the same "the panel draws
/// itself from the server's own answer" rule the Settings panel follows.
fn demo_json(app: &Arc<App>) -> Value {
    let config = app.config();
    // N-29: free groups of the site's pool, as a new sender would be
    // offered them — not the pool.
    let groups: Vec<Value> = app
        .suggest_groups("", DEMO_SUGGESTIONS)
        .map(|suggestion| suggestion.groups)
        .unwrap_or_default()
        .into_iter()
        .map(|group| json!({ "address": group.to_string() }))
        .collect();
    // One entry per sender row, always all of them and always in order,
    // whether or not anything has ever been started in it: a row is a
    // source this machine advertises, so a page that hid the empty ones
    // would be hiding something a controller can already see.
    // N-29: where each row sends is its own group, kept with the row.
    let senders: Vec<Value> = app
        .sender_rows()
        .iter()
        .zip(app.demo_states())
        .map(|(row, state)| {
            json!({
                "index": row.index,
                // What the operator called it, for this machine's own page,
                // and what the rest of the network calls it, for the line
                // that tells them what a controller will show (ADR 0024).
                "name": row.name,
                "label": row.label,
                "destination": app.row_group(row).to_string(),
                "state": state.as_ref().map(|state| {
                    let mut json = demo_state_json(state);
                    // P-10: who is receiving it is the node's to say, not
                    // the row's own memory of a box it patched.
                    if !state.phase.is_finished() {
                        json["receivers"] = json!(app.row_receivers(row));
                    }
                    json
                }),
                // What the row is set to, kept through its Stop and across
                // a restart (P-10): the card of a row that is not sending
                // shows this rather than the page's defaults.
                "settings": app.row_settings(&row.name).map(|request| request.to_page()),
            })
        })
        .collect();
    json!({
        "senders": senders,
        "groups": groups,
        // What a row's sound defaults to when tone is ticked (UI-04): the
        // shape a converter embeds when this machine has one to patch,
        // the 2110-30 default when it does not.
        "default_shape": if config.device.endpoint().is_some() { "embed" } else { "standard" },
        // The clock every row follows (a row never has its own flag), for
        // the line an idle row shows. A running row says what its stream
        // actually declares instead.
        "clock_setting": if config.ptp.enabled { "PTP" } else { "free-running" },
        // ADR 0035 decision 6: why a row's large packets are greyed on this
        // machine — its media interface below a jumbo MTU — or null.
        "large_packets_unavailable": app.large_packets_unavailable(),
    })
}

fn demo_state_json(state: &DemoState) -> Value {
    json!({
        "phase": state.phase.as_str(),
        "finished": state.phase.is_finished(),
        "message": state.message,
        "advice": state.advice,
        "started_at": state.started_unix_ms,
        "pattern": state.pattern,
        "channel": state.channel,
        "destination": state.destination,
        "resolved": state.resolved,
        // The SDP this demo's sender wrote (R-20) — what an operator
        // pastes into a third-party receiver, or saves as a stream.
        "sdp": state.sdp,
        // Which clock that file declares (UI-04), read off the file rather
        // than the setting, so an unlocked PTP clock reads as what it is.
        "clock": state.sdp.as_deref().map(crate::demo::declared_clock),
        "watch": state.watch,
        // What the session was started with, in the page's own shape, so a
        // row this page did not start shows its own settings and Apply
        // changes only what the operator changed (N-15).
        "request": state.request.to_page(),
        // Why a running generator is not sending, judged from its bytes
        // (N-15); null while it is.
        "not_sending": state.not_sending,
        // LX-14: the sender's pacer was refused real-time priority, and
        // what to do about it; null while it has it (or cannot say).
        "priority_warning": state
            .stats
            .filter(|s| s.realtime == Some(false))
            .map(|_| crate::demo::ORDINARY_PRIORITY_WARNING),
        "stats": state.stats.map(|s| json!({
            "elapsed_s": s.elapsed_s,
            "frames_sent": s.frames_sent,
            "frames_dropped": s.frames_dropped,
            "slots_skipped": s.slots_skipped,
            "packets_queued": s.packets_queued,
            "payload_bytes": s.payload_bytes,
            "tx_packets": s.tx_packets,
            "tx_drops": s.tx_drops,
            "tx_packets_late": s.tx_packets_late,
            "rtcp_reports": s.rtcp_reports,
            "rtcp_dropped": s.rtcp_dropped,
            "unexplained_drops": s.unexplained_drops,
            "realtime": s.realtime,
        })),
        "log": state.log,
    })
}

fn verdict_json(verdict: &Verdict) -> Value {
    json!({
        "outcome": verdict.outcome.as_str(),
        "headline": verdict.headline,
        "explanation": verdict.explanation,
        "loss_percent": verdict.loss_percent,
        "packets_received": verdict.packets_received,
        "packets_lost": verdict.packets_lost,
        "frames_completed": verdict.frames_completed,
        "frames_assembled": verdict.frames_assembled,
        "layers": verdict.layers.iter().map(|l| json!({
            "name": l.name, "value": l.value, "note": l.note,
        })).collect::<Vec<_>>(),
    })
}

fn history_json(app: &Arc<App>, query: &str) -> Value {
    let limit = query_value(query, "limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(40usize)
        .clamp(1, 500);
    json!({
        "root": app.results().root().display().to_string(),
        "runs": app.results().history(limit).iter().map(|run| json!({
            "id": run.id,
            "path": run.path,
            "test_name": run.test_name,
            "channels": run.channels,
            "format": run.format,
            "started": run.started,
            "outcome": run.outcome,
            "headline": run.headline,
            "loss_percent": if run.loss_percent.is_finite() {
                json!(run.loss_percent)
            } else {
                Value::Null
            },
            "has_manifest": run.has_manifest,
            "snapshot_url": run.has_snapshot.then(|| format!("api/history/snapshot?id={}", run.id)),
            // What "copy for analysis" puts on the clipboard: the folder a
            // session can read, and one line saying what is in it.
            "for_analysis": format!("{}\n{}", run.path, run.summary()),
        })).collect::<Vec<_>>(),
    })
}

fn history_detail_json(app: &Arc<App>, query: &str) -> Value {
    let Some(id) = query_value(query, "id") else {
        return json!({ "error": "no run was named" });
    };
    json!({
        "id": id,
        "manifest": app.results().manifest(&id),
        "ticks": app.results().ticks(&id),
        "snapshot_url": app.results().has_snapshot(&id).then(|| format!("api/history/snapshot?id={id}")),
    })
}

/// One value out of a query string. Only the two shapes this UI sends
/// (`limit=20`, `id=bench-…`) — no percent-decoding, because a run id is
/// alphanumeric and a limit is a number.
/// `/api/v1/events?after=<seq>&limit=<n>`: this machine's events newer
/// than `after`, newest first, and whose they are.
fn events_json(app: &Arc<App>, query: &str) -> Value {
    let after = query_value(query, "after")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let limit = query_value(query, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, lunalux_log::KEPT);
    // `newest` lets a reader that asked for "after 900" from an engine
    // that has since restarted (and is at 12) see it should start again.
    let newest = lunalux_log::recent(0, 1).first().map_or(0, |h| h.seq);
    json!({
        "machine": app.machine_label(),
        "newest": newest,
        "events": lunalux_log::recent(after, limit).iter().map(|h| json!({
            "seq": h.seq,
            "at_unix_ms": h.at_unix_ms,
            "what": h.what,
            "stream": h.stream,
            "cause": h.cause,
            "detail": h.detail,
        })).collect::<Vec<_>>(),
    })
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| value.to_string())
    })
}

#[cfg(test)]
mod tests {
    /// R-40: one warning line below eight usable devices, none at eight,
    /// and nothing to say where there is no BPF path at all. R-46: the fix
    /// is the page's button, never a terminal command.
    #[test]
    fn too_few_bpf_devices_is_one_warning_line() {
        const ROOMY: Option<usize> = Some(32 * 1024 * 1024);
        let four = super::bpf_json(Some(4), 4, ROOMY);
        assert_eq!(four["usable"], 4);
        assert_eq!(four["provisioned"], 4);
        assert_eq!(
            four["warning"],
            "Only 4 BPF capture devices are usable on this machine. Receivers past that fall \
             back to the socket path and lose packets."
        );
        assert_eq!(four["fix"], "set_up");
        assert!(super::bpf_json(Some(0), 0, ROOMY)["warning"]
            .as_str()
            .unwrap()
            .starts_with("No BPF capture devices are usable"));
        for fine in [
            super::bpf_json(Some(8), 8, ROOMY),
            super::bpf_json(Some(33), 33, ROOMY),
        ] {
            assert!(fine["warning"].is_null() && fine["fix"].is_null());
        }
        let linux = super::bpf_json(None, 0, None);
        assert!(linux["usable"].is_null() && linux["warning"].is_null());
        assert!(linux["max_buffer_bytes"].is_null() && linux["provisioned"].is_null());
        assert!(linux["fix"].is_null());
    }

    /// LX-13: a Linux machine whose receive-buffer ceiling would clamp
    /// LunaLux's request says so, once; one the installer raised says
    /// nothing, and a machine with no such knob says nothing.
    #[test]
    fn a_low_receive_buffer_ceiling_is_a_warning() {
        let stock = super::receive_json(Some(212_992));
        assert_eq!(
            stock["warning"],
            "Receive buffers are capped at 208 KB on this machine. \
             A busy wall has little room to ride out a stall. \
             Installing LunaLux again raises it to 16 MB."
        );
        assert_eq!(stock["buffer_ceiling_bytes"], 212_992);
        let the_brain = super::receive_json(Some(4 * 1024 * 1024));
        assert!(the_brain["warning"]
            .as_str()
            .unwrap()
            .starts_with("Receive buffers are capped at 4 MB"));
        for fine in [8 * 1024 * 1024, 16 * 1024 * 1024, 64 * 1024 * 1024] {
            assert!(super::receive_json(Some(fine))["warning"].is_null());
        }
        let mac = super::receive_json(None);
        assert!(mac["warning"].is_null() && mac["buffer_ceiling_bytes"].is_null());
    }

    /// R-44: a machine still on macOS's 512 KiB capture-buffer ceiling
    /// says so, with the same fix; one raised to the kernel's cap says
    /// nothing. Both problems at once are one line with one fix.
    #[test]
    fn a_small_capture_buffer_is_a_warning() {
        let stock = super::bpf_json(Some(33), 33, Some(512 * 1024));
        assert_eq!(stock["max_buffer_bytes"], 512 * 1024);
        assert_eq!(
            stock["warning"],
            "Capture buffers are capped at 512 KiB on this machine. \
             A busy wall has little room to ride out a stall."
        );
        assert_eq!(stock["fix"], "set_up");
        let raised = super::bpf_json(Some(33), 33, Some(32 * 1024 * 1024));
        assert!(raised["warning"].is_null());
        let both = super::bpf_json(Some(4), 4, Some(512 * 1024));
        let both = both["warning"].as_str().unwrap();
        assert!(both.starts_with("Only 4 BPF capture devices"));
        assert!(both.contains("capped at 512 KiB"));
    }

    /// R-46: the setup has run (32 devices are the group's) but this login
    /// cannot open them yet. Asking for the password again would change
    /// nothing, so the warning says to log out, and offers no button.
    #[test]
    fn provisioned_devices_this_login_cannot_open_say_log_out() {
        let waiting = super::bpf_json(Some(0), 33, Some(32 * 1024 * 1024));
        assert_eq!(waiting["warning"], crate::capture_setup::NEEDS_LOGIN);
        assert_eq!(waiting["fix"], "log_in_again");
        // A buffer still to raise is a setup to run as well: the button.
        let both = super::bpf_json(Some(0), 33, Some(512 * 1024));
        assert_eq!(both["fix"], "set_up");
        assert!(both["warning"]
            .as_str()
            .unwrap()
            .ends_with(crate::capture_setup::NEEDS_LOGIN));
    }

    /// No operator-facing capture warning names a terminal command.
    #[test]
    fn the_capture_warning_never_says_sudo() {
        for usable in [0, 1, 4] {
            for buffer in [512 * 1024, 32 * 1024 * 1024] {
                let warning = super::bpf_json(Some(usable), usable, Some(buffer))["warning"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                assert!(
                    !warning.contains("sudo") && !warning.contains(".sh"),
                    "{warning}"
                );
            }
        }
    }

    use super::*;
    use crate::run::Phase;
    use crate::watch::WatchPhase;

    /// UI-03: a destination is served with *who* is sending to it, not
    /// only a sentence naming them.
    ///
    /// The page has to answer "is this row carrying the source the
    /// operator picked?", and until UI-03 the only material it had was
    /// `source` — the sentence `attribute_sources` writes — so it rebuilt
    /// that sentence in JavaScript and compared strings. At the bench the
    /// compare missed and the row lost its Unpatch button. If these two
    /// fields stop being served the page falls back to that same string
    /// compare, silently.
    #[test]
    fn a_destination_is_served_with_the_identity_of_what_is_sending_to_it() {
        use crate::connections::{DestinationView, DeviceView, NodeView};

        let routing = Routing {
            supported: true,
            running: true,
            nodes: vec![NodeView {
                key: "converter".into(),
                label: "Converter".into(),
                endpoint: "10.0.0.2:8090".into(),
                is_self: false,
                reachable: true,
                can_be_routed: true,
                note: None,
                detail: None,
                devices: vec![DeviceView {
                    id: "d".into(),
                    name: "SDI 1".into(),
                    sources: Vec::new(),
                    destinations: vec![DestinationView {
                        id: "r1".into(),
                        name: "SDI 1".into(),
                        also_called: None,
                        essence: "video".into(),
                        receiving: true,
                        listening_to: Some("239.20.20.1:6000".into()),
                        source: Some("Pattern 1 on This machine".into()),
                        source_node: Some("this-mac".into()),
                        source_id: Some("sender-7".into()),
                        note: None,
                        media_types: Vec::new(),
                        signal: None,
                        signal_by: None,
                        signal_reason: None,
                        two_senders: false,
                        broken: None,
                        max_udp: None,
                    }],
                }],
            }],
            ..Routing::default()
        };

        let json = connections_json(&routing);
        let destination = &json["nodes"][0]["devices"][0]["destinations"][0];
        assert_eq!(destination["source_node"], "this-mac");
        assert_eq!(destination["source_id"], "sender-7");
        // The sentence is still there — it is what the row reads out.
        assert_eq!(destination["source"], "Pattern 1 on This machine");
    }

    /// R-25: the page is handed the remembered-node rows, with the
    /// sentence, the advice and what the box last was — everything the
    /// row needs and nothing it has to work out for itself.
    #[test]
    fn the_page_is_handed_what_a_node_that_went_quiet_is_doing_now() {
        let missing = vec![crate::discovery::MissingNode {
            name: "IP-Video-Converter-3x3G".into(),
            endpoint: "10.0.0.2:8090".into(),
            was: "9 outputs, 9 inputs".into(),
            last_seen_seconds_ago: 92,
            note: "IP-Video-Converter-3x3G at 10.0.0.2:8090 is answering, but everything \
                   LunaLux asks it comes back as an error."
                .into(),
            advice: "Power-cycle IP-Video-Converter-3x3G.".into(),
            detail: "HTTP 500 from /x-nmos/node/".into(),
            kind: "service-failing".into(),
        }];

        let rows = missing_json(&missing);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "IP-Video-Converter-3x3G");
        assert_eq!(rows[0]["endpoint"], "10.0.0.2:8090");
        // What it last was: the half that makes the rest worth reading.
        assert_eq!(rows[0]["was"], "9 outputs, 9 inputs");
        assert_eq!(rows[0]["last_seen_seconds_ago"], 92);
        assert_eq!(rows[0]["kind"], "service-failing");
        assert!(rows[0]["note"].as_str().unwrap().contains("answering"));
        assert!(rows[0]["advice"].as_str().unwrap().contains("Power-cycle"));
    }

    /// ADR 0036, UI-09: "patch at" is gone from the page and from this
    /// route. A request still asking for a time is refused with a reason —
    /// patching now is not what it asked for — and before anything is
    /// looked up.
    #[test]
    fn a_patch_asking_for_a_time_is_refused_not_made_now() {
        let dir = std::env::temp_dir().join(format!("lunalux-bench-ui09-{}", std::process::id()));
        let mut config = lunalux_config::Config::default();
        config.bench.results = dir.join("results");
        config.streams.directory = dir.join("streams");
        let app = App::new(config, dir.join("config.toml"));
        let refused = patch_connection(
            &app,
            r#"{"from_node":"a","sender":"s","to_node":"b","receiver":"r","at_unix_ms":1790596800000}"#,
        )
        .expect_err("a time is refused");
        assert!(refused.contains("Patch without one"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The normal bench: nothing has gone away, so there is nothing to
    /// show and the page draws no panel at all.
    #[test]
    fn a_bench_where_nothing_has_gone_away_sends_an_empty_list() {
        assert!(missing_json(&[]).as_array().unwrap().is_empty());
    }

    #[test]
    fn the_catalog_the_page_receives_lists_every_test_with_its_choices() {
        let catalog = catalog_json();
        let tests = catalog["tests"].as_array().unwrap();
        assert_eq!(tests.len(), 7);
        // The loopback check leads the list (R-18): the one entry a fresh
        // machine with no device configured can actually run.
        assert_eq!(tests[0]["id"], "loopback");
        assert_eq!(tests[0]["requires_device"], false);

        let format_loss = tests.iter().find(|t| t["id"] == "format-loss").unwrap();
        assert_eq!(format_loss["default_seconds"], 45);
        assert_eq!(format_loss["watch"], "never");
        assert_eq!(format_loss["requires_device"], true);
        // The guided-format choices, with "whatever is playing" first.
        let formats = format_loss["formats"].as_array().unwrap();
        assert_eq!(formats[0], "whatever is playing");
        assert!(formats.iter().any(|f| f == "720p60"));
        // The sweep's steps are visible before it is started.
        let sweep = tests.iter().find(|t| t["id"] == "sysctl-sweep").unwrap();
        assert_eq!(sweep["steps"].as_array().unwrap().len(), 3);

        // The visual check always opens a viewer; the soak may, and offers
        // named duration choices instead of a free number of seconds.
        let visual_check = tests.iter().find(|t| t["id"] == "visual-check").unwrap();
        assert_eq!(visual_check["watch"], "always");
        let soak = tests.iter().find(|t| t["id"] == "soak").unwrap();
        assert_eq!(soak["watch"], "optional");
        let presets = soak["duration_presets"].as_array().unwrap();
        assert_eq!(presets.len(), 3);
        assert_eq!(presets[2]["label"], "Until stopped");
        assert_eq!(soak["max_seconds"], 24 * 3600);
    }

    #[test]
    fn query_values_are_read_out_of_the_two_shapes_the_page_sends() {
        assert_eq!(query_value("limit=20", "limit").as_deref(), Some("20"));
        assert_eq!(
            query_value("a=1&id=bench-20260819-120000", "id").as_deref(),
            Some("bench-20260819-120000")
        );
        assert_eq!(query_value("", "id"), None);
        assert_eq!(query_value("id", "id"), None);
    }

    /// The phases a page has to render. Listed here so a new phase cannot
    /// be added without the UI hearing about it.
    fn phase_names() -> [&'static str; 6] {
        [
            Phase::Preparing.as_str(),
            Phase::NeedsYou.as_str(),
            Phase::Measuring.as_str(),
            Phase::Done.as_str(),
            Phase::Failed.as_str(),
            Phase::Stopped.as_str(),
        ]
    }

    #[test]
    fn every_phase_the_run_engine_can_report_is_one_the_page_knows() {
        let page = ui::PAGE;
        for phase in phase_names() {
            assert!(
                page.contains(phase),
                "the page has no rendering for the {phase:?} phase"
            );
        }
    }

    /// The phases a standalone watch can report, listed for the same reason
    /// `phase_names` is: a new one added here must be added to the page.
    fn watch_phase_names() -> [&'static str; 4] {
        [
            WatchPhase::Starting.as_str(),
            WatchPhase::Live.as_str(),
            WatchPhase::Stopped.as_str(),
            WatchPhase::Failed.as_str(),
        ]
    }

    #[test]
    fn every_watch_phase_the_page_can_be_shown_is_one_it_knows_the_word_for() {
        let page = ui::PAGE;
        for phase in watch_phase_names() {
            assert!(
                page.contains(phase),
                "the page has no rendering for the watch {phase:?} phase"
            );
        }
    }

    /// A Demo sender's own phases (M4-11) — listed for the same reason
    /// `watch_phase_names` is: a new one added here must be added to the
    /// page.
    fn demo_phase_names() -> [&'static str; 4] {
        [
            crate::demo::DemoPhase::Starting.as_str(),
            crate::demo::DemoPhase::Live.as_str(),
            crate::demo::DemoPhase::Stopped.as_str(),
            crate::demo::DemoPhase::Failed.as_str(),
        ]
    }

    #[test]
    fn every_demo_phase_the_page_can_be_shown_is_one_it_knows_the_word_for() {
        let page = ui::PAGE;
        for phase in demo_phase_names() {
            assert!(
                page.contains(phase),
                "the page has no rendering for the demo {phase:?} phase"
            );
        }
    }

    #[test]
    fn a_watch_state_becomes_a_snapshot_link_only_once_the_file_exists() {
        let dir = std::env::temp_dir().join(format!(
            "lunalux-bench-server-watch-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("bench-watchtest")).unwrap();
        let results = ResultsStore::new(dir.clone());

        let state = crate::watch::WatchState {
            channel: "SDI 1".into(),
            channels: vec!["SDI 1".into()],
            phase: WatchPhase::Stopped,
            message: "Stopped watching.".into(),
            advice: None,
            started_unix_ms: 0,
            run_id: Some("bench-watchtest".into()),
        };
        let json = watch_json(std::slice::from_ref(&state), &results);
        assert_eq!(json["channels"][0]["snapshot_url"], Value::Null);

        std::fs::write(dir.join("bench-watchtest").join("snapshot.png"), b"x").unwrap();
        let json = watch_json(std::slice::from_ref(&state), &results);
        assert_eq!(
            json["channels"][0]["snapshot_url"],
            "api/history/snapshot?id=bench-watchtest"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_page_is_self_contained() {
        // Same rule as our artifacts: no CDN, no external assets. A bench
        // that has no route to the internet must still render the page.
        let page = ui::PAGE;
        for forbidden in [
            "src=\"http",
            "href=\"http",
            "@import",
            "<script src",
            "<link rel=\"stylesheet\"",
            "cdn.",
            "googleapis",
        ] {
            assert!(
                !page.contains(forbidden),
                "the page reaches outside itself: {forbidden:?}"
            );
        }
    }
}
