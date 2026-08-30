//! What the bench asks a device about: its senders, whether they are on,
//! and what they are sending.
//!
//! Deliberately a thin, plain view of IS-04/IS-05 — the fields the bench
//! and (later) a controller act on, not a transcription of the specs. What
//! the device said verbatim stays available: [`Sender::description`] is its
//! own text, and [`StreamFormat::sdp`] is the transport file byte for byte.

use std::fmt;

use lunalux_sdp::model::{MediaType, Rational, StreamDescription};

use crate::discovery::ApiVersion;
use crate::error::NmosError;

/// The video media section's multicast group and port, read the same way
/// for a sender's transport file and for what a controller hands a
/// receiver. `None` when the description has no video in it.
pub(crate) fn video_destination(parsed: &StreamDescription) -> Option<Destination> {
    let media = parsed
        .media
        .iter()
        .find(|m| m.media_type == MediaType::Video)?;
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
    /// Where the node says this sender's transport file is, verbatim.
    ///
    /// IS-04 publishes this precisely so a controller need not guess, and
    /// since M6-05 [`crate::NmosClient::transport_file`] follows it. Empty
    /// when the node published none, which is the only case that falls back
    /// to the IS-05 location this client used to assume.
    pub manifest_href: String,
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
}

impl Receiver {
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
}

impl StreamFormat {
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
        })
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
            manifest_href: String::new(),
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
        };
        assert_eq!(receiver.display_name(), "Input 1");
    }
}
