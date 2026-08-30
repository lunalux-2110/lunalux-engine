//! [`StreamDescription`] → SDP text, the inverse of [`crate::parser::parse`].
//!
//! Regenerates a canonical line order (RFC 8866 §5's ordering) rather than
//! preserving whatever order the original text used; content is otherwise
//! lossless for anything this crate parsed into a typed field, plus
//! whatever it kept raw ([`RawAttribute`]/[`RawLine`]).

use crate::attrs;
use crate::fmtp;
use crate::model::{ConnectionData, MediaDescription, RawAttribute, StreamDescription};

fn push_line(out: &mut String, s: &str) {
    out.push_str(s);
    out.push('\n');
}

fn format_connection(c: &ConnectionData) -> String {
    let mut s = format!("IN {} {}", c.addr_type, c.address);
    if let Some(ttl) = c.ttl {
        s.push_str(&format!("/{ttl}"));
    }
    if let Some(n) = c.num_addresses {
        s.push_str(&format!("/{n}"));
    }
    s
}

fn format_raw_attribute(a: &RawAttribute) -> String {
    match &a.value {
        Some(v) => format!("a={}:{v}", a.name),
        None => format!("a={}", a.name),
    }
}

fn write_media(out: &mut String, m: &MediaDescription) {
    let port = match m.port_count {
        Some(c) => format!("{}/{c}", m.port),
        None => m.port.to_string(),
    };
    let fmt = m
        .fmt
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    push_line(out, &format!("m={} {port} {} {fmt}", m.media_type, m.proto));
    if let Some(info) = &m.media_info {
        push_line(out, &format!("i={info}"));
    }
    if let Some(c) = &m.connection {
        push_line(out, &format!("c={}", format_connection(c)));
    }
    for line in &m.other_lines {
        push_line(out, &format!("{}={}", line.kind, line.value));
    }
    if let Some(sf) = &m.source_filter {
        push_line(
            out,
            &format!("a=source-filter: {}", attrs::format_source_filter(sf)),
        );
    }
    if let Some(mid) = &m.mid {
        push_line(out, &format!("a=mid:{mid}"));
    }
    if let Some(r) = &m.rtcp {
        push_line(out, &format!("a=rtcp:{}", attrs::format_rtcp(r)));
    }
    for r in &m.rtpmap {
        push_line(out, &format!("a=rtpmap:{}", attrs::format_rtpmap(r)));
    }
    if let (Some(v), Some(pt)) = (&m.video_format, m.payload_type) {
        push_line(out, &format!("a=fmtp:{pt} {}", fmtp::format_video_fmtp(v)));
    }
    if let (Some(a), Some(pt)) = (&m.audio_format, m.payload_type) {
        if let Some(params) = fmtp::format_audio_fmtp(a) {
            push_line(out, &format!("a=fmtp:{pt} {params}"));
        }
        if let Some(ptime) = a.ptime_ms {
            push_line(out, &format!("a=ptime:{ptime}"));
        }
    }
    for t in &m.ts_refclk {
        push_line(out, &format!("a=ts-refclk:{}", attrs::format_ts_refclk(t)));
    }
    if let Some(mc) = &m.mediaclk {
        push_line(out, &format!("a=mediaclk:{}", attrs::format_mediaclk(mc)));
    }
    for s in &m.ssrc {
        push_line(out, &format!("a=ssrc:{}", attrs::format_ssrc(s)));
    }
    if let Some(d) = &m.direction {
        push_line(out, &format!("a={d}"));
    }
    for attr in &m.unknown_attributes {
        push_line(out, &format_raw_attribute(attr));
    }
}

impl StreamDescription {
    /// Renders this description back to SDP text.
    pub fn to_sdp_string(&self) -> String {
        let mut out = String::new();
        push_line(&mut out, "v=0");
        push_line(
            &mut out,
            &format!(
                "o={} {} {} {} {} {}",
                self.origin.username,
                self.origin.sess_id,
                self.origin.sess_version,
                self.origin.net_type,
                self.origin.addr_type,
                self.origin.unicast_address
            ),
        );
        push_line(&mut out, &format!("s={}", self.session_name));
        if let Some(info) = &self.session_info {
            push_line(&mut out, &format!("i={info}"));
        }
        if let Some(c) = &self.connection {
            push_line(&mut out, &format!("c={}", format_connection(c)));
        }
        for t in &self.timing {
            push_line(&mut out, &format!("t={} {}", t.start, t.stop));
        }
        for line in &self.other_session_lines {
            push_line(&mut out, &format!("{}={}", line.kind, line.value));
        }
        if let Some(g) = &self.group_dup {
            push_line(&mut out, &format!("a=group:DUP {}", g.mids.join(" ")));
        }
        for attr in &self.session_attributes {
            push_line(&mut out, &format_raw_attribute(attr));
        }
        for m in &self.media {
            write_media(&mut out, m);
        }
        out
    }
}
