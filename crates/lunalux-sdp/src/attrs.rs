//! Parsing and regeneration for the non-`fmtp` typed attributes:
//! `a=rtpmap`, `a=ts-refclk` (RFC 7273), `a=mediaclk`, `a=source-filter`
//! (RFC 4570), and `a=group:DUP` (ST 2022-7).

use crate::model::{
    AddrType, FilterMode, MediaClk, MediaClkKind, Rtcp, RtpMap, SourceFilter, SsrcAttribute,
    TsRefClk, TsRefClkSource,
};

/// `a=rtpmap:<pt> <encoding-name>/<clock-rate>[/<encoding-params>]`.
pub(crate) fn parse_rtpmap(value: &str) -> Option<RtpMap> {
    let value = value.trim();
    let mut it = value.splitn(2, char::is_whitespace);
    let payload_type = it.next()?.parse().ok()?;
    let rest = it.next()?.trim();
    let mut parts = rest.splitn(3, '/');
    let encoding_name = parts.next()?.to_string();
    let clock_rate = parts.next()?.parse().ok()?;
    let encoding_params = parts.next().map(str::to_string);
    Some(RtpMap {
        payload_type,
        encoding_name,
        clock_rate,
        encoding_params,
    })
}

pub(crate) fn format_rtpmap(r: &RtpMap) -> String {
    match &r.encoding_params {
        Some(p) => format!(
            "{} {}/{}/{p}",
            r.payload_type, r.encoding_name, r.clock_rate
        ),
        None => format!("{} {}/{}", r.payload_type, r.encoding_name, r.clock_rate),
    }
}

/// `a=ts-refclk:ptp=<version>:<gmid>[:<domain>]`, `a=ts-refclk:ptp=traceable`,
/// or `a=ts-refclk:localmac=<mac>` (RFC 7273). Any other registered source
/// name is kept as [`TsRefClkSource::Other`] without complaint — the brief
/// only asks this crate to type ptp/localmac.
pub(crate) fn parse_ts_refclk(value: &str) -> TsRefClkSource {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix("ptp=") {
        if rest == "traceable" {
            return TsRefClkSource::PtpTraceable;
        }
        let mut parts = rest.splitn(3, ':');
        if let (Some(version), Some(grandmaster)) = (parts.next(), parts.next()) {
            let domain = match parts.next() {
                Some(d) => match d.parse() {
                    Ok(d) => Some(d),
                    Err(_) => return TsRefClkSource::Other(value.to_string()),
                },
                None => None,
            };
            if !version.is_empty() && !grandmaster.is_empty() {
                return TsRefClkSource::Ptp {
                    version: version.to_string(),
                    grandmaster: grandmaster.to_string(),
                    domain,
                };
            }
        }
        TsRefClkSource::Other(value.to_string())
    } else if let Some(mac) = value.strip_prefix("localmac=") {
        TsRefClkSource::LocalMac {
            mac: mac.to_string(),
        }
    } else {
        TsRefClkSource::Other(value.to_string())
    }
}

/// True iff [`parse_ts_refclk`] recognized `value` as a `ptp=`/`localmac=`
/// form it could fully type (used to decide whether a fallback-to-`Other`
/// deserves a warning).
pub(crate) fn is_recognized_ts_refclk_prefix(value: &str) -> bool {
    let value = value.trim();
    value.starts_with("ptp=") || value.starts_with("localmac=")
}

pub(crate) fn format_ts_refclk(t: &TsRefClk) -> String {
    match &t.source {
        TsRefClkSource::Ptp {
            version,
            grandmaster,
            domain: Some(domain),
        } => format!("ptp={version}:{grandmaster}:{domain}"),
        TsRefClkSource::Ptp {
            version,
            grandmaster,
            domain: None,
        } => format!("ptp={version}:{grandmaster}"),
        TsRefClkSource::PtpTraceable => "ptp=traceable".to_string(),
        TsRefClkSource::LocalMac { mac } => format!("localmac={mac}"),
        TsRefClkSource::Other(raw) => raw.clone(),
    }
}

/// `a=ssrc:<ssrc-id> <attribute>[:<value>]` (RFC 5576). The id is a 32-bit
/// decimal; whatever follows it is kept verbatim (see [`SsrcAttribute`]).
/// A line with no attribute at all is technically malformed under the RFC
/// but harmless to type, so a bare id is accepted.
pub(crate) fn parse_ssrc(value: &str) -> Option<SsrcAttribute> {
    let value = value.trim();
    let mut it = value.splitn(2, char::is_whitespace);
    let ssrc = it.next()?.parse().ok()?;
    let attribute = it
        .next()
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .map(str::to_string);
    Some(SsrcAttribute { ssrc, attribute })
}

pub(crate) fn format_ssrc(s: &SsrcAttribute) -> String {
    match &s.attribute {
        Some(attribute) => format!("{} {attribute}", s.ssrc),
        None => s.ssrc.to_string(),
    }
}

/// `a=mediaclk:direct=<offset>`. Any other value is kept as
/// [`MediaClkKind::Other`] without complaint (other kinds, e.g. `sender`,
/// are legitimate and simply not typed further here).
pub(crate) fn parse_mediaclk(value: &str) -> MediaClkKind {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix("direct=") {
        let offset_str = rest.split_whitespace().next().unwrap_or(rest);
        if let Ok(offset) = offset_str.parse() {
            return MediaClkKind::Direct { offset };
        }
    }
    MediaClkKind::Other(value.to_string())
}

pub(crate) fn is_recognized_mediaclk_prefix(value: &str) -> bool {
    value.trim().starts_with("direct=")
}

pub(crate) fn format_mediaclk(m: &MediaClk) -> String {
    match &m.kind {
        MediaClkKind::Direct { offset } => format!("direct={offset}"),
        MediaClkKind::Other(raw) => raw.clone(),
    }
}

/// `a=source-filter: <incl|excl> <nettype> <addrtype> <dest-addr>
/// <src-addr> ...` (RFC 4570).
pub(crate) fn parse_source_filter(value: &str) -> Option<SourceFilter> {
    let mut parts = value.split_whitespace();
    let mode = match parts.next()? {
        "incl" => FilterMode::Incl,
        "excl" => FilterMode::Excl,
        _ => return None,
    };
    let net_type = parts.next()?.to_string();
    let addr_type = match parts.next()? {
        "IP4" => AddrType::IP4,
        "IP6" => AddrType::IP6,
        _ => return None,
    };
    let dest_address = parts.next()?.to_string();
    let src_addresses: Vec<String> = parts.map(str::to_string).collect();
    if src_addresses.is_empty() {
        return None;
    }
    Some(SourceFilter {
        mode,
        net_type,
        addr_type,
        dest_address,
        src_addresses,
    })
}

pub(crate) fn format_source_filter(s: &SourceFilter) -> String {
    format!(
        "{} {} {} {} {}",
        s.mode,
        s.net_type,
        s.addr_type,
        s.dest_address,
        s.src_addresses.join(" ")
    )
}

/// `a=rtcp:<port>[ <nettype> <addrtype> <address>]` (RFC 3605). The port is
/// the only part this crate types; anything after it is preserved verbatim.
pub(crate) fn parse_rtcp(value: &str) -> Option<Rtcp> {
    let value = value.trim();
    let mut it = value.splitn(2, char::is_whitespace);
    let port = it.next()?.parse().ok()?;
    let address = it.next().map(str::trim).filter(|a| !a.is_empty());
    Some(Rtcp {
        port,
        address: address.map(str::to_string),
    })
}

pub(crate) fn format_rtcp(r: &Rtcp) -> String {
    match &r.address {
        Some(a) => format!("{} {a}", r.port),
        None => r.port.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtpmap_parses_with_and_without_params() {
        assert_eq!(
            parse_rtpmap("96 raw/90000"),
            Some(RtpMap {
                payload_type: 96,
                encoding_name: "raw".to_string(),
                clock_rate: 90000,
                encoding_params: None
            })
        );
        assert_eq!(
            parse_rtpmap("97 L24/48000/8"),
            Some(RtpMap {
                payload_type: 97,
                encoding_name: "L24".to_string(),
                clock_rate: 48000,
                encoding_params: Some("8".to_string())
            })
        );
    }

    /// RFC 3605: the port alone is what ST 2110 senders write, and the
    /// address form is what a device that disagrees writes. Both survive
    /// a round trip.
    #[test]
    fn rtcp_parses_the_port_and_preserves_any_address_suffix() {
        assert_eq!(
            parse_rtcp("5005"),
            Some(Rtcp {
                port: 5005,
                address: None
            })
        );
        let with_address = parse_rtcp("5005 IN IP4 10.0.0.7").expect("RFC 3605 address form");
        assert_eq!(
            with_address,
            Rtcp {
                port: 5005,
                address: Some("IN IP4 10.0.0.7".to_string())
            }
        );
        assert_eq!(format_rtcp(&with_address), "5005 IN IP4 10.0.0.7");
        assert_eq!(
            format_rtcp(&Rtcp {
                port: 5005,
                address: None
            }),
            "5005"
        );
        // A port that is not a number is not an `a=rtcp` line we can type;
        // the caller keeps it verbatim and warns.
        assert_eq!(parse_rtcp("not-a-port"), None);
        assert_eq!(parse_rtcp(""), None);
    }

    #[test]
    fn ts_refclk_ptp_with_and_without_domain() {
        assert_eq!(
            parse_ts_refclk("ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:24"),
            TsRefClkSource::Ptp {
                version: "IEEE1588-2008".to_string(),
                grandmaster: "39-A7-94-FF-FE-07-CB-D0".to_string(),
                domain: Some(24)
            }
        );
        assert_eq!(
            parse_ts_refclk("ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0"),
            TsRefClkSource::Ptp {
                version: "IEEE1588-2008".to_string(),
                grandmaster: "39-A7-94-FF-FE-07-CB-D0".to_string(),
                domain: None
            }
        );
        assert_eq!(
            parse_ts_refclk("ptp=traceable"),
            TsRefClkSource::PtpTraceable
        );
    }

    #[test]
    fn ts_refclk_localmac() {
        assert_eq!(
            parse_ts_refclk("localmac=40-a3-6b-a0-2b-d2"),
            TsRefClkSource::LocalMac {
                mac: "40-a3-6b-a0-2b-d2".to_string()
            }
        );
    }

    #[test]
    fn mediaclk_direct_offset() {
        assert_eq!(
            parse_mediaclk("direct=0"),
            MediaClkKind::Direct { offset: 0 }
        );
        assert_eq!(
            parse_mediaclk("sender"),
            MediaClkKind::Other("sender".to_string())
        );
    }

    #[test]
    fn source_filter_incl_ssm() {
        let sf = parse_source_filter("incl IN IP4 239.1.1.1 192.168.1.10").unwrap();
        assert_eq!(sf.mode, FilterMode::Incl);
        assert_eq!(sf.addr_type, AddrType::IP4);
        assert_eq!(sf.dest_address, "239.1.1.1");
        assert_eq!(sf.src_addresses, vec!["192.168.1.10".to_string()]);
    }
}
