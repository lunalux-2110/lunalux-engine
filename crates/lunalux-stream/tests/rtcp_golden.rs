//! Golden vectors for the RTCP Sender Report reader.
//!
//! `tests/vectors/rtcp/README.md` is the specification these assert
//! against: datagrams laid out from RFC 3550 §6.4 in Python and checked in
//! as bytes, so [`lunalux_stream::rtcp::parse_sender_report`] is compared
//! with the spec rather than with `build_sender_report` — the only other
//! implementation of this format in the tree, and the one that would share
//! any mistake.
//!
//! Five of the ten vectors are shapes **our own sender cannot produce**
//! (reception report blocks, padding, a Receiver Report ahead of the Sender
//! Report), and five are malformed. That ratio is deliberate: the reports
//! worth reading come from other people's equipment, and conventions.md's
//! rule is that malformed network data is expected input — each bad file
//! must come back as a named error with a position, never a panic and never
//! a plausible-looking report.

use lunalux_stream::rtcp::{
    build_sender_report, media_time_from_ntp, ns_from_ntp, ntp_from_unix_ns, parse_sender_report,
    RtcpParseError, SenderReport, MAX_COMPOUND_LEN, NTP_EPOCH_TO_UNIX_SECS,
};

/// The one synchronisation source every valid vector describes, stated
/// here from the sidecar rather than read out of any of them.
fn expected() -> SenderReport {
    SenderReport {
        ssrc: 0x5EA1_0C01,
        ntp_time: 0xE9A4_2B8C_8000_0000,
        rtp_time: 0x0112_A880,
        packet_count: 1_234_567,
        octet_count: 1_728_000_000,
    }
}

const BARE: &[u8] = include_bytes!("vectors/rtcp/sr_bare.bin");
const SDES_COMPOUND: &[u8] = include_bytes!("vectors/rtcp/sr_sdes_compound.bin");
const TWO_BLOCKS: &[u8] = include_bytes!("vectors/rtcp/sr_two_report_blocks.bin");
const PADDED: &[u8] = include_bytes!("vectors/rtcp/sr_padded_compound.bin");
const RR_FIRST: &[u8] = include_bytes!("vectors/rtcp/rr_then_sr.bin");

/// Every well-formed vector carries the same report, whatever it is
/// wrapped in. A reader that got an offset wrong somewhere would produce a
/// *different* report from one of these, not an error.
#[test]
fn every_valid_shape_yields_the_same_sender_report() {
    for (name, bytes) in [
        ("sr_bare", BARE),
        ("sr_sdes_compound", SDES_COMPOUND),
        ("sr_two_report_blocks", TWO_BLOCKS),
        ("sr_padded_compound", PADDED),
        ("rr_then_sr", RR_FIRST),
    ] {
        let report =
            parse_sender_report(bytes).unwrap_or_else(|e| panic!("{name} should parse, got {e}"));
        assert_eq!(report, expected(), "{name}");
    }
}

/// The field values, spelled out once against the sidecar's own arithmetic
/// — so a reader that swapped two fields of the same width (packet count
/// and octet count are both `u32` and adjacent) is caught.
#[test]
fn the_fields_are_the_numbers_the_sidecar_states() {
    let report = parse_sender_report(BARE).expect("parses");
    assert_eq!(report.ssrc, 1_587_612_673);
    assert_eq!(report.packet_count, 1_234_567);
    assert_eq!(report.octet_count, 1_728_000_000);

    // Exactly 200 seconds at the 90 kHz video clock.
    assert_eq!(report.rtp_time, 200 * 90_000);

    // The NTP fraction is exactly half a second: a reader dividing by 1e9
    // where it should shift by 32 gets a visibly wrong answer here.
    assert_eq!(report.ntp_time & 0xFFFF_FFFF, 0x8000_0000);
    assert_eq!(report.ntp_time >> 32, 3_919_850_380);
    assert_eq!(ns_from_ntp(report.ntp_time) % 1_000_000_000, 500_000_000);

    // ...and that instant, read as the wallclock RFC 3550 means, is
    // 2024-03-19T15:19:40.5Z.
    let unix_secs = (report.ntp_time >> 32) - NTP_EPOCH_TO_UNIX_SECS;
    assert_eq!(unix_secs, 1_710_861_580);
}

/// Reception report blocks are skipped by *length*. The proof is that the
/// sender info in front of them still reads correctly and the SDES behind
/// them is reached — and that the 48 bytes of blocks are 48 bytes of
/// difference in the file, not in the answer.
#[test]
fn reception_report_blocks_are_skipped_not_interpreted() {
    assert_eq!(TWO_BLOCKS[0] & 0b0001_1111, 2, "the vector really has RC=2");
    assert_eq!(parse_sender_report(TWO_BLOCKS).expect("parses"), expected());

    // The Sender Report sub-packet really is 48 bytes longer than a bare
    // one — two blocks of 24 — and the reader stepped over all of it.
    let declared = (u16::from_be_bytes([TWO_BLOCKS[2], TWO_BLOCKS[3]]) as usize + 1) * 4;
    assert_eq!(declared, 28 + 48);
    assert_eq!(TWO_BLOCKS[declared + 1], 202, "the SDES is where we said");
}

/// A Receiver Report may come first (RFC 3550 §6.1). The reader has to
/// walk to the Sender Report rather than assume it is at byte 0 — and this
/// is the one vector where a reader that only looked at the first four
/// bytes would return the wrong thing instead of failing.
#[test]
fn a_compound_is_walked_not_assumed() {
    assert_eq!(RR_FIRST[1], 201, "the vector really starts with an RR");
    assert_eq!(parse_sender_report(RR_FIRST).expect("parses"), expected());
}

/// Malformed input, one named error each. None of these may panic, and
/// none may come back as a report.
#[test]
fn malformed_datagrams_are_named_errors_not_panics() {
    /// Name, bytes, and the error the bytes must come back as.
    type Case = (&'static str, &'static [u8], fn(RtcpParseError) -> bool);

    let cases: [Case; 5] = [
        (
            "bad_version",
            include_bytes!("vectors/rtcp/bad_version.bin"),
            |e| matches!(e, RtcpParseError::UnsupportedVersion { version: 1 }),
        ),
        (
            "truncated_sender_info",
            include_bytes!("vectors/rtcp/truncated_sender_info.bin"),
            |e| {
                matches!(
                    e,
                    RtcpParseError::LengthOverrun {
                        at: 0,
                        declared: 28,
                        available: 20
                    }
                )
            },
        ),
        (
            "length_overrun",
            include_bytes!("vectors/rtcp/length_overrun.bin"),
            |e| {
                matches!(
                    e,
                    RtcpParseError::LengthOverrun {
                        at: 0,
                        declared: 244,
                        available: 28
                    }
                )
            },
        ),
        (
            "lying_report_count",
            include_bytes!("vectors/rtcp/lying_report_count.bin"),
            |e| {
                matches!(
                    e,
                    RtcpParseError::ShortSenderReport {
                        at: 0,
                        declared: 28,
                        needed: 772,
                        report_blocks: 31
                    }
                )
            },
        ),
        (
            "rtp_not_rtcp",
            include_bytes!("vectors/rtcp/rtp_not_rtcp.bin"),
            |e| matches!(e, RtcpParseError::NotCompoundHead { payload_type: 97 }),
        ),
    ];
    for (name, bytes, want) in cases {
        let err = parse_sender_report(bytes)
            .expect_err(&format!("{name} must not parse as a Sender Report"));
        assert!(want(err), "{name} came back as {err:?}");
    }
}

/// An empty datagram, and every truncation of a valid one, must be a value
/// rather than an index panic. Exhaustive because it is cheap: a reader
/// that walks a compound has one bounds check per sub-packet and it only
/// takes one of them being wrong.
#[test]
fn no_prefix_of_a_valid_compound_can_panic_the_reader() {
    for vector in [BARE, SDES_COMPOUND, TWO_BLOCKS, PADDED, RR_FIRST] {
        for len in 0..vector.len() {
            let _ = parse_sender_report(&vector[..len]);
        }
        assert!(
            parse_sender_report(vector).is_ok(),
            "the whole thing parses"
        );
    }
}

/// A valid compound with no Sender Report in it is not an error in the
/// bytes — it is a legal RTCP packet that does not answer the question.
#[test]
fn a_report_less_compound_says_so_specifically() {
    // The SDES half of the compound vector, on its own... except that a
    // compound may not *start* with SDES, so this is the §6.1 error.
    let sdes_only = &SDES_COMPOUND[28..];
    assert_eq!(
        parse_sender_report(sdes_only),
        Err(RtcpParseError::NotCompoundHead { payload_type: 202 })
    );

    // A Receiver Report alone, though, is a perfectly legal compound head
    // with nothing we are looking for behind it.
    let rr_only = &RR_FIRST[..RR_FIRST.len() - 28];
    assert_eq!(
        parse_sender_report(rr_only),
        Err(RtcpParseError::NoSenderReport)
    );

    assert_eq!(
        parse_sender_report(&[]),
        Err(RtcpParseError::TooShort { len: 0 })
    );
}

/// The two halves of this module against each other: what we build, we
/// read. Kept *after* the vectors rather than instead of them — this alone
/// would pass with a shared misreading of the RFC, which is exactly what
/// the checked-in bytes exist to rule out.
#[test]
fn the_builder_and_the_reader_agree() {
    let mut buf = [0u8; MAX_COMPOUND_LEN];
    let len = build_sender_report(&mut buf, &expected(), "lunalux-test@10.0.0.1").expect("builds");
    assert_eq!(
        parse_sender_report(&buf[..len]).expect("parses"),
        expected()
    );
}

/// ADR 0014's wallclock lands in the field RFC 3550 specifies, and comes
/// back out of it.
#[test]
fn a_unix_wallclock_round_trips_through_the_ntp_field() {
    // 2024-03-19T15:19:40.5Z, the sidecar's instant, as Unix nanoseconds.
    let unix_ns = 1_710_861_580_500_000_000u64;
    let ntp = ntp_from_unix_ns(unix_ns);
    assert_eq!(ntp, expected().ntp_time, "the vector's own NTP field");

    let back = ns_from_ntp(ntp) - NTP_EPOCH_TO_UNIX_SECS as u128 * 1_000_000_000;
    assert!(
        (back as i128 - unix_ns as i128).abs() <= 1,
        "{back} vs {unix_ns}"
    );

    // And the media-time reading of the same field is 70 years larger,
    // which is the whole reason a consumer must not mix the two epochs.
    assert_eq!(
        media_time_from_ntp(ntp).0 as u64 / 1_000_000_000,
        unix_ns / 1_000_000_000 + NTP_EPOCH_TO_UNIX_SECS
    );
}
