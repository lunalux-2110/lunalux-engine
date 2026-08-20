//! The IS-04/IS-05 client: list a device's outputs, read whether they are
//! transmitting, turn them on and off, and fetch what they are sending.
//!
//! Every interaction here is a port of something `scripts/bench-check.sh`
//! and `scripts/bench-run.sh` already proved against the bench hardware —
//! the video-sender filter, the paired `activation` on a `master_enable`
//! change, the transport-file fetch. Where the device and the specs
//! disagree, the device wins and the reason is in a comment.

use std::time::Duration;

use serde_json::Value;

use crate::error::NmosError;
use crate::http::{HttpTransport, Method, TcpTransport, TransportError};
use crate::model::{ConnectionState, Destination, Essence, Sender, StreamFormat};

/// IS-04 node API version this client speaks. The bench device serves 1.3.
const NODE_API: &str = "/x-nmos/node/v1.3";
/// IS-05 connection API version this client speaks.
const CONNECTION_API: &str = "/x-nmos/connection/v1.1";

/// How many times a *read* is attempted before the device is called
/// unreachable, and how long to pause between attempts.
///
/// Observed on the bench 2026-08-19: a device that answers in two
/// milliseconds either side of it can refuse a single connection while it
/// is busy — one such blip failed a whole run that was otherwise fine.
/// Reads are safe to repeat, so they are. Writes are not retried here even
/// though this device's `master_enable` change happens to be idempotent:
/// deciding that for every NMOS device is not this layer's call.
const READ_ATTEMPTS: u32 = 3;
const RETRY_PAUSE: Duration = Duration::from_millis(250);

/// How long to wait on a device before calling it unreachable. Long enough
/// for a busy device to answer, short enough that the bench UI's poll loop
/// keeps its cadence when the device is off.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// An NMOS device, seen from the controller side.
///
/// Generic over its transport so tests drive it from recorded device
/// responses (`tests/recorded_device.rs`) and the bench drives it over TCP.
#[derive(Debug, Clone)]
pub struct NmosClient<T: HttpTransport> {
    transport: T,
}

impl NmosClient<TcpTransport> {
    /// Talks to the device at `host:port` — for the bench converter,
    /// `10.0.0.2:8090`.
    pub fn connect(host: impl Into<String>, port: u16) -> Self {
        Self::with_timeout(host, port, DEFAULT_TIMEOUT)
    }

    /// [`NmosClient::connect`] with a different patience.
    pub fn with_timeout(host: impl Into<String>, port: u16, timeout: Duration) -> Self {
        Self {
            transport: TcpTransport::new(host, port, timeout),
        }
    }
}

impl<T: HttpTransport> NmosClient<T> {
    /// Wraps any transport — the seam tests use.
    pub fn with_transport(transport: T) -> Self {
        Self { transport }
    }

    /// `host:port` of the device, for messages that name an address.
    pub fn endpoint(&self) -> String {
        self.transport.endpoint()
    }

    /// Is the device answering at all? A cheap yes/no for a status panel:
    /// the same request as [`NmosClient::senders`], reduced to reachability.
    pub fn is_reachable(&self) -> bool {
        self.senders().is_ok()
    }

    /// Every sender the device advertises, essence and all.
    pub fn senders(&self) -> Result<Vec<Sender>, NmosError> {
        let path = format!("{NODE_API}/senders");
        let value = self.get_json(&path)?;
        let array = value.as_array().ok_or_else(|| NmosError::NotAnNmosDevice {
            endpoint: self.endpoint(),
            detail: format!("{path} did not answer with a list of senders"),
        })?;

        let mut senders = Vec::with_capacity(array.len());
        for entry in array {
            let id =
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| NmosError::BadResponse {
                        path: path.clone(),
                        detail: "a sender in the list has no id".into(),
                    })?;
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            senders.push(Sender {
                id: id.to_string(),
                description: description.to_string(),
                label: entry
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                essence: Essence::from_description(description),
            });
        }
        Ok(senders)
    }

    /// The device's video outputs, in the order a person reads them
    /// (`SDI 1`, `SDI 2`, `SDI 3`).
    ///
    /// The filter is the one the bench scripts proved: a sender whose
    /// description carries no `/` suffix. Audio and ancillary senders are
    /// real senders on the same device and measuring one by mistake looks
    /// exactly like a broken video stream.
    pub fn video_senders(&self) -> Result<Vec<Sender>, NmosError> {
        let mut video: Vec<Sender> = self
            .senders()?
            .into_iter()
            .filter(|s| s.essence == Essence::Video)
            .collect();
        if video.is_empty() {
            return Err(NmosError::NoVideoSenders);
        }
        video.sort_by(|a, b| a.description.cmp(&b.description));
        Ok(video)
    }

    /// The video output the operator named, e.g. `"SDI 1"`. Matching is
    /// case-insensitive and ignores surrounding space, because this string
    /// comes from a UI field or a test definition, not from the device.
    pub fn find_video_sender(&self, name: &str) -> Result<Sender, NmosError> {
        let video = self.video_senders()?;
        let wanted = name.trim().to_ascii_lowercase();
        video
            .iter()
            .find(|s| s.description.trim().to_ascii_lowercase() == wanted)
            .cloned()
            .ok_or_else(|| NmosError::NoSuchSender {
                name: name.to_string(),
                available: video.iter().map(|s| s.description.clone()).collect(),
            })
    }

    /// What a sender is doing right now (IS-05 `active`).
    pub fn active(&self, sender: &Sender) -> Result<ConnectionState, NmosError> {
        self.connection_state(sender, "active")
    }

    /// What a sender would do on its next activation (IS-05 `staged`).
    pub fn staged(&self, sender: &Sender) -> Result<ConnectionState, NmosError> {
        self.connection_state(sender, "staged")
    }

    /// Turns a sender's transmission on or off, immediately.
    ///
    /// Both directions carry `activation: activate_immediate`. That is not
    /// belt-and-braces: on this hardware a `master_enable` change *without*
    /// the paired activation is accepted and then does nothing, which is
    /// how a bench session once spent an hour measuring a stream that had
    /// never started.
    pub fn set_transmitting(&self, sender: &Sender, on: bool) -> Result<(), NmosError> {
        let path = format!("{CONNECTION_API}/single/senders/{}/staged", sender.id);
        let body = serde_json::json!({
            "master_enable": on,
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();
        let response = self
            .transport
            .request(Method::Patch, &path, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_sender(sender));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path,
                detail: first_line(&response.body),
            });
        }
        Ok(())
    }

    /// What a sender says it is sending: its transport file, parsed.
    ///
    /// On this hardware an input with nothing plugged into it answers with
    /// an SDP that has no video in it, so "no format" is a *cabling*
    /// diagnosis, not a protocol one — hence [`NmosError::NoTransportFile`]
    /// rather than a parse error.
    pub fn stream_format(&self, sender: &Sender) -> Result<StreamFormat, NmosError> {
        let text = self.transport_file(sender)?;
        let parsed = lunalux_sdp::parse(&text).map_err(|e| NmosError::BadTransportFile {
            name: sender.display_name().to_string(),
            detail: e.to_string(),
        })?;
        StreamFormat::from_sdp(&text, &parsed.description).ok_or_else(|| {
            NmosError::NoTransportFile {
                name: sender.display_name().to_string(),
                detail: "the stream description contains no video".into(),
            }
        })
    }

    /// The transport file verbatim, for saving next to a run's results.
    pub fn transport_file(&self, sender: &Sender) -> Result<String, NmosError> {
        let path = format!(
            "{CONNECTION_API}/single/senders/{}/transportfile",
            sender.id
        );
        let response = self.read(&path)?;
        if response.status == 404 {
            return Err(self.no_such_sender(sender));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path,
                detail: first_line(&response.body),
            });
        }
        if !response.body.contains("m=video") {
            return Err(NmosError::NoTransportFile {
                name: sender.display_name().to_string(),
                detail: format!(
                    "the device sent {} bytes with no video in them",
                    response.body.len()
                ),
            });
        }
        Ok(response.body)
    }

    fn connection_state(&self, sender: &Sender, which: &str) -> Result<ConnectionState, NmosError> {
        let path = format!("{CONNECTION_API}/single/senders/{}/{which}", sender.id);
        let response = self.read(&path)?;
        if response.status == 404 {
            return Err(self.no_such_sender(sender));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path,
                detail: first_line(&response.body),
            });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|e| NmosError::NotAnNmosDevice {
                endpoint: self.endpoint(),
                detail: format!("{path} did not answer with JSON: {e}"),
            })?;
        Ok(ConnectionState {
            transmitting: value
                .get("master_enable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            destination: first_destination(&value),
        })
    }

    /// A GET, retried through a busy device (see [`READ_ATTEMPTS`]).
    fn read(&self, path: &str) -> Result<crate::http::HttpResponse, NmosError> {
        let mut attempt = 1;
        loop {
            match self.transport.request(Method::Get, path, None) {
                Ok(response) => return Ok(response),
                Err(TransportError::Unreachable(detail)) if attempt < READ_ATTEMPTS => {
                    attempt += 1;
                    let _ = detail;
                    std::thread::sleep(RETRY_PAUSE);
                }
                Err(error) => return Err(self.transport_error(error)),
            }
        }
    }

    fn get_json(&self, path: &str) -> Result<Value, NmosError> {
        let response = self.read(path)?;
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: path.to_string(),
                detail: first_line(&response.body),
            });
        }
        serde_json::from_str(&response.body).map_err(|e| NmosError::NotAnNmosDevice {
            endpoint: self.endpoint(),
            detail: format!("{path} did not answer with JSON: {e}"),
        })
    }

    fn transport_error(&self, error: TransportError) -> NmosError {
        match error {
            TransportError::Unreachable(detail) => NmosError::Unreachable {
                endpoint: self.endpoint(),
                detail,
            },
            TransportError::Protocol(detail) => NmosError::NotAnNmosDevice {
                endpoint: self.endpoint(),
                detail,
            },
        }
    }

    /// A 404 on a sender path means the device no longer has that sender —
    /// it was renumbered, or the device rebooted into a different config.
    fn no_such_sender(&self, sender: &Sender) -> NmosError {
        let available = self
            .video_senders()
            .map(|list| list.iter().map(|s| s.description.clone()).collect())
            .unwrap_or_default();
        NmosError::NoSuchSender {
            name: sender.display_name().to_string(),
            available,
        }
    }
}

/// The first leg's destination from an IS-05 connection document.
///
/// `staged` answers `"auto"` for parameters the device has not resolved,
/// so a port is a number *or* a string — reading it as either is what the
/// recorded `staged-sdi1.json` fixture exists to hold us to.
fn first_destination(value: &Value) -> Option<Destination> {
    let params = value.get("transport_params")?.as_array()?.first()?;
    let ip = params.get("destination_ip")?.as_str()?;
    if ip.is_empty() || ip == "auto" {
        return None;
    }
    let port = params.get("destination_port")?;
    let port = match port {
        Value::Number(n) => u16::try_from(n.as_u64()?).ok()?,
        Value::String(s) => s.parse().ok()?,
        _ => return None,
    };
    Some(Destination {
        ip: ip.to_string(),
        port,
    })
}

/// The first line of a device's error body, trimmed for a log message.
fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resolved_destination_reads_as_ip_and_port() {
        let active: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/bmd-converter/active-sdi1.json"
        ))
        .unwrap();
        assert_eq!(
            first_destination(&active),
            Some(Destination {
                ip: "239.10.10.1".into(),
                port: 5004
            })
        );
    }

    #[test]
    fn a_staged_document_with_auto_ports_still_reads() {
        // The staged endpoint answers "auto" for source_port; the
        // destination is a real number there, and must not be dropped
        // because a sibling field is a string.
        let staged: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/bmd-converter/staged-sdi1.json"
        ))
        .unwrap();
        assert_eq!(
            first_destination(&staged),
            Some(Destination {
                ip: "239.10.10.1".into(),
                port: 5004
            })
        );
    }

    #[test]
    fn a_port_written_as_a_string_is_accepted_and_auto_is_not_invented() {
        let stringy = serde_json::json!({
            "transport_params": [{ "destination_ip": "239.1.1.1", "destination_port": "5004" }]
        });
        assert_eq!(
            first_destination(&stringy),
            Some(Destination {
                ip: "239.1.1.1".into(),
                port: 5004
            })
        );
        let unresolved = serde_json::json!({
            "transport_params": [{ "destination_ip": "auto", "destination_port": "auto" }]
        });
        assert_eq!(first_destination(&unresolved), None);
        assert_eq!(first_destination(&serde_json::json!({})), None);
    }

    #[test]
    fn error_bodies_are_summarized_to_one_line() {
        assert_eq!(first_line("\n\n  boom  \nmore"), "boom");
        assert_eq!(first_line(""), "");
        assert_eq!(first_line(&"x".repeat(500)).len(), 200);
    }
}
