//! The node half of the C ABI, driven the way a C consumer drives it.
//!
//! A real node, a real service, a real socket, and every call made through
//! raw pointers and return codes — because a test that used the Rust client
//! directly would not be testing the boundary, which is the whole of what
//! this crate is.
//!
//! What is proven here is the landmine list O-02 established for the
//! receiver half, applied to this one: **nulls are refused rather than
//! dereferenced, a double release is a no-op rather than a double free, and
//! an attachment that has expired is recovered from rather than
//! crashed on.** Plus the two facts the plugin's behaviour rests on: a
//! rename keeps the UUID, and an attach to a machine with no node service
//! is a sentence rather than an error.

use std::ffi::{c_char, CStr, CString};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_ffi::*;
use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::Service;

/// A machine with a node service on it: the node, the service, and a
/// loopback server in front of both.
struct Machine {
    port: u16,
    service: Arc<Service>,
}

/// What the test node is called — the machine every app's label leads
/// with (N-28).
const MACHINE: &str = "the-brain";

/// What a controller calls an app's `label` on this machine.
fn named(label: &str) -> String {
    format!("{MACHINE} · {label}")
}

impl Machine {
    fn start() -> Machine {
        Machine::with_service(Service::new)
    }

    fn with_service(make: impl FnOnce(Arc<Node>) -> Service) -> Machine {
        let node = Arc::new(Node::new(
            NodeConfig {
                label: MACHINE.into(),
                ..NodeConfig::default()
            },
            Identity::in_memory(),
        ));
        let service = Arc::new(make(node));
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").expect("a free port"));
        let port = listener.local_addr().unwrap().port();
        for _ in 0..6 {
            let listener = Arc::clone(&listener);
            let service = Arc::clone(&service);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    answer(&service, stream);
                }
            });
        }
        Machine { port, service }
    }

    /// This machine's receivers, as a controller reading IS-04 sees them:
    /// label and id.
    fn advertised(&self) -> Vec<(String, String)> {
        self.listed("receivers")
    }

    /// The same for its senders.
    fn advertised_senders(&self) -> Vec<(String, String)> {
        self.listed("senders")
    }

    fn listed(&self, kind: &str) -> Vec<(String, String)> {
        let body = self
            .service
            .node()
            .read(&format!("/x-nmos/node/v1.3/{kind}"))
            .body;
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .map(|receiver| {
                (
                    receiver["label"].as_str().unwrap_or_default().to_string(),
                    receiver["id"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    fn id_of(&self, label: &str) -> Option<String> {
        self.advertised()
            .into_iter()
            .find(|(advertised, _)| *advertised == named(label))
            .map(|(_, id)| id)
    }

    fn sender_id_of(&self, label: &str) -> Option<String> {
        self.advertised_senders()
            .into_iter()
            .find(|(name, _)| *name == named(label))
            .map(|(_, id)| id)
    }
}

fn answer(service: &Arc<Service>, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
            Err(_) => return,
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if raw.len() >= split + 4 + length {
            break (
                head,
                String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string(),
            );
        }
    };
    let mut start = head.lines().next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let answer = service.respond(&method, &path, Some(&body));
    let payload = answer.body.to_string();
    let response = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: \
         {}\r\n\r\n{payload}",
        answer.status,
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("waited five seconds for {what}");
}

fn text(value: *const c_char) -> String {
    if value.is_null() {
        return String::new();
    }
    // SAFETY: every pointer this is called on is one the ABI documents as a
    // NUL-terminated string valid until its release.
    unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned()
}

fn last_error() -> String {
    text(lunalux_last_error())
}

fn empty_change() -> LlNodeChange {
    LlNodeChange {
        key: ptr::null(),
        label: ptr::null(),
        receiving: 0,
        transmitting: 0,
        sdp: ptr::null(),
        group: ptr::null(),
        port: 0,
        token: ptr::null_mut(),
    }
}

/// The plugin's own two calls, as C makes them.
fn attach(port: u16) -> *mut LlNode {
    let app = CString::new("lunalux-obs").unwrap();
    let instance = CString::new("1").unwrap();
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let node = unsafe { lunalux_node_attach(app.as_ptr(), instance.as_ptr(), port) };
    assert!(!node.is_null(), "attach: {}", last_error());
    node
}

fn register(node: *mut LlNode, key: &str, label: &str) -> i32 {
    let key = CString::new(key).unwrap();
    let label = CString::new(label).unwrap();
    // SAFETY: a live handle and NUL-terminated strings that outlive the
    // call; `description` and `interface` are documented as nullable.
    unsafe {
        lunalux_node_register_receiver(node, key.as_ptr(), label.as_ptr(), ptr::null(), ptr::null())
    }
}

const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=LunaLux pattern\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.1/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

/// The whole plugin lifecycle through the C door: attach, register, be
/// advertised, be renamed, be routed to, and go away.
#[test]
fn a_source_registers_renames_and_is_routed_to_through_the_c_abi() {
    let machine = Machine::start();
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);

    until("the source to reach the node", || {
        machine.id_of("Camera 4").is_some()
    });
    let first = machine.id_of("Camera 4").expect("registered");

    // The operator renames it in OBS. Same key, new label.
    assert_eq!(register(node, "3f2a", "Camera 4 — wide"), LL_OK);
    until("the rename to reach the node", || {
        machine.id_of("Camera 4 — wide").is_some()
    });
    assert_eq!(
        machine.id_of("Camera 4 — wide").as_deref(),
        Some(first.as_str()),
        "a rename must not change what a controller has routed to"
    );

    // A controller routes a stream to it.
    let answer = machine.service.node().respond(
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/receivers/{first}/staged"),
        Some(
            &serde_json::json!({
                "master_enable": true,
                "transport_file": { "type": "application/sdp", "data": SDP },
                "activation": { "mode": "activate_immediate" },
            })
            .to_string(),
        ),
    );
    assert_eq!(answer.response.status, 200, "{}", answer.response.body);
    for change in &answer.changes {
        machine.service.claim_receiver_change(change);
    }

    let key = CString::new("3f2a").unwrap();
    let mut change = empty_change();
    until("the activation to cross the C ABI", || {
        // SAFETY: a live handle, a NUL-terminated key, and writable storage
        // for one change — which is released on every path below.
        let code = unsafe { lunalux_node_take_change(node, key.as_ptr(), &mut change) };
        if code == LL_OK && change.receiving != 0 {
            return true;
        }
        if code == LL_OK {
            // SAFETY: filled by the call above, released exactly once.
            unsafe { lunalux_node_change_release(&mut change) };
        }
        false
    });

    assert_eq!(
        text(change.key),
        "3f2a",
        "the app's own key, not the node's"
    );
    assert_eq!(text(change.label), "Camera 4 — wide");
    assert_eq!(text(change.sdp), SDP);
    assert_eq!(text(change.group), "239.21.10.1");
    assert_eq!(change.port, 5004);
    // SAFETY: filled above, released exactly once.
    unsafe { lunalux_node_change_release(&mut change) };

    // The source is destroyed: off the node, identity kept.
    let key_ptr = key.as_ptr();
    // SAFETY: a live handle and a NUL-terminated key.
    assert_eq!(unsafe { lunalux_node_remove(node, key_ptr) }, LL_OK);
    until("the resource to leave the node", || {
        machine.advertised().is_empty()
    });

    // Registered again and put away rather than deleted — a scene
    // collection closed — it leaves the node the same way.
    assert_eq!(register(node, "3f2a", "Camera 4 — wide"), LL_OK);
    until("the resource to come back", || {
        !machine.advertised().is_empty()
    });
    // SAFETY: a live handle and a NUL-terminated key.
    assert_eq!(unsafe { lunalux_node_leave(node, key_ptr) }, LL_OK);
    until("the resource to leave the node again", || {
        machine.advertised().is_empty()
    });

    // SAFETY: the handle from `attach`, detached exactly once.
    unsafe { lunalux_node_detach(node) };
}

/// Nulls are refused with a named argument, never dereferenced — and every
/// free is a no-op on null, so a C consumer's cleanup path runs whether or
/// not the thing was ever created.
/// OBS-10: a source with a PyroWave decoder says so through the C ABI, and
/// a controller reading IS-04 sees it in the receiver's `caps`.
#[test]
fn a_source_says_what_it_can_decode_through_the_c_abi() {
    let machine = Machine::start();
    let node = attach(machine.port);
    let key = CString::new("5b1c").unwrap();
    let label = CString::new("Camera 5").unwrap();
    let types = CString::new("video/raw, video/pyrowave").unwrap();
    // SAFETY: a live handle and NUL-terminated strings.
    let code = unsafe {
        lunalux_node_register_receiver_accepting(
            node,
            key.as_ptr(),
            label.as_ptr(),
            ptr::null(),
            ptr::null(),
            types.as_ptr(),
        )
    };
    assert_eq!(code, LL_OK, "{}", last_error());
    until("the source to reach the node", || {
        machine.id_of("Camera 5").is_some()
    });
    let body = machine
        .service
        .node()
        .read("/x-nmos/node/v1.3/receivers")
        .body;
    let receivers: Value = serde_json::from_str(&body).expect("IS-04 JSON");
    let camera = receivers
        .as_array()
        .expect("a list")
        .iter()
        .find(|r| r["label"] == named("Camera 5"))
        .expect("advertised");
    assert_eq!(
        camera["caps"]["media_types"],
        serde_json::json!(["video/raw", "video/pyrowave"])
    );
    // SAFETY: detached once.
    unsafe { lunalux_node_detach(node) };
}

#[test]
fn null_arguments_are_refused_not_dereferenced() {
    let key = CString::new("3f2a").unwrap();
    let mut change = empty_change();

    // SAFETY: every call below passes a null where the ABI documents null
    // as refusable, which is precisely what is being tested.
    unsafe {
        assert_eq!(
            lunalux_node_register_receiver(
                ptr::null(),
                key.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null()
            ),
            LL_ERR_NULL_ARG
        );
        assert!(last_error().contains("node"), "{}", last_error());

        assert_eq!(
            lunalux_node_remove(ptr::null(), key.as_ptr()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_node_leave(ptr::null(), key.as_ptr()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_node_receiver_closed(ptr::null(), key.as_ptr()),
            LL_ERR_NULL_ARG
        );
        assert_eq!(
            lunalux_node_take_change(ptr::null(), key.as_ptr(), &mut change),
            LL_ERR_NULL_ARG
        );
        assert!(change.token.is_null(), "a refused take must clear `out`");
        assert_eq!(
            lunalux_node_take_change(ptr::null(), key.as_ptr(), ptr::null_mut()),
            LL_ERR_NULL_ARG
        );
        assert!(lunalux_node_presence(ptr::null(), ptr::null_mut()).is_null());

        // A null key is refused by name rather than registering something
        // nameless on this machine's node.
        let machine = Machine::start();
        let node = attach(machine.port);
        assert_eq!(
            lunalux_node_register_receiver(
                node,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null()
            ),
            LL_ERR_NULL_ARG
        );
        assert!(last_error().contains("key"), "{}", last_error());
        assert_eq!(lunalux_node_leave(node, ptr::null()), LL_ERR_NULL_ARG);

        lunalux_node_change_release(ptr::null_mut());
        lunalux_node_detach(ptr::null_mut());
        lunalux_node_detach(node);
    }
}

/// Releasing a change twice is a no-op, not a double free — the obvious C
/// mistake, and the one that would be a silent heap corruption rather than
/// a visible failure.
#[test]
fn releasing_a_change_twice_is_a_no_op() {
    let machine = Machine::start();
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);

    let key = CString::new("3f2a").unwrap();
    let mut change = empty_change();
    until("an activation to collect", || {
        // SAFETY: a live handle, a NUL-terminated key, writable storage.
        unsafe { lunalux_node_take_change(node, key.as_ptr(), &mut change) == LL_OK }
    });
    assert!(!change.token.is_null());

    // SAFETY: filled above; the second release sees the cleared token and
    // returns, which is the behaviour being pinned.
    unsafe {
        lunalux_node_change_release(&mut change);
        assert!(change.token.is_null(), "release clears the token");
        assert!(change.key.is_null(), "and every pointer with it");
        lunalux_node_change_release(&mut change);
        lunalux_node_change_release(&mut change);
        lunalux_node_detach(node);
    }
}

/// An attachment that expired under a running app — a host that restarted,
/// a lease missed while the machine was asleep — is recovered from without
/// the app being told and without anything crashing.
///
/// ADR 0022's lease, from the client's side: the app re-attaches,
/// re-registers everything it has, and the node gives back the identities
/// it kept.
#[test]
fn an_expired_attachment_is_recovered_from_not_crashed_on() {
    let machine = Machine::with_service(|node| {
        Service::with_timing(node, Duration::from_millis(0), Duration::from_millis(50))
    });
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);
    until("the source to reach the node", || {
        machine.id_of("Camera 4").is_some()
    });
    let before = machine.id_of("Camera 4").expect("registered");

    // Every attachment on this service is already overdue; this is the
    // host's timer finding one that has stopped renewing.
    assert!(!machine.service.sweep().is_empty());

    until("the app to put itself back", || {
        machine.id_of("Camera 4").is_some()
    });
    assert_eq!(
        machine.id_of("Camera 4").as_deref(),
        Some(before.as_str()),
        "the resource that came back is the one that went"
    );

    // The calls a plugin keeps making across all of that are still answered
    // with codes rather than crashes.
    let key = CString::new("3f2a").unwrap();
    let mut change = empty_change();
    // SAFETY: a live handle, a NUL-terminated key, writable storage; any
    // change taken is released immediately.
    unsafe {
        assert!(matches!(
            lunalux_node_take_change(node, key.as_ptr(), &mut change),
            LL_OK | LL_AGAIN
        ));
        lunalux_node_change_release(&mut change);
        assert_eq!(lunalux_node_receiver_closed(node, key.as_ptr()), LL_OK);
        lunalux_node_detach(node);
    }
}

/// N-01 §6 through the C door: on a machine with no node service, attaching
/// succeeds, everything answers, nothing blocks, and the sentence says
/// plainly that there is no NMOS presence and that the manual path still
/// works.
#[test]
fn with_no_service_the_abi_still_answers_and_says_so() {
    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };

    let started = Instant::now();
    let node = attach(free);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);

    let key = CString::new("3f2a").unwrap();
    let mut change = empty_change();
    let mut attached = -1;
    // SAFETY: a live handle, NUL-terminated key, writable out-params.
    let note = unsafe {
        assert_eq!(
            lunalux_node_take_change(node, key.as_ptr(), &mut change),
            LL_AGAIN
        );
        assert_eq!(lunalux_node_receiver_closed(node, key.as_ptr()), LL_OK);
        let note = lunalux_node_presence(node, &mut attached);
        assert!(!note.is_null());
        let owned = text(note);
        lunalux_string_free(note);
        owned
    };
    // SAFETY: the handle from `attach`, detached exactly once.
    unsafe { lunalux_node_detach(node) };
    let spent = started.elapsed();

    assert_eq!(attached, 0, "there is no node on this machine to be on");
    assert!(note.contains("not available"), "{note}");
    assert!(note.contains("LunaLux"), "{note}");
    assert!(
        !note.contains("Bench"),
        "R-41: no Bench in what the operator reads: {note}"
    );
    assert!(
        note.contains("works either way"),
        "the manual path is first-class and the panel has to say so: {note}"
    );
    assert!(
        spent < Duration::from_secs(3),
        "a plugin must never wait on a service that is not there: {spent:?}"
    );
}

/// And with one, the sentence says the other thing — including what this
/// machine is called on the network, which is what an operator matches
/// against their controller's list.
#[test]
fn with_a_service_the_sentence_names_the_node() {
    let machine = Machine::start();
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);
    until("the source to reach the node", || {
        machine.id_of("Camera 4").is_some()
    });

    let mut attached = -1;
    // SAFETY: a live handle and writable storage for one `int32_t`.
    let note = unsafe {
        let note = lunalux_node_presence(node, &mut attached);
        let owned = text(note);
        lunalux_string_free(note);
        lunalux_node_detach(node);
        owned
    };
    assert_eq!(attached, 1, "{note}");
    assert!(note.contains("registered"), "{note}");
    assert!(note.contains(MACHINE), "the node's own label: {note}");
}

/// The sender half of the same lifecycle, which is what the OBS *output*
/// does: register what this machine would send, be advertised as routable
/// before a packet exists, be started by a controller, and say honestly
/// whether it reached the wire.
///
/// The standing-sender shape (ADR 0022, `SenderRegistration::controllable`).
/// The point of testing it here rather than only in `lunalux-node-service`
/// is the door: an app registers a sender by handing C strings across the
/// wall, and reads the activation back out of an [`LlNodeChange`] whose
/// `transmitting` — not `receiving` — is the field that means anything.
#[test]
fn a_sender_registers_and_a_controller_starts_it_through_the_c_abi() {
    let machine = Machine::start();
    let node = attach(machine.port);

    let key = CString::new("program").unwrap();
    let label = CString::new("OBS Program").unwrap();
    let description = CString::new("What OBS is showing on this machine").unwrap();
    let sdp = CString::new(SDP).unwrap();
    // SAFETY: a live handle and NUL-terminated strings that outlive the
    // call; `interface` is documented as nullable.
    let code = unsafe {
        lunalux_node_register_sender(
            node,
            key.as_ptr(),
            label.as_ptr(),
            description.as_ptr(),
            sdp.as_ptr(),
            ptr::null(),
            1,
        )
    };
    assert_eq!(code, LL_OK, "register_sender: {}", last_error());

    until("the sender to reach the node", || {
        machine.sender_id_of("OBS Program").is_some()
    });
    let id = machine.sender_id_of("OBS Program").expect("registered");
    assert!(
        machine.advertised().is_empty(),
        "a sender must not appear among this machine's receivers"
    );

    // A controller enables it. There is no transport file to send: a sender
    // is described by the one its app registered.
    let answer = machine.service.node().respond(
        "PATCH",
        &format!("/x-nmos/connection/v1.1/single/senders/{id}/staged"),
        Some(
            &serde_json::json!({
                "master_enable": true,
                "activation": { "mode": "activate_immediate" },
            })
            .to_string(),
        ),
    );
    assert_eq!(answer.response.status, 200, "{}", answer.response.body);
    for change in &answer.sender_changes {
        machine.service.claim_sender_change(change);
    }

    let mut change = empty_change();
    until("the activation to cross the C ABI", || {
        // SAFETY: a live handle, a NUL-terminated key, and writable storage
        // for one change — released on every path below.
        let code = unsafe { lunalux_node_take_sender_change(node, key.as_ptr(), &mut change) };
        if code == LL_OK && change.transmitting != 0 {
            return true;
        }
        if code == LL_OK {
            // SAFETY: filled by the call above, released exactly once.
            unsafe { lunalux_node_change_release(&mut change) };
        }
        false
    });
    assert_eq!(text(change.key), "program", "the app's own key");
    assert_eq!(text(change.label), "OBS Program");
    assert_eq!(change.receiving, 0, "a sender's change is not a receiver's");
    assert_eq!(text(change.group), "239.21.10.1");
    assert_eq!(change.port, 5004);
    assert!(
        change.sdp.is_null(),
        "a sender carries the description it registered, not one sent to it"
    );
    // SAFETY: filled above, released exactly once.
    unsafe { lunalux_node_change_release(&mut change) };

    // The app started sending and says so, which is what stops the node
    // claiming a stream nobody is emitting.
    // SAFETY: a live handle and a NUL-terminated key.
    assert_eq!(
        unsafe { lunalux_node_sender_transmitting(node, key.as_ptr(), 1) },
        LL_OK
    );
    until("the node to be told it is on the wire", || {
        machine
            .service
            .node()
            .sender_states()
            .iter()
            .any(|state| state.transmitting)
    });

    // Destroying the output takes it off the node, identity kept.
    // SAFETY: a live handle and a NUL-terminated key.
    assert_eq!(unsafe { lunalux_node_remove(node, key.as_ptr()) }, LL_OK);
    until("the sender to leave the node", || {
        machine.advertised_senders().is_empty()
    });

    // SAFETY: the handle from `attach`, detached exactly once.
    unsafe { lunalux_node_detach(node) };
}

/// OBS-12: the three versions a panel shows, as C reads them. The engine's
/// own is a `git describe` string that is never null and never empty; the
/// host's is what the attach reply said, null when there is no attachment
/// — and the port is written either way, so the panel can say where it
/// looked.
#[test]
fn a_host_can_say_which_engine_and_which_bench() {
    let engine = text(lunalux_version());
    // A `git describe` string, as Bench's `/api/v1/status` says it — or, in a
    // tree with no git (a source tarball, or `scripts/linux-gate.sh`, which
    // does not copy `.git`), the crate version `lunalux-log` falls back to.
    assert!(
        engine.starts_with('v') || engine == env!("CARGO_PKG_VERSION"),
        "a `git describe` string or the no-git fallback: {engine:?}"
    );
    assert_eq!(engine, lunalux_log::BUILD, "the same string Bench bakes");
    assert_eq!(
        lunalux_version(),
        lunalux_version(),
        "one string for the library's life, not a new one per call"
    );

    let machine = Machine::with_service(|node| {
        let service = Service::new(node);
        service.set_host_version("v0.3.0-144-gd6fddb4");
        service
    });
    let node = attach(machine.port);
    let mut attached = 0;
    until("the plugin to attach", || {
        // SAFETY: a live handle and a writable out-param.
        let note = unsafe { lunalux_node_presence(node, &mut attached) };
        // SAFETY: the string that call returned, freed once.
        unsafe { lunalux_string_free(note) };
        attached == 1
    });
    let mut port = 0u16;
    // SAFETY: a live handle and a writable out-param.
    let version = unsafe { lunalux_node_host_version(node, &mut port) };
    assert_eq!(text(version), "v0.3.0-144-gd6fddb4");
    assert_eq!(port, machine.port);
    // SAFETY: the string that call returned, freed once; the handle from
    // `attach`, detached once.
    unsafe {
        lunalux_string_free(version);
        lunalux_node_detach(node);
    }

    let free = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };
    let node = attach(free);
    let mut port = 0u16;
    // SAFETY: as above.
    unsafe {
        assert!(lunalux_node_host_version(node, &mut port).is_null());
        assert_eq!(port, free);
        assert!(lunalux_node_host_version(ptr::null(), ptr::null_mut()).is_null());
        lunalux_node_detach(node);
    }
}

/// N-18 through the C door: a plain attach tells the node this library's
/// build as the app's; `lunalux_node_attach_as` tells the plugin's own,
/// and the library's beside it either way.
#[test]
fn a_host_says_which_build_it_is() {
    let machine = Machine::start();
    let plain = attach(machine.port);
    let app = CString::new("lunalux-obs").unwrap();
    let instance = CString::new("2").unwrap();
    let version = CString::new("v0.3.1-12-gabc1234").unwrap();
    // SAFETY: all three strings are NUL-terminated and outlive the call.
    let plugin = unsafe {
        lunalux_node_attach_as(
            app.as_ptr(),
            instance.as_ptr(),
            version.as_ptr(),
            machine.port,
        )
    };
    assert!(!plugin.is_null(), "attach_as: {}", last_error());
    until("both to attach", || {
        machine.service.attachments().len() == 2
    });

    let mut builds: Vec<_> = machine
        .service
        .attachments()
        .into_iter()
        .map(|a| (a.instance, a.version, a.library))
        .collect();
    builds.sort();
    let library = Some(lunalux_log::BUILD.to_string());
    assert_eq!(
        builds,
        vec![
            ("1".to_string(), library.clone(), library.clone()),
            (
                "2".to_string(),
                Some("v0.3.1-12-gabc1234".to_string()),
                library
            ),
        ]
    );
    // SAFETY: the handles from the two attaches, each detached once.
    unsafe {
        lunalux_node_detach(plain);
        lunalux_node_detach(plugin);
    }
}

/// N-13 through the C door: a source reports what it is getting on every
/// tick, the client carries it to the machine's node service, and a source
/// showing nothing (a null receiver) is filed as receiving nothing — no
/// signal, by its own account. Nulls where a handle or key must be are
/// refused, as everywhere else.
#[test]
fn a_source_reports_what_it_gets_through_the_c_abi() {
    let machine = Machine::start();
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a", "Camera 4"), LL_OK);
    until("the source to reach the node", || {
        machine.id_of("Camera 4").is_some()
    });

    let key = CString::new("3f2a").unwrap();
    // SAFETY: a live handle, a NUL-terminated key, and a null receiver,
    // which the function documents as "showing nothing".
    let reported = unsafe { lunalux_node_receiver_report(node, key.as_ptr(), ptr::null()) };
    assert_eq!(reported, LL_OK, "{}", last_error());
    until("the report to reach the node service", || {
        machine
            .service
            .receiver_report("lunalux-obs:3f2a")
            .is_some()
    });
    let report = machine
        .service
        .receiver_report("lunalux-obs:3f2a")
        .expect("filed");
    assert!(!report.is_listening());
    assert_eq!(report.signal(), Some(false));

    // SAFETY: each call passes a null where the contract forbids one, which
    // is what is being tested; nothing is dereferenced.
    unsafe {
        assert_ne!(
            lunalux_node_receiver_report(ptr::null(), key.as_ptr(), ptr::null()),
            LL_OK
        );
        assert_ne!(
            lunalux_node_receiver_report(node, ptr::null(), ptr::null()),
            LL_OK
        );
        lunalux_node_detach(node);
    }
}

/// N-14: an audio receiver reports the same way a video one does, through
/// its own entry point — a null handle means "showing nothing", exactly as
/// [`lunalux_node_receiver_report`] treats a null video receiver, and it is
/// the same key an OBS source's `<uuid>-audio` receiver reports under.
#[test]
fn an_audio_source_reports_what_it_gets_through_the_c_abi() {
    let machine = Machine::start();
    let node = attach(machine.port);
    assert_eq!(register(node, "3f2a-audio", "Camera 4/Audio"), LL_OK);
    until("the source to reach the node", || {
        machine.id_of("Camera 4/Audio").is_some()
    });

    let key = CString::new("3f2a-audio").unwrap();
    // SAFETY: a live handle, a NUL-terminated key, and a null receiver,
    // which the function documents as "showing nothing".
    let reported = unsafe { lunalux_node_receiver_report_audio(node, key.as_ptr(), ptr::null()) };
    assert_eq!(reported, LL_OK, "{}", last_error());
    until("the report to reach the node service", || {
        machine
            .service
            .receiver_report("lunalux-obs:3f2a-audio")
            .is_some()
    });
    let report = machine
        .service
        .receiver_report("lunalux-obs:3f2a-audio")
        .expect("filed");
    assert!(!report.is_listening());
    assert_eq!(report.signal(), Some(false));

    // SAFETY: each call passes a null where the contract forbids one, which
    // is what is being tested; nothing is dereferenced.
    unsafe {
        assert_ne!(
            lunalux_node_receiver_report_audio(ptr::null(), key.as_ptr(), ptr::null()),
            LL_OK
        );
        assert_ne!(
            lunalux_node_receiver_report_audio(node, ptr::null(), ptr::null()),
            LL_OK
        );
        lunalux_node_detach(node);
    }
}
