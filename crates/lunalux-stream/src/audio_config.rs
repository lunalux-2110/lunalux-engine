//! Turning a `StreamDescription` into an audio receiver session's
//! configuration — including the `AudioFmtp` → `AudioFormat` mapping, which
//! is the audio twin of the split frame-model.md ratified for video.
//!
//! Same rule as [`crate::config`], because it is the same rule: **a
//! receiver declines clearly, it does not guess.** What differs is how
//! little an audio description says. A 2110-20 `a=fmtp` line spells out
//! sampling, depth, geometry and rate; a 2110-30 essence is described
//! almost entirely by `a=rtpmap:<pt> L24/48000/2` and `a=ptime:1`, and the
//! payload itself carries no header to check any of it against. So the two
//! numbers this module derives — the sample frame size and the packet's
//! sample count — are load-bearing in a way their video counterparts are
//! not: they are the *only* thing that says a 288-byte payload is 48 stereo
//! L24 sample frames rather than 96 mono ones.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::str::FromStr;

use lunalux_net::InterfaceSelector;
use lunalux_sdp::model::{
    AudioEncoding, AudioFmtp, ConnectionData, FilterMode, MediaDescription, MediaType,
    StreamDescription,
};
use st2110_core::audio::{AudioFormat, SampleFormat, DEFAULT_PTIME_NS};

use crate::config::{DEFAULT_PACKET_BUFFER_BYTES, MAX_DECLARED_PACKET_BUFFER_BYTES};
use crate::error::ConfigError;

/// Default packet pool for an audio session: about a second of 1 ms
/// packets.
///
/// A 2110-30 flow is 1000 packets a second against video's 259 200, so the
/// sizing packet-model.md rule 1 asks for lands somewhere completely
/// different: a second of audio costs less memory than 4 ms of 1080p60.
pub const DEFAULT_AUDIO_PACKET_POOL_BUFFERS: usize = 1024;

/// Default RX → audio session queue depth: half a second of 1 ms packets.
pub const DEFAULT_AUDIO_PACKET_QUEUE_CAPACITY: usize = 512;

/// Default pooled delivery buffers: 256 ms of 1 ms packets.
///
/// The brief's "small pooled buffers", sized in packets because that is the
/// unit an audio session runs out of — one being filled, whatever the
/// delivery queue holds, and whatever the consumer is still looking at. At
/// stereo L24 that is 72 kB, against the ~31 MB a video session's six frame
/// buffers cost at 1080p.
pub const DEFAULT_AUDIO_POOL_PACKETS: usize = 256;

/// Default delivery queue: 128 ms of 1 ms packets.
///
/// Deeper than video's three frames on purpose. The video queue is shallow
/// because a display that falls behind should show the *current* picture;
/// audio has no such notion — a consumer that skips a packet hears a click,
/// so the queue's job is to absorb a scheduling hiccup rather than to stay
/// fresh. Still bounded, still newest-wins, still counted.
pub const DEFAULT_AUDIO_QUEUE_CAPACITY: usize = 128;

/// Everything an audio receiver session needs to know, with nothing left to
/// interpret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioReceiverConfig {
    /// A name for logs and diagnostics (the SDP session name, by default).
    pub name: String,
    /// Multicast group (or local unicast address) and port to receive on.
    pub bind: SocketAddrV4,
    /// Which interface to join the group on.
    pub interface: InterfaceSelector,
    /// Sources for a source-specific join, from `a=source-filter`. Empty
    /// means any-source.
    pub sources: Vec<Ipv4Addr>,
    /// The RTP payload type this session accepts; packets carrying anything
    /// else are counted and dropped.
    pub payload_type: Option<u8>,
    /// What the samples are.
    pub format: AudioFormat,
    /// Sample frames the declared `a=ptime` says each packet carries.
    ///
    /// Carried for *sizing*, and for nothing else: the receive path takes
    /// each packet's sample count from its own length, because the wire is
    /// the authority and a sender that changes packet time mid-stream is
    /// describable, if unusual. What this number decides is how big a
    /// buffer has to be.
    pub sample_frames_per_packet: u32,
    /// Delivery buffers to allocate up front, each one packet long.
    pub audio_pool_packets: usize,
    /// Packets the delivery queue holds before it starts evicting the
    /// oldest.
    pub audio_queue_capacity: usize,
    /// Packet buffers to allocate up front (live path only).
    pub packet_pool_buffers: usize,
    /// Bytes per packet buffer (live path only).
    pub packet_buffer_bytes: usize,
    /// RX → session queue depth (live path only).
    pub packet_queue_capacity: usize,
}

impl AudioReceiverConfig {
    /// Configure an audio receiver from a parsed SDP, using its first
    /// `m=audio` section.
    ///
    /// A description carrying both essences is the ordinary case from M5
    /// on: this picks the audio one and
    /// [`ReceiverConfig::from_stream_description`](crate::ReceiverConfig::from_stream_description)
    /// picks the video one, from the same file, with neither having to know
    /// about the other.
    pub fn from_stream_description(sdp: &StreamDescription) -> Result<Self, ConfigError> {
        if sdp.media.is_empty() {
            return Err(ConfigError::NoMediaSection);
        }
        let (index, media) = sdp
            .media
            .iter()
            .enumerate()
            .find(|(_, m)| m.media_type == MediaType::Audio)
            .ok_or_else(|| ConfigError::NotAudio {
                index: 0,
                media_type: sdp.media[0].media_type.to_string(),
            })?;

        let mut config = Self::from_media(index, media, sdp.connection.as_ref())?;
        if !sdp.session_name.is_empty() && sdp.session_name != " " {
            config.name = sdp.session_name.clone();
        }
        Ok(config)
    }

    /// Configure an audio receiver from one media section, falling back to
    /// the session-level `c=` line for its address.
    pub fn from_media(
        index: usize,
        media: &MediaDescription,
        session_connection: Option<&ConnectionData>,
    ) -> Result<Self, ConfigError> {
        if media.media_type != MediaType::Audio {
            return Err(ConfigError::NotAudio {
                index,
                media_type: media.media_type.to_string(),
            });
        }
        if media.port == 0 {
            return Err(ConfigError::InactivePort { index });
        }
        let fmtp = media
            .audio_format
            .as_ref()
            .ok_or(ConfigError::MissingAudioFormat { index })?;

        let format = audio_format_from_fmtp(fmtp)?;
        let sample_frames_per_packet = format
            .samples_per_ptime(declared_ptime_ns(fmtp))
            .map_err(|source| ConfigError::UnsupportedAudioFormat { source })?;

        let connection = media
            .connection
            .as_ref()
            .or(session_connection)
            .ok_or(ConfigError::MissingConnection { index })?;
        let address = Ipv4Addr::from_str(&connection.address).map_err(|e| {
            ConfigError::InvalidConnectionAddress {
                address: connection.address.clone(),
                reason: e.to_string(),
            }
        })?;

        let mut sources = Vec::new();
        if let Some(filter) = &media.source_filter {
            if filter.mode != FilterMode::Incl {
                return Err(ConfigError::ExclusiveSourceFilter);
            }
            for src in &filter.src_addresses {
                // `*` is RFC 4570's "any source", i.e. no filter at all.
                if src == "*" {
                    continue;
                }
                sources.push(Ipv4Addr::from_str(src).map_err(|e| {
                    ConfigError::InvalidSourceAddress {
                        address: src.clone(),
                        reason: e.to_string(),
                    }
                })?);
            }
        }

        Ok(Self {
            name: format!("{}:{}", address, media.port),
            bind: SocketAddrV4::new(address, media.port),
            interface: InterfaceSelector::Default,
            sources,
            payload_type: media
                .payload_type
                .or(media.rtpmap.first().map(|r| r.payload_type)),
            format,
            sample_frames_per_packet,
            audio_pool_packets: DEFAULT_AUDIO_POOL_PACKETS,
            audio_queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
            packet_pool_buffers: DEFAULT_AUDIO_PACKET_POOL_BUFFERS,
            packet_buffer_bytes: declared_packet_buffer_bytes(&format, sample_frames_per_packet),
            packet_queue_capacity: DEFAULT_AUDIO_PACKET_QUEUE_CAPACITY,
        })
    }

    /// Bytes in one packet of this configuration's format and packet time —
    /// the length of every pooled delivery buffer.
    pub fn packet_bytes(&self) -> usize {
        self.format.payload_bytes(self.sample_frames_per_packet)
    }

    /// Join on a specific interface. Naming one is effectively mandatory on
    /// a multi-homed host.
    pub fn with_interface(mut self, interface: InterfaceSelector) -> Self {
        self.interface = interface;
        self
    }

    /// Override the name used in diagnostics.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Size the delivery pool and queue. The pool must exceed the queue:
    /// something has to be left to fill while the queue is full.
    pub fn with_audio_buffers(mut self, packets: usize, queue_capacity: usize) -> Self {
        self.audio_pool_packets = packets;
        self.audio_queue_capacity = queue_capacity;
        self
    }

    /// Size the packet pool and queue (live receive path only).
    pub fn with_packet_buffers(
        mut self,
        buffers: usize,
        buffer_bytes: usize,
        queue_capacity: usize,
    ) -> Self {
        self.packet_pool_buffers = buffers;
        self.packet_buffer_bytes = buffer_bytes;
        self.packet_queue_capacity = queue_capacity;
        self
    }

    /// Accept only this RTP payload type.
    pub fn with_payload_type(mut self, payload_type: Option<u8>) -> Self {
        self.payload_type = payload_type;
        self
    }
}

/// The packet time a description declares, in nanoseconds.
///
/// `a=ptime` absent means [`DEFAULT_PTIME_NS`] — 1 ms, which ST 2110-30
/// builds its conformance levels around and which every device this project
/// has met emits. That is a default, not a guess: a description that omits
/// `ptime` has said "the usual one", and the packets themselves will
/// confirm or contradict it within a millisecond of the session starting.
fn declared_ptime_ns(fmtp: &AudioFmtp) -> u64 {
    match fmtp.ptime_ms {
        Some(ms) if ms.is_finite() && ms > 0.0 => (ms * 1_000_000.0).round() as u64,
        _ => DEFAULT_PTIME_NS,
    }
}

/// How large this stream's datagrams have to be, as a receive buffer size.
///
/// The audio counterpart of the video side's `MAXUDP` handling, and it
/// exists for the same reason: a 64-channel L24 essence at 1 ms is a
/// 9228-byte datagram, and a receiver that kept the 1500-byte default would
/// report every packet of it as `truncated`. Unlike `MAXUDP` this is not a
/// claim from the network — it is arithmetic on the format the description
/// declares — but the two guards are the same anyway: it only ever raises
/// from the standard MTU, and it stops at
/// [`MAX_DECLARED_PACKET_BUFFER_BYTES`], so a description cannot make this
/// engine reserve a pool for a datagram no wire could carry.
fn declared_packet_buffer_bytes(format: &AudioFormat, sample_frames: u32) -> usize {
    let datagram = format
        .payload_bytes(sample_frames)
        .saturating_add(st2110_core::rtp::FIXED_HEADER_LEN);
    datagram.clamp(
        DEFAULT_PACKET_BUFFER_BYTES,
        MAX_DECLARED_PACKET_BUFFER_BYTES,
    )
}

/// Map a declared ST 2110-30 format onto the engine's format.
///
/// The declining is the interesting part, and there is less of it than on
/// the video side because there is less to decline:
/// - `L16` and `L24` are implemented; anything else (`L20`, a codec name, a
///   typo) is refused *by the name the description used*, so an operator
///   sees their own spelling in the error.
/// - Channel counts outside `1..=MAX_CHANNELS` are refused — the ceiling is
///   ours, not the standard's, and it is there so a declaration cannot size
///   a buffer without limit.
/// - The sample rate is carried through whatever it is. 2110-30 is 48 kHz,
///   but a 44.1 or 96 kHz AES67 essence is bytes we can transport perfectly
///   and timestamps we can read exactly; refusing it would be declining
///   audio we can carry, in the same spirit as accepting an unknown
///   colorimetry on the video side.
pub fn audio_format_from_fmtp(fmtp: &AudioFmtp) -> Result<AudioFormat, ConfigError> {
    let sample = match &fmtp.encoding {
        AudioEncoding::L16 => SampleFormat::L16,
        AudioEncoding::L24 => SampleFormat::L24,
        AudioEncoding::Other(name) => {
            return Err(ConfigError::UnsupportedEncoding {
                value: name.clone(),
            })
        }
    };
    AudioFormat::new(sample, fmtp.sample_rate, fmtp.channels)
        .map_err(|source| ConfigError::UnsupportedAudioFormat { source })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TONE_SDP: &str = "\
v=0\r
o=- 1 1 IN IP4 10.0.0.2\r
s=LunaLux tone\r
t=0 0\r
m=audio 5006 RTP/AVP 97\r
c=IN IP4 239.10.10.2/64\r
a=source-filter:incl IN IP4 239.10.10.2 10.0.0.2\r
a=rtpmap:97 L24/48000/2\r
a=ptime:1\r
a=ts-refclk:localmac=64-4B-F0-14-1F-50\r
a=mediaclk:direct=0\r
a=sendonly\r
";

    fn tone_config() -> AudioReceiverConfig {
        let sdp = lunalux_sdp::parse(TONE_SDP).expect("fixture SDP parses");
        AudioReceiverConfig::from_stream_description(&sdp.description).expect("and is receivable")
    }

    #[test]
    fn a_2110_30_description_maps_to_a_complete_configuration() {
        let config = tone_config();
        assert_eq!(config.name, "LunaLux tone");
        assert_eq!(
            config.bind,
            SocketAddrV4::new(Ipv4Addr::new(239, 10, 10, 2), 5006)
        );
        assert_eq!(config.sources, vec![Ipv4Addr::new(10, 0, 0, 2)]);
        assert_eq!(config.payload_type, Some(97));
        assert_eq!(config.format, AudioFormat::l24_48k_stereo());
        assert_eq!(config.sample_frames_per_packet, 48);
        assert_eq!(config.packet_bytes(), 288);
        // 288 + 12 is well inside an MTU, so the default stands.
        assert_eq!(config.packet_buffer_bytes, DEFAULT_PACKET_BUFFER_BYTES);
    }

    fn config_from(text: &str) -> Result<AudioReceiverConfig, ConfigError> {
        let sdp = lunalux_sdp::parse(text).expect("SDP parses");
        AudioReceiverConfig::from_stream_description(&sdp.description)
    }

    /// `a=ptime` absent means the standard 1 ms, which is a default rather
    /// than a guess — the packets confirm it within a millisecond.
    #[test]
    fn a_description_without_ptime_takes_the_2110_30_default() {
        let text = TONE_SDP.replace("a=ptime:1\r\n", "");
        assert_eq!(config_from(&text).unwrap().sample_frames_per_packet, 48);
    }

    #[test]
    fn the_other_standard_packet_time_is_honoured() {
        let text = TONE_SDP.replace("a=ptime:1", "a=ptime:0.125");
        assert_eq!(config_from(&text).unwrap().sample_frames_per_packet, 6);
    }

    /// A packet time that is not a whole number of samples would make the
    /// RTP timestamp step fractional; the refusal comes from the wire math
    /// and keeps its own wording.
    #[test]
    fn a_fractional_packet_time_is_declined() {
        let text = TONE_SDP.replace("a=ptime:1", "a=ptime:0.3");
        let err = config_from(&text).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsupportedAudioFormat { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn l16_is_receivable_and_changes_the_packet_size() {
        let text = TONE_SDP.replace("L24/48000/2", "L16/48000/2");
        let config = config_from(&text).unwrap();
        assert_eq!(config.format.sample, SampleFormat::L16);
        assert_eq!(config.packet_bytes(), 192);
    }

    /// The operator sees their own spelling back, which is what makes an
    /// error actionable.
    #[test]
    fn an_unimplemented_encoding_is_declined_by_name() {
        let text = TONE_SDP.replace("L24/48000/2", "L20/48000/2");
        let err = config_from(&text).unwrap_err();
        assert_eq!(
            err,
            ConfigError::UnsupportedEncoding {
                value: "L20".to_string()
            }
        );
        assert!(err.to_string().contains("L20"), "{err}");
    }

    /// A rate 2110-30 does not use is still audio we can carry byte for
    /// byte and time exactly — the same judgement the video side makes
    /// about an unknown colorimetry.
    #[test]
    fn a_non_48khz_aes67_rate_is_carried_not_refused() {
        let text = TONE_SDP.replace("L24/48000/2", "L24/96000/2");
        let config = config_from(&text).unwrap();
        assert_eq!(config.format.sample_rate, 96_000);
        assert_eq!(config.sample_frames_per_packet, 96);
    }

    /// A many-channel essence is a jumbo datagram by arithmetic rather
    /// than by declaration, and it has to size the receive buffer or every
    /// packet of it arrives truncated.
    #[test]
    fn a_wide_essence_raises_the_receive_buffer_like_maxudp_does() {
        let text = TONE_SDP.replace("L24/48000/2", "L24/48000/64");
        let config = config_from(&text).unwrap();
        assert_eq!(config.packet_bytes(), 48 * 64 * 3);
        assert_eq!(
            config.packet_buffer_bytes,
            (48 * 64 * 3 + 12).min(MAX_DECLARED_PACKET_BUFFER_BYTES)
        );
        assert!(config.packet_buffer_bytes > DEFAULT_PACKET_BUFFER_BYTES);
    }

    /// The ceiling is ours, so a description cannot size a buffer without
    /// limit.
    #[test]
    fn an_absurd_channel_count_is_declined() {
        let text = TONE_SDP.replace("L24/48000/2", "L24/48000/256");
        let err = config_from(&text).unwrap_err();
        assert!(
            matches!(err, ConfigError::UnsupportedAudioFormat { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_video_only_sdp_is_declined_as_not_audio() {
        let text = "\
v=0\r
o=- 1 1 IN IP4 10.0.0.2\r
s=video only\r
t=0 0\r
m=video 5004 RTP/AVP 96\r
c=IN IP4 239.10.10.1/64\r
a=rtpmap:96 raw/90000\r
a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=64; height=4; exactframerate=60\r
";
        let err = config_from(text).unwrap_err();
        assert!(
            matches!(err, ConfigError::NotAudio { index: 0, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn an_inactive_port_is_declined() {
        let text = TONE_SDP.replace("m=audio 5006", "m=audio 0");
        assert_eq!(
            config_from(&text).unwrap_err(),
            ConfigError::InactivePort { index: 0 }
        );
    }

    #[test]
    fn an_exclusive_source_filter_is_declined() {
        let text = TONE_SDP.replace(
            "a=source-filter:incl IN IP4 239.10.10.2 10.0.0.2",
            "a=source-filter:excl IN IP4 239.10.10.2 10.0.0.2",
        );
        assert_eq!(
            config_from(&text).unwrap_err(),
            ConfigError::ExclusiveSourceFilter
        );
    }

    /// Without `a=rtpmap` there is nothing at all to say what the bytes
    /// are: no depth, no rate, no channel count. That is the one audio
    /// description this engine genuinely cannot act on.
    #[test]
    fn a_description_with_no_rtpmap_is_declined_by_section() {
        let text = TONE_SDP.replace("a=rtpmap:97 L24/48000/2\r\n", "");
        assert_eq!(
            config_from(&text).unwrap_err(),
            ConfigError::MissingAudioFormat { index: 0 }
        );
    }

    #[test]
    fn builders_override_the_defaults() {
        let config = tone_config()
            .with_name("probe")
            .with_interface(InterfaceSelector::Name("en7".into()))
            .with_audio_buffers(8, 4)
            .with_packet_buffers(64, 1200, 32)
            .with_payload_type(None);
        assert_eq!(config.name, "probe");
        assert_eq!(config.interface, InterfaceSelector::Name("en7".into()));
        assert_eq!(config.audio_pool_packets, 8);
        assert_eq!(config.audio_queue_capacity, 4);
        assert_eq!(config.packet_pool_buffers, 64);
        assert_eq!(config.packet_buffer_bytes, 1200);
        assert_eq!(config.packet_queue_capacity, 32);
        assert_eq!(config.payload_type, None);
    }

    /// A description carrying both essences is the ordinary case from M5
    /// on: each side picks its own section out of one file.
    #[test]
    fn both_essences_in_one_description_configure_independently() {
        let text = "\
v=0\r
o=- 1 1 IN IP4 10.0.0.2\r
s=both\r
t=0 0\r
m=video 5004 RTP/AVP 96\r
c=IN IP4 239.10.10.1/64\r
a=rtpmap:96 raw/90000\r
a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=64; height=4; exactframerate=60\r
m=audio 5006 RTP/AVP 97\r
c=IN IP4 239.10.10.2/64\r
a=rtpmap:97 L24/48000/2\r
a=ptime:1\r
";
        let sdp = lunalux_sdp::parse(text).expect("SDP parses");
        let video = crate::ReceiverConfig::from_stream_description(&sdp.description).unwrap();
        let audio = AudioReceiverConfig::from_stream_description(&sdp.description).unwrap();
        assert_eq!(video.bind.port(), 5004);
        assert_eq!(audio.bind.port(), 5006);
        assert_eq!(audio.format, AudioFormat::l24_48k_stereo());
    }
}
