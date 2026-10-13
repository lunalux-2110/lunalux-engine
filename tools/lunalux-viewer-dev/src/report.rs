//! What a `viewer-dev` window tells LunaLux on loopback, and the one small
//! HTTP client it tells it with.
//!
//! A Watch window (`viewer-dev --sdp …`, which Bench's Watch panel opens)
//! reports what each of its streams has delivered every half second
//! (N-14), so its Utilization row is measured rather than estimated. The
//! same client asks a running LunaLux Viewer to come to the front when its
//! icon is clicked again (V-06).

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use lunalux_view::source::RunningSource;

/// How often a Watch window reports.
const REPORT_EVERY: Duration = Duration::from_millis(500);

/// How long one request may take. Loopback, a small JSON body, and a
/// server that answers from memory: a second is already a sick server.
const PATIENCE: Duration = Duration::from_secs(1);

/// One stream's running totals, spelled as LunaLux's `/api/v1/watch/report`
/// reads them: the node service's `Counters`, field for field.
///
/// A compressed stream's own counters where it has them — its frame count
/// is every frame delivered, damaged or not, where the shared snapshot's
/// mapping would count a damaged one twice.
pub fn counters(stream: &RunningSource) -> lunalux_node_service::Counters {
    match stream.coded_stats() {
        Some(coded) => lunalux_node_service::Counters {
            payload_bytes: coded.rx.bytes,
            packets: coded.rx.packets,
            frames: coded.frames_delivered,
            packets_lost: coded.packets_lost,
            frames_damaged: coded.frames_damaged,
            raster_mismatch: None,
            two_senders: coded.two_senders,
            picture: Some(picture(stream)),
        },
        None => {
            let stats = stream.stats();
            lunalux_node_service::Counters {
                payload_bytes: stats.rx.bytes,
                packets: stats.rx.packets,
                frames: stats.frames_completed + stats.frames_damaged,
                packets_lost: stats.packets_lost,
                frames_damaged: stats.frames_damaged,
                raster_mismatch: stats.raster_mismatch,
                two_senders: stats.two_senders,
                picture: Some(picture(stream)),
            }
        }
    }
}

/// TOOL-09: the screen's dropouts, as the render thread counted them.
fn picture(stream: &RunningSource) -> lunalux_node_service::Picture {
    let count = stream.picture().snapshot(std::time::Instant::now());
    lunalux_node_service::Picture {
        dropouts: count.dropouts,
        not_drawn: count.not_drawn,
        black_ms: count.black_ms,
        black_now: count.black_now,
    }
}

fn counters_json(stream: &RunningSource) -> Value {
    let c = counters(stream);
    json!({
        "payload_bytes": c.payload_bytes,
        "packets": c.packets,
        "frames": c.frames,
        "packets_lost": c.packets_lost,
        "frames_damaged": c.frames_damaged,
        "raster_mismatch": c
            .raster_mismatch
            .map(|(width, height)| json!({ "width": width, "height": height })),
        "two_senders": c
            .two_senders
            .map(|(first, other)| json!([first.to_string(), other.to_string()])),

        // TOOL-09: what the screen did with them.
        "picture": c.picture.map(|p| json!({
            "dropouts": p.dropouts,
            "not_drawn": p.not_drawn,
            "black_ms": p.black_ms,
            "black_now_ms": p.black_now.map(|d| d.as_millis() as u64),
        })),
    })
}

/// Reports every stream's counters to LunaLux on a half-second beat, for a
/// Watch window (N-14), keyed by each stream's own label (the SDP's session
/// name) — the channel name Bench's watch module gave it.
///
/// Best effort and silent, forever, on its own thread: a window run by
/// hand with no LunaLux behind it works exactly as it always has.
pub fn spawn_watch_reporter(port: u16, streams: Vec<Arc<RunningSource>>) {
    if streams.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("watch-report".into())
        .spawn(move || loop {
            let reports: Vec<Value> = streams
                .iter()
                .map(|stream| json!({ "key": stream.label(), "counters": counters_json(stream) }))
                .collect();
            let _ = request(
                port,
                "POST",
                "/api/v1/watch/report",
                &json!({ "reports": reports }).to_string(),
            );
            std::thread::sleep(REPORT_EVERY);
        })
        .expect("a thread for the watch report");
}

/// A JSON request to `127.0.0.1:port`, and the JSON that comes back —
/// whether the server said yes (2xx) or said why not (4xx). `Err` is
/// "nothing answered, or not with JSON".
///
/// Hand-rolled for the reason `lunalux-node-service`'s client is: one
/// request shape, to a server in this project, on loopback — nothing an
/// HTTP crate adds is wanted here.
pub fn request(port: u16, method: &str, path: &str, body: &str) -> Result<Value, String> {
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, PATIENCE)
        .map_err(|e| format!("nothing is answering on {address}: {e}"))?;
    stream
        .set_read_timeout(Some(PATIENCE * 10))
        .and_then(|()| stream.set_write_timeout(Some(PATIENCE)))
        .map_err(|e| format!("{address}: {e}"))?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("{address}: {e}"))?;
    let mut reply = String::new();
    stream
        .read_to_string(&mut reply)
        .map_err(|e| format!("{address}: {e}"))?;
    let (head, json) = reply
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{address} answered with something that is not HTTP"))?;
    if !head.starts_with("HTTP/1.1 2") && !head.starts_with("HTTP/1.1 4") {
        return Err(format!(
            "{address} answered {}",
            head.lines().next().unwrap_or("")
        ));
    }
    serde_json::from_str(json).map_err(|e| format!("{address} answered with bad JSON: {e}"))
}
