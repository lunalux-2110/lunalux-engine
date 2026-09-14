//! RFC 8866 line grammar and the `a=` attribute dispatch that builds a
//! [`StreamDescription`] from SDP text.
//!
//! Structure is enforced (this is where [`SdpError`] comes from: a missing
//! `v=`/`o=`/`s=`/`t=`/`m=` line, or a line that isn't `<type>=<value>` at
//! all, stops parsing). Content within a recognized line is tolerant: an
//! attribute or fmtp param this crate doesn't understand becomes a
//! [`SdpWarning`] and is preserved verbatim rather than rejected.

use crate::attrs;
use crate::error::{ParseOutcome, SdpError, SdpWarning};
use crate::fmtp;
use crate::model::{
    AddrType, ConnectionData, Direction, GroupDup, MediaClk, MediaClkKind, MediaDescription,
    MediaType, Origin, RawAttribute, RawLine, Rtcp, RtpMap, SourceFilter, SsrcAttribute,
    StreamDescription, Timing, TsRefClk, TsRefClkSource, VideoEncoding, VideoFmtp,
};

struct SourceLine<'a> {
    line_no: usize,
    kind: char,
    value: &'a str,
}

fn split_lines(text: &str) -> Result<Vec<SourceLine<'_>>, SdpError> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() < 2 || bytes[1] != b'=' || !bytes[0].is_ascii_alphabetic() {
            return Err(SdpError::MalformedLine { line: line_no });
        }
        out.push(SourceLine {
            line_no,
            kind: bytes[0] as char,
            value: trimmed[2..].trim(),
        });
    }
    Ok(out)
}

fn parse_addr_type(s: &str) -> Option<AddrType> {
    match s {
        "IP4" => Some(AddrType::IP4),
        "IP6" => Some(AddrType::IP6),
        _ => None,
    }
}

fn parse_origin(value: &str, line: usize) -> Result<Origin, SdpError> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    let [username, sess_id, sess_version, net_type, addr_type, unicast_address] = tokens[..] else {
        return Err(SdpError::MalformedField {
            line,
            kind: 'o',
            reason: format!(
                "expected 6 whitespace-separated fields, found {}",
                tokens.len()
            ),
        });
    };
    let addr_type = parse_addr_type(addr_type).ok_or_else(|| SdpError::MalformedField {
        line,
        kind: 'o',
        reason: format!("unknown addrtype '{addr_type}'"),
    })?;
    Ok(Origin {
        username: username.to_string(),
        sess_id: sess_id.to_string(),
        sess_version: sess_version.to_string(),
        net_type: net_type.to_string(),
        addr_type,
        unicast_address: unicast_address.to_string(),
    })
}

fn parse_timing(value: &str, line: usize) -> Result<Timing, SdpError> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    let [start, stop] = tokens[..] else {
        return Err(SdpError::MalformedField {
            line,
            kind: 't',
            reason: format!(
                "expected 2 whitespace-separated fields, found {}",
                tokens.len()
            ),
        });
    };
    let start = start.parse().map_err(|_| SdpError::MalformedField {
        line,
        kind: 't',
        reason: format!("invalid start time '{start}'"),
    })?;
    let stop = stop.parse().map_err(|_| SdpError::MalformedField {
        line,
        kind: 't',
        reason: format!("invalid stop time '{stop}'"),
    })?;
    Ok(Timing { start, stop })
}

fn parse_connection(value: &str, line: usize) -> Result<ConnectionData, SdpError> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    let [_net_type, addr_type, addr_field] = tokens[..] else {
        return Err(SdpError::MalformedField {
            line,
            kind: 'c',
            reason: format!(
                "expected 3 whitespace-separated fields, found {}",
                tokens.len()
            ),
        });
    };
    let addr_type = parse_addr_type(addr_type).ok_or_else(|| SdpError::MalformedField {
        line,
        kind: 'c',
        reason: format!("unknown addrtype '{addr_type}'"),
    })?;
    let mut parts = addr_field.split('/');
    let address = parts.next().unwrap_or_default().to_string();
    let (ttl, num_addresses) = match addr_type {
        AddrType::IP4 => (
            parts.next().and_then(|s| s.parse().ok()),
            parts.next().and_then(|s| s.parse().ok()),
        ),
        AddrType::IP6 => (None, parts.next().and_then(|s| s.parse().ok())),
    };
    Ok(ConnectionData {
        addr_type,
        address,
        ttl,
        num_addresses,
    })
}

/// The fixed fields on an `m=` line, before any `a=`/`c=`/etc. attributes.
struct MediaHeader {
    media_type: MediaType,
    port: u16,
    port_count: Option<u16>,
    proto: String,
    fmt: Vec<u8>,
}

fn parse_media_header(value: &str, line: usize) -> Result<MediaHeader, SdpError> {
    let mut tokens = value.split_whitespace();
    let media_tok = tokens.next().ok_or_else(|| SdpError::MalformedField {
        line,
        kind: 'm',
        reason: "empty media description".to_string(),
    })?;
    let media_type = match media_tok {
        "video" => MediaType::Video,
        "audio" => MediaType::Audio,
        "application" => MediaType::Application,
        other => MediaType::Other(other.to_string()),
    };
    let port_tok = tokens.next().ok_or_else(|| SdpError::MalformedField {
        line,
        kind: 'm',
        reason: "missing port".to_string(),
    })?;
    let (port_str, count_str) = match port_tok.split_once('/') {
        Some((p, c)) => (p, Some(c)),
        None => (port_tok, None),
    };
    let port: u16 = port_str.parse().map_err(|_| SdpError::MalformedField {
        line,
        kind: 'm',
        reason: format!("invalid port '{port_str}'"),
    })?;
    let port_count = count_str
        .map(|c| {
            c.parse().map_err(|_| SdpError::MalformedField {
                line,
                kind: 'm',
                reason: format!("invalid port count '{c}'"),
            })
        })
        .transpose()?;
    let proto = tokens
        .next()
        .ok_or_else(|| SdpError::MalformedField {
            line,
            kind: 'm',
            reason: "missing proto".to_string(),
        })?
        .to_string();
    let fmt: Vec<u8> = tokens
        .map(|t| {
            t.parse().map_err(|_| SdpError::MalformedField {
                line,
                kind: 'm',
                reason: format!("invalid payload type '{t}' in fmt list"),
            })
        })
        .collect::<Result<_, _>>()?;
    if fmt.is_empty() {
        return Err(SdpError::MalformedField {
            line,
            kind: 'm',
            reason: "no payload types listed".to_string(),
        });
    }
    Ok(MediaHeader {
        media_type,
        port,
        port_count,
        proto,
        fmt,
    })
}

/// `a=<name>` or `a=<name>:<value>`.
fn split_attr(value: &str) -> (String, Option<String>) {
    match value.split_once(':') {
        Some((name, val)) => (name.trim().to_string(), Some(val.trim().to_string())),
        None => (value.trim().to_string(), None),
    }
}

fn handle_session_attribute(
    value: &str,
    line: usize,
    group_dup: &mut Option<GroupDup>,
    session_attributes: &mut Vec<RawAttribute>,
    warnings: &mut Vec<SdpWarning>,
) {
    let (name, val) = split_attr(value);
    if name == "group" {
        let val = val.unwrap_or_default();
        let mut tokens = val.split_whitespace();
        match tokens.next() {
            Some("DUP") => {
                *group_dup = Some(GroupDup {
                    mids: tokens.map(str::to_string).collect(),
                });
                return;
            }
            Some(semantics) => {
                warnings.push(SdpWarning::UnsupportedGroupSemantics {
                    line,
                    semantics: semantics.to_string(),
                });
            }
            None => warnings.push(SdpWarning::UnknownAttribute {
                line,
                name: name.clone(),
            }),
        }
        session_attributes.push(RawAttribute {
            name,
            value: Some(val),
        });
        return;
    }
    warnings.push(SdpWarning::UnknownAttribute {
        line,
        name: name.clone(),
    });
    session_attributes.push(RawAttribute { name, value: val });
}

/// Accumulates a media section's raw attribute data while its `a=`/`i=`/
/// `c=`/etc. lines are consumed; [`finish_media`] turns it into a typed
/// [`MediaDescription`].
struct MediaBuilder {
    media_type: MediaType,
    port: u16,
    port_count: Option<u16>,
    proto: String,
    fmt: Vec<u8>,
    media_info: Option<String>,
    connection: Option<ConnectionData>,
    source_filter: Option<SourceFilter>,
    rtcp: Option<Rtcp>,
    mid: Option<String>,
    rtpmap: Vec<RtpMap>,
    /// `(line, payload_type, params)` from the (at most one, typed) `a=fmtp`
    /// line this section carries.
    fmtp_raw: Option<(usize, u8, String)>,
    ptime: Option<f64>,
    ts_refclk_raw: Vec<(usize, String)>,
    mediaclk_raw: Option<(usize, String)>,
    ssrc: Vec<SsrcAttribute>,
    direction: Option<Direction>,
    unknown_attributes: Vec<RawAttribute>,
    other_lines: Vec<RawLine>,
}

fn handle_media_attribute(
    value: &str,
    line: usize,
    b: &mut MediaBuilder,
    warnings: &mut Vec<SdpWarning>,
) {
    let (name, val) = split_attr(value);
    match name.as_str() {
        "mid" => b.mid = val,
        "sendrecv" => b.direction = Some(Direction::SendRecv),
        "sendonly" => b.direction = Some(Direction::SendOnly),
        "recvonly" => b.direction = Some(Direction::RecvOnly),
        "inactive" => b.direction = Some(Direction::Inactive),
        "rtpmap" => {
            let raw = val.unwrap_or_default();
            match attrs::parse_rtpmap(&raw) {
                Some(r) => b.rtpmap.push(r),
                None => {
                    warnings.push(SdpWarning::UnparsedRtpMap {
                        line,
                        value: raw.clone(),
                    });
                    b.unknown_attributes.push(RawAttribute {
                        name,
                        value: Some(raw),
                    });
                }
            }
        }
        "fmtp" => {
            let raw = val.unwrap_or_default();
            match fmtp::split_fmtp_value(&raw) {
                Some((pt, params)) => b.fmtp_raw = Some((line, pt, params.to_string())),
                None => {
                    warnings.push(SdpWarning::UnknownAttribute {
                        line,
                        name: name.clone(),
                    });
                    b.unknown_attributes.push(RawAttribute {
                        name,
                        value: Some(raw),
                    });
                }
            }
        }
        "ts-refclk" => b.ts_refclk_raw.push((line, val.unwrap_or_default())),
        "mediaclk" => b.mediaclk_raw = Some((line, val.unwrap_or_default())),
        // RFC 5576. Typed so a conformant device's `a=ssrc:… cname:…` —
        // which every Blackmagic transport file carries — stops emitting a
        // warning an operator would learn to ignore.
        "ssrc" => {
            let raw = val.unwrap_or_default();
            match attrs::parse_ssrc(&raw) {
                Some(s) => b.ssrc.push(s),
                None => {
                    warnings.push(SdpWarning::UnknownAttribute {
                        line,
                        name: name.clone(),
                    });
                    b.unknown_attributes.push(RawAttribute {
                        name,
                        value: Some(raw),
                    });
                }
            }
        }
        "ptime" => match val.as_deref().map(str::parse::<f64>) {
            Some(Ok(p)) => b.ptime = Some(p),
            _ => {
                warnings.push(SdpWarning::UnknownAttribute {
                    line,
                    name: name.clone(),
                });
                b.unknown_attributes.push(RawAttribute { name, value: val });
            }
        },
        "rtcp" => {
            let raw = val.unwrap_or_default();
            match attrs::parse_rtcp(&raw) {
                Some(r) => b.rtcp = Some(r),
                None => {
                    warnings.push(SdpWarning::UnknownAttribute {
                        line,
                        name: name.clone(),
                    });
                    b.unknown_attributes.push(RawAttribute {
                        name,
                        value: Some(raw),
                    });
                }
            }
        }
        "source-filter" => {
            let raw = val.unwrap_or_default();
            match attrs::parse_source_filter(&raw) {
                Some(sf) => b.source_filter = Some(sf),
                None => {
                    warnings.push(SdpWarning::UnparsedSourceFilter {
                        line,
                        value: raw.clone(),
                    });
                    b.unknown_attributes.push(RawAttribute {
                        name,
                        value: Some(raw),
                    });
                }
            }
        }
        _ => {
            warnings.push(SdpWarning::UnknownAttribute {
                line,
                name: name.clone(),
            });
            b.unknown_attributes.push(RawAttribute { name, value: val });
        }
    }
}

fn finish_media(b: MediaBuilder, warnings: &mut Vec<SdpWarning>) -> MediaDescription {
    let MediaBuilder {
        media_type,
        port,
        port_count,
        proto,
        fmt,
        media_info,
        connection,
        source_filter,
        rtcp,
        mid,
        rtpmap,
        fmtp_raw,
        ptime,
        ts_refclk_raw,
        mediaclk_raw,
        ssrc,
        direction,
        mut unknown_attributes,
        other_lines,
    } = b;

    let mut payload_type = None;
    let mut video_format: Option<VideoFmtp> = None;
    let mut audio_format = None;

    let preserve_fmtp = |unknown: &mut Vec<RawAttribute>, pt: u8, params: &str| {
        unknown.push(RawAttribute {
            name: "fmtp".to_string(),
            value: Some(format!("{pt} {params}")),
        });
    };

    match media_type {
        MediaType::Video => {
            if let Some((line, pt, params)) = &fmtp_raw {
                match fmtp::parse_video_fmtp(params, *line, warnings) {
                    Ok(mut v) => {
                        // What the essence *is* comes off `a=rtpmap`, not
                        // off `a=fmtp` — `raw` for ST 2110-20, `pyrowave`
                        // and friends for the compressed essences ST
                        // 2110-22 carries (ADR 0026). The fmtp parameters
                        // describe the picture and mean the same thing
                        // either way, which is the whole reason the -22
                        // framing is codec-agnostic.
                        //
                        // The rtpmap for this fmtp's payload type, or the
                        // first one: the same order the audio arm below
                        // reads them in, and the same order the rest of
                        // the project does.
                        if let Some(map) = rtpmap
                            .iter()
                            .find(|m| m.payload_type == *pt)
                            .or_else(|| rtpmap.first())
                        {
                            v.encoding = VideoEncoding::from_encoding_name(&map.encoding_name);
                        }
                        video_format = Some(v);
                        payload_type = Some(*pt);
                    }
                    Err(reason) => {
                        warnings.push(SdpWarning::VideoFmtpFallback {
                            line: *line,
                            reason,
                        });
                        preserve_fmtp(&mut unknown_attributes, *pt, params);
                    }
                }
            }
        }
        MediaType::Audio => {
            let chosen = match &fmtp_raw {
                Some((_, pt, _)) => rtpmap
                    .iter()
                    .find(|r| r.payload_type == *pt)
                    .or_else(|| rtpmap.first()),
                None => rtpmap.first(),
            };
            match chosen {
                Some(rm) => {
                    let fmtp_params = match &fmtp_raw {
                        Some((_, pt, params)) if *pt == rm.payload_type => fmtp::tokenize(params),
                        _ => Vec::new(),
                    };
                    payload_type = Some(rm.payload_type);
                    audio_format = Some(fmtp::build_audio_fmtp(rm, ptime, fmtp_params));
                    if let Some((_, pt, params)) = &fmtp_raw {
                        if *pt != rm.payload_type {
                            preserve_fmtp(&mut unknown_attributes, *pt, params);
                        }
                    }
                }
                None => {
                    if let Some((line, pt, params)) = &fmtp_raw {
                        warnings.push(SdpWarning::AudioFmtpFallback {
                            line: *line,
                            reason: "no matching a=rtpmap for this payload type".to_string(),
                        });
                        preserve_fmtp(&mut unknown_attributes, *pt, params);
                    }
                }
            }
        }
        _ => {
            if let Some((_, pt, params)) = &fmtp_raw {
                preserve_fmtp(&mut unknown_attributes, *pt, params);
            }
        }
    }

    let ts_refclk = ts_refclk_raw
        .into_iter()
        .map(|(line, raw)| {
            let source = attrs::parse_ts_refclk(&raw);
            if matches!(source, TsRefClkSource::Other(_))
                && attrs::is_recognized_ts_refclk_prefix(&raw)
            {
                warnings.push(SdpWarning::UnparsedTsRefclk { line, value: raw });
            }
            TsRefClk { source }
        })
        .collect();

    let mediaclk = mediaclk_raw.map(|(line, raw)| {
        let kind = attrs::parse_mediaclk(&raw);
        if matches!(kind, MediaClkKind::Other(_)) && attrs::is_recognized_mediaclk_prefix(&raw) {
            warnings.push(SdpWarning::UnparsedMediaClk { line, value: raw });
        }
        MediaClk { kind }
    });

    MediaDescription {
        media_type,
        port,
        port_count,
        proto,
        fmt,
        media_info,
        connection,
        source_filter,
        rtcp,
        mid,
        rtpmap,
        payload_type,
        video_format,
        audio_format,
        ts_refclk,
        mediaclk,
        ssrc,
        direction,
        unknown_attributes,
        other_lines,
    }
}

/// Parses `text` (RFC 8866, plus the ST 2110 / IPMX attributes this crate
/// understands) into a [`StreamDescription`]. Structural problems (missing
/// required lines, lines that aren't `<type>=<value>`) are fatal; content
/// problems within an otherwise well-formed line become warnings and the
/// offending data is preserved verbatim. Never panics on untrusted input.
pub fn parse(text: &str) -> Result<ParseOutcome, SdpError> {
    if text.trim().is_empty() {
        return Err(SdpError::EmptyInput);
    }
    let eof = text.lines().count() + 1;
    let lines = split_lines(text)?;
    let mut warnings = Vec::new();
    let mut idx = 0usize;

    let line = lines.first().ok_or(SdpError::MissingRequiredLine {
        line: eof,
        kind: 'v',
    })?;
    if line.kind != 'v' {
        return Err(SdpError::UnexpectedLineType {
            line: line.line_no,
            expected: 'v',
            found: line.kind,
        });
    }
    if line.value != "0" {
        return Err(SdpError::MalformedField {
            line: line.line_no,
            kind: 'v',
            reason: format!("expected \"0\", found \"{}\"", line.value),
        });
    }
    idx += 1;

    let line = lines.get(idx).ok_or(SdpError::MissingRequiredLine {
        line: eof,
        kind: 'o',
    })?;
    if line.kind != 'o' {
        return Err(SdpError::UnexpectedLineType {
            line: line.line_no,
            expected: 'o',
            found: line.kind,
        });
    }
    let origin = parse_origin(line.value, line.line_no)?;
    idx += 1;

    let line = lines.get(idx).ok_or(SdpError::MissingRequiredLine {
        line: eof,
        kind: 's',
    })?;
    if line.kind != 's' {
        return Err(SdpError::UnexpectedLineType {
            line: line.line_no,
            expected: 's',
            found: line.kind,
        });
    }
    let session_name = line.value.to_string();
    idx += 1;

    let mut session_info = None;
    let mut connection = None;
    let mut timing = Vec::new();
    let mut group_dup = None;
    let mut session_attributes = Vec::new();
    let mut other_session_lines = Vec::new();

    while idx < lines.len() && lines[idx].kind != 'm' {
        let line = &lines[idx];
        match line.kind {
            'i' => session_info = Some(line.value.to_string()),
            'c' => connection = Some(parse_connection(line.value, line.line_no)?),
            't' => timing.push(parse_timing(line.value, line.line_no)?),
            'a' => handle_session_attribute(
                line.value,
                line.line_no,
                &mut group_dup,
                &mut session_attributes,
                &mut warnings,
            ),
            'u' | 'e' | 'p' | 'b' | 'r' | 'z' | 'k' => other_session_lines.push(RawLine {
                kind: line.kind,
                value: line.value.to_string(),
            }),
            other => {
                warnings.push(SdpWarning::UnknownLineType {
                    line: line.line_no,
                    kind: other,
                });
                other_session_lines.push(RawLine {
                    kind: other,
                    value: line.value.to_string(),
                });
            }
        }
        idx += 1;
    }

    if timing.is_empty() {
        return Err(SdpError::MissingTiming {
            line: lines.get(idx).map(|l| l.line_no).unwrap_or(eof),
        });
    }

    let mut media = Vec::new();
    while idx < lines.len() {
        let m_line = &lines[idx];
        let header = parse_media_header(m_line.value, m_line.line_no)?;
        let mut builder = MediaBuilder {
            media_type: header.media_type,
            port: header.port,
            port_count: header.port_count,
            proto: header.proto,
            fmt: header.fmt,
            media_info: None,
            connection: None,
            source_filter: None,
            rtcp: None,
            mid: None,
            rtpmap: Vec::new(),
            fmtp_raw: None,
            ptime: None,
            ts_refclk_raw: Vec::new(),
            mediaclk_raw: None,
            ssrc: Vec::new(),
            direction: None,
            unknown_attributes: Vec::new(),
            other_lines: Vec::new(),
        };
        idx += 1;

        while idx < lines.len() && lines[idx].kind != 'm' {
            let line = &lines[idx];
            match line.kind {
                'i' => builder.media_info = Some(line.value.to_string()),
                'c' => builder.connection = Some(parse_connection(line.value, line.line_no)?),
                'a' => {
                    handle_media_attribute(line.value, line.line_no, &mut builder, &mut warnings)
                }
                'b' | 'k' => builder.other_lines.push(RawLine {
                    kind: line.kind,
                    value: line.value.to_string(),
                }),
                other => {
                    warnings.push(SdpWarning::UnknownLineType {
                        line: line.line_no,
                        kind: other,
                    });
                    builder.other_lines.push(RawLine {
                        kind: other,
                        value: line.value.to_string(),
                    });
                }
            }
            idx += 1;
        }

        media.push(finish_media(builder, &mut warnings));
    }

    if media.is_empty() {
        return Err(SdpError::NoMediaSections);
    }

    Ok(ParseOutcome {
        description: StreamDescription {
            origin,
            session_name,
            session_info,
            timing,
            connection,
            group_dup,
            session_attributes,
            other_session_lines,
            media,
        },
        warnings,
    })
}
