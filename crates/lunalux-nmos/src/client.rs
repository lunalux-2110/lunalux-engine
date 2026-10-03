//! The IS-04/IS-05 client: list a device's outputs, read whether they are
//! transmitting, turn them on and off, and fetch what they are sending; list
//! a device's inputs and patch one onto a stream.
//!
//! Every interaction here is a port of something `scripts/bench-check.sh`
//! and `scripts/bench-run.sh` already proved against the bench hardware —
//! the video-sender filter, the paired `activation` on a `master_enable`
//! change, the transport-file fetch. Where the device and the specs
//! disagree, the device wins and the reason is in a comment.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lunalux_sdp::model::StreamDescription;
use serde_json::Value;

use crate::discovery::ApiVersion;
use crate::error::NmosError;
use crate::http::{HttpTransport, Method, TcpTransport, TransportError};
use crate::model::{
    self, AudioStream, ConnectionApi, ConnectionState, Control, Destination, Device, Essence,
    GroupHint, Receiver, ReceiverState, Sender, SentStream, StreamFormat, GROUP_HINT_TAG,
    MAX_UDP_CAP,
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

/// Where this client looks for IS-05 when a device publishes no `controls`
/// entry for it — the location M2-08 assumed and every hardware run since
/// has used, kept only as the last thing tried.
///
/// It is not a fallback for *patching*: a device that lists no connection
/// API is refused ([`NmosError::NoConnectionApi`]), because guessing there
/// is what turned "this device does not do routing" into an unexplained
/// 404. It is the fallback for a *sender's transport file* alone, where
/// there is a second published answer (`manifest_href`) and this is what
/// happens when a node publishes neither.
const ASSUMED_CONNECTION_API: &str = "/x-nmos/connection/v1.1";

/// How many times a *read* is attempted before the device is called
/// unreachable, and how long to pause between attempts.
///
/// Observed on the bench 2026-08-19: a device that answers in two
/// milliseconds either side of it can refuse a single connection while it
/// is busy — one such blip failed a whole run that was otherwise fine.
/// Reads are safe to repeat, so they are. Writes are not retried here even
/// though this device's `master_enable` change happens to be idempotent:
/// deciding that for every NMOS device is not this layer's call.
///
/// Two since N-26 (it was three): a device that has started refusing is a
/// device that is struggling, and three connections where one failed is
/// three times the load exactly then. One retry still covers the blip
/// above. A caller that polls in the background asks for one attempt
/// ([`NmosClient::with_read_attempts`]).
const READ_ATTEMPTS: u32 = 2;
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

/// When an IS-05 change takes effect, for [`NmosClient::patch_receiver_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activation {
    /// Now — `activate_immediate`, what every other call here sends.
    Immediate,
    /// At a TAI moment, written `<seconds>:<nanoseconds>` —
    /// `activate_scheduled_absolute` (N-09's plumbing on the node side,
    /// N-12's "Patch at hh:mm:ss" on the controller's).
    At(String),
}

/// Seconds TAI runs ahead of UTC — 37 since 2017, the same constant and
/// the same reasoning as `lunalux-nmos-node`'s resource versions.
const TAI_MINUS_UTC_SECONDS: u64 = 37;

impl Activation {
    /// At a wall-clock moment, in milliseconds since the Unix epoch (UTC).
    pub fn at_unix_ms(unix_ms: u64) -> Activation {
        let seconds = unix_ms / 1000 + TAI_MINUS_UTC_SECONDS;
        let nanoseconds = (unix_ms % 1000) * 1_000_000;
        Activation::At(format!("{seconds}:{nanoseconds}"))
    }

    fn to_json(&self) -> Value {
        match self {
            Activation::Immediate => serde_json::json!({ "mode": "activate_immediate" }),
            Activation::At(tai) => serde_json::json!({
                "mode": "activate_scheduled_absolute",
                "requested_time": tai,
            }),
        }
    }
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
    /// The node's device list, read at most once per client.
    ///
    /// Every IS-05 call needs it — a device's `controls` are what say where
    /// its connection API is (M6-03's SESSION-NOTES, note 4) — and a
    /// controller reading nine receivers off a node should not fetch the
    /// same small document nine times. Shared across clones because clones
    /// are the same node; only a *successful* read is kept, so a node that
    /// was starting up when first asked is asked again rather than being
    /// written off for the life of the client.
    devices: Arc<Mutex<Option<Vec<Device>>>>,
    /// Which essence each flow on the node carries, by flow id, read at
    /// most once per client.
    ///
    /// IS-04 puts the authoritative answer to "what is this sender
    /// sending" on the *flow* a sender points at, not on the sender —
    /// which is why a controller that read only the sender list had to
    /// guess from the resource's name, and got LunaLux's own OBS audio
    /// output wrong for it (NMOS-FIX-01). Cached and shared exactly like
    /// `devices`, and for the same reason: reading nine senders off a node
    /// should not fetch the same small document nine times.
    flows: Arc<Mutex<Option<FlowEssences>>>,
    /// The label to name this node by when something goes wrong, e.g.
    /// `IP-Video-Converter-3x3G`. Falls back to the endpoint, which is
    /// true but is not what the operator picked from a list.
    label: Option<String>,
    /// How many times a read is attempted ([`READ_ATTEMPTS`] unless a
    /// caller says otherwise — see [`NmosClient::with_read_attempts`]).
    read_attempts: u32,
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
            devices: Arc::new(Mutex::new(None)),
            flows: Arc::new(Mutex::new(None)),
            label: None,
            read_attempts: READ_ATTEMPTS,
        }
    }

    /// The same client, attempting each read `attempts` times (at least
    /// once) instead of [`READ_ATTEMPTS`] (N-26). A background poll asks
    /// for one: a device that did not answer this pass is asked again next
    /// pass, or later, never three times in a second.
    pub fn with_read_attempts(mut self, attempts: u32) -> Self {
        self.read_attempts = attempts.max(1);
        self
    }

    /// The same client, naming this node the way the operator's list does.
    ///
    /// Failures have to name the node by *label*, not by address (M6-05):
    /// "SDI 1 on IP-Video-Converter-3x3G cannot be patched from here" is a
    /// sentence an operator can act on, and `10.0.0.2:8090` is not.
    pub fn called(mut self, label: impl Into<String>) -> Self {
        let label = label.into();
        self.label = (!label.trim().is_empty()).then_some(label);
        self
    }

    /// What to call this node in a sentence.
    pub fn node_name(&self) -> String {
        self.label.clone().unwrap_or_else(|| self.endpoint())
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

        // What each flow carries, asked once. Best-effort on purpose: a
        // node that will not serve `/flows` is still a node whose senders
        // can be listed and routed, so its absence costs the naming
        // heuristic below and nothing else.
        let flows = self.flow_essences();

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
            let flow_id = text(entry, "flow_id");
            senders.push(Sender {
                id: id.to_string(),
                description: description.to_string(),
                label: entry
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                essence: flows
                    .iter()
                    .find(|(flow, _)| *flow == flow_id)
                    .map(|(_, essence)| *essence)
                    .unwrap_or_else(|| Essence::from_description(description)),
                device_id: text(entry, "device_id"),
                group: group_hint(entry),
                manifest_href: text(entry, "manifest_href"),
                version: text(entry, "version"),
                subscription_active: subscription_active(entry),
            });
        }
        Ok(senders)
    }

    /// Which essence every flow on this node carries, by flow id.
    ///
    /// Empty rather than an error when the node will not answer: this is
    /// the *better* of two readings of a sender's essence, not the only
    /// one, and a device that serves no flow list (or serves one this
    /// client cannot parse) must not stop its senders being listed.
    fn flow_essences(&self) -> FlowEssences {
        if let Some(flows) = self
            .flows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return flows;
        }
        let Ok(value) = self.get_json(&format!("{}/flows", self.node_api)) else {
            return Vec::new();
        };
        let Some(array) = value.as_array() else {
            return Vec::new();
        };
        let flows: FlowEssences = array
            .iter()
            .filter_map(|entry| {
                let id = entry.get("id").and_then(Value::as_str)?;
                let essence = Essence::from_urn(entry.get("format").and_then(Value::as_str)?)?;
                Some((id.to_string(), essence))
            })
            .collect();
        *self.flows.lock().unwrap_or_else(PoisonError::into_inner) = Some(flows.clone());
        flows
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

    /// What the node calls itself — IS-04's `self` resource, `label`
    /// first and its longer `description` when there is no label.
    ///
    /// This is the name to put in a controller's list. The alternative is
    /// the name mDNS advertises it under, which for the bench converter is
    /// `bmd_nmos_10-0-0-2` where its own answer is
    /// `2110 IP Video Converter 3x3G` — one of those is a name an operator
    /// picks a box out by and the other is an address with punctuation.
    pub fn node_label(&self) -> Result<String, NmosError> {
        let path = format!("{}/self", self.node_api);
        let value = self.get_json(&path)?;
        for field in ["label", "description"] {
            let name = text(&value, field);
            if !name.trim().is_empty() {
                return Ok(name);
            }
        }
        Ok(self.endpoint())
    }

    /// Every device the node lists, with the APIs each says it serves.
    ///
    /// A node is not a device: the bench converter is one node with three
    /// devices, one per SDI channel, and each publishes its own `controls`.
    /// A controller needs this to group a node's senders and receivers the
    /// way the box itself groups them, and to know where to send a routing
    /// change.
    ///
    /// Read once per client and kept ([`NmosClient::devices`]'s cache), so
    /// reading nine receivers off a node does not fetch it nine times.
    pub fn devices(&self) -> Result<Vec<Device>, NmosError> {
        if let Some(devices) = self
            .devices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Ok(devices);
        }
        let path = format!("{}/devices", self.node_api);
        let value = self.get_json(&path)?;
        let array = value.as_array().ok_or_else(|| NmosError::NotAnNmosDevice {
            endpoint: self.endpoint(),
            detail: format!("{path} did not answer with a list of devices"),
        })?;
        let devices: Vec<Device> = array
            .iter()
            .filter_map(|entry| {
                let id = entry.get("id").and_then(Value::as_str)?;
                Some(Device {
                    id: id.to_string(),
                    label: text(entry, "label"),
                    description: text(entry, "description"),
                    controls: entry
                        .get("controls")
                        .and_then(Value::as_array)
                        .map(|controls| {
                            controls
                                .iter()
                                .filter_map(|control| {
                                    Some(Control {
                                        urn: control.get("type").and_then(Value::as_str)?.into(),
                                        href: control.get("href").and_then(Value::as_str)?.into(),
                                        authorization: control
                                            .get("authorization")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
            })
            .collect();
        *self.devices.lock().unwrap_or_else(PoisonError::into_inner) = Some(devices.clone());
        Ok(devices)
    }

    /// Where to send a routing change for the device a resource belongs
    /// to, and which version of the connection API to speak there.
    ///
    /// Both facts come from the device's own `controls` list. Until M6-05
    /// they were a compiled-in guess that happened to be right about the
    /// one box this project owns; M6-03's SESSION-NOTES asked for exactly
    /// this and this is it.
    ///
    /// A resource that names no device, or names one the node does not
    /// list, is still routed if *some* device on the node does connection
    /// management — a node serving one IS-05 for everything is a common
    /// and legal shape, and refusing it over a missing cross-reference
    /// would be pedantry an operator pays for.
    fn connection_api_for(&self, device_id: &str) -> Result<ConnectionApi, NmosError> {
        let devices = self.devices()?;
        let node = self.node_name();
        if let Some(device) = devices.iter().find(|device| device.id == device_id) {
            return device.connection_api(&node);
        }
        let mut refusal = None;
        for device in &devices {
            match device.connection_api(&node) {
                Ok(api) => return Ok(api),
                Err(error) => {
                    refusal.get_or_insert(error);
                }
            }
        }
        // No devices at all is not "this device does not do routing" — it
        // is a node that has not described itself, and saying so as a bad
        // answer is truer than naming a device that does not exist.
        Err(refusal.unwrap_or_else(|| NmosError::BadResponse {
            path: format!("{}/devices", self.node_api),
            detail: "the node lists no devices, so nothing on it says where routing changes go"
                .into(),
        }))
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
        let url = self
            .connection_api_for(&sender.device_id)?
            .single("senders", &sender.id, "staged");
        let body = serde_json::json!({
            "master_enable": on,
            "activation": { "mode": "activate_immediate" },
        })
        .to_string();
        let response = self
            .transport
            .request_url(Method::Patch, &url, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_sender(sender));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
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
    ///
    /// **Fetched from the sender's own `manifest_href`** since M6-05.
    /// IS-04 publishes that URL precisely so a controller need not guess
    /// where a stream is described, and it is the only answer for a node
    /// that serves no IS-05 at all — which is exactly what LunaLux's own
    /// node is until M6-04, and what makes our senders patchable onto
    /// other people's receivers today. The IS-05 `transportfile` location
    /// this client used to build is tried only for a sender that publishes
    /// no manifest, and the sentence a failure produces says which of the
    /// two was asked (M6-02's SESSION-NOTES).
    pub fn transport_file(&self, sender: &Sender) -> Result<String, NmosError> {
        let (url, published) = self.manifest_url(sender)?;
        let response = self.read_url(&url)?;
        if response.status == 404 {
            // A sender the node no longer has, or a manifest the node
            // will not serve. Which one it is decides the sentence, so
            // ask the node whether it still lists the sender at all.
            return Err(match self.senders() {
                Ok(senders) if senders.iter().any(|listed| listed.id == sender.id) => {
                    NmosError::NoTransportFile {
                        name: sender.display_name().to_string(),
                        detail: format!("{url} answered 404 ({})", where_from(published)),
                    }
                }
                _ => self.no_such_sender(sender),
            });
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
                detail: first_line(&response.body),
            });
        }
        // The file has to describe the essence this sender carries.
        // Until NMOS-FIX-01 this asked for video whoever was asking, so
        // **every audio sender's transport file was refused** — the
        // converter's `SDI 1/Audio` answered perfectly well and the
        // controller threw the answer away, which is the whole reason
        // audio to a converter was never patched. An essence this client
        // does not recognize is not judged by its sections at all.
        if let Some(wanted) = sender.essence.media_type() {
            if !response.body.contains(&format!("m={wanted}")) {
                return Err(NmosError::NoTransportFile {
                    name: sender.display_name().to_string(),
                    detail: format!(
                        "{url} ({}) sent {} bytes with no {wanted} in them",
                        where_from(published),
                        response.body.len()
                    ),
                });
            }
        }
        Ok(response.body)
    }

    /// What a sender says it is sending, whichever essence it carries.
    ///
    /// [`NmosClient::stream_format`]'s essence-agnostic twin, and what a
    /// controller listing a device's outputs wants: an audio sender
    /// described as `L24 48k 2ch` is a source an operator can route,
    /// where "not sending a picture" is a source the page greys out
    /// (NMOS-FIX-01). Ancillary and anything else this client does not
    /// model are read as video, which is what their `m=video` section
    /// makes them on the wire.
    pub fn sent_stream(&self, sender: &Sender) -> Result<SentStream, NmosError> {
        if sender.essence != Essence::Audio {
            return self.stream_format(sender).map(SentStream::Video);
        }
        let text = self.transport_file(sender)?;
        let parsed = lunalux_sdp::parse(&text).map_err(|e| NmosError::BadTransportFile {
            name: sender.display_name().to_string(),
            detail: e.to_string(),
        })?;
        AudioStream::from_sdp(&text, &parsed.description)
            .map(SentStream::Audio)
            .ok_or_else(|| NmosError::NoTransportFile {
                name: sender.display_name().to_string(),
                detail: "the stream description names no audio format".into(),
            })
    }

    /// Where to ask for a sender's transport file: what it published, or
    /// the connection API's own location when it published nothing.
    ///
    /// The second half is a fallback twice over. The device's `controls`
    /// still decide where its connection API is; only when *that* cannot
    /// be resolved either does this land on the address M2-08 assumed —
    /// which is the path every hardware run before M6-05 took, so it stays
    /// reachable rather than being removed on a spec argument.
    fn manifest_url(&self, sender: &Sender) -> Result<(String, bool), NmosError> {
        if !sender.manifest_href.trim().is_empty() {
            return Ok((sender.manifest_href.trim().to_string(), true));
        }
        let base = match self.connection_api_for(&sender.device_id) {
            Ok(api) => api.base_url,
            Err(_) => format!("http://{}{ASSUMED_CONNECTION_API}", self.endpoint()),
        };
        Ok((
            format!("{base}/single/senders/{}/transportfile", sender.id),
            false,
        ))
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
                // A receiver publishes its own `format`, which is IS-04's
                // own answer and beats reading its name. The naming
                // heuristic stays as the fallback for a node that omits
                // it.
                essence: entry
                    .get("format")
                    .and_then(Value::as_str)
                    .and_then(Essence::from_urn)
                    .unwrap_or_else(|| Essence::from_description(description)),
                device_id: text(entry, "device_id"),
                group: group_hint(entry),
                // OBS-10: what it says it can be given, so a controller
                // does not offer it a stream it cannot decode.
                media_types: entry
                    .get("caps")
                    .and_then(|caps| caps.get("media_types"))
                    .and_then(Value::as_array)
                    .map(|types| {
                        types
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                // ADR 0035 decision 4: the largest datagram it takes, so a
                // controller does not offer it large packets it cannot.
                max_udp: max_udp_cap(entry),
                version: text(entry, "version"),
                subscription_active: subscription_active(entry),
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
        self.patch_receiver_at(receiver, source, enable, &Activation::Immediate)
    }

    /// [`NmosClient::patch_receiver`], taking effect `when` — a scheduled
    /// activation is staged now and carried out by the device at that
    /// moment. The same checks and the same carving of the transport file.
    pub fn patch_receiver_at(
        &self,
        receiver: &Receiver,
        source: StreamSource<'_>,
        enable: bool,
        when: &Activation,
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
        // The file has to describe what *this* receiver takes. A spec
        // 2110 device models each essence as its own receiver with its own
        // `caps` — the bench converter's `SDI 1/Audio` advertises
        // `audio/L24` and nothing else — so this is the receiver's
        // question, not video's (NMOS-FIX-01).
        let wanted = receiver
            .essence
            .media_type()
            .unwrap_or(lunalux_sdp::model::MediaType::Video);
        if model::essence_destination(&description, &wanted).is_none() {
            return Err(NmosError::NoTransportFile {
                name: receiver.display_name().to_string(),
                detail: format!("the stream description contains no {wanted}"),
            });
        }

        // **A receiver is handed one essence.** Measured against the bench
        // converter 2026-09-20, driving it by hand with a LunaLux
        // `sync-test` transport file — which describes a picture and its
        // beeps in one session, off one clock:
        //
        // | transport file | receiver | answer |
        // |---|---|---|
        // | video + audio | `SDI 1` | **400** `setRxPeerSDP Failed: SDP parsing` |
        // | video alone | `SDI 1` | 200 |
        // | audio alone | `SDI 1/Audio` | 200 |
        // | video + audio | `SDI 1/Audio` | **400**, the same refusal |
        //
        // So the box takes a description of the stream *that receiver*
        // decodes and refuses a description of several — which is the
        // whole shape of a spec 2110 device, where essences are separate
        // flows on separate receivers. Nothing about audio in particular:
        // the video half of a combined file was being refused just as
        // flatly, which is why NMOS-FIX-01's first patch of a `sync-test`
        // source to a converter failed outright rather than arriving
        // silent.
        //
        // Only when there *is* something else in the file. A sender that
        // publishes one essence — every transport file this project had
        // sent a converter before now, `lunalux-pattern bars` included —
        // is passed through byte for byte, so the path proven since M4-05
        // is the same path.
        let carved;
        let sdp_text = if description.media.iter().any(|m| m.media_type != wanted) {
            match model::carve(&description, &wanted) {
                Some(one) => {
                    carved = one.to_sdp_string();
                    carved.as_str()
                }
                None => sdp_text,
            }
        } else {
            sdp_text
        };
        match self.patch_receiver_with_sdp(receiver, sdp_text, enable, when) {
            Err(NmosError::Refused {
                status: 400,
                path,
                detail,
            }) if wanted == lunalux_sdp::model::MediaType::Video => {
                Err(
                    rate_refusal(receiver, &description, &path, &detail).unwrap_or(
                        NmosError::Refused {
                            status: 400,
                            path,
                            detail,
                        },
                    ),
                )
            }
            other => other,
        }
    }

    fn patch_receiver_with_sdp(
        &self,
        receiver: &Receiver,
        sdp_text: &str,
        enable: bool,
        when: &Activation,
    ) -> Result<(), NmosError> {
        let url = self.connection_api_for(&receiver.device_id)?.single(
            "receivers",
            &receiver.id,
            "staged",
        );
        let body = serde_json::json!({
            "sender_id": Value::Null,
            "master_enable": enable,
            "transport_file": {
                "type": "application/sdp",
                "data": sdp_text,
            },
            "activation": when.to_json(),
        })
        .to_string();
        let response = self
            .transport
            .request_url(Method::Patch, &url, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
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
        self.disconnect_receiver_at(receiver, &Activation::Immediate)
    }

    /// [`NmosClient::disconnect_receiver`], taking effect `when`.
    pub fn disconnect_receiver_at(
        &self,
        receiver: &Receiver,
        when: &Activation,
    ) -> Result<(), NmosError> {
        let url = self.connection_api_for(&receiver.device_id)?.single(
            "receivers",
            &receiver.id,
            "staged",
        );
        let body = serde_json::json!({
            "master_enable": false,
            "activation": when.to_json(),
        })
        .to_string();
        let response = self
            .transport
            .request_url(Method::Patch, &url, Some(&body))
            .map_err(|e| self.transport_error(e))?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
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
        let url =
            self.connection_api_for(&receiver.device_id)?
                .single("receivers", &receiver.id, which);
        let response = self.read_url(&url)?;
        if response.status == 404 {
            return Err(self.no_such_receiver(receiver));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
                detail: first_line(&response.body),
            });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|e| NmosError::NotAnNmosDevice {
                endpoint: self.endpoint(),
                detail: format!("{url} did not answer with JSON: {e}"),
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
        let url = self
            .connection_api_for(&sender.device_id)?
            .single("senders", &sender.id, which);
        let response = self.read_url(&url)?;
        if response.status == 404 {
            return Err(self.no_such_sender(sender));
        }
        if !response.is_success() {
            return Err(NmosError::Refused {
                status: response.status,
                path: url,
                detail: first_line(&response.body),
            });
        }
        let value: Value =
            serde_json::from_str(&response.body).map_err(|e| NmosError::NotAnNmosDevice {
                endpoint: self.endpoint(),
                detail: format!("{url} did not answer with JSON: {e}"),
            })?;
        Ok(ConnectionState {
            transmitting: value
                .get("master_enable")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            destination: first_destination(&value),
            receiver_id: value
                .get("receiver_id")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// A GET, retried through a busy device (see [`READ_ATTEMPTS`]).
    fn read(&self, path: &str) -> Result<crate::http::HttpResponse, NmosError> {
        let mut attempt = 1;
        loop {
            match self.transport.request(Method::Get, path, None) {
                Ok(response) => return Ok(response),
                // Both silences are worth another go: the blip this
                // exists for shows up as a refused connection, and a
                // device busy enough to refuse one is a device that can
                // also be slow enough to miss a deadline.
                Err(TransportError::Unreachable(_) | TransportError::TimedOut(_))
                    if attempt < self.read_attempts =>
                {
                    attempt += 1;
                    std::thread::sleep(RETRY_PAUSE);
                }
                Err(error) => return Err(self.transport_error(error)),
            }
        }
    }

    /// A GET of a URL a device published, retried the same way [`read`]
    /// retries a path — the busy-device blip M2-08 saw does not care which
    /// of the two the request came from.
    ///
    /// [`read`]: NmosClient::read
    fn read_url(&self, url: &str) -> Result<crate::http::HttpResponse, NmosError> {
        let mut attempt = 1;
        loop {
            match self.transport.request_url(Method::Get, url, None) {
                Ok(response) => return Ok(response),
                Err(TransportError::Unreachable(_) | TransportError::TimedOut(_))
                    if attempt < self.read_attempts =>
                {
                    attempt += 1;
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
            // Both are "the device did not answer" to a caller holding
            // an `NmosError`; the distinction R-25 needs is drawn by
            // `crate::health`, which reads the transport error itself.
            TransportError::Unreachable(detail) | TransportError::TimedOut(detail) => {
                NmosError::Unreachable {
                    endpoint: self.endpoint(),
                    detail,
                }
            }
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

/// Which essence each flow carries, by flow id.
type FlowEssences = Vec<(String, Essence)>;

/// The group a resource's IS-04 `tags` put it in, when it was tagged.
///
/// BCP-002-01's tag is an array of strings; the first usable entry wins,
/// because a resource in two groups is a device saying something this
/// controller has no way to act on and the alternative is acting on
/// neither.
fn group_hint(entry: &Value) -> Option<GroupHint> {
    entry
        .get("tags")?
        .get(GROUP_HINT_TAG)?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find_map(GroupHint::parse)
}

/// The largest datagram a receiver says it takes: the biggest
/// [`MAX_UDP_CAP`] `maximum` across its `caps.constraint_sets` (IS-04
/// lets a receiver list several sets, any one of which it accepts).
/// `None` when no set names it — the standard size, not "no limit".
fn max_udp_cap(entry: &Value) -> Option<u32> {
    entry
        .get("caps")?
        .get("constraint_sets")?
        .as_array()?
        .iter()
        .filter_map(|set| set.get(MAX_UDP_CAP)?.get("maximum")?.as_u64())
        .filter_map(|max| u32::try_from(max).ok())
        .max()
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

/// A string field of a JSON object, empty when the device left it out.
/// IS-04's `subscription.active` on a sender or receiver (N-26): for a
/// sender, what IS-05 `master_enable` says; for a receiver, whether it is
/// switched on. False when the node does not say.
fn subscription_active(entry: &Value) -> bool {
    entry
        .get("subscription")
        .and_then(|subscription| subscription.get("active"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn text(entry: &Value, field: &str) -> String {
    entry
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Which of the two transport-file locations was asked, for the detail a
/// failure carries — the difference between "the node said the stream is
/// here and it is not" and "LunaLux had to guess".
fn where_from(published: bool) -> &'static str {
    if published {
        "the address the sender published"
    } else {
        "no address published, so the connection API was asked"
    }
}

/// A 400 for a picture at the one frame rate a converter has been measured
/// refusing, named as that — or `None`, leaving the generic refusal.
///
/// The bench converter answers a 30 fps description with a bare `400 SDP
/// format refused`, at 720p and 1080p alike, and takes the same stream at 60
/// (NMOS-FIX-01, 2026-09-21; OBS at the 2026-09-23 bench). The generic
/// advice for a refusal — try again, then power-cycle — is exactly wrong for
/// it, and cost a bench session a converter reboot to learn. Only the
/// measured rate is named: a 400 for anything else is not guessed at.
fn rate_refusal(
    receiver: &Receiver,
    description: &StreamDescription,
    path: &str,
    detail: &str,
) -> Option<NmosError> {
    let video = description
        .media
        .iter()
        .filter_map(|media| media.video_format.as_ref())
        .next()?;
    let rate = video.exactframerate;
    if rate.den == 0 || rate.num != 30 * rate.den {
        return None;
    }
    Some(NmosError::RateRefused {
        name: receiver.display_name().to_string(),
        width: video.width,
        height: video.height,
        rate: "30".to_string(),
        detail: if detail.is_empty() {
            format!("HTTP 400 from {path}")
        } else {
            format!("HTTP 400 from {path}: {detail}")
        },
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

    /// ADR 0035 decision 4, read back: the cap a LunaLux receiver writes
    /// (`lunalux-nmos-node`'s `constraint_sets`), the largest of several
    /// sets, and nothing at all for a receiver that names none.
    #[test]
    fn a_receivers_max_udp_cap_is_read_from_its_constraint_sets() {
        let lunalux = serde_json::json!({ "caps": {
            "media_types": ["video/raw"],
            "constraint_sets": [{ "urn:x-lunalux:cap:transport:max_udp": { "maximum": 8960 } }],
        }});
        assert_eq!(max_udp_cap(&lunalux), Some(8960));
        let two_sets = serde_json::json!({ "caps": { "constraint_sets": [
            { "urn:x-lunalux:cap:transport:max_udp": { "maximum": 1460 } },
            { "urn:x-nmos:cap:format:grain_rate": { "enum": [] } },
            { "urn:x-lunalux:cap:transport:max_udp": { "maximum": 8960 } },
        ]}});
        assert_eq!(max_udp_cap(&two_sets), Some(8960));
        assert_eq!(
            max_udp_cap(&serde_json::json!({ "caps": { "media_types": [] } })),
            None
        );
        assert_eq!(max_udp_cap(&serde_json::json!({})), None);
    }
}
