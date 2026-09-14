//! `a=fmtp` parameter parsing and regeneration: ST 2110-20 video (typed,
//! required fields must all be present and valid) and ST 2110-30 audio
//! (parse-only, built from `a=rtpmap` + `a=ptime` + raw fmtp params).

use crate::error::SdpWarning;
use crate::model::{
    AudioEncoding, AudioFmtp, Colorimetry, PackingMode, Rational, RtpMap, Sampling, TpMode,
    VideoEncoding, VideoFmtp,
};

/// Splits an `fmtp` attribute value into its payload type and parameter
/// string: `"<pt> <params>"`.
pub(crate) fn split_fmtp_value(value: &str) -> Option<(u8, &str)> {
    let value = value.trim();
    let mut it = value.splitn(2, char::is_whitespace);
    let pt = it.next()?.parse::<u8>().ok()?;
    let params = it.next().unwrap_or("").trim();
    Some((pt, params))
}

/// Tokenizes a `;`-separated fmtp parameter string into `(key, value)`
/// pairs. Bare flags (`interlace`, with no `=`) come back with an empty
/// value string.
pub(crate) fn tokenize(params: &str) -> Vec<(String, String)> {
    params
        .split(';')
        .map(str::trim)
        .filter(|tok| !tok.is_empty())
        .map(|tok| match tok.split_once('=') {
            Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
            None => (tok.to_string(), String::new()),
        })
        .collect()
}

fn parse_sampling(s: &str) -> Sampling {
    match s {
        "YCbCr-4:2:2" => Sampling::YCbCr422,
        "YCbCr-4:4:4" => Sampling::YCbCr444,
        "YCbCr-4:2:0" => Sampling::YCbCr420,
        "RGB" => Sampling::Rgb,
        other => Sampling::Other(other.to_string()),
    }
}

fn parse_colorimetry(s: &str) -> Colorimetry {
    match s {
        "BT601" => Colorimetry::Bt601,
        "BT709" => Colorimetry::Bt709,
        "BT2020" => Colorimetry::Bt2020,
        "BT2100" => Colorimetry::Bt2100,
        "ST2065-1" => Colorimetry::St2065_1,
        "ST2065-3" => Colorimetry::St2065_3,
        other => Colorimetry::Other(other.to_string()),
    }
}

fn parse_packing_mode(s: &str) -> PackingMode {
    match s {
        "2110GPM" => PackingMode::General,
        "2110BPM" => PackingMode::Block,
        other => PackingMode::Other(other.to_string()),
    }
}

fn parse_tp_mode(s: &str) -> TpMode {
    match s {
        "2110TPN" => TpMode::Narrow,
        "2110TPNL" => TpMode::NarrowLinear,
        "2110TPW" => TpMode::Wide,
        other => TpMode::Other(other.to_string()),
    }
}

pub(crate) fn parse_rational(s: &str) -> Option<Rational> {
    match s.split_once('/') {
        Some((n, d)) => {
            let num = n.trim().parse().ok()?;
            let den: u32 = d.trim().parse().ok()?;
            if den == 0 {
                return None;
            }
            Some(Rational { num, den })
        }
        None => Some(Rational {
            num: s.trim().parse().ok()?,
            den: 1,
        }),
    }
}

/// Parses ST 2110-20 video fmtp params. `sampling`, `depth`, `width`,
/// `height`, and `exactframerate` must all be present and valid or this
/// returns `Err` with a human-readable reason (caller falls back to
/// preserving the whole `a=fmtp` line raw). Every other recognized field
/// is optional; unrecognized params are collected into `unrecognized`
/// with a warning each.
pub(crate) fn parse_video_fmtp(
    params: &str,
    line: usize,
    warnings: &mut Vec<SdpWarning>,
) -> Result<VideoFmtp, String> {
    let mut sampling = None;
    let mut depth = None;
    let mut width = None;
    let mut height = None;
    let mut exactframerate = None;
    let mut colorimetry = None;
    let mut packing_mode = None;
    let mut smpte_standard_number = None;
    let mut tp_mode = None;
    let mut troff = None;
    let mut cmax = None;
    let mut max_udp = None;
    let mut interlace = false;
    let mut segmented = false;
    let mut unrecognized = Vec::new();

    for (key, value) in tokenize(params) {
        match key.to_ascii_lowercase().as_str() {
            "sampling" => sampling = Some(parse_sampling(&value)),
            "depth" => match value.parse() {
                Ok(v) => depth = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "width" => match value.parse() {
                Ok(v) => width = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "height" => match value.parse() {
                Ok(v) => height = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "exactframerate" => match parse_rational(&value) {
                Some(r) => exactframerate = Some(r),
                None => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "colorimetry" => colorimetry = Some(parse_colorimetry(&value)),
            "pm" => packing_mode = Some(parse_packing_mode(&value)),
            "ssn" => smpte_standard_number = Some(value),
            "tp" => tp_mode = Some(parse_tp_mode(&value)),
            "troff" => match value.parse() {
                Ok(v) => troff = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "cmax" => match value.parse() {
                Ok(v) => cmax = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "maxudp" => match value.parse() {
                Ok(v) => max_udp = Some(v),
                Err(_) => invalid(&mut unrecognized, warnings, line, key, value),
            },
            "interlace" => interlace = true,
            "segmented" => segmented = true,
            _ => {
                warnings.push(SdpWarning::UnrecognizedFmtpParam {
                    line,
                    key: key.clone(),
                });
                unrecognized.push((key, value));
            }
        }
    }

    match (sampling, depth, width, height, exactframerate) {
        (Some(sampling), Some(depth), Some(width), Some(height), Some(exactframerate)) => {
            Ok(VideoFmtp {
                // `a=fmtp` cannot say what the essence is — that is
                // `a=rtpmap`'s job — so this parses as the uncompressed
                // default and the caller, which has both lines in front of
                // it, corrects it. See `parser::finish_media`.
                encoding: VideoEncoding::Raw,
                sampling,
                depth,
                width,
                height,
                exactframerate,
                colorimetry,
                packing_mode,
                smpte_standard_number,
                tp_mode,
                troff,
                cmax,
                max_udp,
                interlace,
                segmented,
                unrecognized,
            })
        }
        (sampling, depth, width, height, exactframerate) => Err(format!(
            "missing/invalid required field(s):{}{}{}{}{}",
            if sampling.is_none() { " sampling" } else { "" },
            if depth.is_none() { " depth" } else { "" },
            if width.is_none() { " width" } else { "" },
            if height.is_none() { " height" } else { "" },
            if exactframerate.is_none() {
                " exactframerate"
            } else {
                ""
            },
        )),
    }
}

fn invalid(
    unrecognized: &mut Vec<(String, String)>,
    warnings: &mut Vec<SdpWarning>,
    line: usize,
    key: String,
    value: String,
) {
    warnings.push(SdpWarning::InvalidFmtpParamValue {
        line,
        key: key.clone(),
        value: value.clone(),
    });
    unrecognized.push((key, value));
}

/// Regenerates the `key=value;...` body of an `a=fmtp` line for a video
/// format (does not include the leading `a=fmtp:<pt> `).
pub(crate) fn format_video_fmtp(v: &VideoFmtp) -> String {
    let mut parts = vec![
        format!("sampling={}", v.sampling),
        format!("width={}", v.width),
        format!("height={}", v.height),
        format!("exactframerate={}", v.exactframerate),
        format!("depth={}", v.depth),
    ];
    if let Some(c) = &v.colorimetry {
        parts.push(format!("colorimetry={c}"));
    }
    if let Some(pm) = &v.packing_mode {
        parts.push(format!("PM={pm}"));
    }
    if let Some(ssn) = &v.smpte_standard_number {
        parts.push(format!("SSN={ssn}"));
    }
    if let Some(tp) = &v.tp_mode {
        parts.push(format!("TP={tp}"));
    }
    if let Some(troff) = v.troff {
        parts.push(format!("TROFF={troff}"));
    }
    if let Some(cmax) = v.cmax {
        parts.push(format!("CMAX={cmax}"));
    }
    if let Some(max_udp) = v.max_udp {
        parts.push(format!("MAXUDP={max_udp}"));
    }
    if v.interlace {
        parts.push("interlace".to_string());
    }
    if v.segmented {
        parts.push("segmented".to_string());
    }
    for (k, val) in &v.unrecognized {
        if val.is_empty() {
            parts.push(k.clone());
        } else {
            parts.push(format!("{k}={val}"));
        }
    }
    parts.join(";")
}

fn parse_audio_encoding(name: &str) -> AudioEncoding {
    match name {
        "L16" => AudioEncoding::L16,
        "L24" => AudioEncoding::L24,
        other => AudioEncoding::Other(other.to_string()),
    }
}

/// Builds a typed audio format from the `a=rtpmap` entry describing it,
/// plus `a=ptime` and raw `a=fmtp` params (channel-order etc., not
/// interpreted — see the task brief's "parse-only" scope for 2110-30).
pub(crate) fn build_audio_fmtp(
    rtpmap: &RtpMap,
    ptime_ms: Option<f64>,
    fmtp_params: Vec<(String, String)>,
) -> AudioFmtp {
    let channels = rtpmap
        .encoding_params
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    AudioFmtp {
        encoding: parse_audio_encoding(&rtpmap.encoding_name),
        sample_rate: rtpmap.clock_rate,
        channels,
        ptime_ms,
        fmtp_params,
    }
}

/// Regenerates the `key=value;...` body of an `a=fmtp` line for an audio
/// format, or `None` if there are no params to emit (audio format info
/// otherwise comes entirely from `a=rtpmap`/`a=ptime`).
pub(crate) fn format_audio_fmtp(a: &AudioFmtp) -> Option<String> {
    if a.fmtp_params.is_empty() {
        return None;
    }
    Some(
        a.fmtp_params
            .iter()
            .map(|(k, v)| {
                if v.is_empty() {
                    k.clone()
                } else {
                    format!("{k}={v}")
                }
            })
            .collect::<Vec<_>>()
            .join(";"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_fmtp_required_fields_parse() {
        let mut warnings = Vec::new();
        let fmtp = parse_video_fmtp(
            "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60000/1001;depth=10",
            1,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(fmtp.sampling, Sampling::YCbCr422);
        assert_eq!(fmtp.width, 1920);
        assert_eq!(fmtp.height, 1080);
        assert_eq!(fmtp.exactframerate, Rational::new(60000, 1001));
        assert_eq!(fmtp.depth, 10);
        assert!(warnings.is_empty());
    }

    #[test]
    fn video_fmtp_missing_required_field_is_err() {
        let mut warnings = Vec::new();
        let err =
            parse_video_fmtp("sampling=YCbCr-4:2:2;width=1920", 1, &mut warnings).unwrap_err();
        assert!(err.contains("height"));
        assert!(err.contains("exactframerate"));
        assert!(err.contains("depth"));
    }

    /// A jumbo stream is unreadable to anyone who has to guess its
    /// datagram size, so `MAXUDP` is typed rather than left to the
    /// `unrecognized` bag — a parameter that arrives with a warning
    /// attached is one no receiver can act on without apologising for it.
    #[test]
    fn video_fmtp_max_udp_is_understood_and_written_back() {
        let mut warnings = Vec::new();
        let fmtp = parse_video_fmtp(
            "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60;depth=10;MAXUDP=8012",
            1,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(fmtp.max_udp, Some(8012));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(format_video_fmtp(&fmtp).contains("MAXUDP=8012"));
    }

    /// A `MAXUDP` that is not a byte count tells a receiver nothing, so it
    /// is kept verbatim and complained about rather than guessed at.
    #[test]
    fn video_fmtp_unparseable_max_udp_is_a_warning_not_a_guess() {
        let mut warnings = Vec::new();
        let fmtp = parse_video_fmtp(
            "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60;depth=10;MAXUDP=jumbo",
            3,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(fmtp.max_udp, None);
        assert_eq!(
            fmtp.unrecognized,
            vec![("MAXUDP".to_string(), "jumbo".to_string())]
        );
        assert_eq!(
            warnings,
            vec![SdpWarning::InvalidFmtpParamValue {
                line: 3,
                key: "MAXUDP".to_string(),
                value: "jumbo".to_string(),
            }]
        );
    }

    #[test]
    fn video_fmtp_unrecognized_param_becomes_warning_and_is_kept() {
        let mut warnings = Vec::new();
        let fmtp = parse_video_fmtp(
            "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60;depth=10;TCS=SDR",
            7,
            &mut warnings,
        )
        .unwrap();
        assert_eq!(
            fmtp.unrecognized,
            vec![("TCS".to_string(), "SDR".to_string())]
        );
        assert_eq!(
            warnings,
            vec![SdpWarning::UnrecognizedFmtpParam {
                line: 7,
                key: "TCS".to_string()
            }]
        );
    }

    #[test]
    fn video_fmtp_flags_and_optional_fields_roundtrip_through_format() {
        let mut warnings = Vec::new();
        let fmtp = parse_video_fmtp(
            "sampling=YCbCr-4:2:2;width=1920;height=1080;exactframerate=60000/1001;depth=10;\
             colorimetry=BT709;PM=2110GPM;SSN=ST2110-20:2017;TP=2110TPN;TROFF=100;CMAX=1000;\
             interlace;segmented",
            1,
            &mut warnings,
        )
        .unwrap();
        assert!(fmtp.interlace);
        assert!(fmtp.segmented);
        assert_eq!(fmtp.troff, Some(100));
        assert_eq!(fmtp.cmax, Some(1000));

        let formatted = format_video_fmtp(&fmtp);
        let mut warnings2 = Vec::new();
        let line = format!("96 {formatted}");
        let (pt, params) = split_fmtp_value(&line).unwrap();
        assert_eq!(pt, 96);
        let reparsed = parse_video_fmtp(params, 1, &mut warnings2).unwrap();
        assert_eq!(reparsed, fmtp);
        assert!(warnings2.is_empty());
    }

    #[test]
    fn rational_parses_integer_and_fraction() {
        assert_eq!(parse_rational("60"), Some(Rational::new(60, 1)));
        assert_eq!(
            parse_rational("60000/1001"),
            Some(Rational::new(60000, 1001))
        );
        assert_eq!(parse_rational("60/0"), None);
        assert_eq!(parse_rational("abc"), None);
    }

    #[test]
    fn split_fmtp_value_splits_pt_and_params() {
        assert_eq!(
            split_fmtp_value("96 sampling=YCbCr-4:2:2"),
            Some((96, "sampling=YCbCr-4:2:2"))
        );
        assert_eq!(split_fmtp_value("bad params"), None);
    }
}
