//! What the bench asks a device about: its senders, whether they are on,
//! and what they are sending.
//!
//! Deliberately a thin, plain view of IS-04/IS-05 — the fields the bench
//! and (later) a controller act on, not a transcription of the specs. What
//! the device said verbatim stays available: [`Sender::description`] is its
//! own text, and [`StreamFormat::sdp`] is the transport file byte for byte.

use std::fmt;

use lunalux_sdp::model::{GroupDup, MediaType, Rational, StreamDescription};

use crate::discovery::ApiVersion;
use crate::error::NmosError;

/// One essence's multicast group and port, read the same way for a
/// sender's transport file and for what a controller hands a receiver.
/// `None` when the description has no such media section in it.
///
/// The media-level `c=` wins over the session-level one, which is what
/// makes this correct for a transport file carrying video *and* audio:
/// the two essences are separate groups on a 2110 plant, and a reader
/// that took the session line would route both to the video group.
pub(crate) fn essence_destination(
    parsed: &StreamDescription,
    media_type: &MediaType,
) -> Option<Destination> {
    let media = parsed.media.iter().find(|m| &m.media_type == media_type)?;
    let address = media
        .connection
        .as_ref()
        .or(parsed.connection.as_ref())
        .map(|c| c.address.clone())?;
    Some(Destination {
        ip: address,
        port: media.port,
    })
}

/// The video media section's multicast group and port. `None` when the
/// description has no video in it.
pub(crate) fn video_destination(parsed: &StreamDescription) -> Option<Destination> {
    essence_destination(parsed, &MediaType::Video)
}

/// One essence lifted out of a transport file that describes several.
///
/// NMOS-FIX-01: a spec 2110 device models each essence as its own receiver
/// with its own `caps` — the bench converter's `SDI 1/Audio` advertises
/// `audio/L24` and nothing else — so handing it a transport file that
/// opens with an `m=video` section is handing it a description of a stream
/// it did not say it could take. LunaLux's own senders publish one file
/// with both essences in it (a `sync-test` pattern is video and beeps off
/// one clock), which is the shape this exists to cut down.
///
/// Every session-level line is kept, because the session header —
/// `o=`/`s=`/`t=`, the reference clock, whatever the device wrote that
/// this crate does not model — describes the whole file and not the media
/// section that happened to be first. `a=group:DUP` is narrowed to the
/// `mid`s that survive and dropped when fewer than two do: a 2022-7 pair
/// with one leg removed is not a pair.
///
/// `None` when there is no media of that type to carve.
pub(crate) fn carve(
    parsed: &StreamDescription,
    media_type: &MediaType,
) -> Option<StreamDescription> {
    let media: Vec<_> = parsed
        .media
        .iter()
        .filter(|m| &m.media_type == media_type)
        .cloned()
        .collect();
    if media.is_empty() {
        return None;
    }
    let kept: Vec<&str> = media.iter().filter_map(|m| m.mid.as_deref()).collect();
    let group_dup = parsed.group_dup.as_ref().and_then(|group| {
        let mids: Vec<String> = group
            .mids
            .iter()
            .filter(|mid| kept.contains(&mid.as_str()))
            .cloned()
            .collect();
        (mids.len() >= 2).then_some(GroupDup { mids })
    });
    Some(StreamDescription {
        media,
        group_dup,
        ..parsed.clone()
    })
}

/// Which essence a sender carries, decided from its description.
///
/// The Blackmagic converter names its nine senders `SDI 1`, `SDI 1/Audio`,
/// `SDI 1/Ancillary`, and so on: the essence is the part after the `/`, and
/// a video sender is one with no `/` at all. That is the rule
/// `scripts/bench-check.sh` proved on hardware and this is its port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Essence {
    Video,
    Audio,
    Ancillary,
    /// A suffix we do not recognize — kept distinct from video so a device
    /// that names things differently never gets measured by accident.
    Other,
}

impl Essence {
    /// Classifies a sender description, e.g. `"SDI 1/Audio"` → [`Essence::Audio`].
    ///
    /// A **guess**, and the last one this crate falls back on. It reads
    /// one vendor's naming convention, and a device that names its
    /// resources some other way — LunaLux's own OBS output calls them
    /// `… — video` and `… — audio` — is read wrong by it. Prefer
    /// [`Essence::from_urn`] wherever the device published a `format`.
    pub fn from_description(description: &str) -> Self {
        match description.split_once('/') {
            None => Essence::Video,
            Some((_, suffix)) => match suffix.trim().to_ascii_lowercase().as_str() {
                "audio" => Essence::Audio,
                "ancillary" | "anc" | "data" => Essence::Ancillary,
                _ => Essence::Other,
            },
        }
    }

    /// Classifies IS-04's own answer: a receiver's `format`, or the
    /// `format` of the flow a sender points at.
    ///
    /// This is what the specification says the essence is, so it wins over
    /// [`Essence::from_description`]'s reading of a name. `None` for an
    /// empty or absent urn, which is the only case that falls back.
    pub fn from_urn(urn: &str) -> Option<Self> {
        match urn.trim() {
            "" => None,
            "urn:x-nmos:format:video" => Some(Essence::Video),
            "urn:x-nmos:format:audio" => Some(Essence::Audio),
            "urn:x-nmos:format:data" => Some(Essence::Ancillary),
            _ => Some(Essence::Other),
        }
    }

    /// Which `m=` section of a transport file carries this essence.
    ///
    /// Not the identity mapping it looks like it should be: **ST 2110-40
    /// ancillary data rides in an `m=video` section** (`a=rtpmap:<pt>
    /// smpte291/90000`), which is also what the bench converter's
    /// ancillary receivers advertise in their `caps`
    /// (`video/smpte291`). `None` for an essence this crate does not
    /// recognize, which means "do not judge the file by its sections".
    pub fn media_type(self) -> Option<MediaType> {
        match self {
            Essence::Video | Essence::Ancillary => Some(MediaType::Video),
            Essence::Audio => Some(MediaType::Audio),
            Essence::Other => None,
        }
    }
}

/// The IS-04 tag that says which group a sender or receiver belongs to.
pub const GROUP_HINT_TAG: &str = "urn:x-nmos:tag:grouphint/v1.0";

/// AMWA BCP-002-01's group hint: `<group name>:<role in group>`.
///
/// The specification's own answer to "which audio goes with this video",
/// and the only one that does not read a device's names and hope. The
/// bench converter tags every resource with it — `Receive0:Video:device`,
/// `Receive0:Audio:device` for the two halves of SDI 1 — so the audio
/// receiver a video patch should carry its sound to is the one in the same
/// group. Anything after the role is a vendor's own scoping and is
/// ignored rather than refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupHint {
    /// What the device calls this group, e.g. `Receive0`.
    pub group: String,
    /// This resource's part in it, e.g. `Video` or `Audio`.
    pub role: String,
}

impl GroupHint {
    /// Reads one tag value. `None` for text with no role in it, which is
    /// not a group hint however much it looks like one.
    pub fn parse(value: &str) -> Option<GroupHint> {
        let (group, rest) = value.trim().split_once(':')?;
        let role = rest.split(':').next().unwrap_or_default();
        if group.is_empty() || role.is_empty() {
            return None;
        }
        Some(GroupHint {
            group: group.to_string(),
            role: role.to_string(),
        })
    }
}

impl fmt::Display for Essence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Essence::Video => "video",
            Essence::Audio => "audio",
            Essence::Ancillary => "ancillary",
            Essence::Other => "other",
        })
    }
}

/// One sender as IS-04 lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    /// IS-04 sender id (a UUID) — used in every IS-05 path, never shown to
    /// an operator.
    pub id: String,
    /// The device's own name for the output, e.g. `SDI 1`. This is what the
    /// operator sees and what the bench matches channel names against.
    pub description: String,
    /// The device's label, when it differs from the description.
    pub label: String,
    pub essence: Essence,
    /// Which [`Device`] on the node this sender belongs to. IS-05 lives on
    /// the *device*, not the node — the bench converter is one node with
    /// three devices, one per SDI channel — so this is what says which
    /// `controls` list governs this sender.
    pub device_id: String,
    /// Which group of resources this sender belongs to, when the device
    /// tagged it (BCP-002-01) — how the audio that goes with a video
    /// output is found without reading its name. See [`GroupHint`].
    pub group: Option<GroupHint>,
    /// Where the node says this sender's transport file is, verbatim.
    ///
    /// IS-04 publishes this precisely so a controller need not guess, and
    /// since M6-05 [`crate::NmosClient::transport_file`] follows it. Empty
    /// when the node published none, which is the only case that falls back
    /// to the IS-05 location this client used to assume.
    pub manifest_href: String,
    /// IS-04's `version` (`<seconds>:<nanoseconds>`), which a node moves
    /// whenever the resource changes (N-26): what a poll compares to know
    /// whether the transport file can have changed.
    pub version: String,
    /// IS-04's `subscription.active`: whether the sender is transmitting —
    /// what IS-05 `master_enable` says, on the converters and on LunaLux's
    /// own node alike (N-26 checked both), without asking IS-05.
    pub subscription_active: bool,
}

impl Sender {
    /// The name to put in front of a person: the description if the device
    /// gave one, else its label, else something that at least is not empty.
    pub fn display_name(&self) -> &str {
        if !self.description.is_empty() {
            &self.description
        } else if !self.label.is_empty() {
            &self.label
        } else {
            "unnamed output"
        }
    }
}

/// Where a sender is sending: the IS-05 `transport_params` that matter to a
/// receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub ip: String,
    pub port: u16,
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ip, self.port)
    }
}

/// A sender's IS-05 connection state (`active` or `staged`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionState {
    /// Is this output transmitting? The device's `master_enable`.
    pub transmitting: bool,
    /// The first leg's destination, when the device gave a usable one.
    /// `staged` may answer `"auto"` for the ports it has not resolved yet,
    /// which is why this is optional rather than assumed.
    pub destination: Option<Destination>,
    /// The receiver a controller named when it connected this sender, if
    /// one did. IS-05 keeps it on the sender's own document so that a
    /// unicast sender knows who it is feeding; for the multicast senders
    /// this project routes it is usually `null` even while something *is*
    /// listening, which is why a controller deciding whether to switch a
    /// sender off must also look at what is routed from it (M6-07).
    pub receiver_id: Option<String>,
}

/// One receiver as IS-04 lists it.
///
/// On the bench converter a receiver shares its physical channel's name
/// with the matching sender (`"SDI 1"` is both an input the box can send
/// from and an output it can decode a stream onto) — [`Essence`] and the
/// description/label split are exactly [`Sender`]'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    /// IS-04 receiver id (a UUID) — used in every IS-05 receiver path,
    /// never shown to an operator.
    pub id: String,
    /// The device's own name for the channel, e.g. `SDI 1`.
    pub description: String,
    /// The device's label, when it differs from the description.
    pub label: String,
    pub essence: Essence,
    /// Which [`Device`] on the node this receiver belongs to — the one
    /// whose `controls` say where to PATCH it. See [`Sender::device_id`].
    pub device_id: String,
    /// Which group of resources this receiver belongs to, when the device
    /// tagged it. See [`Sender::group`] and [`GroupHint`].
    pub group: Option<GroupHint>,
    /// What this receiver says it can be given — IS-04's
    /// `caps.media_types`, verbatim: `["video/raw"]` for a converter's SDI
    /// output, `["video/raw", "video/pyrowave"]` for a LunaLux receiver
    /// with a PyroWave decoder installed (OBS-10).
    ///
    /// **Empty means the receiver declared nothing**, which IS-04 permits
    /// and which is read as "no opinion" rather than "accepts nothing":
    /// see [`Receiver::accepts`].
    pub media_types: Vec<String>,
    /// The largest UDP datagram it says it takes — its IS-04
    /// `caps.constraint_sets`' [`MAX_UDP_CAP`] `maximum` (ADR 0035
    /// decision 4). `None` when it said nothing, which is the standard's
    /// [`STANDARD_UDP_SIZE_LIMIT`]: see [`Receiver::takes_datagram`].
    pub max_udp: Option<u32>,
    /// IS-04's `version` (N-26): moved whenever the receiver changes,
    /// which is when a poll reads its IS-05 `active` again.
    pub version: String,
    /// IS-04's `subscription.active`: whether it is switched on (N-26).
    pub subscription_active: bool,
}

/// The IS-04 receiver capability a LunaLux receiver advertises the largest
/// datagram it takes under (ADR 0035 decision 4). The node's own spelling
/// is `lunalux_nmos_node::MAX_UDP_CONSTRAINT`; this is the reader's.
pub const MAX_UDP_CAP: &str = "urn:x-lunalux:cap:transport:max_udp";

/// ST 2110-10 §6.3's Standard UDP Size Limit, the UDP header included:
/// what every receiver takes, and what a receiver that says nothing and a
/// sender that declares no `MAXUDP` both mean (§8.6).
pub const STANDARD_UDP_SIZE_LIMIT: u32 = 1460;

impl Receiver {
    /// Whether this receiver takes a stream whose largest datagram is
    /// `max_udp` — a sender's declared `MAXUDP`, `None` for one that
    /// declared nothing (ADR 0035 decision 5).
    ///
    /// Unlike [`Receiver::accepts`], silence *is* judged here: the
    /// standard gives it a meaning. A receiver that says nothing takes
    /// [`STANDARD_UDP_SIZE_LIMIT`], so a converter is never offered a
    /// large-packet sender.
    pub fn takes_datagram(&self, max_udp: Option<u32>) -> bool {
        max_udp.unwrap_or(STANDARD_UDP_SIZE_LIMIT)
            <= self.max_udp.unwrap_or(STANDARD_UDP_SIZE_LIMIT)
    }

    /// Whether this receiver says it can take `media_type`.
    ///
    /// A receiver that declared no `caps.media_types` is not judged —
    /// refusing to route to a device because it said too little would be
    /// this controller inventing a constraint the device never stated.
    /// Compared case-insensitively, as IANA media types are.
    pub fn accepts(&self, media_type: &str) -> bool {
        self.media_types.is_empty()
            || self
                .media_types
                .iter()
                .any(|declared| declared.eq_ignore_ascii_case(media_type))
    }

    /// The name to put in front of a person: the description if the device
    /// gave one, else its label, else something that at least is not empty.
    pub fn display_name(&self) -> &str {
        if !self.description.is_empty() {
            &self.description
        } else if !self.label.is_empty() {
            &self.label
        } else {
            "unnamed input"
        }
    }
}

/// A receiver's IS-05 connection state (`active` or `staged`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverState {
    /// Is this receiver decoding onto its SDI output? The device's
    /// `master_enable`.
    pub enabled: bool,
    /// The multicast group and port it is listening to, when the device has
    /// resolved one. `staged` may answer `"auto"`/`null` for a leg it has
    /// not resolved yet, which is why this is optional rather than assumed.
    pub listening_to: Option<Destination>,
}

/// The IS-05 Connection API versions this client knows how to drive.
///
/// Highest first is not assumed anywhere — [`Device::connection_api`]
/// sorts — but both are listed because a device offering only the older
/// one is still a device we can patch: the single `staged`/`active`
/// endpoints and the `transport_file` shape this client sends are v1.0's,
/// unchanged in v1.1. **v1.1 is the version proven on hardware** (the
/// bench converter offers v1.0 and v1.1 and this picks v1.1); v1.0 is
/// accepted rather than exercised.
pub const SUPPORTED_CONNECTION_VERSIONS: &[ApiVersion] =
    &[ApiVersion::new(1, 0), ApiVersion::new(1, 1)];

/// The control type that means "the IS-05 Connection API is here", with
/// the version after the slash: `urn:x-nmos:control:sr-ctrl/v1.1`.
const SR_CTRL: &str = "urn:x-nmos:control:sr-ctrl/";

/// One entry of a device's IS-04 `controls` list: an API the device says
/// it serves, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    /// The control type urn, e.g. `urn:x-nmos:control:sr-ctrl/v1.1`.
    pub urn: String,
    /// The absolute URL the device published for it.
    pub href: String,
    /// Whether the device requires an authorized client. This LunaLux has
    /// none (a stated v1 non-goal), so a control that wants one is a
    /// control it cannot use — which is worth saying, not skipping in
    /// silence.
    pub authorization: bool,
}

impl Control {
    /// The IS-05 version this control announces, when it is one.
    fn connection_version(&self) -> Option<ApiVersion> {
        ApiVersion::parse(self.urn.strip_prefix(SR_CTRL)?)
    }
}

/// One device as IS-04 lists it: the thing that owns senders and receivers
/// and says where its connection API is.
///
/// A node is not a device. The bench converter is **one node with three
/// devices**, one per SDI channel, each with its own `controls` list — so
/// "which IS-05 do I PATCH this receiver on" is a per-device question and
/// this is what answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// IS-04 device id (a UUID) — never shown to an operator.
    pub id: String,
    /// The device's own name for itself, e.g. `SDI 1`.
    pub label: String,
    /// Its longer description, e.g. `Blackmagic 2110 IP Video Converter`.
    pub description: String,
    /// Every API it says it serves, in its own order.
    pub controls: Vec<Control>,
}

impl Device {
    /// The name to put in front of a person.
    pub fn display_name(&self) -> &str {
        if !self.label.is_empty() {
            &self.label
        } else if !self.description.is_empty() {
            &self.description
        } else {
            "unnamed device"
        }
    }

    /// Where this device's IS-05 Connection API is and which version it
    /// speaks — read from what it published, never assumed.
    ///
    /// The highest version both sides know wins, the same rule M6-03
    /// applied to the Node API version in a node's TXT record. A device
    /// that lists no usable connection API is refused with the list it did
    /// give, because "patching does not work here" and "LunaLux guessed a
    /// URL and got a 404" look identical to an operator otherwise.
    pub fn connection_api(&self, node: &str) -> Result<ConnectionApi, NmosError> {
        let mut usable: Vec<(ApiVersion, &Control)> = self
            .controls
            .iter()
            .filter(|control| !control.authorization)
            .filter_map(|control| Some((control.connection_version()?, control)))
            .filter(|(version, _)| SUPPORTED_CONNECTION_VERSIONS.contains(version))
            .collect();
        usable.sort_by_key(|(version, _)| *version);
        match usable.pop() {
            Some((version, control)) => Ok(ConnectionApi {
                base_url: control.href.trim_end_matches('/').to_string(),
                version,
            }),
            None => Err(NmosError::NoConnectionApi {
                node: node.to_string(),
                device: self.display_name().to_string(),
                offered: self.offered(),
                needs_authorization: self.only_authorized_connection_apis(),
            }),
        }
    }

    /// What this device did list, for the sentence a refusal produces.
    fn offered(&self) -> String {
        if self.controls.is_empty() {
            return "nothing at all".to_string();
        }
        self.controls
            .iter()
            .map(|control| control.urn.clone())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether the only connection APIs on offer are ones that want a
    /// login — a different problem from having none, and a different thing
    /// to tell an operator.
    fn only_authorized_connection_apis(&self) -> bool {
        let connection: Vec<&Control> = self
            .controls
            .iter()
            .filter(|control| control.urn.starts_with(SR_CTRL))
            .collect();
        !connection.is_empty() && connection.iter().all(|control| control.authorization)
    }
}

/// Where a device's IS-05 Connection API is, and which version of it this
/// client will speak there.
///
/// Until M6-05 this was a constant — `/x-nmos/connection/v1.1` on whatever
/// host the Node API was on — which worked because the one box the project
/// owns happens to serve it exactly there. This is the same two facts,
/// read from the device instead (M6-03's SESSION-NOTES, note 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionApi {
    /// The absolute base URL, e.g.
    /// `http://10.0.0.2:8090/x-nmos/connection/v1.1`, without a trailing
    /// slash.
    pub base_url: String,
    pub version: ApiVersion,
}

impl ConnectionApi {
    /// One resource's connection document, e.g. `…/single/receivers/<id>/staged`.
    pub(crate) fn single(&self, kind: &str, id: &str, document: &str) -> String {
        format!("{}/single/{kind}/{id}/{document}", self.base_url)
    }
}

/// The video a sender says it is sending, read from its transport file.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFormat {
    pub width: u32,
    pub height: u32,
    /// Frames per second as the SDP wrote it, e.g. `60` or `60000/1001`.
    pub frame_rate: Rational,
    pub interlaced: bool,
    /// Multicast group and port from the SDP — where a receiver joins.
    pub destination: Option<Destination>,
    /// The transport file verbatim. The bench saves this next to a run's
    /// results and hands it to `lunalux-stream` unchanged.
    pub sdp: String,
    /// The `a=rtpmap` encoding: `raw` for ST 2110-20, a codec's media
    /// subtype (`pyrowave`) for a compressed ST 2110-22 flow (OBS-10).
    ///
    /// What decides whether a receiver can take this sender at all: the
    /// picture's geometry is the same either way, and a converter that
    /// decodes only `video/raw` handed a PyroWave flow shows nothing.
    pub encoding: String,
    /// Its `MAXUDP`: the largest UDP datagram it sends, when it declared
    /// one (ST 2110-10 §8.6). `None` is the standard size. The other thing
    /// that decides whether a receiver can take it (ADR 0035 decision 5):
    /// see [`Receiver::takes_datagram`].
    pub max_udp: Option<u32>,
}

impl StreamFormat {
    /// The IANA media type IS-04 spells this essence with, as a receiver's
    /// `caps.media_types` lists it: `video/raw`, `video/pyrowave`.
    pub fn media_type(&self) -> String {
        format!("video/{}", self.encoding)
    }

    /// Whether it sends datagrams larger than every receiver takes — "large
    /// packets" (ADR 0035): a declared `MAXUDP` above
    /// [`STANDARD_UDP_SIZE_LIMIT`].
    pub fn large_packets(&self) -> bool {
        self.max_udp
            .is_some_and(|max| max > STANDARD_UDP_SIZE_LIMIT)
    }

    /// Frames per second as a number, for arithmetic and display.
    pub fn fps(&self) -> f64 {
        if self.frame_rate.den == 0 {
            return 0.0;
        }
        f64::from(self.frame_rate.num) / f64::from(self.frame_rate.den)
    }

    /// How this format is spoken about at a bench: `1920x1080p60`,
    /// `1280x720p59.94`, `1920x1080i30`.
    pub fn label(&self) -> String {
        let fps = self.fps();
        let fps = if (fps - fps.round()).abs() < 0.005 {
            format!("{}", fps.round() as u32)
        } else {
            format!("{fps:.2}")
        };
        let scan = if self.interlaced { 'i' } else { 'p' };
        format!("{}x{}{}{}", self.width, self.height, scan, fps)
    }

    /// Roughly how many packets a second this format implies on the wire.
    ///
    /// Ported from `scripts/bench-run.sh`, which measured it against real
    /// streams: 4:2:2 10-bit is 2.5 bytes per pixel, and this hardware puts
    /// about 1220 payload bytes in a packet. It is an *estimate* — its job
    /// is the bench's "the device claims 1080p60 but only 400 packets a
    /// second are arriving, so the generator is off" check, not accounting.
    pub fn expected_packet_rate(&self) -> u32 {
        const PAYLOAD_BYTES: f64 = 1220.0;
        const BYTES_PER_PIXEL: f64 = 2.5;
        let bytes_per_frame = f64::from(self.width) * f64::from(self.height) * BYTES_PER_PIXEL;
        let rate = bytes_per_frame / PAYLOAD_BYTES * self.fps();
        if rate.is_finite() && rate > 0.0 {
            rate as u32
        } else {
            0
        }
    }

    /// Does this stream match the geometry a test asked for? Used by guided
    /// steps, which poll until the operator's change to the generator has
    /// actually landed.
    pub fn matches(&self, want_width: u32, want_height: u32, want_fps: f64) -> bool {
        self.width == want_width
            && self.height == want_height
            // Frame rates arrive as 60 or 60000/1001; half a frame of
            // tolerance separates every rate a device sends without
            // splitting 59.94 from 60.
            && (self.fps() - want_fps).abs() < 0.5
    }

    /// Reads the format out of a parsed transport file. `None` when the SDP
    /// describes no video (the device sent an audio-only or empty one).
    pub fn from_sdp(sdp_text: &str, parsed: &StreamDescription) -> Option<Self> {
        let media = parsed
            .media
            .iter()
            .find(|m| m.media_type == MediaType::Video)?;
        let fmtp = media.video_format.as_ref()?;
        Some(Self {
            width: fmtp.width,
            height: fmtp.height,
            frame_rate: fmtp.exactframerate,
            interlaced: fmtp.interlace,
            destination: video_destination(parsed),
            sdp: sdp_text.to_string(),
            encoding: fmtp.encoding.encoding_name().to_string(),
            max_udp: fmtp.max_udp,
        })
    }
}

/// The audio a sender says it is sending, read from its transport file.
///
/// Much shorter than its video counterpart because ST 2110-30 declares
/// much less: `a=rtpmap:<pt> L24/48000/2` *is* the format. Deliberately a
/// description rather than a judgement — an encoding this project cannot
/// play is still an encoding a controller can route, and refusing to name
/// it would grey the sender out on a page whose whole job is routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    /// The RTP encoding name, e.g. `L24`.
    pub encoding: String,
    /// Sampling frequency in Hz, which is also this essence's RTP clock
    /// rate.
    pub sample_rate: u32,
    /// Channels interleaved into one sample frame. RFC 4566 makes the
    /// `a=rtpmap` encoding parameter optional for audio and defines its
    /// absence as one channel, so a missing count is read as mono rather
    /// than refused.
    pub channels: u16,
    /// Multicast group and port from the `m=audio` section — where a
    /// receiver joins.
    pub destination: Option<Destination>,
    /// The transport file verbatim, exactly as [`StreamFormat::sdp`] keeps
    /// it.
    pub sdp: String,
}

impl AudioStream {
    /// How this stream is spoken about at a bench: `L24 48k 2ch`.
    pub fn label(&self) -> String {
        let rate = if self.sample_rate.is_multiple_of(1000) {
            format!("{}k", self.sample_rate / 1000)
        } else {
            format!("{:.1}k", f64::from(self.sample_rate) / 1000.0)
        };
        format!("{} {rate} {}ch", self.encoding, self.channels)
    }

    /// Reads the audio out of a parsed transport file. `None` when the
    /// description has no `m=audio` section, or has one that names no
    /// payload format at all.
    pub fn from_sdp(sdp_text: &str, parsed: &StreamDescription) -> Option<Self> {
        let media = parsed
            .media
            .iter()
            .find(|m| m.media_type == MediaType::Audio)?;
        // A section with several `a=rtpmap` lines describes several
        // payload types; which one is actually sent is `a=fmtp`'s payload
        // type or, failing that, the first on the `m=` line — the order
        // the rest of this project reads them in.
        let rtpmap = media
            .payload_type
            .and_then(|pt| media.rtpmap.iter().find(|map| map.payload_type == pt))
            .or_else(|| media.rtpmap.first())?;
        Some(Self {
            encoding: rtpmap.encoding_name.clone(),
            sample_rate: rtpmap.clock_rate,
            channels: rtpmap
                .encoding_params
                .as_deref()
                .map_or(1, |text| text.trim().parse::<u16>().unwrap_or(1)),
            destination: essence_destination(parsed, &MediaType::Audio),
            sdp: sdp_text.to_string(),
        })
    }
}

/// What a sender says it is sending, whichever essence it carries.
///
/// The controller reads senders of every essence — an audio output is a
/// thing an operator routes, not a thing to filter out — and a panel that
/// could only describe video greyed the audio ones out as "not sending a
/// picture", which is true and useless (NMOS-FIX-01).
#[derive(Debug, Clone, PartialEq)]
pub enum SentStream {
    Video(StreamFormat),
    Audio(AudioStream),
}

impl SentStream {
    /// How the stream is named in one short phrase: `1920x1080p60`,
    /// `L24 48k 2ch`.
    pub fn label(&self) -> String {
        match self {
            SentStream::Video(video) => video.label(),
            SentStream::Audio(audio) => audio.label(),
        }
    }

    /// Where it is sending, when the transport file said.
    pub fn destination(&self) -> Option<&Destination> {
        match self {
            SentStream::Video(video) => video.destination.as_ref(),
            SentStream::Audio(audio) => audio.destination.as_ref(),
        }
    }

    /// The transport file verbatim.
    pub fn sdp(&self) -> &str {
        match self {
            SentStream::Video(video) => &video.sdp,
            SentStream::Audio(audio) => &audio.sdp,
        }
    }

    /// The IANA media type, as a receiver's `caps.media_types` would list
    /// it: `video/raw`, `video/pyrowave`, `audio/L24` (OBS-10).
    pub fn media_type(&self) -> String {
        match self {
            SentStream::Video(video) => video.media_type(),
            SentStream::Audio(audio) => format!("audio/{}", audio.encoding),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_1080p60() -> StreamFormat {
        StreamFormat {
            width: 1920,
            height: 1080,
            frame_rate: Rational::new(60, 1),
            interlaced: false,
            destination: None,
            sdp: String::new(),
            encoding: "raw".into(),
            max_udp: None,
        }
    }

    #[test]
    fn video_senders_are_the_ones_without_a_slash() {
        assert_eq!(Essence::from_description("SDI 1"), Essence::Video);
        assert_eq!(Essence::from_description("SDI 1/Audio"), Essence::Audio);
        assert_eq!(
            Essence::from_description("SDI 3/Ancillary"),
            Essence::Ancillary
        );
        assert_eq!(Essence::from_description("SDI 3/Something"), Essence::Other);
    }

    #[test]
    fn format_labels_read_the_way_a_bench_says_them() {
        assert_eq!(format_1080p60().label(), "1920x1080p60");
        let mut ntsc = format_1080p60();
        ntsc.frame_rate = Rational::new(60000, 1001);
        assert_eq!(ntsc.label(), "1920x1080p59.94");
        let mut interlaced = format_1080p60();
        interlaced.interlaced = true;
        interlaced.frame_rate = Rational::new(30, 1);
        assert_eq!(interlaced.label(), "1920x1080i30");
    }

    #[test]
    fn expected_packet_rate_reproduces_the_bench_scripts_numbers() {
        // research/04's table: 1080p60 ≈ 255k pkt/s, 720p60 ≈ 113k pkt/s.
        assert_eq!(format_1080p60().expected_packet_rate(), 254_950);
        let hd720 = StreamFormat {
            width: 1280,
            height: 720,
            ..format_1080p60()
        };
        assert_eq!(hd720.expected_packet_rate(), 113_311);
    }

    #[test]
    fn a_degenerate_frame_rate_does_not_divide_by_zero() {
        let broken = StreamFormat {
            frame_rate: Rational::new(60, 0),
            ..format_1080p60()
        };
        assert_eq!(broken.fps(), 0.0);
        assert_eq!(broken.expected_packet_rate(), 0);
    }

    #[test]
    fn matching_tolerates_the_fractional_rates_but_not_a_different_one() {
        let mut ntsc = format_1080p60();
        ntsc.frame_rate = Rational::new(60000, 1001);
        assert!(ntsc.matches(1920, 1080, 60.0), "59.94 counts as 60");
        assert!(!ntsc.matches(1920, 1080, 50.0));
        assert!(!ntsc.matches(1280, 720, 60.0));
    }

    #[test]
    fn format_and_destination_come_out_of_a_real_transport_file() {
        let text = include_str!("../tests/fixtures/bmd-converter/transportfile-sdi1.sdp");
        let parsed = lunalux_sdp::parse(text).expect("the device's own SDP must parse");
        let format = StreamFormat::from_sdp(text, &parsed.description).unwrap();
        assert_eq!(format.label(), "1920x1080p60");
        assert_eq!(
            format.destination,
            Some(Destination {
                ip: "239.10.10.1".into(),
                port: 5004
            })
        );
        assert_eq!(format.sdp, text);
    }

    fn control(urn: &str, href: &str) -> Control {
        Control {
            urn: urn.into(),
            href: href.into(),
            authorization: false,
        }
    }

    #[test]
    fn the_highest_connection_api_both_sides_speak_wins_whatever_order_it_came_in() {
        // The bench converter lists v1.0 before v1.1; a device listing them
        // the other way round, or listing a version from the future, must
        // reach the same answer.
        let device = Device {
            id: "d".into(),
            label: "SDI 1".into(),
            description: String::new(),
            controls: vec![
                control(
                    "urn:x-nmos:control:sr-ctrl/v1.1",
                    "http://box/connection/v1.1",
                ),
                control(
                    "urn:x-nmos:control:sr-ctrl/v9.9",
                    "http://box/connection/v9.9",
                ),
                control(
                    "urn:x-nmos:control:sr-ctrl/v1.0",
                    "http://box/connection/v1.0",
                ),
                control(
                    "urn:x-nmos:control:manifest-base/v1.0",
                    "http://box/x-manifest/",
                ),
            ],
        };
        let api = device.connection_api("a box").unwrap();
        assert_eq!(api.version, ApiVersion::new(1, 1));
        assert_eq!(api.base_url, "http://box/connection/v1.1");
    }

    #[test]
    fn a_trailing_slash_does_not_become_a_double_one_in_a_path() {
        let device = Device {
            id: "d".into(),
            label: "SDI 1".into(),
            description: String::new(),
            controls: vec![control(
                "urn:x-nmos:control:sr-ctrl/v1.1",
                "http://box/x-nmos/connection/v1.1/",
            )],
        };
        let api = device.connection_api("a box").unwrap();
        assert_eq!(
            api.single("receivers", "abc", "staged"),
            "http://box/x-nmos/connection/v1.1/single/receivers/abc/staged"
        );
    }

    #[test]
    fn a_device_with_no_usable_control_names_what_it_did_list() {
        let device = Device {
            id: "d".into(),
            label: "LunaLux".into(),
            description: String::new(),
            controls: vec![control(
                "urn:x-nmos:control:manifest-base/v1.0",
                "http://box/x-manifest/",
            )],
        };
        let error = device.connection_api("Bench Mac").unwrap_err();
        assert!(
            error
                .detail()
                .contains("urn:x-nmos:control:manifest-base/v1.0"),
            "{}",
            error.detail()
        );
        assert!(error.to_string().contains("Bench Mac"), "{error}");
    }

    #[test]
    fn a_sender_falls_back_to_its_label_for_a_name() {
        let sender = Sender {
            id: "x".into(),
            description: String::new(),
            label: "Output 1".into(),
            essence: Essence::Video,
            device_id: String::new(),
            group: None,
            manifest_href: String::new(),
            version: String::new(),
            subscription_active: false,
        };
        assert_eq!(sender.display_name(), "Output 1");
    }

    #[test]
    fn a_receiver_falls_back_to_its_label_for_a_name() {
        let receiver = Receiver {
            id: "x".into(),
            description: String::new(),
            label: "Input 1".into(),
            essence: Essence::Video,
            device_id: String::new(),
            group: None,
            media_types: Vec::new(),
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        assert_eq!(receiver.display_name(), "Input 1");
    }

    /// OBS-10: a converter that decodes only uncompressed video is not
    /// offered a PyroWave flow, and a receiver that said nothing is not
    /// judged.
    #[test]
    fn a_receiver_accepts_what_its_caps_say_and_nothing_else() {
        let converter = Receiver {
            id: "x".into(),
            description: "SDI 1".into(),
            label: String::new(),
            essence: Essence::Video,
            device_id: String::new(),
            group: None,
            media_types: vec!["video/raw".into()],
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        assert!(converter.accepts("video/raw"));
        assert!(!converter.accepts("video/pyrowave"));
        let silent = Receiver {
            media_types: Vec::new(),
            ..converter.clone()
        };
        assert!(silent.accepts("video/pyrowave"));
        let lunalux = Receiver {
            media_types: vec!["video/raw".into(), "video/PyroWave".into()],
            ..converter
        };
        assert!(lunalux.accepts("video/pyrowave"));
    }

    /// ADR 0035 decisions 4, 5 and 9: a receiver that said nothing takes
    /// the standard size, so a large-packet sender is never offered to a
    /// converter; one that advertised the extended limit takes it; and a
    /// standard sender goes anywhere.
    #[test]
    fn a_receiver_takes_the_datagrams_its_cap_says_and_silence_is_1460() {
        let converter = Receiver {
            id: "x".into(),
            description: "SDI 1".into(),
            label: String::new(),
            essence: Essence::Video,
            device_id: String::new(),
            group: None,
            media_types: vec!["video/raw".into()],
            max_udp: None,
            version: String::new(),
            subscription_active: false,
        };
        let tile = Receiver {
            max_udp: Some(8960),
            ..converter.clone()
        };
        assert!(converter.takes_datagram(None));
        assert!(converter.takes_datagram(Some(1460)));
        assert!(!converter.takes_datagram(Some(8020)));
        assert!(tile.takes_datagram(Some(8020)));
        assert!(tile.takes_datagram(None));
        assert!(!tile.takes_datagram(Some(9000)));
    }

    #[test]
    fn a_large_packet_stream_is_one_that_declares_more_than_1460() {
        assert!(!format_1080p60().large_packets());
        let standard = StreamFormat {
            max_udp: Some(1460),
            ..format_1080p60()
        };
        assert!(!standard.large_packets());
        let jumbo = StreamFormat {
            max_udp: Some(8020),
            ..format_1080p60()
        };
        assert!(jumbo.large_packets());
    }
}
