//! Classic pcap file reader (hand-rolled: the format is small and stable
//! enough that a dependency would just re-derive it worse, per this
//! project's build-our-own preference).
//!
//! Format (all fields little- or big-endian depending on the magic number —
//! `tcpdump`, our capture tool, always writes classic pcap, never pcapng):
//!
//! ```text
//! [24-byte global header] [16-byte record header][record data] [16-byte record header][record data] ...
//! ```
//!
//! Global header: `magic(4) version_major(2) version_minor(2) thiszone(4)
//! sigfigs(4) snaplen(4) network(4)`.
//!
//! Record header: `ts_seconds(4) ts_fraction(4) incl_len(4) orig_len(4)`,
//! where `ts_fraction` is microseconds or nanoseconds depending on which
//! magic number was present (the nanosecond variant is a de-facto extension
//! some tools, including recent tcpdump, emit).
//!
//! pcapng is explicitly out of scope (see task brief) — a pcapng file's
//! first 4 bytes (`0x0A0D0D0A`) are rejected here as [`PcapError::UnknownMagic`].
//!
//! This is the one classic-pcap parser in the tree (M3-03): the container
//! format only, deliberately — the Ethernet/VLAN/IPv4/UDP unwrap above it
//! lives in `lunalux_net::link` (M2-09 moved it there so the BPF receive
//! path and this crate share exactly one copy). [`crate::capture`] wires
//! the two together for the common "give me this stream's UDP payloads"
//! case.

use thiserror::Error;

const GLOBAL_HEADER_LEN: usize = 24;
const RECORD_HEADER_LEN: usize = 16;

const MAGIC_MICROS: u32 = 0xA1B2C3D4;
const MAGIC_MICROS_SWAPPED: u32 = 0xD4C3B2A1;
const MAGIC_NANOS: u32 = 0xA1B23C4D;
const MAGIC_NANOS_SWAPPED: u32 = 0x4D3CB2A1;

/// Errors from [`PcapReader::new`] and iteration. Every variant carries the
/// byte offset the problem was found at, so a corrupted capture produces a
/// precise diagnostic instead of a panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PcapError {
    #[error("file too short for the 24-byte global header: {len} bytes")]
    TooShortGlobalHeader { len: usize },
    #[error("unrecognized magic number 0x{magic:08X} at byte 0 (not classic pcap — pcapng and other formats are out of scope)")]
    UnknownMagic { magic: u32 },
    #[error("truncated record header at byte {at}: need {RECORD_HEADER_LEN} bytes, {available} available")]
    TruncatedRecordHeader { at: usize, available: usize },
    #[error("truncated record data at byte {at}: need {needed} bytes, {available} available")]
    TruncatedRecordData {
        at: usize,
        needed: usize,
        available: usize,
    },
    #[error("record at byte {at} declares incl_len {incl_len} exceeding orig_len {orig_len}")]
    InclLenExceedsOrigLen {
        at: usize,
        incl_len: u32,
        orig_len: u32,
    },
    #[error("pcap link-layer type {found} is not Ethernet (1) — only Ethernet captures can be unwrapped to UDP")]
    UnsupportedLinkType { found: u32 },
}

/// One captured packet: capture timestamp plus the bytes actually captured
/// (`incl_len`, which may be less than `orig_len` if the capture snaplen
/// truncated it — a snap-truncated record is treated like any other short
/// frame further down the parse pipeline, not specially here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcapRecord<'a> {
    pub ts_seconds: u32,
    /// Sub-second part of the capture timestamp, in the unit [`PcapReader`]
    /// reports via [`PcapReader::timestamp_is_nanos`] (microseconds or
    /// nanoseconds — never mix the two without checking).
    pub ts_fraction: u32,
    pub orig_len: u32,
    pub data: &'a [u8],
}

impl PcapRecord<'_> {
    /// Capture timestamp as nanoseconds since the Unix epoch, given the
    /// sub-second unit reported by the reader that produced this record.
    pub fn timestamp_ns(&self, fraction_is_nanos: bool) -> u64 {
        let frac_ns = if fraction_is_nanos {
            self.ts_fraction as u64
        } else {
            self.ts_fraction as u64 * 1_000
        };
        self.ts_seconds as u64 * 1_000_000_000 + frac_ns
    }
}

/// Reads classic pcap records from an in-memory buffer. Iterate for
/// records; a malformed global header fails in [`PcapReader::new`], a
/// malformed/truncated record fails the iterator (see
/// [`PcapReader::next`]) without panicking.
#[derive(Debug)]
pub struct PcapReader<'a> {
    data: &'a [u8],
    cursor: usize,
    big_endian: bool,
    nanos: bool,
    /// Data-link type (`network` field of the global header). `1` is
    /// Ethernet — the only value [`lunalux_net::unwrap_ethernet`] and
    /// [`crate::capture`] understand.
    pub network: u32,
    /// Once set, iteration is over (fused): further calls to `next` return
    /// `None` even if bytes remain, so a caught error is reported exactly
    /// once.
    done: bool,
}

impl<'a> PcapReader<'a> {
    /// Parses the 24-byte global header and returns a reader positioned at
    /// the first record.
    pub fn new(data: &'a [u8]) -> Result<Self, PcapError> {
        if data.len() < GLOBAL_HEADER_LEN {
            return Err(PcapError::TooShortGlobalHeader { len: data.len() });
        }
        let magic_be = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let (big_endian, nanos) = match magic_be {
            MAGIC_MICROS => (true, false),
            MAGIC_MICROS_SWAPPED => (false, false),
            MAGIC_NANOS => (true, true),
            MAGIC_NANOS_SWAPPED => (false, true),
            magic => return Err(PcapError::UnknownMagic { magic }),
        };
        let network = read_u32(&data[20..24], big_endian);
        Ok(Self {
            data,
            cursor: GLOBAL_HEADER_LEN,
            big_endian,
            nanos,
            network,
            done: false,
        })
    }

    /// Whether [`PcapRecord::ts_fraction`] is nanoseconds (`true`) or
    /// microseconds (`false`) for records this reader produces.
    pub fn timestamp_is_nanos(&self) -> bool {
        self.nanos
    }
}

fn read_u32(bytes: &[u8], big_endian: bool) -> u32 {
    let arr: [u8; 4] = bytes.try_into().expect("caller checked length");
    if big_endian {
        u32::from_be_bytes(arr)
    } else {
        u32::from_le_bytes(arr)
    }
}

impl<'a> Iterator for PcapReader<'a> {
    type Item = Result<PcapRecord<'a>, PcapError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.cursor >= self.data.len() {
            return None;
        }
        let at = self.cursor;
        if self.data.len() < at + RECORD_HEADER_LEN {
            self.done = true;
            return Some(Err(PcapError::TruncatedRecordHeader {
                at,
                available: self.data.len() - at,
            }));
        }
        let header = &self.data[at..at + RECORD_HEADER_LEN];
        let ts_seconds = read_u32(&header[0..4], self.big_endian);
        let ts_fraction = read_u32(&header[4..8], self.big_endian);
        let incl_len = read_u32(&header[8..12], self.big_endian);
        let orig_len = read_u32(&header[12..16], self.big_endian);

        if incl_len > orig_len {
            self.done = true;
            return Some(Err(PcapError::InclLenExceedsOrigLen {
                at,
                incl_len,
                orig_len,
            }));
        }

        let data_start = at + RECORD_HEADER_LEN;
        let data_end = data_start + incl_len as usize;
        if self.data.len() < data_end {
            self.done = true;
            return Some(Err(PcapError::TruncatedRecordData {
                at: data_start,
                needed: incl_len as usize,
                available: self.data.len() - data_start,
            }));
        }

        self.cursor = data_end;
        Some(Ok(PcapRecord {
            ts_seconds,
            ts_fraction,
            orig_len,
            data: &self.data[data_start..data_end],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global_header(magic: u32, network: u32) -> Vec<u8> {
        let mut h = Vec::with_capacity(GLOBAL_HEADER_LEN);
        h.extend_from_slice(&magic.to_be_bytes());
        h.extend_from_slice(&2u16.to_be_bytes()); // version_major
        h.extend_from_slice(&4u16.to_be_bytes()); // version_minor
        h.extend_from_slice(&0i32.to_be_bytes()); // thiszone
        h.extend_from_slice(&0u32.to_be_bytes()); // sigfigs
        h.extend_from_slice(&262144u32.to_be_bytes()); // snaplen
        h.extend_from_slice(&network.to_be_bytes());
        h
    }

    fn record(ts_sec: u32, ts_frac: u32, data: &[u8]) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&ts_sec.to_be_bytes());
        r.extend_from_slice(&ts_frac.to_be_bytes());
        r.extend_from_slice(&(data.len() as u32).to_be_bytes());
        r.extend_from_slice(&(data.len() as u32).to_be_bytes());
        r.extend_from_slice(data);
        r
    }

    #[test]
    fn golden_two_records_big_endian_micros() {
        let mut bytes = global_header(MAGIC_MICROS, 1);
        bytes.extend_from_slice(&record(1000, 500_000, &[0xAA, 0xBB]));
        bytes.extend_from_slice(&record(1001, 250_000, &[0xCC, 0xDD, 0xEE]));

        let reader = PcapReader::new(&bytes).unwrap();
        assert_eq!(reader.network, 1);
        assert!(!reader.timestamp_is_nanos());

        let records: Vec<PcapRecord> = reader.map(|r| r.unwrap()).collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].ts_seconds, 1000);
        assert_eq!(records[0].ts_fraction, 500_000);
        assert_eq!(records[0].data, &[0xAA, 0xBB]);
        assert_eq!(records[1].data, &[0xCC, 0xDD, 0xEE]);
    }

    #[test]
    fn golden_byte_swapped_magic_is_read_correctly() {
        // Write the global header in little-endian order (as a byte-swapped
        // capture tool would), keyed by the swapped magic.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC_MICROS_SWAPPED.to_be_bytes()); // magic bytes are order-invariant to detect
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&262144u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes()); // network = Ethernet
        bytes.extend_from_slice(&7u32.to_le_bytes()); // ts_sec
        bytes.extend_from_slice(&9u32.to_le_bytes()); // ts_usec
        bytes.extend_from_slice(&2u32.to_le_bytes()); // incl_len
        bytes.extend_from_slice(&2u32.to_le_bytes()); // orig_len
        bytes.extend_from_slice(&[0x11, 0x22]);

        let reader = PcapReader::new(&bytes).unwrap();
        assert_eq!(reader.network, 1);
        let records: Vec<PcapRecord> = reader.map(|r| r.unwrap()).collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].ts_seconds, 7);
        assert_eq!(records[0].data, &[0x11, 0x22]);
    }

    #[test]
    fn golden_nanosecond_variant() {
        let mut bytes = global_header(MAGIC_NANOS, 1);
        bytes.extend_from_slice(&record(1, 123_456_789, &[0x01]));
        let reader = PcapReader::new(&bytes).unwrap();
        assert!(reader.timestamp_is_nanos());
        let records: Vec<PcapRecord> = reader.map(|r| r.unwrap()).collect();
        assert_eq!(records[0].timestamp_ns(true), 1_123_456_789);
    }

    #[test]
    fn malformed_too_short_global_header_is_error_not_panic() {
        let bytes = [0u8; 10];
        let err = PcapReader::new(&bytes).unwrap_err();
        assert_eq!(err, PcapError::TooShortGlobalHeader { len: 10 });
    }

    #[test]
    fn malformed_unknown_magic_is_error_not_panic() {
        let bytes = global_header(0x0A0D0D0A, 1); // pcapng magic — explicitly out of scope
        let err = PcapReader::new(&bytes).unwrap_err();
        assert_eq!(err, PcapError::UnknownMagic { magic: 0x0A0D0D0A });
    }

    #[test]
    fn malformed_truncated_mid_record_is_error_not_panic() {
        let mut bytes = global_header(MAGIC_MICROS, 1);
        bytes.extend_from_slice(&record(1, 0, &[1, 2, 3, 4]));
        // A second record header that's cut short (only 5 of 16 bytes).
        let cut_at = bytes.len();
        bytes.extend_from_slice(&[0, 0, 0, 2, 0]);

        let mut reader = PcapReader::new(&bytes).unwrap();
        let first = reader.next().unwrap().unwrap();
        assert_eq!(first.data, &[1, 2, 3, 4]);
        let err = reader.next().unwrap().unwrap_err();
        assert_eq!(
            err,
            PcapError::TruncatedRecordHeader {
                at: cut_at,
                available: 5
            }
        );
        // Fused: no further items, no panic.
        assert!(reader.next().is_none());
    }

    #[test]
    fn malformed_truncated_record_data_is_error_not_panic() {
        let mut bytes = global_header(MAGIC_MICROS, 1);
        // Header claims 10 bytes of data, only 3 are present.
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&10u32.to_be_bytes());
        bytes.extend_from_slice(&10u32.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3]);

        let mut reader = PcapReader::new(&bytes).unwrap();
        let err = reader.next().unwrap().unwrap_err();
        assert_eq!(
            err,
            PcapError::TruncatedRecordData {
                at: GLOBAL_HEADER_LEN + RECORD_HEADER_LEN,
                needed: 10,
                available: 3
            }
        );
    }

    #[test]
    fn malformed_incl_len_exceeds_orig_len_is_error_not_panic() {
        let mut bytes = global_header(MAGIC_MICROS, 1);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&20u32.to_be_bytes()); // incl_len
        bytes.extend_from_slice(&5u32.to_be_bytes()); // orig_len < incl_len
        let mut reader = PcapReader::new(&bytes).unwrap();
        let err = reader.next().unwrap().unwrap_err();
        assert_eq!(
            err,
            PcapError::InclLenExceedsOrigLen {
                at: GLOBAL_HEADER_LEN,
                incl_len: 20,
                orig_len: 5
            }
        );
    }
}
