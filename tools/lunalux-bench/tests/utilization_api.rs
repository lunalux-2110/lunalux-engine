//! TOOL-06, end to end: the real sampler reading this machine's real
//! counters, published by a real Bench server on both routes that promise
//! it — the automation API and the node service — and the two agree.
//!
//! Nothing here goes near the network: the App is built without NMOS or
//! PTP, and the page binds loopback on a port of its own.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_config::Config;

mod support;
use support::serve_for_test;

fn get(page: &str, path: &str) -> (u16, Value) {
    let address = page.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).expect("the page is listening");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("the request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("an answer");
    let status: u16 = answer
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line");
    let body = answer.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

#[test]
fn both_routes_serve_this_machines_measured_utilization() {
    let dir =
        std::env::temp_dir().join(format!("lunalux-bench-utilization-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp directory");
    let mut config = Config::default();
    config.bench.results = dir.join("results");
    let app = App::new(config, dir.join("config.toml"));
    let page = serve_for_test(&app);

    // Before the sampler has two readings there is nothing to say, and
    // the page is told so rather than handed zeros.
    let (status, body) = get(&page, "/api/v1/utilization");
    assert_eq!(status, 503, "{body}");
    assert!(body["error"].as_str().is_some());

    lunalux_bench::utilization::spawn(Arc::clone(&app));
    let deadline = Instant::now() + Duration::from_secs(10);
    let document = loop {
        let (status, body) = get(&page, "/api/v1/utilization");
        if status == 200 {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "no measurement after ten seconds"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!("{}", serde_json::to_string_pretty(&document).unwrap());

    assert!(document["interval_ms"].as_u64().unwrap() >= 900);
    assert_eq!(document["hot_above"], 0.9);
    assert!(document["cpu"]["cores"].as_u64().unwrap() >= 1);
    let cpu = document["cpu"]["fraction"].as_f64().expect("a CPU figure");
    assert!((0.0..=1.0).contains(&cpu), "{cpu}");
    assert!(document["memory"]["total_bytes"].as_u64().unwrap() > 0);
    assert!(document["nics"].is_array());
    for nic in document["nics"].as_array().unwrap() {
        assert!(nic["rx_bps"].as_f64().unwrap() >= 0.0);
        assert!(nic["tx_bps"].as_f64().unwrap() >= 0.0);
    }
    // This test binary is not a LunaLux process, and whatever it is doing
    // it is not LunaLux's share of the machine.
    assert!(document["lunalux"]["sessions"]
        .as_array()
        .unwrap()
        .is_empty());

    // The node service serves the same document: one measurement, two
    // doors (a later one may have replaced it, so compare its shape).
    let (status, node) = get(&page, "/node-service/v1/utilization");
    assert_eq!(status, 200, "{node}");
    for key in [
        "host",
        "cpu",
        "memory",
        "gpus",
        "nics",
        "lunalux",
        "processes",
        "hot",
    ] {
        assert!(
            node.get(key).is_some(),
            "the node service's document has no {key}"
        );
    }
}
