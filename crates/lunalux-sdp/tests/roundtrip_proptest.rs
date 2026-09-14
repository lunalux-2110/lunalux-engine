//! `parse . generate` is stable: for an arbitrary [`StreamDescription`]
//! built by this crate's own public model, generating it to SDP text and
//! reparsing recovers an identical description with no warnings. Per the
//! task brief's "property test on generated descriptions".

use lunalux_sdp::model::*;
use proptest::prelude::*;

fn lower_token(min: usize, max: usize) -> impl Strategy<Value = String> {
    proptest::string::string_regex(&format!("[a-z]{{{min},{max}}}")).unwrap()
}

fn alnum_token(min: usize, max: usize) -> impl Strategy<Value = String> {
    proptest::string::string_regex(&format!("[a-zA-Z0-9]{{{min},{max}}}")).unwrap()
}

fn ip4() -> impl Strategy<Value = String> {
    (1u8..=239, any::<u8>(), any::<u8>(), 1u8..=254)
        .prop_map(|(a, b, c, d)| format!("{a}.{b}.{c}.{d}"))
}

fn digits(min: u64, max: u64) -> impl Strategy<Value = String> {
    (min..=max).prop_map(|n| n.to_string())
}

fn rational() -> impl Strategy<Value = Rational> {
    prop_oneof![
        Just(Rational::new(60000, 1001)),
        Just(Rational::new(30000, 1001)),
        Just(Rational::new(24000, 1001)),
        (1u32..=120).prop_map(|n| Rational::new(n, 1)),
    ]
}

fn sampling() -> impl Strategy<Value = Sampling> {
    prop_oneof![
        Just(Sampling::YCbCr422),
        Just(Sampling::YCbCr444),
        Just(Sampling::YCbCr420),
        Just(Sampling::Rgb),
        lower_token(3, 10).prop_map(Sampling::Other),
    ]
}

fn colorimetry() -> impl Strategy<Value = Colorimetry> {
    prop_oneof![
        Just(Colorimetry::Bt601),
        Just(Colorimetry::Bt709),
        Just(Colorimetry::Bt2020),
        Just(Colorimetry::Bt2100),
        lower_token(3, 10).prop_map(Colorimetry::Other),
    ]
}

fn packing_mode() -> impl Strategy<Value = PackingMode> {
    prop_oneof![
        Just(PackingMode::General),
        Just(PackingMode::Block),
        lower_token(3, 10).prop_map(PackingMode::Other),
    ]
}

fn tp_mode() -> impl Strategy<Value = TpMode> {
    prop_oneof![
        Just(TpMode::Narrow),
        Just(TpMode::NarrowLinear),
        Just(TpMode::Wide),
        lower_token(3, 10).prop_map(TpMode::Other),
    ]
}

/// `raw`, the compressed essences the table knows, and something the
/// table does not — so the round trip is asserted over every arm of
/// `VideoEncoding` and not just the uncompressed one.
fn video_encoding() -> impl Strategy<Value = VideoEncoding> {
    prop_oneof![
        Just(VideoEncoding::Raw),
        Just(VideoEncoding::Compressed(CompressedVideo::Pyrowave)),
        lower_token(3, 10).prop_map(VideoEncoding::Other),
    ]
}

fn video_fmtp() -> impl Strategy<Value = VideoFmtp> {
    (
        // Paired because proptest's tuple strategies stop at twelve
        // elements and this is the thirteenth.
        (video_encoding(), sampling()),
        1u8..=16,
        (2u32..=4096, 2u32..=2160),
        rational(),
        prop::option::of(colorimetry()),
        prop::option::of(packing_mode()),
        prop::option::of(tp_mode()),
        prop::option::of(0u32..=2000),
        prop::option::of(1000u32..=5000),
        prop::option::of(1000u32..=9000),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                (encoding, sampling),
                depth,
                (width, height),
                exactframerate,
                colorimetry,
                packing_mode,
                tp_mode,
                troff,
                cmax,
                max_udp,
                interlace,
                segmented,
            )| VideoFmtp {
                encoding,
                sampling,
                depth,
                width,
                height,
                exactframerate,
                colorimetry,
                packing_mode,
                smpte_standard_number: None,
                tp_mode,
                troff,
                cmax,
                max_udp,
                interlace,
                segmented,
                unrecognized: Vec::new(),
            },
        )
}

fn audio_encoding() -> impl Strategy<Value = AudioEncoding> {
    prop_oneof![
        Just(AudioEncoding::L16),
        Just(AudioEncoding::L24),
        lower_token(3, 8).prop_map(AudioEncoding::Other),
    ]
}

fn fmtp_param() -> impl Strategy<Value = (String, String)> {
    (lower_token(3, 8), lower_token(1, 8))
}

fn audio_fmtp() -> impl Strategy<Value = AudioFmtp> {
    (
        audio_encoding(),
        prop_oneof![Just(44100u32), Just(48000u32), Just(96000u32)],
        1u16..=16,
        prop::option::of(prop_oneof![Just(1.0f64), Just(0.125f64), Just(4.0f64)]),
        prop::collection::vec(fmtp_param(), 0..=2),
    )
        .prop_map(
            |(encoding, sample_rate, channels, ptime_ms, fmtp_params)| AudioFmtp {
                encoding,
                sample_rate,
                channels,
                ptime_ms,
                fmtp_params,
            },
        )
}

fn ts_refclk() -> impl Strategy<Value = TsRefClk> {
    (
        prop::collection::vec(any::<u8>(), 8),
        prop::option::of(0u8..=127),
    )
        .prop_map(|(bytes, domain)| TsRefClk {
            source: TsRefClkSource::Ptp {
                version: "IEEE1588-2008".to_string(),
                grandmaster: bytes
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join("-"),
                domain,
            },
        })
}

fn ssrc_attribute() -> impl Strategy<Value = SsrcAttribute> {
    (any::<u32>(), prop::option::of(alnum_token(1, 12))).prop_map(|(ssrc, attribute)| {
        SsrcAttribute {
            ssrc,
            attribute: attribute.map(|name| format!("cname:{name}")),
        }
    })
}

fn origin() -> impl Strategy<Value = Origin> {
    (
        alnum_token(1, 10),
        digits(0, 9_999_999_999),
        digits(0, 9_999_999_999),
        ip4(),
    )
        .prop_map(|(username, sess_id, sess_version, addr)| Origin {
            username,
            sess_id,
            sess_version,
            net_type: "IN".to_string(),
            addr_type: AddrType::IP4,
            unicast_address: addr,
        })
}

fn connection() -> impl Strategy<Value = ConnectionData> {
    (ip4(), prop::option::of(1u8..=255)).prop_map(|(address, ttl)| ConnectionData {
        addr_type: AddrType::IP4,
        address,
        ttl,
        num_addresses: None,
    })
}

#[derive(Debug, Clone)]
enum Essence {
    Video(VideoFmtp),
    Audio(AudioFmtp),
}

fn essence() -> impl Strategy<Value = Essence> {
    prop_oneof![
        video_fmtp().prop_map(Essence::Video),
        audio_fmtp().prop_map(Essence::Audio),
    ]
}

fn media_description() -> impl Strategy<Value = MediaDescription> {
    (
        essence(),
        96u8..=127,
        1024u16..=65535,
        prop::option::of(alnum_token(1, 6)),
        prop::option::of(prop_oneof![
            Just(Direction::SendRecv),
            Just(Direction::SendOnly),
            Just(Direction::RecvOnly),
            Just(Direction::Inactive),
        ]),
        prop::option::of(ts_refclk()),
        prop::option::of(any::<u32>()),
        prop::option::of(1024u16..=65535),
        prop::collection::vec(ssrc_attribute(), 0..=2),
    )
        .prop_map(
            |(
                essence,
                pt,
                port,
                mid,
                direction,
                ts_refclk_entry,
                mediaclk_offset,
                rtcp_port,
                ssrc_lines,
            )| {
                let (media_type, rtpmap, video_format, audio_format) = match essence {
                    Essence::Video(v) => (
                        MediaType::Video,
                        vec![RtpMap {
                            // The rtpmap and the typed encoding are the
                            // same fact written twice, which is exactly
                            // what the parser has to reconcile.
                            payload_type: pt,
                            encoding_name: v.encoding.encoding_name().to_string(),
                            clock_rate: 90000,
                            encoding_params: None,
                        }],
                        Some(v),
                        None,
                    ),
                    Essence::Audio(a) => (
                        MediaType::Audio,
                        vec![RtpMap {
                            payload_type: pt,
                            encoding_name: a.encoding.to_string(),
                            clock_rate: a.sample_rate,
                            encoding_params: Some(a.channels.to_string()),
                        }],
                        None,
                        Some(a),
                    ),
                };
                MediaDescription {
                    media_type,
                    port,
                    port_count: None,
                    proto: "RTP/AVP".to_string(),
                    fmt: vec![pt],
                    media_info: None,
                    connection: None,
                    source_filter: None,
                    rtcp: rtcp_port.map(|port| Rtcp {
                        port,
                        address: None,
                    }),
                    mid,
                    rtpmap,
                    payload_type: Some(pt),
                    video_format,
                    audio_format,
                    ts_refclk: ts_refclk_entry.into_iter().collect(),
                    mediaclk: mediaclk_offset.map(|offset| MediaClk {
                        kind: MediaClkKind::Direct { offset },
                    }),
                    ssrc: ssrc_lines,
                    direction,
                    unknown_attributes: Vec::new(),
                    other_lines: Vec::new(),
                }
            },
        )
}

fn stream_description() -> impl Strategy<Value = StreamDescription> {
    (
        origin(),
        alnum_token(1, 16),
        prop::option::of(connection()),
        prop::collection::vec(media_description(), 1..=2),
    )
        .prop_map(
            |(origin, session_name, connection, media)| StreamDescription {
                origin,
                session_name,
                session_info: None,
                timing: vec![Timing { start: 0, stop: 0 }],
                connection,
                group_dup: None,
                session_attributes: Vec::new(),
                other_session_lines: Vec::new(),
                media,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn generate_then_parse_recovers_the_same_description(desc in stream_description()) {
        let text = desc.to_sdp_string();
        let outcome = lunalux_sdp::parse(&text)
            .unwrap_or_else(|e| panic!("generated SDP failed to reparse: {e}\n---\n{text}"));
        prop_assert!(
            outcome.warnings.is_empty(),
            "unexpected warnings on reparse: {:?}\n---\n{text}",
            outcome.warnings
        );
        // parse . generate . parse is stable: generating the reparsed
        // description again yields byte-identical text.
        let text2 = outcome.description.to_sdp_string();
        prop_assert_eq!(&text, &text2);
        prop_assert_eq!(outcome.description, desc);
    }
}
