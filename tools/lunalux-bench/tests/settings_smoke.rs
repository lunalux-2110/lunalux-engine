//! R-01's acceptance criterion, driven over the same HTTP surface the page
//! uses: *"On a machine with a different NIC name and a device at a
//! different address, LunaLux works after editing settings in the browser
//! only."*
//!
//! So the tool is started here deliberately misconfigured — pointed at a
//! NIC this machine does not have and a device nobody is serving — and
//! everything after that happens through `/api/v1/settings`: read what is
//! wrong, send corrections, read them back, and find them written to the
//! settings file on disk. No text editor, and no restart.
//!
//! Nothing here reads the machine's own `config.toml`: `App` is handed an
//! explicit [`lunalux_config::Config`], and the file it saves to is inside
//! this test's temporary directory.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use lunalux_bench::app::App;
use lunalux_config::Config;
use serde_json::{json, Value};

mod support;
use support::{free_port, serve_for_test};

/// A NIC name no machine has, so the "there is no interface called X" path
/// is exercised the same way on every developer's laptop and in CI.
const NOT_A_NIC: &str = "lunalux-not-a-nic";

/// This machine's loopback interface name — `lo0` on Darwin, `lo` on Linux
/// (R-10): discovered at runtime instead of assumed, so this suite passes
/// on every OS `lunalux_net::list_interfaces` supports.
fn loopback_interface_name() -> String {
    lunalux_net::list_interfaces()
        .expect("enumerate interfaces")
        .into_iter()
        .find(|i| i.flags.is_loopback)
        .expect("this machine has a loopback interface")
        .name
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-settings-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Something that answers on a TCP port but is not an NMOS device: enough
/// for the reachability check ("the box is plugged in") and no more.
///
/// It replies 404 and closes rather than merely accepting and going quiet,
/// so the status poll that follows a save finds out immediately instead of
/// waiting out the NMOS client's timeout.
fn a_listening_device() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut scratch = [0u8; 2048];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = stream.read(&mut scratch);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    port
}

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

/// A POST, with the status line kept: a refusal is a 400 and a sentence,
/// and this test cares about both halves.
fn post(base: &str, path: &str, body: &Value) -> (u16, Value) {
    let text = request(base, path, Some(&body.to_string()));
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    let (_, body) = text.split_once("\r\n\r\n").expect("a response body");
    (status, serde_json::from_str(body).expect("JSON"))
}

/// A machine LunaLux has not been told about correctly: the wrong NIC, and
/// a device address nobody is serving.
fn a_misconfigured_machine(results: &std::path::Path) -> Config {
    let mut config = Config::default();
    config.network.interface = Some(NOT_A_NIC.into());
    config.device.address = "127.0.0.1".into();
    config.device.port = free_port();
    config.bench.results = results.to_path_buf();
    config
}

#[test]
fn a_machine_is_reconfigured_from_the_browser_alone() {
    let results = temp_dir("browser-only");
    let config_path = results.join("config.toml");
    let device_port = a_listening_device();
    let app = App::new(a_misconfigured_machine(&results), config_path.clone());
    let page = serve_for_test(&app);
    let loopback = loopback_interface_name();

    // What the panel sees first: the interface it was told to use is not
    // on this machine, said in a sentence, and listed as blocking.
    let before = get(&page, "/api/v1/settings");
    assert_eq!(before["settings"]["interface"], json!(NOT_A_NIC));
    // R-41 (R-45): the folder this build writes to, beside the one the file
    // names — the same here, where the file names a plain folder.
    assert_eq!(
        before["settings"]["bench"]["results_effective"],
        json!(results.to_string_lossy())
    );
    let complaint = before["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["setting"] == json!("network.interface"))
        .expect("the interface is complained about");
    assert_eq!(complaint["blocking"], json!(true));
    assert!(
        complaint["message"]
            .as_str()
            .unwrap()
            .contains("no interface called"),
        "{complaint}"
    );
    // And the picker offers real NICs to choose instead — the brief's "a
    // list of real NICs, not a text field".
    let interfaces = before["interfaces"].as_array().unwrap();
    assert!(
        interfaces.iter().any(|i| i["name"] == json!(loopback)),
        "the machine's own interfaces are offered: {interfaces:?}"
    );

    // Now do what an operator would do on the page: pick an interface that
    // exists, point at the device that is actually answering, and move the
    // groups and the results folder.
    let elsewhere = results.join("elsewhere");
    let (status, answer) = post(
        &page,
        "/api/v1/settings/save",
        &json!({
            "interface": loopback,
            "device": { "address": "127.0.0.1", "port": device_port },
            "send": { "first_group": "239.20.20.1", "last_group": "239.20.20.4", "port": 6000, "ttl": 8 },
            "receive": { "first_group": "239.30.30.1", "port": 5006 },
            "bench": { "port": 9111, "results": elsewhere.display().to_string() },
        }),
    );
    assert_eq!(status, 200, "{answer}");
    let message = answer["message"].as_str().unwrap();
    assert!(message.contains("Saved to"), "{message}");
    assert!(
        message.contains("takes effect the next time"),
        "a changed page port has to say it needs a restart: {message}"
    );

    // The running tool is now the new machine — no restart involved.
    let after = get(&page, "/api/v1/settings");
    assert_eq!(after["settings"]["interface"], json!(loopback));
    assert_eq!(after["settings"]["device"]["port"], json!(device_port));
    assert_eq!(
        after["settings"]["send"]["first_group"],
        json!("239.20.20.1")
    );
    assert_eq!(after["settings"]["receive"]["port"], json!(5006));
    assert!(
        after["problems"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["blocking"] == json!(false)),
        "nothing should still be blocking: {}",
        after["problems"]
    );
    assert!(elsewhere.is_dir(), "the results folder is made on save");

    // And it is written down, in the form a person can read and copy to
    // another machine.
    let written = std::fs::read_to_string(&config_path).expect("the settings file");
    assert!(
        written.contains(&format!("interface = \"{loopback}\"")),
        "{written}"
    );
    assert!(
        written.contains("first_group = \"239.20.20.1\""),
        "{written}"
    );
    assert!(
        written.contains(&elsewhere.display().to_string()),
        "{written}"
    );

    // Read back through the same parser a restart would use: the file is
    // the whole state, not a summary of it.
    let reloaded = Config::read(&config_path).unwrap();
    assert!(!reloaded.created);
    assert_eq!(reloaded.config, app.config());
    assert!(reloaded.warnings.is_empty(), "{:?}", reloaded.warnings);
}

#[test]
fn a_nic_this_machine_does_not_have_is_refused_with_what_it_does_have() {
    let results = temp_dir("refusal");
    let config_path = results.join("config.toml");
    let loopback = loopback_interface_name();
    let mut config = Config::default();
    config.network.interface = Some(loopback.clone());
    config.bench.results = results.clone();
    let app = App::new(config, config_path.clone());
    let page = serve_for_test(&app);

    let (status, answer) = post(
        &page,
        "/api/v1/settings/save",
        &json!({ "interface": NOT_A_NIC }),
    );
    assert_eq!(status, 400, "{answer}");
    let error = answer["error"].as_str().unwrap();
    assert!(error.contains(NOT_A_NIC), "{error}");
    assert!(
        error.contains(&loopback),
        "it must say what is available: {error}"
    );

    // Refused means refused: the running tool and the file are untouched.
    assert_eq!(
        app.config().network.interface.as_deref(),
        Some(loopback.as_str())
    );
    assert!(
        !config_path.exists(),
        "a refused save must not write the settings file"
    );
}

#[test]
fn a_device_nothing_answers_at_is_saved_and_said_out_loud() {
    let results = temp_dir("unreachable");
    let mut config = Config::default();
    config.network.interface = Some(loopback_interface_name());
    config.bench.results = results.clone();
    let app = App::new(config, results.join("config.toml"));
    let page = serve_for_test(&app);

    // A port nobody is listening on. Saving still has to work: an operator
    // writing down a device's address before plugging it in is doing the
    // right thing.
    let dead = free_port();
    let (status, answer) = post(
        &page,
        "/api/v1/settings/save",
        &json!({ "device": { "address": "127.0.0.1", "port": dead } }),
    );
    assert_eq!(status, 200, "{answer}");
    let message = answer["message"].as_str().unwrap();
    assert!(message.contains("Saved to"), "{message}");
    assert!(message.contains("Nothing answered at"), "{message}");
    assert_eq!(app.config().device.port, dead);
}

#[test]
fn a_stale_interface_carried_over_from_another_mac_does_not_block_fixing_something_else() {
    // The exact deadlock R-19 found: a config copied from another machine
    // has a NIC name this one does not have. The browser always resends
    // the whole form, so every save keeps re-sending that same stale
    // value even when the operator is trying to fix something unrelated —
    // and a blocking problem on it must not also refuse the field they
    // actually came to change.
    let results = temp_dir("stale-interface-unrelated-fix");
    let config_path = results.join("config.toml");
    let mut config = Config::default();
    config.network.interface = Some(NOT_A_NIC.into());
    config.bench.results = results.clone();
    let app = App::new(config, config_path.clone());
    let page = serve_for_test(&app);

    let (status, answer) = post(
        &page,
        "/api/v1/settings/save",
        &json!({ "interface": NOT_A_NIC, "send": { "ttl": 12 } }),
    );
    assert_eq!(status, 200, "{answer}");
    let message = answer["message"].as_str().unwrap();
    assert!(message.contains("Saved to"), "{message}");
    assert!(
        message.contains("no interface called"),
        "the still-broken interface must still be named, not silently dropped: {message}"
    );
    assert_eq!(app.config().send.ttl, 12, "the fixable field was saved");
    assert_eq!(
        app.config().network.interface.as_deref(),
        Some(NOT_A_NIC),
        "the untouched, still-broken field is left as it was"
    );
    assert!(
        config_path.exists(),
        "the fixable fields must actually reach disk"
    );
}

#[test]
fn actually_changing_a_setting_to_a_new_broken_value_still_refuses_the_whole_save() {
    // The complement of the test above: if the operator *does* type a new,
    // bad value into the field itself, that is a real mistake and the old
    // all-or-nothing refusal must still apply — R-01's "a typo refuses the
    // save" rule is unchanged.
    let results = temp_dir("genuinely-new-bad-value");
    let loopback = loopback_interface_name();
    let mut config = Config::default();
    config.network.interface = Some(loopback);
    config.bench.results = results.clone();
    let app = App::new(config, results.join("config.toml"));
    let page = serve_for_test(&app);

    let (status, answer) = post(
        &page,
        "/api/v1/settings/save",
        &json!({ "interface": NOT_A_NIC, "send": { "ttl": 12 } }),
    );
    assert_eq!(status, 400, "{answer}");
    assert_ne!(app.config().send.ttl, 12, "a refused save changes nothing");
}

#[test]
fn one_field_at_a_time_leaves_the_rest_of_the_machine_alone() {
    let results = temp_dir("one-field");
    let loopback = loopback_interface_name();
    let mut config = Config::default();
    config.network.interface = Some(loopback.clone());
    config.device.address = "127.0.0.1".into();
    config.bench.results = results.clone();
    let app = App::new(config, results.join("config.toml"));
    let page = serve_for_test(&app);

    let (status, _) = post(
        &page,
        "/api/v1/settings/save",
        &json!({ "send": { "ttl": 12 } }),
    );
    assert_eq!(status, 200);
    let now = app.config();
    assert_eq!(now.send.ttl, 12);
    assert_eq!(now.network.interface.as_deref(), Some(loopback.as_str()));
    assert_eq!(now.device.address, "127.0.0.1");
}
