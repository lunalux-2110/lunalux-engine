//! A stream's bit rate from its description, for the receivers that cannot
//! yet report one of their own.

use lunalux_sdp::model::{AudioEncoding, MediaDescription, MediaType, Sampling};

/// Bytes each RTP packet carries on the wire beyond its payload, as an
/// interface's byte counter sees it: Ethernet (14), IPv4 (20), UDP (8) and
/// RTP (12). No FCS or preamble — the OS counters leave those out too.
pub const WIRE_HEADER_BYTES: u64 = 14 + 20 + 8 + 12;

/// ST 2110-20's own per-packet payload header for a one-line packet:
/// extended sequence number (2) and one sample row data header (6).
const VIDEO_PAYLOAD_HEADER: f64 = 8.0;

/// The pixel data a 2110-20 packet typically carries. Senders vary (1,200
/// to ~1,400); the error this assumption introduces is under half a
/// percent of the total, well inside what an estimate is marked for.
const VIDEO_PACKET_PIXEL_BYTES: f64 = 1200.0;

/// The rate this description's format fixes, in bits per second on the
/// wire, or `None` when the format does not fix one — compressed video,
/// or a description this cannot read.
///
/// Uncompressed video and PCM audio are constant bit rate by construction:
/// every frame is the same number of bytes, so the format *is* the rate.
/// Every media section is counted, so a video + audio description gives
/// the pair's total.
pub fn format_bps(sdp: &str) -> Option<f64> {
    let description = lunalux_sdp::parse(sdp).ok()?.description;
    let mut total = 0.0;
    let mut any = false;
    for media in &description.media {
        let bps = match media.media_type {
            MediaType::Video => video_bps(media)?,
            MediaType::Audio => audio_bps(media)?,
            _ => continue,
        };
        total += bps;
        any = true;
    }
    any.then_some(total)
}

fn video_bps(media: &MediaDescription) -> Option<f64> {
    let raw = media
        .rtpmap
        .iter()
        .any(|m| m.encoding_name.eq_ignore_ascii_case("raw"));
    if !raw {
        return None;
    }
    let format = media.video_format.as_ref()?;
    let bits_per_pixel = f64::from(format.depth)
        * match format.sampling {
            Sampling::YCbCr422 => 2.0,
            Sampling::YCbCr444 | Sampling::Rgb => 3.0,
            Sampling::YCbCr420 => 1.5,
            Sampling::Other(_) => return None,
        };
    let rate = &format.exactframerate;
    if rate.den == 0 {
        return None;
    }
    let frames_per_second = f64::from(rate.num) / f64::from(rate.den);
    let frame_bytes = f64::from(format.width) * f64::from(format.height) * bits_per_pixel / 8.0;
    let packets = (frame_bytes / VIDEO_PACKET_PIXEL_BYTES).ceil();
    let wire = frame_bytes + packets * (VIDEO_PAYLOAD_HEADER + WIRE_HEADER_BYTES as f64);
    Some(wire * 8.0 * frames_per_second)
}

fn audio_bps(media: &MediaDescription) -> Option<f64> {
    let format = media.audio_format.as_ref()?;
    let bytes_per_sample = match format.encoding {
        AudioEncoding::L16 => 2.0,
        AudioEncoding::L24 => 3.0,
        AudioEncoding::Other(_) => return None,
    };
    let payload = f64::from(format.sample_rate) * f64::from(format.channels) * bytes_per_sample;
    // ST 2110-30's default packet time is 1 ms.
    let packets = 1000.0 / format.ptime_ms.filter(|p| *p > 0.0).unwrap_or(1.0);
    Some((payload + packets * WIRE_HEADER_BYTES as f64) * 8.0)
}
