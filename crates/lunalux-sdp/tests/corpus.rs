//! Fixture corpus tests: every hand-written SDP under `tests/fixtures/`
//! either parses (valid/quirky cases, some with specific expected
//! warnings) or fails with a specific typed, positioned error (error
//! cases). See the task brief's acceptance criteria.

use lunalux_sdp::error::SdpError;
use lunalux_sdp::model::{
    AddrType, AudioEncoding, Colorimetry, Direction, FilterMode, MediaClkKind, MediaType,
    PackingMode, Rational, Sampling, TpMode, TsRefClkSource,
};
use lunalux_sdp::SdpWarning;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap_or_else(|e| panic!("reading fixture {name}: {e}"))
}

fn fixture_names(prefix: &str) -> Vec<String> {
    let dir = format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR"));
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(prefix) && n.ends_with(".sdp"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no fixtures found with prefix {prefix}");
    names
}

#[test]
fn every_valid_and_quirky_fixture_parses_without_error() {
    for name in fixture_names("valid_")
        .into_iter()
        .chain(fixture_names("quirky_"))
    {
        let text = fixture(&name);
        let outcome = lunalux_sdp::parse(&text);
        assert!(
            outcome.is_ok(),
            "fixture {name} failed to parse: {outcome:?}"
        );
    }
}

/// The SDP a LunaLux sender generates (M4-02), read back through the
/// parser it will meet on every other device.
///
/// The same file is `lunalux-stream`'s golden vector for its generator,
/// so between the two tests one artifact is pinned from both ends: what
/// we emit, and that what we emit is fully typed and warning-free.
#[test]
fn our_own_sender_description_parses_with_nothing_untyped_and_nothing_to_warn_about() {
    let text = fixture("valid_lunalux_sender.sdp");
    let outcome = lunalux_sdp::parse(&text).expect("our own description parses");
    assert!(
        outcome.warnings.is_empty(),
        "a description we generate must not warn our own parser: {:?}",
        outcome.warnings
    );

    let media = &outcome.description.media[0];
    assert_eq!(media.media_type, MediaType::Video);
    assert_eq!(media.port, 5004);
    assert_eq!(media.direction, Some(Direction::SendOnly));
    assert_eq!(
        media.rtcp.as_ref().map(|r| r.port),
        Some(5005),
        "the RTP/RTCP pairing ADR 0010 has senders state outright"
    );

    let video = media.video_format.as_ref().expect("a typed 2110-20 format");
    assert_eq!(video.sampling, Sampling::YCbCr422);
    assert_eq!(video.depth, 10);
    assert_eq!((video.width, video.height), (1920, 1080));
    assert_eq!(video.exactframerate, Rational::new(60, 1));
    assert_eq!(video.colorimetry, Some(Colorimetry::Bt709));
    assert_eq!(video.packing_mode, Some(PackingMode::General));
    assert_eq!(
        video.tp_mode,
        Some(TpMode::Wide),
        "ADR 0008 clause 4: a LunaLux sender never claims narrow"
    );
    assert!(!video.interlace && !video.segmented);
    assert_eq!(
        video.max_udp, None,
        "at the default payload budget the datagram (1208 + 12-byte RTP header + 8-byte UDP \
         header = 1228) is under the standard's own 1460, so ADR 0035 decision 3 leaves MAXUDP \
         out entirely; it appears once a sender declares a jumbo budget"
    );
    assert!(video.unrecognized.is_empty(), "{:?}", video.unrecognized);

    // Free-running, and honest about whose clock it is free-running on.
    assert_eq!(
        media.ts_refclk.first().map(|t| &t.source),
        Some(&TsRefClkSource::LocalMac {
            mac: "64-4B-F0-14-1F-50".to_string()
        })
    );
    assert_eq!(
        media.mediaclk.as_ref().map(|m| &m.kind),
        Some(&MediaClkKind::Direct { offset: 0 })
    );

    // And it survives a trip back out to text unchanged.
    assert_eq!(outcome.description.to_sdp_string(), text);
}

#[test]
fn error_truncated_produces_missing_line_error_with_line_number() {
    let text = fixture("error_truncated.sdp");
    let err = lunalux_sdp::parse(&text).unwrap_err();
    assert_eq!(err, SdpError::MissingRequiredLine { line: 2, kind: 'o' });
}

#[test]
fn error_garbage_produces_malformed_line_error_with_line_number() {
    let text = fixture("error_garbage.sdp");
    let err = lunalux_sdp::parse(&text).unwrap_err();
    assert_eq!(err, SdpError::MalformedLine { line: 1 });
}

#[test]
fn empty_input_is_a_typed_error() {
    assert_eq!(lunalux_sdp::parse("").unwrap_err(), SdpError::EmptyInput);
    assert_eq!(
        lunalux_sdp::parse("   \n  \n").unwrap_err(),
        SdpError::EmptyInput
    );
}

#[test]
fn quirky_unknown_attrs_produces_exactly_the_expected_warnings() {
    let text = fixture("quirky_unknown_attrs.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    // Line-level warnings (group, unknown attrs) surface in source order as
    // the line loop walks the section; fmtp's typed sub-parse happens once
    // the whole section has been collected, so its warning lands last.
    assert_eq!(
        outcome.warnings,
        vec![
            SdpWarning::UnsupportedGroupSemantics {
                line: 5,
                semantics: "LS".to_string()
            },
            SdpWarning::UnknownAttribute {
                line: 6,
                name: "x-vendor-note".to_string()
            },
            SdpWarning::UnknownAttribute {
                line: 11,
                name: "x-custom-flag".to_string()
            },
            SdpWarning::UnrecognizedFmtpParam {
                line: 10,
                key: "TCS".to_string()
            },
        ]
    );
    // Preserved, not dropped.
    assert!(outcome
        .description
        .session_attributes
        .iter()
        .any(|a| a.name == "x-vendor-note"));
    assert!(outcome.description.media[0]
        .unknown_attributes
        .iter()
        .any(|a| a.name == "x-custom-flag"));
    assert_eq!(
        outcome.description.media[0]
            .video_format
            .as_ref()
            .unwrap()
            .unrecognized,
        vec![("TCS".to_string(), "SDR".to_string())]
    );
}

#[test]
fn quirky_odd_whitespace_parses_cleanly_with_no_warnings() {
    let text = fixture("quirky_odd_whitespace.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome.warnings.is_empty(),
        "unexpected warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(outcome.description.session_name, "Quirky whitespace stream");
    assert_eq!(outcome.description.origin.sess_id, "1234");
    let video = outcome.description.media[0].video_format.as_ref().unwrap();
    assert_eq!(video.width, 1920);
    assert_eq!(video.height, 1080);
    assert_eq!(video.exactframerate, Rational::new(60000, 1001));
    let rtpmap = &outcome.description.media[0].rtpmap[0];
    assert_eq!(rtpmap.encoding_name, "raw");
    assert_eq!(rtpmap.clock_rate, 90000);
}

#[test]
fn quirky_missing_optionals_parses_cleanly_with_none_for_every_optional_field() {
    let text = fixture("quirky_missing_optionals.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome.warnings.is_empty(),
        "unexpected warnings: {:?}",
        outcome.warnings
    );
    let video = outcome.description.media[0].video_format.as_ref().unwrap();
    assert_eq!(video.exactframerate, Rational::new(25, 1));
    assert_eq!(video.colorimetry, None);
    assert_eq!(video.packing_mode, None);
    assert_eq!(video.smpte_standard_number, None);
    assert_eq!(video.tp_mode, None);
    assert_eq!(video.troff, None);
    assert_eq!(video.cmax, None);
    assert!(!video.interlace);
    assert!(!video.segmented);
    assert!(outcome.description.media[0].ts_refclk.is_empty());
    assert!(outcome.description.media[0].mediaclk.is_none());
    assert!(outcome.description.media[0].source_filter.is_none());
}

#[test]
fn valid_1080p_stream_round_trips_to_sdp_and_back_losslessly() {
    let text = fixture("valid_1080p59_94_video.sdp");
    let first = lunalux_sdp::parse(&text).unwrap();
    assert!(
        first.warnings.is_empty(),
        "unexpected warnings: {:?}",
        first.warnings
    );

    let video = first.description.media[0].video_format.as_ref().unwrap();
    assert_eq!(video.sampling, Sampling::YCbCr422);
    assert_eq!(video.depth, 10);
    assert_eq!(video.width, 1920);
    assert_eq!(video.height, 1080);
    assert_eq!(video.exactframerate, Rational::new(60000, 1001));
    assert_eq!(video.colorimetry, Some(Colorimetry::Bt709));
    assert_eq!(video.packing_mode, Some(PackingMode::General));
    assert_eq!(video.tp_mode, Some(TpMode::Narrow));

    let regenerated = first.description.to_sdp_string();
    let second = lunalux_sdp::parse(&regenerated).unwrap();
    assert!(
        second.warnings.is_empty(),
        "unexpected warnings on reparse: {:?}",
        second.warnings
    );
    assert_eq!(first.description, second.description);
}

/// R-20: every Blackmagic transport file carries `a=ssrc:… cname:…`
/// (RFC 5576), and until it was typed the parser warned about it on every
/// paste — a meaningless warning line operators were learning to ignore,
/// which is how real warnings die.
#[test]
fn a_blackmagic_ssrc_line_is_typed_with_no_warning_and_round_trips() {
    let text = fixture("valid_bmd_1080p60_colorbars.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome.warnings.is_empty(),
        "a conformant Blackmagic file must not warn: {:?}",
        outcome.warnings
    );

    let media = &outcome.description.media[0];
    assert_eq!(media.ssrc.len(), 1);
    assert_eq!(media.ssrc[0].ssrc, 3_968_947_689);
    assert_eq!(
        media.ssrc[0].attribute.as_deref(),
        Some("cname:12B61A0962BB4C8D840F78197602A378")
    );
    assert!(
        media
            .unknown_attributes
            .iter()
            .all(|attr| attr.name != "ssrc"),
        "a typed ssrc must not also linger as an unknown attribute"
    );

    let regenerated = outcome.description.to_sdp_string();
    let second = lunalux_sdp::parse(&regenerated).unwrap();
    assert_eq!(outcome.description, second.description);
}

/// An `a=ssrc` line whose id is not a number is not typed — it is kept
/// verbatim with the same warning any unknown attribute gets, so nothing
/// is silently dropped.
#[test]
fn a_malformed_ssrc_line_is_preserved_verbatim_with_a_warning() {
    let text = fixture("valid_bmd_1080p60_colorbars.sdp")
        .replace("a=ssrc:3968947689 cname:", "a=ssrc:not-a-number cname:");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome
            .warnings
            .iter()
            .any(|w| w.to_string().contains("ssrc")),
        "{:?}",
        outcome.warnings
    );
    let media = &outcome.description.media[0];
    assert!(media.ssrc.is_empty());
    assert!(media
        .unknown_attributes
        .iter()
        .any(|attr| attr.name == "ssrc"));
}

#[test]
fn valid_2022_7_dup_parses_group_and_both_media_sections() {
    let text = fixture("valid_2022_7_dup.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    let group = outcome.description.group_dup.as_ref().unwrap();
    assert_eq!(group.mids, vec!["1".to_string(), "2".to_string()]);
    assert_eq!(outcome.description.media.len(), 2);
    assert_eq!(outcome.description.media[0].mid, Some("1".to_string()));
    assert_eq!(outcome.description.media[1].mid, Some("2".to_string()));
}

#[test]
fn valid_audio_l24_parses_typed_audio_format() {
    let text = fixture("valid_audio_l24.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome.warnings.is_empty(),
        "unexpected warnings: {:?}",
        outcome.warnings
    );
    let media = &outcome.description.media[0];
    assert_eq!(media.media_type, MediaType::Audio);
    let audio = media.audio_format.as_ref().unwrap();
    assert_eq!(audio.encoding, AudioEncoding::L24);
    assert_eq!(audio.sample_rate, 48000);
    assert_eq!(audio.channels, 8);
    assert_eq!(audio.ptime_ms, Some(1.0));
    assert_eq!(
        audio.fmtp_params,
        vec![("channel-order".to_string(), "SMPTE2110.(ST)".to_string())]
    );
}

#[test]
fn valid_1080i_interlace_stream_parses_flags_and_troff_cmax() {
    let text = fixture("valid_1080i_interlace_video.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    assert!(
        outcome.warnings.is_empty(),
        "unexpected warnings: {:?}",
        outcome.warnings
    );
    let video = outcome.description.media[0].video_format.as_ref().unwrap();
    assert!(video.interlace);
    assert!(video.segmented);
    assert_eq!(video.troff, Some(100));
    assert_eq!(video.cmax, Some(1200));
}

#[test]
fn source_filter_and_connection_parse_typed() {
    let text = fixture("valid_1080p59_94_video.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    let media = &outcome.description.media[0];
    let conn = media.connection.as_ref().unwrap();
    assert_eq!(conn.addr_type, AddrType::IP4);
    assert_eq!(conn.address, "239.100.9.10");
    assert_eq!(conn.ttl, Some(32));
    let sf = media.source_filter.as_ref().unwrap();
    assert_eq!(sf.mode, FilterMode::Incl);
    assert_eq!(sf.dest_address, "239.100.9.10");
    assert_eq!(sf.src_addresses, vec!["192.168.100.2".to_string()]);
}

#[test]
fn ts_refclk_and_mediaclk_and_direction_default_absent() {
    let text = fixture("valid_1080p59_94_video.sdp");
    let outcome = lunalux_sdp::parse(&text).unwrap();
    let media = &outcome.description.media[0];
    assert_eq!(media.ts_refclk.len(), 1);
    assert_eq!(
        media.ts_refclk[0].source,
        TsRefClkSource::Ptp {
            version: "IEEE1588-2008".to_string(),
            grandmaster: "39-A7-94-FF-FE-07-CB-D0".to_string(),
            domain: Some(24)
        }
    );
    assert_eq!(
        media.mediaclk.as_ref().unwrap().kind,
        MediaClkKind::Direct { offset: 0 }
    );
    assert_eq!(media.direction, None::<Direction>);
}
