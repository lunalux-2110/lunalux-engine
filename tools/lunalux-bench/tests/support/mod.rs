//! Shared plumbing for standing up `lunalux_bench::server::serve` inside a
//! test: the "spawn it, wait for it, hand back the base URL" step every
//! smoke test needs, written once instead of five times so the bind-error
//! handling and the retry it needs live in one place.
//!
//! R-14's second half: [`free_port`] binds `127.0.0.1:0`, reads the port,
//! and drops the listener — handing the port straight back to the OS — and
//! `serve` then binds that same port on a fresh thread. Between those two
//! steps, any other test in the suite can win the port; with
//! `--no-fail-fast --all-features` running the whole suite at once, that
//! window gets contested often enough to matter. [`serve_for_test`] retries
//! the pick-port-and-serve cycle a few times and surfaces a real bind
//! failure by name immediately, rather than leaving a caller to poll a dead
//! port until patience runs out and blame a timeout.
//!
//! Compiled once per test binary that declares `mod support;` (the standard
//! shape for code shared between Cargo integration tests): not every
//! consumer calls every helper here, so `dead_code` is allowed rather than
//! silenced per call site.
#![allow(dead_code)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_bench::app::App;

/// A port nothing is listening on, at the moment this returns — not a
/// guarantee it stays free, which is exactly the race [`serve_for_test`]
/// works around.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("read back the bound address")
        .port()
}

/// Polls `attempt` every 50 ms until it returns `Some` or `patience` runs
/// out.
pub fn wait_until<T>(patience: Duration, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    loop {
        if let Some(value) = attempt() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// How many times [`serve_for_test`] will pick a fresh port and try again
/// after a bind failure. The window between `free_port` releasing a port
/// and `serve` re-binding it is small — a second attempt almost always
/// wins — so this is generous rather than tuned.
const BIND_ATTEMPTS: usize = 5;

/// Per-attempt ceiling for the server to either report a bind failure or
/// start accepting connections. Brought down from the 30 s every one of
/// these call sites used before this module existed: a bind failure is now
/// reported immediately rather than silently waited out, so the per-attempt
/// wait only has to cover a slow thread getting scheduled on a loaded
/// runner, not also hide the failure this module fixes.
/// `BIND_ATTEMPTS` attempts at this ceiling still bounds the worst case
/// comfortably under the old single 30 s wait.
const READY_TIMEOUT: Duration = Duration::from_secs(8);

/// Starts `lunalux_bench::server::serve` for `app` on a freshly picked
/// port and returns its base URL once it is accepting connections.
///
/// Retries the whole pick-port-and-serve cycle on a bind failure, and
/// panics with the kernel's own message (`"cannot listen on ...: address
/// in use"`) if every attempt fails — never a bare "the server never came
/// up" that leaves a reader guessing between a slow thread and a lost race.
pub fn serve_for_test(app: &Arc<App>) -> String {
    let mut last_bind_error: Option<String> = None;
    for _ in 0..BIND_ATTEMPTS {
        let port = free_port();
        let app = Arc::clone(app);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            // `serve` blocks until told to stop; it returns early — and
            // only ever with `Err` — when the bind itself failed.
            if let Err(e) = lunalux_bench::server::serve(app, addr) {
                let _ = tx.send(e);
            }
        });

        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Ok(bind_error) = rx.try_recv() {
                last_bind_error = Some(bind_error);
                break;
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return format!("http://127.0.0.1:{port}");
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    match last_bind_error {
        Some(e) => panic!("the bench server could not bind after {BIND_ATTEMPTS} attempts: {e}"),
        None => panic!(
            "the bench server never came up after {BIND_ATTEMPTS} attempts of {READY_TIMEOUT:?} \
             each, with no bind error reported"
        ),
    }
}
