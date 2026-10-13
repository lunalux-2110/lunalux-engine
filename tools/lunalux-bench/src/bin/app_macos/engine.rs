//! Talking to a running engine over its page's HTTP API (R-43): what it
//! has on air, asking it to stop, and fetching a file it offers.
//!
//! Shared by the engine's menu-bar app (`app_macos.rs`) and LunaLux
//! Settings.app (`settings_macos.rs`), and kept free of AppKit for the
//! same reason `probe.rs` is: so the words and the parsing are unit tested
//! on every platform, without a display.
//!
//! Plain HTTP/1.0 over `std::net`: every engine page is on loopback or on
//! the plant network, never behind TLS, and a request here is one small
//! JSON body or one file.

// Compiled into both binaries, and each uses only part of it; off macOS
// neither uses any (see `probe.rs`).
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::Value;

/// How long a question to the engine may take. It answers from memory;
/// a second is already a sick engine.
const PATIENCE: Duration = Duration::from_secs(1);

/// How long a file may take to arrive — a run log can be tens of MB.
const DOWNLOAD_PATIENCE: Duration = Duration::from_secs(30);

/// An answer: the status line's code, the headers, the body.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    /// A header's value, by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `http://host:port/path?query` → (`host`, `port`, `/path?query`).
/// Anything that is not plain `http://` is `None`.
pub fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or("/");
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (authority, 80),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port, path.to_string()))
}

/// One `GET`.
pub fn get(url: &str, patience: Duration) -> Result<Answer, String> {
    let (host, port, path) = split_url(url).ok_or_else(|| format!("not an http address: {url}"))?;
    let address = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("{host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host}: no address"))?;
    let mut stream = TcpStream::connect_timeout(&address, patience.min(PATIENCE))
        .map_err(|e| format!("{host}:{port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(patience));
    let _ = stream.set_write_timeout(Some(patience));
    stream
        .write_all(
            format!("GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    parse(&raw).ok_or_else(|| format!("{host}:{port} did not answer in HTTP"))
}

fn parse(raw: &[u8]) -> Option<Answer> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    Some(Answer {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    })
}

/// The page's base address for an engine on this machine.
pub fn local_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// One page route, at `/api/v1/<rest>`, or at `/api/<rest>` when the
/// engine is from before 0.4 and says 404 to the first (R-41).
pub fn get_api(base: &str, rest: &str, patience: Duration) -> Result<Answer, String> {
    let answer = get(&format!("{base}/api/v1/{rest}"), patience)?;
    if answer.status != 404 {
        return Ok(answer);
    }
    get(&format!("{base}/api/{rest}"), patience)
}

/// The engine's `/api/v1/status`, or `None` when nothing answers as one.
pub fn status(base: &str) -> Option<Value> {
    let answer = get_api(base, "status", PATIENCE).ok()?;
    (answer.status == 200)
        .then(|| serde_json::from_slice(&answer.body).ok())
        .flatten()
}

/// Asks the engine to quit the way it quits itself (`/api/v1/shutdown`:
/// off the registry, clock down, everything it hosts stopped). Best effort.
pub fn shut_down(base: &str) {
    let _ = get_api(base, "shutdown", PATIENCE);
}

/// "A, B and C".
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// What "Quit LunaLux" asks before it stops anything, from the engine's
/// `/api/v1/status`: `None` when nothing is on air (quit without asking).
///
/// Short sentences, one to a line — the operator reads it in a dialog.
pub fn quit_question(status: &Value) -> Option<String> {
    let names = |key: &str| -> Vec<String> {
        status["on_air"][key]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let (sending, receiving) = (names("sending"), names("receiving"));
    let mut lines = Vec::new();
    if !sending.is_empty() {
        lines.push(format!("Sending: {}.", listed(&sending)));
    }
    if !receiving.is_empty() {
        lines.push(format!("Showing: {}.", listed(&receiving)));
    }
    if lines.is_empty() {
        return None;
    }
    lines.push("Quitting LunaLux stops all of it.".to_string());
    Some(lines.join("\n"))
}

/// The file name a download should be saved under: the
/// `Content-Disposition` filename when there is one, else the last part
/// of the path. Never a path of its own — a name only.
pub fn download_name(disposition: Option<&str>, url: &str) -> String {
    let from_header = disposition.and_then(|d| {
        d.split(';')
            .map(str::trim)
            .find_map(|part| part.strip_prefix("filename="))
            .map(|name| name.trim_matches('"').to_string())
    });
    let from_path = || {
        split_url(url)
            .map(|(_, _, path)| {
                path.split('?')
                    .next()
                    .unwrap_or("")
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_default()
    };
    let name = from_header.unwrap_or_else(from_path);
    let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if name.is_empty() || name == "." || name == ".." {
        "LunaLux download".to_string()
    } else {
        name.to_string()
    }
}

/// Fetches `url` into `directory`, under [`download_name`], never
/// overwriting: `log.txt`, then `log 2.txt`, … Returns where it went.
pub fn download(url: &str, directory: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let answer = get(url, DOWNLOAD_PATIENCE)?;
    if answer.status != 200 {
        return Err(format!("the page answered {}", answer.status));
    }
    let name = download_name(answer.header("Content-Disposition"), url);
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name.clone(), String::new()),
    };
    let mut path = directory.join(&name);
    let mut n = 2;
    while path.exists() {
        path = directory.join(format!("{stem} {n}{extension}"));
        n += 1;
    }
    std::fs::write(&path, &answer.body).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_url_splits_into_host_port_and_path() {
        assert_eq!(
            split_url("http://127.0.0.1:7810/api/status"),
            Some(("127.0.0.1".into(), 7810, "/api/status".into()))
        );
        assert_eq!(
            split_url("http://the-brain.local:7811"),
            Some(("the-brain.local".into(), 7811, "/".into()))
        );
        assert_eq!(
            split_url("http://h:1/#settings"),
            Some(("h".into(), 1, "/".into()))
        );
        assert_eq!(split_url("https://h/"), None);
        assert_eq!(split_url("http://:80/"), None);
    }

    #[test]
    fn an_answer_is_read_off_the_wire() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"run.log\"\r\n\r\nbody";
        let answer = parse(raw).unwrap();
        assert_eq!(answer.status, 200);
        assert_eq!(
            answer.header("content-disposition"),
            Some("attachment; filename=\"run.log\"")
        );
        assert_eq!(answer.body, b"body");
    }

    #[test]
    fn nothing_on_air_is_no_question() {
        assert_eq!(quit_question(&json!({})), None);
        assert_eq!(
            quit_question(&json!({ "on_air": { "sending": [], "receiving": [] } })),
            None
        );
    }

    #[test]
    fn the_question_names_what_would_stop_in_short_lines() {
        let status = json!({ "on_air": {
            "sending": ["Bars", "Pattern 2", "Tone"],
            "receiving": ["Program"],
        }});
        assert_eq!(
            quit_question(&status).unwrap(),
            "Sending: Bars, Pattern 2 and Tone.\n\
             Showing: Program.\n\
             Quitting LunaLux stops all of it."
        );
        let receiving_only = json!({ "on_air": { "sending": [], "receiving": ["A", "B"] } });
        assert_eq!(
            quit_question(&receiving_only).unwrap(),
            "Showing: A and B.\nQuitting LunaLux stops all of it."
        );
    }

    #[test]
    fn a_download_is_named_by_its_header_then_its_path_and_never_a_path() {
        assert_eq!(
            download_name(
                Some("attachment; filename=\"bench-20260928.log\""),
                "http://h:1/x"
            ),
            "bench-20260928.log"
        );
        assert_eq!(
            download_name(None, "http://h:1/api/logging/download?x=1"),
            "download"
        );
        assert_eq!(
            download_name(
                Some("attachment; filename=\"../../etc/passwd\""),
                "http://h:1/x"
            ),
            "passwd"
        );
        assert_eq!(download_name(None, "http://h:1/"), "LunaLux download");
    }
}
