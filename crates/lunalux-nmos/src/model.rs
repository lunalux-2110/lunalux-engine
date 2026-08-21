//! What the bench asks a device about: its senders, whether they are on,
//! and what they are sending.
//!
//! Deliberately a thin, plain view of IS-04/IS-05 — the fields the bench
//! and (later) a controller act on, not a transcription of the specs. What
//! the device said verbatim stays available: [`Sender::description`] is its
//! own text, and [`StreamFormat::sdp`] is the transport file byte for byte.

use std::fmt;

use lunalux_sdp::model::{MediaType, Rational, StreamDescription};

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

    #[test]
    fn a_sender_falls_back_to_its_label_for_a_name() {
        let sender = Sender {
            id: "x".into(),
            description: String::new(),
            label: "Output 1".into(),
            essence: Essence::Video,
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
        };
        assert_eq!(receiver.display_name(), "Input 1");
    }
}
