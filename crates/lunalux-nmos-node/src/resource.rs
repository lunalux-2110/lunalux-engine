//! The IS-04 data model, as much of it as LunaLux can fill in honestly.
//!
//! # The shape, and why it is worth getting right
//!
//! IS-04 does not have a flat list of "streams". A **node** is a machine.
//! It owns **devices**; a device owns **senders** and **receivers**. What a
//! sender carries is described separately: a **flow** (this picture, at
//! this size, in this colourspace) which comes from a **source** (the thing
//! generating pictures at all). A sender points at a flow, a flow points at
//! a source, and both point back at the device.
//!
//! That indirection is not ceremony. It is what lets a controller say "this
//! receiver wants *that* content" and survive the content being re-routed
//! through a different sender. Collapsing it — one sender resource with the
//! format inlined — would serve today's bench and break the first time
//! anything real asked a question about content rather than transport.
//!
//! # Modelled honestly, not exhaustively
//!
//! Everything IS-04 v1.3 *requires* of a node, device, generic source, raw
//! video flow and sender is here and true. Optional attributes are present
//! only where LunaLux actually knows the answer: no invented LLDP topology,
//! no `caps` we do not enforce, no clock we are not using. The one place
//! this crate has to choose rather than know is field order on interlaced
//! video, and [`VideoFlowFormat::from_description`] says so where it does
//! it.

use lunalux_sdp::model::{MediaType, Rational, Sampling, StreamDescription};
use serde_json::{json, Map, Value};

use crate::error::NodeError;
use crate::uuid::Uuid;
use crate::version::ResourceVersion;

/// The IS-05 Connection API version this crate implements.
///
/// One entry, same reasoning as [`API_VERSION`]: v1.1 is what the code
/// builds, so v1.1 is what the device's `controls` advertises. It is also
/// the version this project's own client has driven against hardware since
/// M2-08, and the one M6-05 taught it to *read* from a `controls` list
/// rather than assume.
pub const CONNECTION_API_VERSION: &str = "v1.1";

/// The control type that says where a device's Connection API is.
pub const SR_CTRL_URN: &str = "urn:x-nmos:control:sr-ctrl";

/// The transport every sender and receiver on this node speaks, as **IS-04**
/// names it: RTP to a multicast group, which is ST 2110's own.
pub const TRANSPORT: &str = "urn:x-nmos:transport:rtp.mcast";

/// The same transport as **IS-05** names it.
///
/// The two specifications deliberately differ in how specific they are, and
/// this is not a duplicate to keep in step: IS-05's own
/// `transporttype-response-schema` says "transport type URN base […] with
/// any subclassifications or versions removed", and its enum contains no
/// `.mcast` at all. IS-04 says *how* the stream travels because a
/// controller choosing a route needs to know; IS-05 says *which family of
/// transport parameters* the constraints below are about, and multicast and
/// unicast RTP have the same ones.
///
/// [`the_two_specifications_name_the_same_transport_at_different_depths`]
/// keeps the pair honest.
pub const TRANSPORT_BASE: &str = "urn:x-nmos:transport:rtp";

/// The IS-04 API version this crate implements.
///
/// One entry, and it is the truth: v1.3 is what the code below builds, so
/// v1.3 is what `/x-nmos/node/` lists. Claiming the v1.0–v1.2 lineage as
/// well — which the bench converter does — would mean serving those
/// versions' documents, which differ in more than their paths.
pub const API_VERSION: &str = "v1.3";

/// The clock every source on this node references.
///
/// One internal clock, because that is what LunaLux senders run on today:
/// free-running from the machine's own oscillator (R-18). When PTP lock
/// becomes something a sender can claim, this becomes a `clock_ptp` entry
/// and the sources keep referring to it by the same name.
pub const CLOCK_NAME: &str = "clk0";

/// One of this machine's network interfaces, as the node advertises it.
///
/// IS-04 wants a MAC address for `port_id` so that IS-06 topology
/// discovery can line a node's interfaces up with the switch ports they are
/// plugged into. An interface with no MAC — loopback, a tunnel — therefore
/// cannot be advertised, which is why [`NodeInterface::from_mac`] is the
/// only way to build one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInterface {
    /// The kernel's name (`en7`, `eth0`) — what a sender's
    /// `interface_bindings` refers to.
    pub name: String,
    /// LLDP chassis id. LunaLux does not speak LLDP, so this is the
    /// interface's own MAC: permitted by the schema, and true.
    pub chassis_id: String,
    /// LLDP port id: the interface's MAC, `xx-xx-xx-xx-xx-xx`.
    pub port_id: String,
}

impl NodeInterface {
    /// Describes the interface named `name` with hardware address `mac`.
    pub fn from_mac(name: impl Into<String>, mac: [u8; 6]) -> Self {
        let formatted = mac
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join("-");
        Self {
            name: name.into(),
            chassis_id: formatted.clone(),
            port_id: formatted,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "chassis_id": self.chassis_id,
            "port_id": self.port_id,
        })
    }
}

/// What a host tells this crate about the machine it is running on.
///
/// Handed in rather than discovered: library code never fetches settings
/// (`interfaces/configuration.md`), and "which address is this node
/// reachable at" is a question only the host can answer — it is the one
/// that opened the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeConfig {
    /// What a person calls this machine in a controller's list.
    pub label: String,
    pub description: String,
    /// The hostname or IP a controller reaches the Node API on. This ends
    /// up in `href` and in `api.endpoints`, so a wrong value here is a node
    /// that can be found and not talked to.
    pub host: String,
    /// The port the host is serving the Node API on.
    pub port: u16,
    /// The interfaces senders may bind to. May be empty — a machine with no
    /// media interface configured advertises none rather than guessing.
    pub interfaces: Vec<NodeInterface>,
    pub device_label: String,
    pub device_description: String,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            label: "LunaLux".to_string(),
            description: "LunaLux 2110".to_string(),
            host: "localhost".to_string(),
            port: 0,
            interfaces: Vec::new(),
            device_label: "LunaLux".to_string(),
            device_description: "LunaLux senders and receivers on this machine".to_string(),
        }
    }
}

impl NodeConfig {
    /// `http://host:port` — the base every URL this node publishes hangs
    /// off.
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
}

/// What a host asks this crate to advertise as a sender.
///
/// The `key` is the identity contract: the same key gets the same UUIDs
/// back on every launch ([`crate::Identity`]), so a host must derive it
/// from what the sender *is* ("demo", "loopback") and never from something
/// per-run like a timestamp or a process id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderRegistration {
    pub key: String,
    /// What a person sees in a controller. IS-04 labels are freeform, and
    /// this one is the whole reason a controller is easier than typing
    /// addresses — make it say what the thing is.
    pub label: String,
    pub description: String,
    /// The stream's transport file, verbatim. It is served at the sender's
    /// `manifest_href` and is where every flow attribute below is read
    /// from, so it must be the SDP the sender is actually transmitting.
    pub sdp: String,
    /// Which of the node's interfaces this sender leaves by. Names must be
    /// ones the node advertises, or a controller cannot line them up.
    pub interface_bindings: Vec<String>,
    /// Whether a controller may start and stop this sender over IS-05.
    ///
    /// `false` is a sender that exists only while something else is
    /// already generating its pictures — the shape every sender this crate
    /// hosted before M6-07 had, and still the right one for a stream a
    /// person started by hand. It is advertised in IS-04 and answers no
    /// connection management, because a PATCH a controller could send and
    /// watch do nothing is worse than an honest refusal.
    ///
    /// `true` is a **standing** sender: declared before it sends anything,
    /// listed under the connection API, and started by the activation
    /// itself. That is what M6-07 asks for — *"shouldn't a patch event
    /// start a source sending as soon as it's needed?"* — and what makes
    /// routing one gesture instead of two. A host that registers one must
    /// carry out every [`crate::SenderChange`] the node hands it.
    pub controllable: bool,
}

/// The picture a sender is carrying, as IS-04 describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFlowFormat {
    pub frame_width: u32,
    pub frame_height: u32,
    pub grain_rate: Rational,
    pub interlace_mode: &'static str,
    pub colorspace: String,
    /// Per-component sample grid and depth, which IS-04 wants spelled out
    /// rather than implied by a sampling name.
    pub components: Vec<Component>,
}

/// One colour component of a raw video flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
}

impl Component {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "width": self.width,
            "height": self.height,
            "bit_depth": self.bit_depth,
        })
    }
}

impl VideoFlowFormat {
    /// Reads a parsed transport file into the flow attributes IS-04 wants.
    ///
    /// `name` is only used to name the sender in any error.
    ///
    /// Two judgement calls, both made in the open:
    ///
    /// - **Field order on interlaced video is guessed.** ST 2110-20's fmtp
    ///   carries `interlace` and `segmented` but says nothing about which
    ///   field comes first, while IS-04 makes you pick. Segmented video is
    ///   `interlaced_psf`, which is knowable; anything else interlaced is
    ///   reported as `interlaced_tff`, the overwhelmingly common order for
    ///   the HD formats this project handles. Everything LunaLux itself
    ///   sends is progressive, so this only ever applies to a transport
    ///   file written by something else.
    /// - **Missing colorimetry is a refusal, not a default.** It is a
    ///   required ST 2110-20 parameter and IS-04 requires `colorspace`, so
    ///   filling in "BT709" would be publishing a guess as a fact — exactly
    ///   what a controller would then route on.
    pub fn from_description(name: &str, parsed: &StreamDescription) -> Result<Self, NodeError> {
        let media = parsed
            .media
            .iter()
            .find(|m| m.media_type == MediaType::Video)
            .ok_or_else(|| NodeError::NoVideo {
                name: name.to_string(),
            })?;
        let fmtp = media
            .video_format
            .as_ref()
            .ok_or_else(|| NodeError::UnusableFormat {
                name: name.to_string(),
                detail: "its video has no fmtp line, so its size and rate are unknown".to_string(),
            })?;

        let colorspace = fmtp
            .colorimetry
            .as_ref()
            .map(ToString::to_string)
            .ok_or_else(|| NodeError::UnusableFormat {
                name: name.to_string(),
                detail: "the fmtp line has no `colorimetry`, and IS-04 requires a flow to state \
                         its colourspace"
                    .to_string(),
            })?;

        if fmtp.exactframerate.den == 0 {
            return Err(NodeError::UnusableFormat {
                name: name.to_string(),
                detail: format!(
                    "its frame rate is written {}, which is not a rate",
                    fmtp.exactframerate
                ),
            });
        }

        let interlace_mode = match (fmtp.interlace, fmtp.segmented) {
            (false, _) => "progressive",
            (true, true) => "interlaced_psf",
            (true, false) => "interlaced_tff",
        };

        Ok(Self {
            frame_width: fmtp.width,
            frame_height: fmtp.height,
            grain_rate: fmtp.exactframerate,
            interlace_mode,
            colorspace,
            components: components_for(name, &fmtp.sampling, fmtp.depth, fmtp.width, fmtp.height)?,
        })
    }
}

/// The component grid a sampling structure implies, at `depth` bits.
///
/// Refuses a sampling this crate has no layout for rather than assuming
/// 4:2:2: a wrong component grid is a lie about the content itself, and a
/// receiver's capability check is entitled to believe it.
fn components_for(
    name: &str,
    sampling: &Sampling,
    depth: u8,
    width: u32,
    height: u32,
) -> Result<Vec<Component>, NodeError> {
    let full = |component| Component {
        name: component,
        width,
        height,
        bit_depth: depth,
    };
    Ok(match sampling {
        Sampling::YCbCr422 => vec![
            full("Y"),
            Component {
                name: "Cb",
                width: width / 2,
                height,
                bit_depth: depth,
            },
            Component {
                name: "Cr",
                width: width / 2,
                height,
                bit_depth: depth,
            },
        ],
        Sampling::YCbCr444 => vec![full("Y"), full("Cb"), full("Cr")],
        Sampling::YCbCr420 => vec![
            full("Y"),
            Component {
                name: "Cb",
                width: width / 2,
                height: height / 2,
                bit_depth: depth,
            },
            Component {
                name: "Cr",
                width: width / 2,
                height: height / 2,
                bit_depth: depth,
            },
        ],
        Sampling::Rgb => vec![full("R"), full("G"), full("B")],
        Sampling::Other(other) => {
            return Err(NodeError::UnusableFormat {
                name: name.to_string(),
                detail: format!(
                    "its sampling is {other:?}, and this node does not know what components that \
                     has"
                ),
            })
        }
    })
}

/// The five fields every IS-04 resource carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Core {
    pub id: Uuid,
    pub version: ResourceVersion,
    pub label: String,
    pub description: String,
}

impl Core {
    fn write_into(&self, object: &mut Map<String, Value>) {
        object.insert("id".into(), json!(self.id.to_string()));
        object.insert("version".into(), json!(self.version.to_string()));
        object.insert("label".into(), json!(self.label));
        object.insert("description".into(), json!(self.description));
        // Tags are a required object of string arrays. Empty is legal and
        // is the truth: LunaLux tags nothing yet.
        object.insert("tags".into(), json!({}));
    }
}

/// This machine, as one IS-04 node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeResource {
    pub core: Core,
    pub config: NodeConfig,
}

impl NodeResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("href".into(), json!(format!("{}/", self.config.base_url())));
        object.insert("caps".into(), json!({}));
        object.insert(
            "api".into(),
            json!({
                "versions": [API_VERSION],
                "endpoints": [{
                    "host": self.config.host,
                    "port": self.config.port,
                    "protocol": "http",
                    // BCP-003-01 TLS and IS-10 authorization are explicit
                    // non-goals for v1 (goals/lunalux-nmos.md). Saying so
                    // is better than leaving a controller to assume.
                    "authorization": false,
                }],
            }),
        );
        // No IS-09 system service, no registry, nothing else running here.
        object.insert("services".into(), json!([]));
        object.insert(
            "clocks".into(),
            json!([{ "name": CLOCK_NAME, "ref_type": "internal" }]),
        );
        object.insert(
            "interfaces".into(),
            Value::Array(
                self.config
                    .interfaces
                    .iter()
                    .map(NodeInterface::to_json)
                    .collect(),
            ),
        );
        Value::Object(object)
    }
}

/// The one device every LunaLux resource on this machine hangs off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceResource {
    pub core: Core,
    pub node_id: Uuid,
    pub senders: Vec<Uuid>,
    pub receivers: Vec<Uuid>,
    /// Where this device's Connection API is, as an absolute URL on the
    /// address the node actually reaches the network by.
    ///
    /// Absolute rather than a path, because that is what IS-04 asks for and
    /// because M6-05 proved a controller *follows* it: our own client reads
    /// `controls` and refuses a device that lists nothing usable, rather
    /// than guessing at a URL. Ours has to be here to be read.
    pub connection_href: String,
}

impl DeviceResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("type".into(), json!("urn:x-nmos:device:generic"));
        object.insert("node_id".into(), json!(self.node_id.to_string()));
        object.insert("senders".into(), ids(&self.senders));
        object.insert("receivers".into(), ids(&self.receivers));
        object.insert(
            "controls".into(),
            json!([{
                "type": format!("{SR_CTRL_URN}/{CONNECTION_API_VERSION}"),
                "href": self.connection_href,
                // No IS-10 authorization on this node (a stated v1
                // non-goal), and saying so is what lets a controller
                // decide whether it can use this without trying.
                "authorization": false,
            }]),
        );
        Value::Object(object)
    }
}

/// Where pictures come from, before anything decides how to send them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceResource {
    pub core: Core,
    pub device_id: Uuid,
    pub grain_rate: Rational,
}

impl SourceResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("caps".into(), json!({}));
        object.insert("device_id".into(), json!(self.device_id.to_string()));
        object.insert("parents".into(), json!([]));
        object.insert("clock_name".into(), json!(CLOCK_NAME));
        object.insert("grain_rate".into(), grain_rate(self.grain_rate));
        object.insert("format".into(), json!("urn:x-nmos:format:video"));
        Value::Object(object)
    }
}

/// One source's pictures at one particular size and colourspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowResource {
    pub core: Core,
    pub source_id: Uuid,
    pub device_id: Uuid,
    pub format: VideoFlowFormat,
}

impl FlowResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("source_id".into(), json!(self.source_id.to_string()));
        object.insert("device_id".into(), json!(self.device_id.to_string()));
        object.insert("parents".into(), json!([]));
        object.insert("grain_rate".into(), grain_rate(self.format.grain_rate));
        object.insert("format".into(), json!("urn:x-nmos:format:video"));
        object.insert("frame_width".into(), json!(self.format.frame_width));
        object.insert("frame_height".into(), json!(self.format.frame_height));
        object.insert("interlace_mode".into(), json!(self.format.interlace_mode));
        object.insert("colorspace".into(), json!(self.format.colorspace));
        // ST 2110-20's fmtp has no transfer characteristic parameter, so
        // there is nothing to read one from; SDR is IS-04's own default and
        // is what every format this project has sent or received is.
        object.insert("transfer_characteristic".into(), json!("SDR"));
        object.insert("media_type".into(), json!("video/raw"));
        object.insert(
            "components".into(),
            Value::Array(
                self.format
                    .components
                    .iter()
                    .map(Component::to_json)
                    .collect(),
            ),
        );
        Value::Object(object)
    }
}

/// A flow on the wire: where to get it, and whether it is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderResource {
    pub core: Core,
    pub flow_id: Uuid,
    pub device_id: Uuid,
    /// Where the transport file is served — an absolute URL, because a
    /// controller may be on the other side of the plant from whatever
    /// resolved the node.
    pub manifest_href: String,
    pub interface_bindings: Vec<String>,
    pub active: bool,
    /// The receiver a controller named when it connected this sender, when
    /// one did. Null for every multicast route this project has ever made,
    /// which is what IS-04 expects — a sender cannot know who is listening
    /// to a group.
    pub subscription_receiver_id: Option<Uuid>,
}

impl SenderResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("flow_id".into(), json!(self.flow_id.to_string()));
        object.insert("transport".into(), json!(TRANSPORT));
        object.insert("device_id".into(), json!(self.device_id.to_string()));
        object.insert("manifest_href".into(), json!(self.manifest_href));
        object.insert(
            "interface_bindings".into(),
            Value::Array(
                self.interface_bindings
                    .iter()
                    .map(|name| json!(name))
                    .collect(),
            ),
        );
        object.insert(
            "subscription".into(),
            json!({
                // Multicast: nothing is subscribed *to* this sender in a way
                // it could know about, so this is null unless a controller
                // named a receiver when it connected the sender.
                "receiver_id": self
                    .subscription_receiver_id
                    .map(|id| json!(id.to_string()))
                    .unwrap_or(Value::Null),
                "active": self.active,
            }),
        );
        Value::Object(object)
    }
}

/// What a host asks this crate to advertise as a receiver.
///
/// Same identity contract as [`SenderRegistration`]: the `key` is what the
/// state file remembers, so it must name what the receiver *is* — ADR
/// 0018's receivers are standing destinations that outlive any window, and
/// a controller that routed to one yesterday must find the same one today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverRegistration {
    pub key: String,
    /// What an operator picking a destination on another machine reads.
    pub label: String,
    pub description: String,
    /// Which of the node's interfaces this receiver listens on. Names must
    /// be ones the node advertises, exactly as for a sender.
    pub interface_bindings: Vec<String>,
}

/// Somewhere on this machine a stream can be routed to.
///
/// ADR 0018: a LunaLux receiver is a **viewer window that may or may not be
/// open yet**. The resource is the standing destination; activating it is
/// what opens the window, and closing the window deactivates the receiver
/// rather than deleting it. That is why these are declared by the host up
/// front instead of appearing when a window does — a controller cannot
/// route to a destination that does not exist, which would invert the whole
/// point of routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverResource {
    pub core: Core,
    pub device_id: Uuid,
    pub interface_bindings: Vec<String>,
    /// The sender this receiver is currently subscribed to, when a
    /// controller named one. `None` covers both "nothing routed here" and
    /// "routed from a transport file with no sender id", which is what
    /// every non-NMOS sender produces.
    pub subscription_sender_id: Option<Uuid>,
    /// Whether the receiver is currently receiving — IS-05's
    /// `master_enable`, mirrored into IS-04 where a controller reading only
    /// the Node API can see it.
    pub active: bool,
}

impl ReceiverResource {
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        self.core.write_into(&mut object);
        object.insert("device_id".into(), json!(self.device_id.to_string()));
        object.insert("transport".into(), json!(TRANSPORT));
        object.insert("format".into(), json!("urn:x-nmos:format:video"));
        // What this receiver can actually be given. Uncompressed video is
        // what LunaLux's viewer renders; claiming anything else would be a
        // capability a controller could route to and get nothing from.
        object.insert("caps".into(), json!({ "media_types": ["video/raw"] }));
        object.insert(
            "interface_bindings".into(),
            Value::Array(
                self.interface_bindings
                    .iter()
                    .map(|name| json!(name))
                    .collect(),
            ),
        );
        object.insert(
            "subscription".into(),
            json!({
                "sender_id": self
                    .subscription_sender_id
                    .map(|id| json!(id.to_string()))
                    .unwrap_or(Value::Null),
                "active": self.active,
            }),
        );
        Value::Object(object)
    }
}

fn ids(list: &[Uuid]) -> Value {
    Value::Array(list.iter().map(|id| json!(id.to_string())).collect())
}

fn grain_rate(rate: Rational) -> Value {
    json!({ "numerator": rate.num, "denominator": rate.den })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one thing that could go wrong with having both spellings: they
    /// have to be the same transport, one of them simply less specific.
    #[test]
    fn the_two_specifications_name_the_same_transport_at_different_depths() {
        let subclassification = TRANSPORT
            .strip_prefix(TRANSPORT_BASE)
            .expect("IS-04's transport is IS-05's with something added");
        assert!(
            subclassification.starts_with('.'),
            "{TRANSPORT} is not a subclassification of {TRANSPORT_BASE}"
        );
    }

    const BENCH_SDP: &str = "v=0\r\n\
        o=- 888783702 2 IN IP4 10.0.0.2\r\n\
        s=SDI 1\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.10.10.1/255\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=mediaclk:direct=0\r\n";

    fn describe(sdp: &str) -> Result<VideoFlowFormat, NodeError> {
        let parsed = lunalux_sdp::parse(sdp).expect("the fixture must parse");
        VideoFlowFormat::from_description("SDI 1", &parsed.description)
    }

    #[test]
    fn a_real_transport_file_becomes_the_flow_attributes_is04_wants() {
        let format = describe(BENCH_SDP).unwrap();
        assert_eq!(format.frame_width, 1920);
        assert_eq!(format.frame_height, 1080);
        assert_eq!(format.grain_rate, Rational::new(60, 1));
        assert_eq!(format.interlace_mode, "progressive");
        assert_eq!(format.colorspace, "BT709");
        assert_eq!(
            format.components,
            vec![
                Component {
                    name: "Y",
                    width: 1920,
                    height: 1080,
                    bit_depth: 10
                },
                Component {
                    name: "Cb",
                    width: 960,
                    height: 1080,
                    bit_depth: 10
                },
                Component {
                    name: "Cr",
                    width: 960,
                    height: 1080,
                    bit_depth: 10
                },
            ]
        );
    }

    #[test]
    fn interlaced_and_segmented_video_are_told_apart() {
        let interlaced = BENCH_SDP.replace("TP=2110TPN;", "TP=2110TPN; interlace;");
        assert_eq!(
            describe(&interlaced).unwrap().interlace_mode,
            "interlaced_tff"
        );
        let segmented = BENCH_SDP.replace("TP=2110TPN;", "TP=2110TPN; interlace; segmented;");
        assert_eq!(
            describe(&segmented).unwrap().interlace_mode,
            "interlaced_psf"
        );
    }

    #[test]
    fn a_fractional_frame_rate_is_kept_exact_rather_than_rounded() {
        let ntsc = BENCH_SDP.replace("exactframerate=60;", "exactframerate=60000/1001;");
        let format = describe(&ntsc).unwrap();
        assert_eq!(format.grain_rate, Rational::new(60000, 1001));
        assert_eq!(
            grain_rate(format.grain_rate),
            json!({ "numerator": 60000, "denominator": 1001 })
        );
    }

    #[test]
    fn missing_colorimetry_is_refused_rather_than_guessed() {
        let no_colour = BENCH_SDP.replace("colorimetry=BT709; ", "");
        let error = describe(&no_colour).unwrap_err();
        assert!(
            matches!(&error, NodeError::UnusableFormat { detail, .. } if detail.contains("colorimetry")),
            "{error}"
        );
    }

    #[test]
    fn a_sampling_with_no_known_component_layout_is_refused() {
        let odd = BENCH_SDP.replace("sampling=YCbCr-4:2:2;", "sampling=CLYCbCr-4:2:2;");
        let error = describe(&odd).unwrap_err();
        assert!(
            matches!(&error, NodeError::UnusableFormat { detail, .. } if detail.contains("components")),
            "{error}"
        );
    }

    #[test]
    fn an_sdp_with_no_video_names_the_sender_rather_than_the_parser() {
        let audio_only = "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=x\r\nt=0 0\r\n\
                          m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.10.10.1/255\r\n\
                          a=rtpmap:97 L24/48000/2\r\n";
        let error = describe(audio_only).unwrap_err();
        assert_eq!(
            error,
            NodeError::NoVideo {
                name: "SDI 1".into()
            }
        );
    }

    #[test]
    fn every_sampling_this_crate_knows_produces_a_component_per_plane() {
        for (sampling, expected) in [
            (
                Sampling::YCbCr444,
                vec![("Y", 1920, 1080), ("Cb", 1920, 1080), ("Cr", 1920, 1080)],
            ),
            (
                Sampling::YCbCr420,
                vec![("Y", 1920, 1080), ("Cb", 960, 540), ("Cr", 960, 540)],
            ),
            (
                Sampling::Rgb,
                vec![("R", 1920, 1080), ("G", 1920, 1080), ("B", 1920, 1080)],
            ),
        ] {
            let components = components_for("x", &sampling, 10, 1920, 1080).unwrap();
            let actual: Vec<_> = components
                .iter()
                .map(|c| (c.name, c.width, c.height))
                .collect();
            assert_eq!(actual, expected, "{sampling}");
        }
    }

    #[test]
    fn an_interface_is_described_by_its_hardware_address() {
        let interface = NodeInterface::from_mac("en7", [0x7c, 0x2e, 0x0d, 0x1b, 0xa4, 0x74]);
        assert_eq!(interface.port_id, "7c-2e-0d-1b-a4-74");
        assert_eq!(interface.chassis_id, "7c-2e-0d-1b-a4-74");
        assert_eq!(interface.name, "en7");
    }
}
