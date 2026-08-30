//! The IS-04/IS-05 client: list a device's outputs, read whether they are
//! transmitting, turn them on and off, and fetch what they are sending; list
//! a device's inputs and patch one onto a stream.
//!
//! Every interaction here is a port of something `scripts/bench-check.sh`
//! and `scripts/bench-run.sh` already proved against the bench hardware —
//! the video-sender filter, the paired `activation` on a `master_enable`
//! change, the transport-file fetch. Where the device and the specs
//! disagree, the device wins and the reason is in a comment.

use std::time::Duration;

use lunalux_sdp::model::StreamDescription;
use serde_json::Value;

use crate::discovery::ApiVersion;
use crate::error::NmosError;
use crate::http::{HttpTransport, Method, TcpTransport, TransportError};
use crate::model::{
    self, ConnectionState, Destination, Essence, Receiver, ReceiverState, Sender, StreamFormat,
};

/// The IS-04 Node API version this client speaks when nobody has said
/// otherwise. The bench device serves 1.3, and so does LunaLux's own node.
///
/// It is a *default* rather than a constant since M6-03: a node discovered
/// on the network advertises the versions it serves in its TXT record, and
/// [`NmosClient::speaking_node_api`] points this client at the highest one
/// both sides know ([`crate::discovery::DiscoveredNode::client`]). A
/// client built from a typed-in address has nothing to read, so it starts
/// here.
pub const DEFAULT_NODE_API: ApiVersion = ApiVersion::new(1, 3);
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

/// What to point a receiver at, for [`NmosClient::patch_receiver`].
///
/// Either shape ends up read for the same two things — the video media's
/// multicast group and port — via [`model::video_destination`]. `Sdp` is
/// what a non-NMOS sender like `lunalux-pattern` gives a controller: it
/// writes its own transport file rather than registering itself, so there
/// is no [`StreamDescription`] until something parses that file.
/// `Description` skips the reparse when the caller already has one, e.g.
/// from [`NmosClient::stream_format`] on another device's sender.
pub enum StreamSource<'a> {
    Description(&'a StreamDescription),
    Sdp(&'a str),
}

/// `/x-nmos/node/v1.3` — the versioned root every IS-04 read hangs off.
fn node_api_root(version: ApiVersion) -> String {
    format!("/x-nmos/node/{version}")
}

/// An NMOS device, seen from the controller side.
///
/// Generic over its transport so tests drive it from recorded device
/// responses (`tests/recorded_device.rs`) and the bench drives it over TCP.
#[derive(Debug, Clone)]
pub struct NmosClient<T: HttpTransport> {
    transport: T,
    /// The versioned Node API root, `/x-nmos/node/v1.3`. Per client
    /// rather than per crate, because two devices on one bench may serve
    /// different versions and each has already said which.
    node_api: String,
}

impl NmosClient<TcpTransport> {
    /// Talks to the device at `host:port`. Where those come from is the
    /// caller's business — for LunaLux's own tools it is this machine's
    /// settings file (`lunalux-config`), never a compiled-in address.
    pub fn connect(host: impl Into<String>, port: u16) -> Self {
        Self::with_timeout(host, port, DEFAULT_TIMEOUT)
    }

    /// [`NmosClient::connect`] with a different patience.
    pub fn with_timeout(host: impl Into<String>, port: u16, timeout: Duration) -> Self {
        Self::with_transport(TcpTransport::new(host, port, timeout))
    }
}

impl<T: HttpTransport> NmosClient<T> {
    /// Wraps any transport — the seam tests use.
    pub fn with_transport(transport: T) -> Self {
        Self {
            transport,
            node_api: node_api_root(DEFAULT_NODE_API),
        }
    }

    /// The same client, speaking `version` of the Node API.
    ///
    /// What a discovered node's TXT record decides. Only the IS-04 half
    /// moves: IS-05's version is advertised nowhere in that record — a
    /// node's `controls` list is where it is stated — so the connection
    /// API stays where M2-08's hardware work left it, and reading it per
    /// node is a later brief's job.
    pub fn speaking_node_api(mut self, version: ApiVersion) -> Self {
        self.node_api = node_api_root(version);
        self
    }

    /// The Node API version this client is speaking.
    pub fn node_api_version(&self) -> &str {
        self.node_api.rsplit('/').next().unwrap_or(&self.node_api)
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
        let path = format!("{}/senders", self.node_api);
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

    /// Every receiver the device advertises.
    pub fn receivers(&self) -> Result<Vec<Receiver>, NmosError> {
        let path = format!("{}/receivers", self.node_api);
        let value = self.get_json(&path)?;
        let array = value.as_array().ok_or_else(|| NmosError::NotAnNmosDevice {
            endpoint: self.endpoint(),
            detail: format!("{path} did not answer with a list of receivers"),
        })?;

        let mut receivers = Vec::with_capacity(array.len());
        for entry in array {
            let id =
                entry
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| NmosError::BadResponse {
                        path: path.clone(),
                        detail: "a receiver in the list has no id".into(),
                    })?;
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            receivers.push(Receiver {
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
        Ok(receivers)
    }

    /// The device's video inputs — where a controller can point a stream —
    /// in the order a person reads them (`SDI 1`, `SDI 2`, `SDI 3`). Same
    /// filter as [`NmosClient::video_senders`], same reason.
    pub fn video_receivers(&self) -> Result<Vec<Receiver>, NmosError> {
        let mut video: Vec<Receiver> = self
            .receivers()?
            .into_iter()
            .filter(|r| r.essence == Essence::Video)
            .collect();
        if video.is_empty() {
            return Err(NmosError::NoVideoReceivers);
        }
        video.sort_by(|a, b| a.description.cmp(&b.description));
        Ok(video)
    }

    /// The video input the operator named, e.g. `"SDI 1"`. Matching is
    /// case-insensitive and ignores surrounding space, same as
    /// [`NmosClient::find_video_sender`].
    pub fn find_video_receiver(&self, name: &str) -> Result<Receiver, NmosError> {
        let video = self.video_receivers()?;
        let wanted = name.trim().to_ascii_lowercase();
        video
            .iter()
            .find(|r| r.description.trim().to_ascii_lowercase() == wanted)
            .cloned()
            .ok_or_else(|| NmosError::NoSuchReceiver {
                name: name.to_string(),
                available: video.iter().map(|r| r.description.clone()).collect(),
            })
    }

    /// What a receiver is doing right now (IS-05 `active`).
    pub fn receiver_active(&self, receiver: &Receiver) -> Result<ReceiverState, NmosError> {
        self.receiver_connection_state(receiver, "active")
    }

    /// What a receiver would do on its next activation (IS-05 `staged`).
    pub fn receiver_staged(&self, receiver: &Receiver) -> Result<ReceiverState, NmosError> {
        self.receiver_connection_state(receiver, "staged")
    }

    /// Points a receiver at a stream and switches it on, immediately.
    ///
    /// The PATCH carries the SDP itself as `transport_file` rather than a
    /// hand-built `transport_params`: an earlier version of this method
    /// computed `multicast_ip`/`destination_port`/`interface_ip` from the
    /// parsed description and got `setRxPeerSDP Failed: SDP parsing` back
    /// from the bench converter for every value of `interface_ip` and
    /// `source_ip` tried (`"auto"`, the box's own address, `"0.0.0.0"`).
    /// Handing it the transport file verbatim and letting the box resolve
    /// its own transport params — confirmed against the bench 2026-08-20,
    /// `active` then read back exactly the multicast group and port — is
    /// what actually works, and is a legal shape either way (IS-05 allows
    /// a receiver PATCH to carry `transport_file` in place of
    /// `transport_params`). `sender_id` is always sent as `null`: every
    /// stream this controls is a non-NMOS sender (`lunalux-pattern`, or
    /// any other box that just publishes an SDP), so there is never a
    /// registered id to give. Both `master_enable` and
    /// `activation.mode: activate_immediate` are always sent together —
    /// [`NmosClient::set_transmitting`]'s doc comment has the hardware
    /// reason, and M2-HW-01 confirmed it holds for the opposite direction
    /// too, which is why [`NmosClient::disconnect_receiver`] carries the
    /// same pair.
    pub fn patch_receiver(
        &self,
        receiver: &Receiver,
        source: StreamSource<'_>,
        enable: bool,
    ) -> Result<(), NmosError> {
        // `Sdp` sends the caller's text back out byte for byte (parsed only
        // to check it has video); `Description` has no text of its own, so
        // one gets generated. Either way the box gets to parse it itself.
        let owned;
        let (description, sdp_text): (StreamDescription, &str) = match source {
            StreamSource::Sdp(text) => {
                let parsed = lunalux_sdp::parse(text).map_err(|e| NmosError::BadTransportFile {
                    name: receiver.display_name().to_string(),
                    detail: e.to_string(),
                })?;
                (parsed.description, text)
            }
            StreamSource::Description(description) => {
                owned = description.to_sdp_string();
                (description.clone(), owned.as_str())
            }
        };
        if model::video_destination(&description).is_none() {
            return Err(NmosError::NoTransportFile {
                name: receiver.display_name().to_string(),
                detail: "the stream description contains no video".into(),
            });
        }
        self.patch_receiver_with_sdp(receiver, sdp_text, enable)
    }

    fn patch_receiver_with_sdp(
        &self,
        receiver: &Receiver,
        sdp_text: &str,
        enable: bool,
    ) -> Result<(), NmosError> {
        let path = format!("{CONNECTION_API}/single/receivers/{}/staged", receiver.id);
        let body = serde_json::json!({
            "sender_id": Value::Null,
            "master_enable": enable,
            "transport_file": {
                "type": "application/sdp",
                "data": sdp_text,
            },
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();
        let response = self
            .transport
            .request(Method::Patch, &path, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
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

    /// Disconnects a receiver: switches it off, carrying the same paired
    /// activation `master_enable` needs in either direction (see
    /// [`NmosClient::patch_receiver`]'s doc comment). Transport params are
    /// left as they are — nothing is listening, so what they say does not
    /// matter until the next [`NmosClient::patch_receiver`] sets them.
    pub fn disconnect_receiver(&self, receiver: &Receiver) -> Result<(), NmosError> {
        let path = format!("{CONNECTION_API}/single/receivers/{}/staged", receiver.id);
        let body = serde_json::json!({
            "master_enable": false,
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();
        let response = self
            .transport
            .request(Method::Patch, &path, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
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

    fn receiver_connection_state(
        &self,
        receiver: &Receiver,
        which: &str,
    ) -> Result<ReceiverState, NmosError> {
        let path = format!("{CONNECTION_API}/single/receivers/{}/{which}", receiver.id);
        let response = self.read(&path)?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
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
        Ok(ReceiverState {
            enabled: value
                .get("master_enable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            listening_to: first_receiver_destination(&value),
        })
    }

    /// A 404 on a receiver path means the device no longer has that
    /// receiver — same reasoning as [`NmosClient::no_such_sender`].
    fn no_such_receiver(&self, receiver: &Receiver) -> NmosError {
        let available = self
            .video_receivers()
            .map(|list| list.iter().map(|r| r.description.clone()).collect())
            .unwrap_or_default();
        NmosError::NoSuchReceiver {
            name: receiver.display_name().to_string(),
            available,
        }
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

/// The first leg's multicast group from a receiver's IS-05 connection
/// document.
///
/// A receiver names the same idea `multicast_ip`/`destination_port` where a
/// sender's document calls it `destination_ip`/`destination_port` — that is
/// the one shape difference between the two documents this crate has found
/// on this hardware. An unresolved leg reads `null` for `multicast_ip` and
/// `"auto"` for the port (captured 2026-08-20 from the bench receivers,
/// which is what `r1-staged.json` holds this reading to).
fn first_receiver_destination(value: &Value) -> Option<Destination> {
    let params = value.get("transport_params")?.as_array()?.first()?;
    let ip = params.get("multicast_ip")?.as_str()?;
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
