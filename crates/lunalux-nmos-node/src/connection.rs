//! The IS-05 Connection API's data model: what a receiver or a sender is
//! staged to do, what it is actually doing, and the rules for moving one to
//! the other.
//!
//! [`crate::is05`] is the HTTP surface over this, the way [`crate::api`] is
//! the HTTP surface over [`crate::registry`]. Nothing here knows that HTTP
//! exists.
//!
//! # Two documents, and why the split is the whole design
//!
//! A receiver has a **staged** document — what a controller has asked for
//! but not yet committed — and an **active** one, what it is doing now. A
//! controller PATCHes staged as many times as it likes and nothing happens;
//! an *activation* copies staged onto active in one step. That is what lets
//! a plant cut several receivers at the same instant, and it is why a
//! partial PATCH must merge rather than replace: a controller that sets
//! only `master_enable` has not said anything about the multicast group and
//! must not be treated as having cleared it.
//!
//! # Where the parameters actually come from
//!
//! Almost every real activation this project has seen arrives as a
//! **transport file** rather than as transport parameters — our own client
//! sends one (`lunalux-nmos`'s `patch_receiver`, hardware-proven since
//! M4-05), because the senders it routes are things like `lunalux-pattern`
//! that publish an SDP and never register with anybody. IS-05 allows
//! exactly this and says the receiver resolves its own parameters from the
//! file. So staging a transport file here parses it and fills in
//! `multicast_ip`, `destination_port` and `source_ip` — which is what makes
//! `active` readable by a controller afterwards, and is the behaviour the
//! bench converter has always had.

use lunalux_sdp::model::MediaType;
use serde_json::{json, Map, Value};

use crate::uuid::Uuid;
use crate::version::ResourceVersion;

/// The port a receiver falls back to when nothing has said otherwise.
///
/// IS-05 forbids `"auto"` in an *active* document — the receiver has to
/// have decided — so something has to be decided even when a controller
/// staged nothing and sent no transport file. 5004 is ST 2110's own
/// customary first port and the one every stream this project has sent or
/// received uses.
const DEFAULT_RTP_PORT: u16 = 5004;

/// The literal IS-05 uses for "you choose".
pub(crate) const AUTO: &str = "auto";

/// How a staged document becomes the active one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivationMode {
    Immediate,
    ScheduledAbsolute,
    ScheduledRelative,
}

impl ActivationMode {
    pub(crate) fn parse(text: &str) -> Option<ActivationMode> {
        match text {
            "activate_immediate" => Some(ActivationMode::Immediate),
            "activate_scheduled_absolute" => Some(ActivationMode::ScheduledAbsolute),
            "activate_scheduled_relative" => Some(ActivationMode::ScheduledRelative),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ActivationMode::Immediate => "activate_immediate",
            ActivationMode::ScheduledAbsolute => "activate_scheduled_absolute",
            ActivationMode::ScheduledRelative => "activate_scheduled_relative",
        }
    }

    fn is_scheduled(self) -> bool {
        !matches!(self, ActivationMode::Immediate)
    }
}

/// The `activation` object of a staged or active document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Activation {
    pub(crate) mode: Option<ActivationMode>,
    /// What the controller asked for, verbatim, in the `<sec>:<nsec>` TAI
    /// spelling IS-05 uses. Kept as the controller wrote it because that is
    /// what a `GET staged` has to echo back.
    pub(crate) requested_time: Option<String>,
    /// When the activation happened, or is going to.
    pub(crate) activation_time: Option<ResourceVersion>,
}

impl Activation {
    fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.map(|mode| json!(mode.as_str())).unwrap_or(Value::Null),
            "requested_time": self
                .requested_time
                .as_ref()
                .map(|time| json!(time))
                .unwrap_or(Value::Null),
            "activation_time": self
                .activation_time
                .map(|time| json!(time.to_string()))
                .unwrap_or(Value::Null),
        })
    }

    /// Whether this activation is waiting for a moment that has not come.
    pub(crate) fn is_pending(&self) -> bool {
        self.mode.is_some_and(ActivationMode::is_scheduled)
    }

    /// Whether a scheduled activation's moment has arrived.
    pub(crate) fn is_due(&self, now: ResourceVersion) -> bool {
        self.is_pending() && self.activation_time.is_some_and(|at| at <= now)
    }
}

/// A transport file as a controller supplied it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct TransportFile {
    /// `application/sdp`, or whatever else a controller claimed.
    pub(crate) kind: Option<String>,
    pub(crate) data: Option<String>,
}

impl TransportFile {
    fn to_json(&self) -> Value {
        json!({
            "type": self.kind.as_ref().map(|k| json!(k)).unwrap_or(Value::Null),
            "data": self.data.as_ref().map(|d| json!(d)).unwrap_or(Value::Null),
        })
    }
}

/// A number that may still be `"auto"` — IS-05 allows either spelling in a
/// staged document and neither ambiguity in an active one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Port {
    Auto,
    Fixed(u16),
}

impl Port {
    fn to_json(&self) -> Value {
        match self {
            Port::Auto => json!(AUTO),
            Port::Fixed(port) => json!(port),
        }
    }
}

/// One leg's RTP receiver transport parameters.
///
/// One leg only: this node has no redundant (ST 2022-7) receivers, and a
/// second leg would be a claim about a second interface it does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceiverParams {
    pub(crate) source_ip: Option<String>,
    pub(crate) multicast_ip: Option<String>,
    /// The address on this machine to join from. `"auto"` until resolved.
    pub(crate) interface_ip: String,
    pub(crate) destination_port: Port,
    pub(crate) rtp_enabled: bool,
}

impl Default for ReceiverParams {
    fn default() -> Self {
        Self {
            source_ip: None,
            multicast_ip: None,
            interface_ip: AUTO.to_string(),
            destination_port: Port::Auto,
            rtp_enabled: true,
        }
    }
}

impl ReceiverParams {
    fn to_json(&self) -> Value {
        json!({
            "source_ip": self.source_ip.as_ref().map(|ip| json!(ip)).unwrap_or(Value::Null),
            "multicast_ip": self
                .multicast_ip
                .as_ref()
                .map(|ip| json!(ip))
                .unwrap_or(Value::Null),
            "interface_ip": self.interface_ip,
            "destination_port": self.destination_port.to_json(),
            "rtp_enabled": self.rtp_enabled,
        })
    }

    /// Applies whatever a controller sent in one leg of a PATCH.
    ///
    /// Merges: a key that is absent means "leave it alone", which is the
    /// difference between a controller enabling a receiver and a controller
    /// clearing where it was pointed.
    fn merge(&mut self, patch: &Map<String, Value>) -> Result<(), String> {
        for (key, value) in patch {
            match (key.as_str(), value) {
                ("source_ip", Value::Null) => self.source_ip = None,
                ("source_ip", Value::String(ip)) => self.source_ip = Some(ip.clone()),
                ("multicast_ip", Value::Null) => self.multicast_ip = None,
                ("multicast_ip", Value::String(ip)) => self.multicast_ip = Some(ip.clone()),
                ("interface_ip", Value::String(ip)) => self.interface_ip = ip.clone(),
                ("destination_port", Value::String(text)) if text == AUTO => {
                    self.destination_port = Port::Auto
                }
                ("destination_port", Value::Number(number)) => {
                    let port = number
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .ok_or_else(|| format!("{number} is not a port number"))?;
                    self.destination_port = Port::Fixed(port);
                }
                ("rtp_enabled", Value::Bool(on)) => self.rtp_enabled = *on,
                (name, value) => {
                    return Err(format!(
                        "{name} is not a transport parameter this receiver has, or {value} is not \
                         a value it can take"
                    ))
                }
            }
        }
        Ok(())
    }

    /// Resolves every `"auto"` into something concrete, which is what an
    /// *active* document is not allowed to be without.
    ///
    /// `interface_address` is the address this node reaches the network by;
    /// it is the only sensible answer to "which of this machine's
    /// interfaces", since the node advertises exactly one.
    fn resolve(&mut self, interface_address: &str) {
        if self.interface_ip == AUTO {
            self.interface_ip = interface_address.to_string();
        }
        if self.destination_port == Port::Auto {
            self.destination_port = Port::Fixed(DEFAULT_RTP_PORT);
        }
    }
}

/// One receiver's staged or active document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ConnectionState {
    pub(crate) sender_id: Option<Uuid>,
    pub(crate) master_enable: bool,
    pub(crate) activation: Activation,
    pub(crate) transport_file: TransportFile,
    pub(crate) params: ReceiverParams,
}

impl ConnectionState {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "sender_id": self
                .sender_id
                .map(|id| json!(id.to_string()))
                .unwrap_or(Value::Null),
            "master_enable": self.master_enable,
            "activation": self.activation.to_json(),
            "transport_file": self.transport_file.to_json(),
            "transport_params": [self.params.to_json()],
        })
    }

    /// Where this receiver is pointed, when it has been told.
    pub(crate) fn destination(&self) -> Option<(String, u16)> {
        let group = self.multicast_group()?;
        let port = match self.params.destination_port {
            Port::Fixed(port) => port,
            Port::Auto => DEFAULT_RTP_PORT,
        };
        Some((group, port))
    }

    fn multicast_group(&self) -> Option<String> {
        let group = self.params.multicast_ip.as_ref()?;
        (group != AUTO && !group.is_empty()).then(|| group.clone())
    }

    /// The stream description a controller supplied, if it supplied one.
    pub(crate) fn sdp(&self) -> Option<&str> {
        self.transport_file
            .data
            .as_deref()
            .filter(|sdp| !sdp.trim().is_empty())
    }
}

/// One leg's RTP **sender** transport parameters.
///
/// One leg, for the same reason a receiver has one: this node advertises a
/// single interface, and a second leg would be a claim about a second one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SenderParams {
    /// The address on this machine the stream leaves from.
    pub(crate) source_ip: String,
    /// The multicast group it is sent to.
    pub(crate) destination_ip: Option<String>,
    pub(crate) source_port: Port,
    pub(crate) destination_port: Port,
    pub(crate) rtp_enabled: bool,
}

impl Default for SenderParams {
    fn default() -> Self {
        Self {
            source_ip: AUTO.to_string(),
            destination_ip: None,
            source_port: Port::Auto,
            destination_port: Port::Auto,
            rtp_enabled: true,
        }
    }
}

impl SenderParams {
    fn to_json(&self) -> Value {
        json!({
            "source_ip": self.source_ip,
            "destination_ip": self
                .destination_ip
                .as_ref()
                .map(|ip| json!(ip))
                .unwrap_or(Value::Null),
            "source_port": self.source_port.to_json(),
            "destination_port": self.destination_port.to_json(),
            "rtp_enabled": self.rtp_enabled,
        })
    }

    /// Applies one leg of a PATCH, merging the way a receiver's does.
    ///
    /// **Where this sender sends is not a controller's to choose.** It is a
    /// LunaLux setting — the multicast group this machine is configured to
    /// send on — and the stream is generated to match it, so a value that
    /// disagrees with `wire` is refused by name rather than accepted and
    /// then quietly not done. `"auto"` always means "whatever you already
    /// send on", which is the answer every controller wants here.
    fn merge(&mut self, patch: &Map<String, Value>, wire: &SenderWire) -> Result<(), String> {
        for (key, value) in patch {
            match (key.as_str(), value) {
                ("source_ip", Value::String(ip)) if ip == AUTO => self.source_ip = AUTO.to_string(),
                ("source_ip", Value::String(ip)) => {
                    check_fixed("source_ip", ip, wire.source_ip.as_deref())?;
                    self.source_ip = ip.clone();
                }
                ("destination_ip", Value::String(ip)) if ip == AUTO => self.destination_ip = None,
                ("destination_ip", Value::String(ip)) => {
                    check_fixed("destination_ip", ip, wire.destination_ip.as_deref())?;
                    self.destination_ip = Some(ip.clone());
                }
                ("source_port", Value::String(text)) if text == AUTO => {
                    self.source_port = Port::Auto
                }
                ("source_port", Value::Number(number)) => {
                    self.source_port = Port::Fixed(read_port(number)?)
                }
                ("destination_port", Value::String(text)) if text == AUTO => {
                    self.destination_port = Port::Auto
                }
                ("destination_port", Value::Number(number)) => {
                    let port = read_port(number)?;
                    check_fixed(
                        "destination_port",
                        &port.to_string(),
                        wire.destination_port.map(|p| p.to_string()).as_deref(),
                    )?;
                    self.destination_port = Port::Fixed(port);
                }
                ("rtp_enabled", Value::Bool(on)) => self.rtp_enabled = *on,
                (name, value) => {
                    return Err(format!(
                        "{name} is not a transport parameter this sender has, or {value} is not \
                         a value it can take"
                    ))
                }
            }
        }
        Ok(())
    }

    /// Resolves every `"auto"` from what this sender actually puts on the
    /// wire — an active document may contain none (IS-05).
    fn resolve(&mut self, wire: &SenderWire) {
        if self.source_ip == AUTO {
            self.source_ip = wire
                .source_ip
                .clone()
                .unwrap_or_else(|| "0.0.0.0".to_string());
        }
        if self.destination_ip.is_none() {
            self.destination_ip.clone_from(&wire.destination_ip);
        }
        if self.destination_port == Port::Auto {
            self.destination_port = Port::Fixed(wire.destination_port.unwrap_or(DEFAULT_RTP_PORT));
        }
        if self.source_port == Port::Auto {
            self.source_port = Port::Fixed(wire.source_port.unwrap_or(DEFAULT_RTP_PORT));
        }
    }
}

/// A parameter this sender cannot be talked out of, and what a controller
/// asked for instead.
fn check_fixed(name: &str, asked: &str, actual: Option<&str>) -> Result<(), String> {
    match actual {
        Some(actual) if actual == asked => Ok(()),
        Some(actual) => Err(format!(
            "This sender sends to {actual}; {name} is a LunaLux setting on the machine \
             generating the stream, not something a controller can move it to. Send \
             {name}: \"auto\" to take it as it is."
        )),
        None => Err(format!(
            "This sender has not said what its {name} is yet, so it cannot be held to \
             {asked}. Send {name}: \"auto\" to take it as it is."
        )),
    }
}

fn read_port(number: &serde_json::Number) -> Result<u16, String> {
    number
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .ok_or_else(|| format!("{number} is not a port number"))
}

/// What a sender's own transport file says it is putting on the wire.
///
/// A sender here does not *take* a transport file, it publishes one — so
/// this is read out of the SDP the host registered rather than out of
/// anything a controller sent, and it is the answer to every `"auto"` in a
/// staged document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SenderWire {
    pub(crate) source_ip: Option<String>,
    pub(crate) destination_ip: Option<String>,
    pub(crate) source_port: Option<u16>,
    pub(crate) destination_port: Option<u16>,
}

/// Reads what a sender is sending out of its own transport file.
pub(crate) fn sender_wire(sdp: &str) -> SenderWire {
    let Ok(parsed) = lunalux_sdp::parse(sdp) else {
        return SenderWire::default();
    };
    let description = &parsed.description;
    let Some(video) = description
        .media
        .iter()
        .find(|media| media.media_type == lunalux_sdp::model::MediaType::Video)
    else {
        return SenderWire::default();
    };
    SenderWire {
        // The `o=` line is where a sender says which of its own addresses
        // the stream leaves by, and an `incl` source filter repeats it.
        source_ip: video
            .source_filter
            .as_ref()
            .filter(|filter| filter.mode == lunalux_sdp::model::FilterMode::Incl)
            .and_then(|filter| filter.src_addresses.first())
            .cloned()
            .or_else(|| Some(description.origin.unicast_address.clone()))
            .filter(|address| !address.is_empty()),
        destination_ip: video
            .connection
            .as_ref()
            .or(description.connection.as_ref())
            .map(|connection| connection.address.clone()),
        // ST 2110 senders send from the port they send to, which is what
        // every SDP this project generates describes.
        source_port: Some(video.port),
        destination_port: Some(video.port),
    }
}

/// One sender's staged or active document.
///
/// The mirror of [`ConnectionState`], and deliberately a separate type:
/// IS-05 gives a sender a `receiver_id` where a receiver has a `sender_id`,
/// gives it no `transport_file` to accept (it publishes one instead), and
/// gives its transport parameters different names. Sharing one struct
/// between the two would mean a document that answers questions it has no
/// business answering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SenderConnectionState {
    pub(crate) receiver_id: Option<Uuid>,
    pub(crate) master_enable: bool,
    pub(crate) activation: Activation,
    pub(crate) params: SenderParams,
}

impl SenderConnectionState {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "receiver_id": self
                .receiver_id
                .map(|id| json!(id.to_string()))
                .unwrap_or(Value::Null),
            "master_enable": self.master_enable,
            "activation": self.activation.to_json(),
            "transport_params": [self.params.to_json()],
        })
    }

    /// Where this sender is sending, when it has settled on somewhere.
    pub(crate) fn destination(&self) -> Option<(String, u16)> {
        let group = self
            .params
            .destination_ip
            .as_ref()
            .filter(|group| *group != AUTO && !group.is_empty())?;
        let port = match self.params.destination_port {
            Port::Fixed(port) => port,
            Port::Auto => DEFAULT_RTP_PORT,
        };
        Some((group.clone(), port))
    }
}

/// What a PATCH onto a sender asked for, once it has been understood.
#[derive(Debug)]
pub(crate) struct StagedSenderPatch {
    pub(crate) state: SenderConnectionState,
    pub(crate) requested: Option<ActivationMode>,
}

/// Reads a PATCH body onto a copy of a sender's staged document.
///
/// Validated whole before anything is stored, exactly as a receiver's is.
pub(crate) fn apply_sender_patch(
    current: &SenderConnectionState,
    body: &Value,
    wire: &SenderWire,
) -> Result<StagedSenderPatch, String> {
    let object = body
        .as_object()
        .ok_or_else(|| "A staged document has to be a JSON object.".to_string())?;
    let mut state = current.clone();
    let mut requested = None;

    for (key, value) in object {
        match (key.as_str(), value) {
            ("receiver_id", Value::Null) => state.receiver_id = None,
            ("receiver_id", Value::String(id)) => {
                state.receiver_id = Some(Uuid::parse(id).ok_or_else(|| {
                    format!("{id:?} is not the id of a receiver — ids are UUIDs.")
                })?)
            }
            ("master_enable", Value::Bool(on)) => state.master_enable = *on,
            ("transport_params", Value::Array(legs)) => {
                if legs.len() != 1 {
                    return Err(format!(
                        "This sender has one leg, and {} were sent. It is not a redundant \
                         (ST 2022-7) sender.",
                        legs.len()
                    ));
                }
                let leg = legs[0]
                    .as_object()
                    .ok_or_else(|| "A transport parameter leg has to be an object.".to_string())?;
                state.params.merge(leg, wire)?;
            }
            ("activation", Value::Null) => state.activation = Activation::default(),
            ("activation", Value::Object(activation)) => {
                requested = read_sender_activation(&mut state, activation)?;
            }
            (name, _) => {
                return Err(format!(
                    "{name} is not something a sender's staged document has."
                ))
            }
        }
    }
    Ok(StagedSenderPatch { state, requested })
}

/// Moves a sender's staged document onto its active one.
pub(crate) fn activate_sender(
    staged: &SenderConnectionState,
    wire: &SenderWire,
    at: ResourceVersion,
) -> SenderConnectionState {
    let mut active = staged.clone();
    active.params.resolve(wire);
    active.activation.activation_time = Some(at);
    active
}

/// An `active` document for a sender no controller has ever touched: not
/// transmitting, and perfectly clear about where it would send if it were.
pub(crate) fn sender_idle(wire: &SenderWire) -> SenderConnectionState {
    let mut state = SenderConnectionState::default();
    state.params.resolve(wire);
    state
}

/// The same document, describing a stream that has moved.
///
/// A standing sender is declared with the transport file it *will* produce
/// and re-registered with the one it actually did, so its active document
/// has to follow the wire rather than keep repeating what was predicted.
/// Everything a controller decided — whether it is on, and which receiver
/// it named — is kept; only the addresses, which were never a controller's
/// to choose, are read again.
pub(crate) fn retarget_sender(
    state: &SenderConnectionState,
    wire: &SenderWire,
) -> SenderConnectionState {
    let mut moved = SenderConnectionState {
        params: SenderParams {
            rtp_enabled: state.params.rtp_enabled,
            ..SenderParams::default()
        },
        ..state.clone()
    };
    moved.params.resolve(wire);
    moved
}

/// A sender's staged document immediately after an activation.
pub(crate) fn clear_sender_activation(staged: &SenderConnectionState) -> SenderConnectionState {
    SenderConnectionState {
        activation: Activation::default(),
        ..staged.clone()
    }
}

/// Everything a sender has to say about what it will accept.
///
/// The two addresses are pinned to what it actually sends: a constraint
/// with one value in it is IS-05's own way of saying "this is not yours to
/// move", and it is what stops a controller staging a destination this
/// machine would never send to and then wondering why nothing arrives.
pub(crate) fn sender_constraints(wire: &SenderWire) -> Value {
    let fixed = |value: Option<String>| match value {
        Some(value) => json!({ "enum": [value] }),
        None => json!({}),
    };
    json!([{
        "source_ip": fixed(wire.source_ip.clone()),
        "destination_ip": fixed(wire.destination_ip.clone()),
        "source_port": { "minimum": 1, "maximum": 65535 },
        "destination_port": fixed(wire.destination_port.map(|port| port.to_string())),
        "rtp_enabled": {},
    }])
}

/// What a PATCH asked for, once it has been understood.
#[derive(Debug)]
pub(crate) struct StagedPatch {
    pub(crate) state: ConnectionState,
    /// The activation the controller asked for, if any.
    pub(crate) requested: Option<ActivationMode>,
}

/// Reads a PATCH body onto a copy of the current staged document.
///
/// Everything is validated *before* anything is stored: a controller that
/// sends one bad parameter among five good ones gets a 400 and an unchanged
/// receiver, rather than a receiver half-way to somewhere neither side
/// asked for.
///
/// `essence` is which kind of `m=` section this receiver takes — video for
/// every receiver before N-10, audio for an OBS source's sound — and so
/// which section of a transport file its parameters are read from.
pub(crate) fn apply_patch(
    current: &ConnectionState,
    body: &Value,
    essence: MediaType,
) -> Result<StagedPatch, String> {
    let object = body
        .as_object()
        .ok_or_else(|| "A staged document has to be a JSON object.".to_string())?;
    let mut state = current.clone();
    let mut requested = None;

    for (key, value) in object {
        match (key.as_str(), value) {
            ("sender_id", Value::Null) => state.sender_id = None,
            ("sender_id", Value::String(id)) => {
                state.sender_id =
                    Some(Uuid::parse(id).ok_or_else(|| {
                        format!("{id:?} is not the id of a sender — ids are UUIDs.")
                    })?)
            }
            ("master_enable", Value::Bool(on)) => state.master_enable = *on,
            ("transport_file", Value::Null) => state.transport_file = TransportFile::default(),
            ("transport_file", Value::Object(file)) => {
                state.transport_file = TransportFile {
                    kind: string_or_null(file.get("type"))?,
                    data: string_or_null(file.get("data"))?,
                };
            }
            ("transport_params", Value::Array(legs)) => {
                if legs.len() != 1 {
                    return Err(format!(
                        "This receiver has one leg, and {} were sent. It is not a redundant \
                         (ST 2022-7) receiver.",
                        legs.len()
                    ));
                }
                let leg = legs[0]
                    .as_object()
                    .ok_or_else(|| "A transport parameter leg has to be an object.".to_string())?;
                state.params.merge(leg)?;
            }
            ("activation", Value::Null) => state.activation = Activation::default(),
            ("activation", Value::Object(activation)) => {
                requested = read_activation(&mut state, activation)?;
            }
            (name, _) => {
                return Err(format!(
                    "{name} is not something a receiver's staged document has."
                ))
            }
        }
    }

    // A transport file is the usual way a stream arrives here, and IS-05
    // says the receiver works its own parameters out from it. Doing that
    // at staging time rather than at activation is what makes `GET staged`
    // show a controller what it is about to commit to.
    if let Some(sdp) = state.sdp().map(str::to_string) {
        resolve_from_transport_file(&mut state, &sdp, essence);
    }
    Ok(StagedPatch { state, requested })
}

fn read_activation(
    state: &mut ConnectionState,
    activation: &Map<String, Value>,
) -> Result<Option<ActivationMode>, String> {
    let mode = match activation.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(mode)) => Some(ActivationMode::parse(mode).ok_or_else(|| {
            format!("{mode:?} is not a way this node knows how to switch a resource over.")
        })?),
        Some(other) => return Err(format!("{other} is not an activation mode.")),
    };
    let requested_time = match activation.get("requested_time") {
        None | Some(Value::Null) => None,
        Some(Value::String(time)) => Some(time.clone()),
        Some(other) => return Err(format!("{other} is not a time.")),
    };

    match (mode, &requested_time) {
        (Some(ActivationMode::Immediate), Some(_)) => {
            return Err(
                "An immediate switch-over happens now, so it cannot also be asked for at a \
                 particular time."
                    .to_string(),
            )
        }
        (Some(mode), None) if mode.is_scheduled() => {
            return Err("A scheduled switch-over needs the time it should happen at.".to_string())
        }
        (None, Some(_)) => {
            return Err(
                "A time was given with no mode saying what should happen at it.".to_string(),
            )
        }
        _ => {}
    }
    if let Some(time) = &requested_time {
        ResourceVersion::parse(time).ok_or_else(|| {
            format!("{time:?} is not a time — times are written <seconds>:<nanoseconds>.")
        })?;
    }

    state.activation = Activation {
        mode,
        requested_time,
        activation_time: None,
    };
    Ok(mode)
}

/// The same activation rules a receiver's PATCH is held to, applied to a
/// sender's document. The rules are IS-05's, not the resource's, so they
/// are written once and read onto whichever document is being staged.
fn read_sender_activation(
    state: &mut SenderConnectionState,
    activation: &Map<String, Value>,
) -> Result<Option<ActivationMode>, String> {
    let mut carrier = ConnectionState::default();
    let mode = read_activation(&mut carrier, activation)?;
    state.activation = carrier.activation;
    Ok(mode)
}

fn string_or_null(value: Option<&Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(format!("{other} should have been text.")),
    }
}

/// Fills in the transport parameters an SDP already answers.
///
/// A parameter the controller set explicitly in the same PATCH is left
/// alone only where the SDP has nothing to say; where both speak, the
/// transport file wins, because it describes the stream that actually
/// exists and the parameters describe what somebody typed.
///
/// Read from the first section of the receiver's own essence. A file with
/// both — a LunaLux pattern's, carried to an audio receiver by a
/// controller that follows the sound (NMOS-FIX-01) — names two groups, and
/// the one this receiver joins is the one it will be listening on.
fn resolve_from_transport_file(state: &mut ConnectionState, sdp: &str, essence: MediaType) {
    let Ok(parsed) = lunalux_sdp::parse(sdp) else {
        return;
    };
    let description = &parsed.description;
    let Some(section) = description
        .media
        .iter()
        .find(|media| media.media_type == essence)
    else {
        return;
    };
    if let Some(connection) = section
        .connection
        .as_ref()
        .or(description.connection.as_ref())
    {
        state.params.multicast_ip = Some(connection.address.clone());
    }
    state.params.destination_port = Port::Fixed(section.port);
    // `source-filter` is how an SDP names the machine sending, which is
    // exactly IS-05's `source_ip`. Absent is normal and means "any", and an
    // exclusion filter says which source *not* to take — neither is a
    // source address, so neither is written down as one.
    state.params.source_ip = section
        .source_filter
        .as_ref()
        .filter(|filter| filter.mode == lunalux_sdp::model::FilterMode::Incl)
        .and_then(|filter| filter.src_addresses.first())
        .cloned();
}

/// Everything a receiver has to say about what it will accept.
///
/// IS-05 wants one constraints object per leg, naming every transport
/// parameter the receiver supports. An empty object against a parameter
/// means "no constraint beyond its type", which is the honest answer for
/// most of these: this receiver joins whatever group it is given.
pub(crate) fn receiver_constraints(interface_address: &str) -> Value {
    json!([{
        "source_ip": {},
        "multicast_ip": {},
        // The one real constraint: this node advertises one interface, so
        // that is the only address it can listen on.
        "interface_ip": { "enum": [interface_address] },
        "destination_port": { "minimum": 1, "maximum": 65535 },
        "rtp_enabled": {},
    }])
}

/// Moves a staged document onto the active one.
///
/// The active document is the staged one with every `"auto"` decided and
/// the activation recorded as having happened — IS-05 is explicit that an
/// active document contains no unresolved parameters, because a controller
/// reading it is asking what the receiver *is doing*, and "it will work it
/// out" is not an answer to that.
pub(crate) fn activate(
    staged: &ConnectionState,
    interface_address: &str,
    at: ResourceVersion,
) -> ConnectionState {
    let mut active = staged.clone();
    active.params.resolve(interface_address);
    // The active document **keeps** the mode and the requested time. They
    // are not a leftover intention: IS-05 defines `/active`'s activation as
    // the record of *how* this receiver came to be doing what it is doing,
    // and a controller reconciling a scheduled cut reads them back to check
    // it landed the way it asked. (Measured, not assumed: the AMWA
    // IS-05-01 suite's `_check_perform_activation` requires
    // `active.activation.mode` to equal the mode used and, for a scheduled
    // activation, `requested_time` to equal the time asked for.)
    active.activation.activation_time = Some(at);
    active
}

/// An `active` document for a receiver nothing has ever routed to.
///
/// Not simply the default: IS-05 forbids `"auto"` anywhere in an active
/// document, and that holds before the first activation as much as after
/// it. A receiver that has never been used is not receiving, and is
/// perfectly clear about which interface and port it would use.
pub(crate) fn idle(interface_address: &str) -> ConnectionState {
    let mut state = ConnectionState::default();
    state.params.resolve(interface_address);
    state
}

/// What a staged document looks like immediately after an activation: the
/// same parameters, with the activation cleared so the next PATCH starts
/// from a clean intention.
pub(crate) fn clear_activation(staged: &ConnectionState) -> ConnectionState {
    ConnectionState {
        activation: Activation::default(),
        ..staged.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.100\r\n\
        s=LunaLux demo\r\n\
        t=0 0\r\n\
        m=video 6000 RTP/AVP 96\r\n\
        c=IN IP4 239.21.10.1/64\r\n\
        a=source-filter:incl IN IP4 239.21.10.1 10.0.0.100\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn patch(current: &ConnectionState, body: Value) -> Result<StagedPatch, String> {
        apply_patch(current, &body, MediaType::Video)
    }

    #[test]
    fn a_transport_file_answers_the_parameters_a_controller_did_not_have_to_send() {
        // This is the shape every patch this project has ever sent to real
        // hardware takes: no transport_params at all, just the SDP.
        let staged = patch(
            &ConnectionState::default(),
            json!({
                "sender_id": Value::Null,
                "master_enable": true,
                "transport_file": { "type": "application/sdp", "data": SDP },
            }),
        )
        .unwrap()
        .state;

        assert_eq!(staged.params.multicast_ip.as_deref(), Some("239.21.10.1"));
        assert_eq!(staged.params.destination_port, Port::Fixed(6000));
        assert_eq!(staged.params.source_ip.as_deref(), Some("10.0.0.100"));
        assert_eq!(staged.destination(), Some(("239.21.10.1".into(), 6000)));
        assert!(staged.master_enable);
    }

    /// A converter's `SDI 1/Audio` sender: its own file, sound only.
    const AUDIO_SDP: &str = "v=0\r\n\
        o=- 2 1 IN IP4 10.0.0.2\r\n\
        s=SDI 1/Audio\r\n\
        t=0 0\r\n\
        m=audio 5004 RTP/AVP 97\r\n\
        c=IN IP4 239.10.10.2/255\r\n\
        a=source-filter:incl IN IP4 239.10.10.2 10.0.0.2\r\n\
        a=rtpmap:97 L24/48000/16\r\n\
        a=ptime:0.125\r\n\
        a=mediaclk:direct=0\r\n";

    fn staged_with(sdp: &str, essence: MediaType) -> ConnectionState {
        apply_patch(
            &ConnectionState::default(),
            &json!({
                "master_enable": true,
                "transport_file": { "type": "application/sdp", "data": sdp },
            }),
            essence,
        )
        .unwrap()
        .state
    }

    /// N-10: an audio receiver resolves its group from the file's sound.
    /// Before, only `m=video` was read, and a receiver given an audio-only
    /// file said it was listening to nothing — a row a controller could
    /// not tell was routed.
    #[test]
    fn an_audio_receiver_reads_its_parameters_from_the_audio_section() {
        let staged = staged_with(AUDIO_SDP, MediaType::Audio);
        assert_eq!(staged.destination(), Some(("239.10.10.2".into(), 5004)));
        assert_eq!(staged.params.source_ip.as_deref(), Some("10.0.0.2"));

        // A file with both essences: each receiver takes its own group.
        let both = format!("{SDP}{}", &AUDIO_SDP[AUDIO_SDP.find("m=audio").unwrap()..]);
        assert_eq!(
            staged_with(&both, MediaType::Audio).destination(),
            Some(("239.10.10.2".into(), 5004))
        );
        assert_eq!(
            staged_with(&both, MediaType::Video).destination(),
            Some(("239.21.10.1".into(), 6000))
        );

        // And a video receiver given sound alone resolves nothing, as
        // before: it has no section of its own to read.
        assert_eq!(staged_with(AUDIO_SDP, MediaType::Video).destination(), None);
    }

    #[test]
    fn a_partial_patch_leaves_everything_it_did_not_mention_alone() {
        let first = patch(
            &ConnectionState::default(),
            json!({
                "master_enable": true,
                "transport_params": [{ "multicast_ip": "239.1.1.1", "destination_port": 5004 }],
            }),
        )
        .unwrap()
        .state;

        // Only master_enable this time: the group must survive.
        let second = patch(&first, json!({ "master_enable": false }))
            .unwrap()
            .state;
        assert!(!second.master_enable);
        assert_eq!(second.params.multicast_ip.as_deref(), Some("239.1.1.1"));
        assert_eq!(second.params.destination_port, Port::Fixed(5004));
    }

    #[test]
    fn an_active_document_has_no_auto_left_in_it() {
        let staged = patch(
            &ConnectionState::default(),
            json!({ "master_enable": true }),
        )
        .unwrap()
        .state;
        assert_eq!(staged.params.interface_ip, AUTO);
        assert_eq!(staged.params.destination_port, Port::Auto);

        let active = activate(&staged, "10.0.0.100", ResourceVersion::now());
        assert_eq!(active.params.interface_ip, "10.0.0.100");
        assert_eq!(
            active.params.destination_port,
            Port::Fixed(DEFAULT_RTP_PORT)
        );
        let json = active.to_json();
        assert_eq!(json["transport_params"][0]["interface_ip"], "10.0.0.100");
        assert!(json["activation"]["activation_time"].is_string());
        assert!(json["activation"]["mode"].is_null());
    }

    #[test]
    fn one_bad_parameter_changes_nothing_at_all() {
        let good = patch(
            &ConnectionState::default(),
            json!({ "transport_params": [{ "multicast_ip": "239.1.1.1" }] }),
        )
        .unwrap()
        .state;

        let error = patch(
            &good,
            json!({
                "master_enable": true,
                "transport_params": [{ "multicast_ip": "239.9.9.9", "nonsense": 1 }],
            }),
        )
        .unwrap_err();
        assert!(error.contains("nonsense"), "{error}");
        // The caller never got a new state, so `good` is what stands.
        assert_eq!(good.params.multicast_ip.as_deref(), Some("239.1.1.1"));
        assert!(!good.master_enable);
    }

    #[test]
    fn a_second_leg_is_refused_because_this_receiver_has_one() {
        let error = patch(
            &ConnectionState::default(),
            json!({ "transport_params": [{}, {}] }),
        )
        .unwrap_err();
        assert!(error.contains("one leg"), "{error}");
    }

    #[test]
    fn an_activation_has_to_make_sense_before_it_is_accepted() {
        for (body, expected) in [
            (
                json!({"activation": {"mode": "activate_immediate", "requested_time": "1:0"}}),
                "cannot also be asked for",
            ),
            (
                json!({"activation": {"mode": "activate_scheduled_absolute"}}),
                "needs the time",
            ),
            (json!({"activation": {"requested_time": "1:0"}}), "no mode"),
            (
                json!({"activation": {"mode": "activate_whenever"}}),
                "not a way this node knows how to switch",
            ),
            (
                json!({"activation": {"mode": "activate_scheduled_absolute",
                                      "requested_time": "not a time"}}),
                "not a time",
            ),
        ] {
            let error = patch(&ConnectionState::default(), body).unwrap_err();
            assert!(
                error.contains(expected),
                "{error} does not say {expected:?}"
            );
        }
    }

    #[test]
    fn an_immediate_activation_is_recognised_and_a_scheduled_one_is_pending() {
        let immediate = patch(
            &ConnectionState::default(),
            json!({"activation": {"mode": "activate_immediate"}}),
        )
        .unwrap();
        assert_eq!(immediate.requested, Some(ActivationMode::Immediate));
        assert!(!immediate.state.activation.is_pending());

        let scheduled = patch(
            &ConnectionState::default(),
            json!({"activation": {"mode": "activate_scheduled_relative",
                                  "requested_time": "5:0"}}),
        )
        .unwrap();
        assert!(scheduled.state.activation.is_pending());
        assert_eq!(
            scheduled.state.activation.requested_time.as_deref(),
            Some("5:0"),
            "a staged document echoes the time the controller asked for"
        );
    }

    #[test]
    fn clearing_an_activation_cancels_a_scheduled_one_and_keeps_the_parameters() {
        let scheduled = patch(
            &ConnectionState::default(),
            json!({
                "transport_params": [{ "multicast_ip": "239.1.1.1" }],
                "activation": {"mode": "activate_scheduled_relative", "requested_time": "5:0"},
            }),
        )
        .unwrap()
        .state;
        let cancelled = patch(&scheduled, json!({"activation": Value::Null}))
            .unwrap()
            .state;
        assert!(!cancelled.activation.is_pending());
        assert_eq!(cancelled.params.multicast_ip.as_deref(), Some("239.1.1.1"));
    }

    #[test]
    fn something_that_is_not_a_receiver_parameter_says_so_by_name() {
        let error = patch(&ConnectionState::default(), json!({ "flow_id": "x" })).unwrap_err();
        assert!(error.contains("flow_id"), "{error}");
        let error = patch(
            &ConnectionState::default(),
            json!({ "transport_params": [{ "source_port": 5004 }] }),
        )
        .unwrap_err();
        assert!(error.contains("source_port"), "{error}");
    }
}
