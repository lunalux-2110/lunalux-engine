//! `video/pyrowave` and the ST 2110-22 mapping table.
//!
//! ADR 0026 decision 3: PyroWave rides a **private mapping, said plainly**
//! — `video/pyrowave` in the SDP, LunaLux-to-LunaLux only, never on a
//! converter path. These tests assert the three things that makes true of
//! this crate: a compressed description parses into a typed essence, it
//! round-trips byte for byte, and an essence with no table entry is
//! reported honestly rather than refused or mistaken for raw.

use lunalux_sdp::model::{CompressedVideo, Sampling, VideoEncoding, COMPRESSED_VIDEO_ENCODINGS};

/// A compressed sender's description, in the shape this engine writes it.
fn pyrowave_sdp() -> String {
    "\
v=0
o=- 305419896 0 IN IP4 10.0.0.12
s=bars compressed
t=0 0
m=video 5004 RTP/AVP 97
c=IN IP4 239.100.0.5/64
a=source-filter: incl IN IP4 239.100.0.5 10.0.0.12
a=rtpmap:97 pyrowave/90000
a=fmtp:97 sampling=YCbCr-4:4:4; width=1920; height=1080; exactframerate=60; depth=10; \
colorimetry=BT709; SSN=ST2110-22:2019; TP=2110TPW
a=ts-refclk:localmac=aa-bb-cc-dd-ee-ff
a=mediaclk:direct=0
a=sendonly
"
    .to_string()
}

#[test]
fn a_pyrowave_description_parses_into_a_typed_compressed_essence() {
    let outcome = lunalux_sdp::parse(&pyrowave_sdp()).expect("parses");
    assert!(
        outcome.warnings.is_empty(),
        "a description this engine writes must parse warning-free: {:?}",
        outcome.warnings
    );

    let media = &outcome.description.media[0];
    let fmtp = media.video_format.as_ref().expect("a typed video format");
    assert_eq!(
        fmtp.encoding,
        VideoEncoding::Compressed(CompressedVideo::Pyrowave)
    );
    assert!(fmtp.encoding.needs_codec(), "pixels need a plugin");
    assert_eq!(
        fmtp.encoding
            .compressed()
            .map(CompressedVideo::is_private_mapping),
        Some(true),
        "ADR 0026 decision 3: this is a private mapping and says so"
    );

    // The picture parameters mean exactly what they mean for -20, which is
    // why the framing could be codec-agnostic at all.
    assert_eq!(fmtp.sampling, Sampling::YCbCr444);
    assert_eq!(fmtp.depth, 10);
    assert_eq!(fmtp.width, 1920);
    assert_eq!(fmtp.height, 1080);
    assert_eq!(fmtp.exactframerate.num, 60);
    assert_eq!(
        fmtp.smpte_standard_number.as_deref(),
        Some("ST2110-22:2019")
    );
}

#[test]
fn a_compressed_description_round_trips_through_generation() {
    let outcome = lunalux_sdp::parse(&pyrowave_sdp()).expect("parses");
    let generated = outcome.description.to_sdp_string();
    let again = lunalux_sdp::parse(&generated).expect("the generated text parses");
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    assert_eq!(
        again.description, outcome.description,
        "generation is lossless for a compressed essence too"
    );
    assert!(
        generated.contains("a=rtpmap:97 pyrowave/90000"),
        "the private mapping survives generation:\n{generated}"
    );
}

/// An essence with no table entry is *named*, not refused. LunaLux can
/// receive, identify and measure any conformant -22 stream (ADR 0026
/// decision 1); what it cannot do without a plugin is show it.
#[test]
fn an_essence_with_no_table_entry_is_reported_honestly() {
    let text = pyrowave_sdp().replace("pyrowave/90000", "jxsv/90000");
    let outcome = lunalux_sdp::parse(&text).expect("parses");
    let fmtp = outcome.description.media[0]
        .video_format
        .as_ref()
        .expect("a typed video format");

    assert_eq!(fmtp.encoding, VideoEncoding::Other("jxsv".to_string()));
    assert!(fmtp.encoding.needs_codec());
    assert_eq!(fmtp.encoding.compressed(), None, "not in the table today");
    assert!(
        outcome.description.to_sdp_string().contains("jxsv/90000"),
        "and it round-trips whether or not we know it"
    );
}

#[test]
fn raw_is_still_raw_and_still_needs_no_codec() {
    let text = pyrowave_sdp()
        .replace("pyrowave/90000", "raw/90000")
        .replace("YCbCr-4:4:4", "YCbCr-4:2:2")
        .replace("ST2110-22:2019", "ST2110-20:2017");
    let outcome = lunalux_sdp::parse(&text).expect("parses");
    let fmtp = outcome.description.media[0]
        .video_format
        .as_ref()
        .expect("a typed video format");
    assert_eq!(fmtp.encoding, VideoEncoding::Raw);
    assert!(!fmtp.encoding.needs_codec());
}

/// Encoding names are SDP tokens, which are case-insensitive.
#[test]
fn the_encoding_name_is_matched_the_way_sdp_spells_tokens() {
    assert_eq!(
        VideoEncoding::from_encoding_name("PyroWave"),
        VideoEncoding::Compressed(CompressedVideo::Pyrowave)
    );
    assert_eq!(VideoEncoding::from_encoding_name("RAW"), VideoEncoding::Raw);
}

/// The table is the extension point. Every entry names an essence, every
/// essence has an entry, and adding a row is the whole cost of adding a
/// codec's mapping — which is what "a table entry later, not a rewrite"
/// has to mean to be worth saying.
#[test]
fn every_table_row_round_trips_through_its_own_name() {
    assert!(!COMPRESSED_VIDEO_ENCODINGS.is_empty());
    for (subtype, essence) in COMPRESSED_VIDEO_ENCODINGS {
        assert_eq!(essence.subtype(), *subtype);
        assert_eq!(
            VideoEncoding::from_encoding_name(subtype),
            VideoEncoding::Compressed(*essence)
        );
        assert_ne!(
            essence.subtype(),
            "unknown",
            "a variant with no table row would be silently misnamed"
        );
        assert!(
            !subtype.starts_with("video/"),
            "the table holds bare subtypes; `video/` is the media type"
        );
    }
}
