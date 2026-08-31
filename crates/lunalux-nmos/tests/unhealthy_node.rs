//! R-25: a node that answers badly is not a node that is absent.
//!
//! The unit tests in `health.rs` classify canned answers. These stand up
//! **real listeners on real sockets** and probe them the way the bench
//! does, because the case this task exists for is one where the fault was
//! in the socket layer's own reporting: a converter that accepted TCP and
//! answered `HTTP 500` was indistinguishable, to everything above the
//! transport, from a converter that had been unplugged.
//!
//! No hardware and no network: every node here is a `TcpListener` on
//! loopback, which is the whole point — the bench provides the real case
//! whenever the converter next misbehaves, and CI must not have to wait
//! for that.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use lunalux_nmos::health::{look, NodeCondition, NODE_API_ROOT};
use lunalux_nmos::TcpTransport;

/// Long enough that a loopback answer always beats it, short enough that
/// the one test which *wants* the deadline does not slow the suite down.
const PATIENCE: Duration = Duration::from_millis(300);

/// How a fake node treats a connection.
enum Behaviour {
    /// Read the request, write these bytes back.
    Answer(String),
    /// Accept, and say nothing until well past the client's deadline.
    Silence,
}

/// A pretend node on loopback that answers every request the same way.
struct FakeNode {
    port: u16,
    stop: Arc<AtomicBool>,
    /// How many connections it has served — what proves a probe is one
    /// request rather than three.
    connections: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl FakeNode {
    /// A node answering with this status and body. The `Content-Length` is
    /// computed rather than written by hand: a header that disagrees with
    /// its body is a *different* fault from the one under test, and one
    /// that would quietly turn every case here into "not a node".
    fn responding(status: u16, reason: &str, content_type: &str, body: &str) -> FakeNode {
        FakeNode::serving(Behaviour::Answer(format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )))
    }

    /// Accepts the connection and then says nothing at all — the box that
    /// is powered off behind something that drops rather than rejects, and
    /// the fault `TcpTransport`'s own docs record having seen on this
    /// bench.
    fn silent() -> FakeNode {
        FakeNode::serving(Behaviour::Silence)
    }

    fn serving(behaviour: Behaviour) -> FakeNode {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let thread = {
            let stop = Arc::clone(&stop);
            let connections = Arc::clone(&connections);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    // Checked *before* serving, so the knock that ends the
                    // accept loop is not mistaken for a probe.
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    connections.fetch_add(1, Ordering::Release);
                    match &behaviour {
                        Behaviour::Answer(response) => {
                            let mut seen = [0u8; 2048];
                            let _ = stream.read(&mut seen);
                            let _ = stream.write_all(response.as_bytes());
                        }
                        Behaviour::Silence => {
                            let mut seen = [0u8; 2048];
                            let _ = stream.read(&mut seen);
                            // Held open, deliberately unanswered: the
                            // client's read deadline is what has to end
                            // this, and that is the thing being tested.
                            std::thread::sleep(PATIENCE * 3);
                        }
                    }
                }
            })
        };
        FakeNode {
            port,
            stop,
            connections,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn look(&self) -> NodeCondition {
        look(
            &TcpTransport::new("127.0.0.1", self.port, PATIENCE),
            NODE_API_ROOT,
        )
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::Acquire)
    }
}

impl Drop for FakeNode {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // One knock to get the accept call to return, which it then
        // declines to serve.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The acceptance criterion, and the afternoon it was written for: a node
/// that returns 500 is reported as answering-but-broken, by name, with the
/// power-cycle suggestion.
#[test]
fn a_node_that_returns_500_is_answering_but_broken_and_says_so_by_name() {
    let node = FakeNode::responding(
        500,
        "Internal Server Error",
        "application/json",
        "{\"code\":500,\"error\":\"internal error\"}",
    );
    let condition = node.look();

    assert_eq!(
        condition.kind(),
        "service-failing",
        "a 500 from a live socket is not an unreachable device: {condition:?}"
    );
    assert!(!condition.is_answering());

    let said = condition.say(Some("IP-Video-Converter-3x3G"), &node.endpoint());
    assert!(
        said.contains("IP-Video-Converter-3x3G"),
        "the sentence must name the box: {said}"
    );
    assert!(
        said.contains(&node.endpoint()),
        "the sentence must name the address: {said}"
    );
    assert!(
        said.contains("answering"),
        "the sentence must say it is answering — that is what makes it different from a \
         box that has gone: {said}"
    );

    let advice = condition.what_to_do(Some("IP-Video-Converter-3x3G"), &node.endpoint());
    assert!(
        advice.contains("Power-cycle") && advice.contains("IP-Video-Converter-3x3G"),
        "the fix is a power cycle of a named box: {advice}"
    );

    // The status stays where a developer can find it and out of the
    // sentence the operator reads.
    assert!(condition.detail().contains("500"), "{}", condition.detail());

    // Bounded: a diagnosis is one request. The client's ordinary reads
    // retry three times, which against a sick box would be three timeouts
    // per poll instead of one.
    assert_eq!(node.connections(), 1, "a look must be a single request");
}

/// Nothing listening: a refusal means a machine is up to do the refusing,
/// which sends an operator to the software rather than to the cabling.
#[test]
fn nothing_listening_is_its_own_sentence() {
    // Port 1 on loopback: reserved, and nothing in CI binds it. The same
    // address `http.rs`'s own unreachable test uses.
    let condition = look(&TcpTransport::new("127.0.0.1", 1, PATIENCE), NODE_API_ROOT);

    assert_eq!(condition.kind(), "nothing-listening", "{condition:?}");
    let said = condition.say(Some("the converter"), "127.0.0.1:1");
    assert!(
        said.contains("nothing is listening on 127.0.0.1:1 any more"),
        "{said}"
    );
    let advice = condition.what_to_do(Some("the converter"), "127.0.0.1:1");
    assert!(
        advice.contains("power-cycle"),
        "a machine that refuses is a machine that is up: {advice}"
    );
}

/// A timeout: nothing came back at all, so the question is power and
/// cabling — a different question from any of the other three.
#[test]
fn a_box_that_never_answers_is_asked_about_its_power() {
    let node = FakeNode::silent();
    let condition = node.look();

    assert_eq!(
        condition.kind(),
        "not-answering",
        "accepting a connection and then saying nothing is a timeout, not a refusal: \
         {condition:?}"
    );
    let advice = condition.what_to_do(Some("the converter"), "10.0.0.2:8090");
    assert!(advice.contains("powered on"), "{advice}");
    assert!(advice.contains("cable"), "{advice}");
}

/// Something else took the port: it answers, and not like a node.
#[test]
fn something_else_on_the_port_is_named_as_something_else() {
    let node = FakeNode::responding(
        200,
        "OK",
        "text/html",
        "<!doctype html><title>Router</title>Log in",
    );
    let condition = node.look();

    assert_eq!(condition.kind(), "not-nmos", "{condition:?}");
    let said = condition.say(Some("the converter"), &node.endpoint());
    assert!(said.contains("Something is answering"), "{said}");
    assert!(
        condition
            .what_to_do(Some("the converter"), &node.endpoint())
            .contains("still the converter's address"),
        "an address that has moved is the thing to check"
    );
}

/// And the control: a node that answers its base path properly is simply
/// working, and nothing is reported about it at all.
#[test]
fn a_working_node_is_answering_and_has_nothing_to_report() {
    let node = FakeNode::responding(
        200,
        "OK",
        "application/json",
        "[\"v1.0/\",\"v1.1/\",\"v1.2/\",\"v1.3/\"]",
    );
    let condition = node.look();

    assert!(condition.is_answering(), "{condition:?}");
    assert_eq!(condition.kind(), "answering");
}

/// All four failures are four different things to read. A controller that
/// collapses any pair of them sends somebody to the wrong end of the room
/// — which is exactly what happened on 2026-08-31.
#[test]
fn the_four_failures_never_read_as_one_another() {
    let broken = FakeNode::responding(503, "Service Unavailable", "text/plain", "");
    let impostor = FakeNode::responding(200, "OK", "text/html", "hello");
    let silent = FakeNode::silent();

    let conditions = [
        broken.look(),
        impostor.look(),
        silent.look(),
        look(&TcpTransport::new("127.0.0.1", 1, PATIENCE), NODE_API_ROOT),
    ];

    let mut sentences: Vec<String> = conditions
        .iter()
        .map(|condition| condition.say(Some("the converter"), "10.0.0.2:8090"))
        .collect();
    sentences.sort();
    let before = sentences.len();
    sentences.dedup();
    assert_eq!(
        before,
        sentences.len(),
        "two failures read the same: {sentences:#?}"
    );

    let mut kinds: Vec<&str> = conditions.iter().map(NodeCondition::kind).collect();
    kinds.sort_unstable();
    kinds.dedup();
    assert_eq!(kinds.len(), 4, "{kinds:?}");
}
