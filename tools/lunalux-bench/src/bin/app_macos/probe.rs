//! Deciding what to do about whatever is already on the bench's port —
//! nothing, a stale build, a live one, or something else entirely — before
//! this app ever binds a socket of its own.
//!
//! Kept free of AppKit and wrapped around nothing but `std::net`, so it can
//! be unit tested without a display — the same split `server.rs`'s route
//! handlers keep from `serve()`'s socket loop.

// The module (and its tests) compile on every platform for exactly the
// reason above, but the only *caller* of its public surface is
// `app_macos.rs`'s `mod macos`, which is `#[cfg(target_os = "macos")]`.
// Off Darwin that leaves this module's pub items genuinely unreferenced
// within the binary — not a bug, so don't let `-D warnings` treat it as
// one there (R-08: this broke the Linux CI leg with no code change of
// its own behind it, the same shape as the toolchain/lint issue).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

/// How long to wait for a reply before deciding nothing usable is there.
/// Loopback, so generous is still fast; a hung process on the port must
/// not make the operator wait long for the app to decide what to do about
/// it.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// What a fresh look at a port found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortState {
    /// Nothing was listening — free to bind and serve here.
    Free,
    /// A LunaLux of this exact build is already serving here.
    RunningSameBuild,
    /// A LunaLux is already serving here, but a different build —
    /// the M4-10 case this whole module exists to catch: silently sharing
    /// a port with a build days old would leave one of the two answering
    /// for the operator's tests without them knowing which. Carries the
    /// other build's own version string, for the message shown about it.
    RunningOtherBuild(String),
    /// Something is listening, but it did not answer like LunaLux —
    /// not ours to share or replace.
    OccupiedByOther,
}

/// Looks at `port` without changing anything lasting: binds and releases
/// immediately if it can (nothing was there), or asks whatever answered
/// what build it is.
///
/// The bind-then-release has an inherent TOCTOU gap — something else could
/// claim the port between this call returning `Free` and the caller's own
/// bind — but this is a single operator's own Mac talking to its own
/// loopback address, not a service race worth more machinery than that.
pub fn look(port: u16, my_version: &str) -> PortState {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            drop(listener);
            PortState::Free
        }
        Err(_) => match fetch_version(port) {
            Some(version) if version == my_version => PortState::RunningSameBuild,
            Some(version) => PortState::RunningOtherBuild(version),
            None => PortState::OccupiedByOther,
        },
    }
}

/// Finds a free port near `preferred`, for when the configured one turns
/// out to be held by something that is not a LunaLux at all.
///
/// Tries a small run of ports right after the preferred one first, so a
/// machine that always ends up one port over stays predictable across
/// restarts, then falls back to whatever the OS hands out rather than
/// give up.
pub fn pick_free_port(preferred: u16) -> u16 {
    for candidate in preferred.saturating_add(1)..=preferred.saturating_add(20) {
        if TcpListener::bind(("127.0.0.1", candidate)).is_ok() {
            return candidate;
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(preferred)
}

/// A bare-bones `GET /api/v1/status` over loopback, tolerant of anything
/// that isn't a well-formed LunaLux answer. No HTTP client dependency for
/// this: it is one fixed request to a fixed local API this same crate
/// owns, and `serve()` does not distinguish methods either.
///
/// An engine from before 0.4 (R-41) serves the page's routes only at
/// `/api/…`, so that is asked second: the build on the port may be the
/// older one this launch is about to offer to replace.
fn fetch_version(port: u16) -> Option<String> {
    ["/api/v1/status", "/api/status"]
        .into_iter()
        .find_map(|path| fetch_version_at(port, path))
}

fn fetch_version_at(port: u16, path: &str) -> Option<String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT)).ok()?;
    stream
        .write_all(format!("GET {path} HTTP/1.0\r\nConnection: close\r\n\r\n").as_bytes())
        .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    let (_, body) = answer.split_once("\r\n\r\n")?;
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value.get("version")?.as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunalux_ports::free_port;

    /// A stub that answers `/api/v1/status` the shape `server.rs` does, with
    /// whatever version string the test wants — enough to drive `look`
    /// without a real `App`.
    fn spawn_stub_status(version: &str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = format!(r#"{{"version":"{version}"}}"#);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        port
    }

    /// A listener that accepts and immediately closes, the shape of some
    /// unrelated localhost service that is not LunaLux.
    fn spawn_stub_garbage() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });
        port
    }

    #[test]
    fn nothing_listening_is_free_to_take() {
        // Port 0 asks the OS for a fresh ephemeral port at the moment
        // `look` binds it, rather than one this test picked and released
        // slightly earlier — the earlier gap let a parallel test's own
        // `bind(0)` race in and reclaim the same port before `look` ran.
        assert_eq!(look(0, "v1"), PortState::Free);
    }

    #[test]
    fn the_same_build_already_running_is_recognised() {
        let port = spawn_stub_status("abc123");
        assert_eq!(look(port, "abc123"), PortState::RunningSameBuild);
    }

    #[test]
    fn a_different_build_already_running_is_named_not_adopted() {
        let port = spawn_stub_status("old-4-days-ago");
        assert_eq!(
            look(port, "new-build"),
            PortState::RunningOtherBuild("old-4-days-ago".to_string())
        );
    }

    #[test]
    fn something_else_entirely_on_the_port_is_never_touched() {
        let port = spawn_stub_garbage();
        assert_eq!(look(port, "v1"), PortState::OccupiedByOther);
    }

    #[test]
    fn a_free_port_is_found_near_the_one_that_was_taken() {
        // Bind-and-hold gets a real, held port for `taken`. `found`,
        // though, comes back from `pick_free_port` already released — the
        // same bind-check-then-drop shape `look()`'s own doc comment
        // accepts as an inherent TOCTOU gap — so on a machine busy enough
        // for another parallel test to grab it in that instant, re-binding
        // it here can legitimately fail. Retry with a fresh pair rather
        // than fail the run on a race that has nothing to do with
        // `pick_free_port`'s own correctness, the same shape
        // `picking_avoids_a_whole_run_of_taken_ports` below already
        // tolerates.
        for _ in 0..5 {
            let held = TcpListener::bind("127.0.0.1:0").unwrap();
            let taken = held.local_addr().unwrap().port();
            let found = pick_free_port(taken);
            assert_ne!(found, taken, "must not hand back the port that is busy");
            if TcpListener::bind(("127.0.0.1", found)).is_ok() {
                return;
            }
        }
        panic!("pick_free_port kept returning ports that were already gone");
    }

    #[test]
    fn picking_avoids_a_whole_run_of_taken_ports() {
        // Other tests in this file are also grabbing ephemeral ports
        // concurrently, and the kernel's ephemeral counter can hand two
        // threads neighbouring numbers — so `base+1..=base+3` occasionally
        // collides with an unrelated test's own port rather than this
        // one's. Retrying with a fresh base on that (rare) collision keeps
        // the test about `pick_free_port`, not about test-suite scheduling.
        for _ in 0..5 {
            let base = free_port();
            let mut held = Vec::with_capacity(3);
            let mut all_bound = true;
            for offset in 1..=3u16 {
                match TcpListener::bind(("127.0.0.1", base + offset)) {
                    Ok(listener) => held.push(listener),
                    Err(_) => {
                        all_bound = false;
                        break;
                    }
                }
            }
            if !all_bound {
                continue;
            }
            let found = pick_free_port(base);
            assert!(found > base + 3, "picked a still-taken port: {found}");
            return;
        }
        panic!("could not occupy three free ports in a row after 5 attempts");
    }
}
