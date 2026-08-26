//! Pasted SDP: what it says, said back, before anything is sent to a
//! device.
//!
//! # Why the panel reads it back
//!
//! An operator does not paste an SDP because they know what is in it. They
//! paste it because a device's web UI, an email or a vendor's chat message
//! handed it to them, and the only way to find out whether it is the right
//! stream is to try it. Every step after that — patch the box, join the
//! group, run a test — is a step where being wrong costs a trip to the rack
//! and a puzzled ten minutes.
//!
//! So the text is parsed the instant it lands in the box and the parse is
//! shown: the group and port a receiver would join, the format, the rate,
//! the reference clock, the source filter. If that reads as the stream the
//! operator meant, they press the button; if it reads as `1280x720p59.94`
//! when they were handed 1080p, they have learned it before the device
//! did.
//!
//! # Warnings are shown, not swallowed
//!
//! `lunalux-sdp` has returned [`SdpWarning`](lunalux_sdp::SdpWarning)s
//! since M1-03 — an fmtp parameter it could not type, an attribute it kept
//! verbatim, a `ts-refclk` it could not read — and until now nothing in
//! this project has ever put one in front of a person. They are exactly
//! the things that explain a stream which "should work" and does not, so
//! they come back with the description rather than being dropped on the
//! floor.
//!
//! # Refusals
//!
//! A refusal is one sentence naming the problem, the house style
//! everywhere else in this tool. The three that matter are text that is
//! not SDP at all, an SDP with no video in it (audio-only transport files
//! are common and patching a video receiver onto one fails obscurely at
//! the device), and an SDP with no destination to join.

use lunalux_nmos::StreamFormat;
use lunalux_sdp::model::{Direction, MediaType, TsRefClkSource};
use serde_json::{json, Value};

/// What LunaLux understood a pasted SDP to be describing.
///
/// Everything is a rendered string rather than a typed value: this exists
/// only to be read by a person on the panel, and the typed model that
/// drives the actual receive is [`StreamFormat`], carried alongside in
/// [`Understood::format`].
#[derive(Debug, Clone)]
pub struct Understood {
    /// The SDP text exactly as pasted — what gets sent to the device, so
    /// it is kept verbatim rather than regenerated from the parse.
    pub sdp: String,
    /// `s=` — the sender's own name for the stream, when it gave one.
    pub session_name: Option<String>,
    /// The multicast group (or unicast address) a receiver joins.
    pub group: String,
    pub port: u16,
    /// `1920x1080p60` — the bench's own way of saying a format.
    pub label: String,
    /// The pixel format, as ST 2110-20 spells it: sampling and depth.
    pub sampling: String,
    /// `60` or `60000/1001`, exactly as the SDP wrote it.
    pub frame_rate: String,
    /// What the sender says its timestamps are locked to.
    pub clock: String,
    /// `a=source-filter:` — which source is allowed to send to the group.
    pub source: Option<String>,
    /// `a=sendonly` and friends, when stated.
    pub direction: Option<String>,
    /// Anything the parser could not fully make sense of, in its own
    /// words.
    pub warnings: Vec<String>,
    /// The typed format, for the code that actually patches or receives.
    pub format: StreamFormat,
}

impl Understood {
    /// One sentence for a log line or a confirmation: what this stream is
    /// and where it is.
    pub fn summary(&self) -> String {
        format!(
            "{} {} on {}:{}",
            self.label, self.sampling, self.group, self.port
        )
    }

    /// What the panel draws itself from.
    pub fn to_json(&self) -> Value {
        json!({
            "session_name": self.session_name,
            "group": self.group,
            "port": self.port,
            "label": self.label,
            "sampling": self.sampling,
            "frame_rate": self.frame_rate,
            "clock": self.clock,
            "source": self.source,
            "direction": self.direction,
            "warnings": self.warnings,
            "summary": self.summary(),
        })
    }
}

/// Reads pasted SDP text, or refuses it in one sentence.
///
/// `what` names the text in a refusal — `"the pasted SDP"`, a file's path,
/// a saved stream's name — so the same message works wherever the text
/// came from.
pub fn understand(what: &str, text: &str) -> Result<Understood, String> {
    if text.trim().is_empty() {
        return Err(format!("{what} is empty — paste the SDP text itself."));
    }
    let outcome = lunalux_sdp::parse(text)
        .map_err(|e| format!("{what} does not read as an SDP file: {e}."))?;
    let description = &outcome.description;

    let format = StreamFormat::from_sdp(text, description).ok_or_else(|| no_video(description))?;
    let destination = format.destination.clone().ok_or_else(|| {
        format!(
            "{what} describes video but names no address to join — it has no `c=` connection line \
             for the video, so there is nothing for a receiver to listen to."
        )
    })?;

    // The video section is the one `StreamFormat` read, so everything else
    // shown is read from the same place rather than from whichever section
    // happens to be first.
    let media = description
        .media
        .iter()
        .find(|m| m.media_type == MediaType::Video)
        .expect("StreamFormat::from_sdp only succeeds on a video section");
    let fmtp = media
        .video_format
        .as_ref()
        .expect("StreamFormat::from_sdp only succeeds with a typed video fmtp");

    Ok(Understood {
        sdp: text.to_string(),
        session_name: Some(description.session_name.trim().to_string())
            .filter(|name| !name.is_empty() && name != "-"),
        group: destination.ip,
        port: destination.port,
        label: format.label(),
        sampling: format!("{} {}-bit", fmtp.sampling, fmtp.depth),
        frame_rate: fmtp.exactframerate.to_string(),
        clock: describe_clock(media),
        source: describe_source(media),
        direction: media.direction.map(describe_direction),
        warnings: outcome.warnings.iter().map(|w| w.to_string()).collect(),
        format,
    })
}

/// Why an SDP with no usable video section is not usable, said in terms of
/// what it *does* have — "this is audio" is a far more useful sentence
/// than "no video found", and an audio-only transport file is the common
/// case (a device's SDI channel publishes one per essence).
fn no_video(description: &lunalux_sdp::StreamDescription) -> String {
    // There is video, but its fmtp could not be typed — the geometry is
    // unknown, so nothing downstream can size a frame.
    if description
        .media
        .iter()
        .any(|m| m.media_type == MediaType::Video)
    {
        return "This SDP has a video section, but its `a=fmtp:` line does not give the \
                sampling, depth, width, height and frame rate LunaLux needs to receive it."
            .to_string();
    }
    let kinds: Vec<String> = description
        .media
        .iter()
        .map(|m| m.media_type.to_string())
        .collect();
    match kinds.len() {
        0 => {
            "This SDP has no media sections at all, so it describes nothing to receive.".to_string()
        }
        1 => format!(
            "This SDP describes {} only, and a video receiver has nothing to do with it.",
            kinds[0]
        ),
        _ => format!(
            "This SDP describes {} — no video, so a video receiver has nothing to do with it.",
            kinds.join(" and ")
        ),
    }
}

/// What the sender says its RTP timestamps are locked to. A stream with no
/// `a=ts-refclk` is not broken, but it is worth saying out loud: it is the
/// difference between a stream that can be timed against a grandmaster and
/// one that can only be watched.
fn describe_clock(media: &lunalux_sdp::model::MediaDescription) -> String {
    let Some(clock) = media.ts_refclk.first() else {
        return "not stated".to_string();
    };
    match &clock.source {
        TsRefClkSource::Ptp {
            grandmaster,
            domain,
            ..
        } => match domain {
            Some(domain) => format!("PTP, grandmaster {grandmaster}, domain {domain}"),
            None => format!("PTP, grandmaster {grandmaster}"),
        },
        TsRefClkSource::PtpTraceable => "PTP (traceable, no grandmaster named)".to_string(),
        TsRefClkSource::LocalMac { mac } => format!("the sender's own clock ({mac})"),
        TsRefClkSource::Other(text) => text.clone(),
    }
}

/// `a=source-filter:` in a sentence. This is the line that decides whether
/// a switch's IGMPv3 join will actually deliver anything, so an operator
/// chasing "I joined and nothing arrived" needs to be able to see it.
fn describe_source(media: &lunalux_sdp::model::MediaDescription) -> Option<String> {
    let filter = media.source_filter.as_ref()?;
    let addresses = filter.src_addresses.join(", ");
    if addresses.is_empty() {
        return None;
    }
    Some(match filter.mode {
        lunalux_sdp::model::FilterMode::Incl => format!("only from {addresses}"),
        lunalux_sdp::model::FilterMode::Excl => format!("from anything except {addresses}"),
    })
}

fn describe_direction(direction: Direction) -> String {
    match direction {
        Direction::SendOnly => "the sender only sends (sendonly)".to_string(),
        Direction::RecvOnly => "this description is of a receiver (recvonly)".to_string(),
        Direction::Inactive => "marked inactive".to_string(),
        Direction::SendRecv => "sends and receives (sendrecv)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bench converter's own transport file, byte for byte from
    /// `fixtures/bmd_1080p60_colorbars.sdp` — the SDP this feature exists
    /// to have an operator paste.
    const BLACKMAGIC: &str = "v=0\r\n\
        o=- 888783702 2 IN IP4 10.0.0.2\r\n\
        s=SDI 1\r\n\
        t=0 0\r\n\
        m=video 5004 RTP/AVP 96\r\n\
        c=IN IP4 239.10.10.1/255\r\n\
        a=source-filter:incl IN IP4 239.10.10.1 10.0.0.2\r\n\
        a=rtpmap:96 raw/90000\r\n\
        a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
        exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
        a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r\n\
        a=mediaclk:direct=0\r\n\
        a=ssrc:3968947689 cname:12B61A0962BB4C8D840F78197602A378\r\n";

    const AUDIO_ONLY: &str = "v=0\r\n\
        o=- 1 1 IN IP4 10.0.0.2\r\n\
        s=SDI 1/Audio\r\n\
        t=0 0\r\n\
        m=audio 5004 RTP/AVP 97\r\n\
        c=IN IP4 239.10.10.5/64\r\n\
        a=rtpmap:97 L24/48000/8\r\n\
        a=ptime:1\r\n";

    #[test]
    fn a_real_blackmagic_sdp_is_described_before_anything_is_patched() {
        let understood = understand("the pasted SDP", BLACKMAGIC).expect("a valid 2110 SDP");
        assert_eq!(understood.group, "239.10.10.1");
        assert_eq!(understood.port, 5004);
        assert_eq!(understood.label, "1920x1080p60");
        assert_eq!(understood.sampling, "YCbCr-4:2:2 10-bit");
        assert_eq!(understood.frame_rate, "60");
        assert_eq!(understood.session_name.as_deref(), Some("SDI 1"));
        assert!(
            understood.clock.contains("7C-2E-0D-FF-FE-1B-A4-74")
                && understood.clock.contains("127"),
            "the grandmaster and domain are what an operator checks: {}",
            understood.clock
        );
        assert_eq!(understood.source.as_deref(), Some("only from 10.0.0.2"));
        // And the text handed to the device is the text that was pasted.
        assert_eq!(understood.sdp, BLACKMAGIC);
    }

    #[test]
    fn text_that_is_not_sdp_at_all_is_refused_in_one_sentence() {
        let error = understand("the pasted SDP", "hello, I am an email").unwrap_err();
        assert!(
            error.starts_with("the pasted SDP does not read as an SDP file"),
            "{error}"
        );
        assert_eq!(error.matches(". ").count(), 0, "one sentence: {error}");
    }

    #[test]
    fn an_empty_box_says_so_rather_than_failing_as_a_parse_error() {
        let error = understand("the pasted SDP", "   \n  ").unwrap_err();
        assert!(error.contains("is empty"), "{error}");
    }

    #[test]
    fn an_audio_only_sdp_is_refused_by_saying_what_it_actually_is() {
        let error = understand("the pasted SDP", AUDIO_ONLY).unwrap_err();
        assert!(
            error.contains("audio"),
            "the refusal has to name the problem, not just deny video: {error}"
        );
    }

    #[test]
    fn a_video_sdp_with_no_usable_fmtp_says_which_line_is_the_problem() {
        let no_fmtp = BLACKMAGIC
            .lines()
            .filter(|line| !line.starts_with("a=fmtp:"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let error = understand("the pasted SDP", &no_fmtp).unwrap_err();
        assert!(error.contains("a=fmtp:"), "{error}");
    }

    #[test]
    fn parse_warnings_reach_the_panel_instead_of_being_swallowed() {
        // An fmtp parameter the crate does not type: parsing succeeds, the
        // stream is receivable, and the operator is told anyway — this is
        // the class of thing that explains a stream which "should work".
        let quirky = BLACKMAGIC.replace("TP=2110TPN;", "TP=2110TPN; VENDOR-MAGIC=7;");
        let understood = understand("the pasted SDP", &quirky).expect("still receivable");
        assert!(
            understood
                .warnings
                .iter()
                .any(|w| w.contains("VENDOR-MAGIC")),
            "the warning about the unknown parameter never reached the panel: {:?}",
            understood.warnings
        );
    }

    #[test]
    fn the_summary_reads_as_one_line_an_operator_can_check() {
        let understood = understand("the pasted SDP", BLACKMAGIC).unwrap();
        assert_eq!(
            understood.summary(),
            "1920x1080p60 YCbCr-4:2:2 10-bit on 239.10.10.1:5004"
        );
    }

    #[test]
    fn a_stream_with_no_reference_clock_says_so_rather_than_leaving_it_blank() {
        let no_clock = BLACKMAGIC
            .lines()
            .filter(|line| !line.starts_with("a=ts-refclk:"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let understood = understand("the pasted SDP", &no_clock).unwrap();
        assert_eq!(understood.clock, "not stated");
    }
}
