//! L-01's Bench acceptance, driven over the same HTTP surface the page
//! uses:
//!
//! > *Bench's toggle works without a restart and the file is reachable
//! > from the page (localhost only).*
//!
//! Both halves are here. The toggle is clicked while the server is already
//! running and the file appears; the download route hands back exactly the
//! bytes that are on the disk, with a filename a browser will save under.
//!
//! Nothing here reads the machine's own `config.toml`: `App` is handed an
//! explicit [`lunalux_config::Config`] whose results folder is inside this
//! test's temporary directory, so a developer's real logs are never
//! touched and rotation cannot reach them.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use lunalux_bench::app::App;
use lunalux_config::Config;
use serde_json::{json, Value};

mod support;
use support::serve_for_test;

/// A process has one run log in it, and these tests each open and close
/// one. Without this they would trip over each other's gate — and the one
/// that asserts "off leaves no folder behind" would fail because a
/// neighbour had just turned logging on.
static ONE_LOG_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serialised() -> MutexGuard<'static, ()> {
    let guard = ONE_LOG_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // A test that panicked left the gate open, and the next one would then
    // fail for its neighbour's reason rather than its own — which is how
    // one real failure here first showed up as three. Start from off.
    lunalux_log::stop();
    guard
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-logging-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn a_machine(results: &Path) -> Config {
    let mut config = Config::default();
    config.bench.results = results.to_path_buf();
    config
}

/// The whole response — status line, headers and body — because this
/// suite cares about the headers on the download route as much as the
/// bytes.
fn request(base: &str, path: &str, body: Option<&str>) -> String {
    let addr = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let request = match body {
        Some(body) => format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        None => format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

fn get(base: &str, path: &str) -> Value {
    let text = request(base, path, None);
    let (_, body) = text.split_once("\r\n\r\n").expect("a response body");
    serde_json::from_str(body).expect("JSON")
}

fn post(base: &str, path: &str, body: &Value) -> Value {
    let text = request(base, path, Some(&body.to_string()));
    let (_, body) = text.split_once("\r\n\r\n").expect("a response body");
    serde_json::from_str(body).expect("JSON")
}

#[test]
fn the_toggle_starts_and_finishes_a_file_without_restarting_anything() {
    let _guard = serialised();
    let results = temp_dir("toggle");
    let config_path = results.join("config.toml");
    let app = App::new(a_machine(&results), config_path.clone());
    let page = serve_for_test(&app);

    // Off is the shipped state, and the panel still names the folder — an
    // operator has to be able to go and find yesterday's file before
    // today's exists.
    let before = get(&page, "/api/v1/logging");
    assert_eq!(before["enabled"], json!(false));
    assert_eq!(before["current"], Value::Null);
    let folder = before["directory"].as_str().unwrap().to_string();
    assert!(folder.ends_with("logs/bench"), "{folder}");

    // One click. Nothing is restarted, and the answer says where the file
    // went in a sentence an operator can act on.
    let on = post(&page, "/api/v1/logging/set", &json!({ "on": true }));
    assert_eq!(on["enabled"], json!(true), "{on}");
    let path = PathBuf::from(on["current"].as_str().expect("a file"));
    assert!(path.exists(), "{} was not created", path.display());
    assert!(
        on["message"].as_str().unwrap().contains("Logging to"),
        "{on}"
    );

    // The header is already in it: a file handed over the moment after the
    // switch was clicked is still a file that says what machine it is from.
    let text = std::fs::read_to_string(&path).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["kind"], json!("header"));
    assert_eq!(first["tool"], json!("bench"));
    // And the resolved settings, not the file's raw text.
    assert_eq!(
        first["config"]["results"],
        json!(results.display().to_string())
    );
    assert!(first["interfaces"].is_object(), "{first}");

    // The choice is written down, so a later launch honours it.
    let saved = std::fs::read_to_string(&config_path).unwrap();
    assert!(saved.contains("logging = true"), "{saved}");

    // Off again finishes the file rather than abandoning it half-written.
    let off = post(&page, "/api/v1/logging/set", &json!({ "on": false }));
    assert_eq!(off["enabled"], json!(false), "{off}");
    let text = std::fs::read_to_string(&path).unwrap();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(last["kind"], json!("closed"), "the file was not finished");
    assert!(std::fs::read_to_string(&config_path)
        .unwrap()
        .contains("logging = false"));

    std::fs::remove_dir_all(&results).unwrap();
}

#[test]
fn clicking_it_on_twice_starts_a_second_file_rather_than_appending() {
    let _guard = serialised();
    // "One run = one file" has to survive a second click: a file that
    // spliced two logging periods together would not be a complete account
    // of either.
    let results = temp_dir("twice");
    let app = App::new(a_machine(&results), results.join("config.toml"));
    let page = serve_for_test(&app);

    let first = post(&page, "/api/v1/logging/set", &json!({ "on": true }));
    let first_path = PathBuf::from(first["current"].as_str().unwrap());
    let second = post(&page, "/api/v1/logging/set", &json!({ "on": true }));
    let second_path = PathBuf::from(second["current"].as_str().unwrap());

    assert_ne!(first_path, second_path);
    assert!(first_path.exists(), "the first file was taken away");
    let first_text = std::fs::read_to_string(&first_path).unwrap();
    assert!(
        first_text.lines().last().unwrap().contains("\"closed\""),
        "the first file was abandoned rather than finished: {first_text}"
    );

    post(&page, "/api/v1/logging/set", &json!({ "on": false }));
    std::fs::remove_dir_all(&results).unwrap();
}

#[test]
fn the_page_can_download_the_file_the_run_is_writing() {
    let _guard = serialised();
    let results = temp_dir("download");
    let app = App::new(a_machine(&results), results.join("config.toml"));
    let page = serve_for_test(&app);

    // With nothing logged, the route is a plain 404 rather than an empty
    // file that would read as a run with nothing in it.
    let missing = request(&page, "/api/v1/logging/download", None);
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");

    let on = post(&page, "/api/v1/logging/set", &json!({ "on": true }));
    let path = PathBuf::from(on["current"].as_str().unwrap());

    let response = request(&page, "/api/v1/logging/download", None);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    // A browser must save it, not render a megabyte of JSON into a tab,
    // and under the name the file has on this machine so two runs do not
    // arrive on somebody's desktop as `download` and `download (1)`.
    assert!(
        response.contains("application/x-ndjson"),
        "no JSON Lines content type: {response}"
    );
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        response.contains(&format!("attachment; filename=\"{name}\"")),
        "no filename to save under: {response}"
    );

    // The bytes are the file's, flushed — a download that lagged the disk
    // would hand over a truncated run and look like a complete one.
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    assert_eq!(body, std::fs::read_to_string(&path).unwrap());
    assert!(body.contains("\"kind\":\"header\""), "{body}");

    post(&page, "/api/v1/logging/set", &json!({ "on": false }));
    std::fs::remove_dir_all(&results).unwrap();
}

#[test]
fn the_download_falls_back_to_the_most_recent_run_when_nothing_is_open() {
    let _guard = serialised();
    // The likeliest way an operator reaches for this: something went
    // wrong, the run has ended, and they want the file it left.
    let results = temp_dir("previous");
    let app = App::new(a_machine(&results), results.join("config.toml"));
    let page = serve_for_test(&app);

    let on = post(&page, "/api/v1/logging/set", &json!({ "on": true }));
    let path = PathBuf::from(on["current"].as_str().unwrap());
    post(&page, "/api/v1/logging/set", &json!({ "on": false }));

    let response = request(&page, "/api/v1/logging/download", None);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    assert_eq!(body, std::fs::read_to_string(&path).unwrap());

    std::fs::remove_dir_all(&results).unwrap();
}

#[test]
fn a_run_that_was_never_logged_leaves_the_settings_file_alone() {
    let _guard = serialised();
    // The "off by default, and off costs nothing" claim at the level an
    // operator would notice it: a Bench nobody asked to log writes no log
    // folder at all.
    let results = temp_dir("untouched");
    let app = App::new(a_machine(&results), results.join("config.toml"));
    let page = serve_for_test(&app);

    let status = get(&page, "/api/v1/logging");
    assert_eq!(status["enabled"], json!(false));
    assert!(
        !results.join("logs").exists(),
        "asking about logging created a folder for it"
    );

    std::fs::remove_dir_all(&results).unwrap();
}
