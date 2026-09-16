//! ST 2110-22 payload framing: a codec-agnostic RTP payload format for
//! compressed video.
//!
//! ADR 0026 decision 1 — **the framing is ours and codec-agnostic**. Nothing
//! in this module knows what a coded byte means. It carries a codec's own
//! packets across RTP, splits the ones too big for the path's MTU, puts them
//! back together, and says which ones did not survive. That is exactly the
//! part of a compressed essence LunaLux can implement openly (ADR 0015 §1:
//! "framing is not the codec"), and it is what lets this engine receive,
//! identify and *measure* any conformant -22 stream whether or not a plugin
//! for its codec is installed.
//!
//! # The problem this format exists to solve
//!
//! C-01 measured it rather than guessing: **a coded block can be bigger than
//! the packet boundary the encoder was asked for, and asking for a smaller
//! boundary does not bound it.** PyroWave's smallest indivisible unit is a
//! coded 32×32 block, and the worst one observed was **1592 bytes** — larger
//! than a standard 1500-byte MTU — at every requested boundary from 700 to
//! 1400. So a payload format that assumes one coded unit fits one packet
//! would fragment or drop on content as innocent as a test pattern.
//!
//! ADR 0026 decision 2 therefore requires block continuation from day one,
//! and this is it: a coded unit may span any number of packets, each
//! carrying its own offset within the unit.
//!
//! # The payload header
//!
//! Eight bytes, big-endian, in front of every payload:
//!
//! ```text
//! byte:    0        1        2        3        4        5        6        7
//!        +--------+--------+-----------------+-----------------+-----------------+
//!        |V=1|flgs|  rsvd  |  Ext Seq Num    |   Unit Index    |  Offset in Unit |
//!        +--------+--------+-----------------+-----------------+-----------------+
//!         \_/ \__/
//!          |    |
//!       version flags:  S = this packet carries the unit's first byte
//!        (4b)   (4b)    E = this packet carries the unit's last byte
//!                       F = this packet is the frame's last  (= the RTP marker)
//! ```
//!
//! - **Extended sequence number** is the 2110-20 trick, reused unchanged: the
//!   high 16 bits of a 32-bit packet counter whose low half is the RTP
//!   sequence number, so loss is detectable past 65 536 packets. It is what
//!   lets [`crate::reassemble::FrameAssembler`] — which is already
//!   codec-agnostic — run the frame lifecycle for a -22 stream with no
//!   changes at all.
//! - **Unit index** counts coded units within the frame, from zero. It is
//!   redundant with the offset in a lossless world and is the whole of the
//!   loss story in a real one: it tells a receiver whether the packet in its
//!   hand continues the unit it was building or announces that the unit is
//!   gone.
//! - **Offset in unit** is where this fragment's bytes go within the unit,
//!   which is what makes a unit re-assemblable from packets that arrived out
//!   of order or not at all.
//! - **The frame's last packet carries `F`, and its RTP packet carries the
//!   marker bit** (ADR 0026 decision 2). Both, deliberately: the marker is
//!   what a 2110 receiver and every analyser on the network reads, and `F`
//!   is what survives into a pcap fixture replayed through this module with
//!   no RTP header in front of it.
//! - **The RTP timestamp is the frame's media time**, exactly as in -20.
//!   Nothing in this module reads it; the frame lifecycle does.
//!
//! # One unit per payload
//!
//! A payload carries a fragment of exactly one coded unit — never two small
//! units packed together. The codec has already chosen its packet sizes
//! (the ABI's `encode_begin` reports how many, `encode_take` hands them over
//! one at a time), and repacking them here would mean this module deciding
//! something the codec's rate control had already decided, for a saving of
//! eight bytes per packet on units that are ~1200 bytes to start with.
//!
//! # Sizes we chose
//!
//! [`MAX_CODED_UNIT_BYTES`] is 65 535 — what a 16-bit offset can address.
//! A codec whose units exceed that is refused by name at packetization
//! ([`CodedBuildError::UnitTooLong`]) rather than silently truncated, and
//! the receive side refuses the same size for the same reason. The precedent
//! is `MAX_DECLARED_PACKET_BUFFER_BYTES` in frame-model.md: a number that
//! arrives from the network sizes an allocation only within a ceiling we
//! chose.

use thiserror::Error;

/// Bytes of payload header in front of every -22 payload.
pub const HEADER_LEN: usize = 8;

/// The payload format version this module writes and reads.
///
/// Four bits, so there are fifteen more. A receiver that meets a version it
/// does not know refuses the packet by name ([`CodedParseError::Version`])
/// instead of interpreting the rest of the header as if it understood it.
pub const VERSION: u8 = 1;

/// The largest coded unit this format can carry: what a 16-bit offset
/// addresses.
///
/// Far above anything measured — C-01's worst coded block was 1592 bytes,
/// and a whole 8000-byte jumbo packet is an eighth of this — so it bounds
/// the format without bounding any codec we know of.
pub const MAX_CODED_UNIT_BYTES: usize = 65_535;

/// Flag bits in the low nibble of byte 0.
const FLAG_UNIT_START: u8 = 0b1000;
const FLAG_UNIT_END: u8 = 0b0100;
const FLAG_FRAME_END: u8 = 0b0010;

/// One -22 payload header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodedHeader {
    /// Payload format version; [`VERSION`] for anything this engine wrote.
    pub version: u8,
    /// This packet carries the first byte of its coded unit.
    pub unit_start: bool,
    /// This packet carries the last byte of its coded unit.
    pub unit_end: bool,
    /// This packet is the last of its frame — the same statement the RTP
    /// marker bit makes, carried in the payload so it survives without one.
    pub frame_end: bool,
    /// High 16 bits of the 32-bit packet counter whose low half is the RTP
    /// sequence number.
    pub ext_seq_num: u16,
    /// Which coded unit of this frame, counting from zero.
    pub unit: u16,
    /// Where this fragment's bytes belong within that unit.
    pub offset: u16,
}

impl CodedHeader {
    /// A header for a packet carrying a whole unit on its own.
    pub fn whole_unit(ext_seq_num: u16, unit: u16, frame_end: bool) -> Self {
        Self {
            version: VERSION,
            unit_start: true,
            unit_end: true,
            frame_end,
            ext_seq_num,
            unit,
            offset: 0,
        }
    }
}

/// A parsed payload: its header, and the coded bytes behind it (borrowed,
/// never copied).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodedPayload<'a> {
    pub header: CodedHeader,
    /// This fragment's coded bytes. Opaque: only a codec plugin knows what
    /// they mean.
    pub data: &'a [u8],
}

/// Why a payload could not be read.
///
/// Malformed network data is expected input (`conventions.md`), so each of
/// these is a value a counter can be attached to, never a panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CodedParseError {
    #[error("payload too short for a -22 header: {len} bytes, need {HEADER_LEN}")]
    TooShort { len: usize },
    #[error("-22 payload version {found}, and this receiver speaks version {VERSION}")]
    Version { found: u8 },
    #[error(
        "-22 payload fragment runs past the unit ceiling: offset {offset} + {len} bytes exceeds \
         {MAX_CODED_UNIT_BYTES}"
    )]
    UnitOverflow { offset: u16, len: usize },
    #[error("-22 payload declares a unit start at offset {offset}, which is not the start")]
    StartNotAtZero { offset: u16 },
    #[error("-22 payload carries a header and no coded bytes")]
    Empty,
}

/// Why a payload could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CodedBuildError {
    #[error("buffer holds {capacity} bytes; this payload needs {needed}")]
    BufferTooSmall { capacity: usize, needed: usize },
    #[error(
        "coded unit is {len} bytes, and this payload format carries at most \
         {MAX_CODED_UNIT_BYTES}"
    )]
    UnitTooLong { len: usize },
    #[error("payload budget of {budget} leaves nothing for coded bytes (header is {HEADER_LEN})")]
    BudgetTooSmall { budget: usize },
    #[error("a payload with no coded bytes says nothing; refusing to build one")]
    Empty,
}

/// Reads a -22 payload header and the coded bytes behind it.
pub fn parse(bytes: &[u8]) -> Result<CodedPayload<'_>, CodedParseError> {
    if bytes.len() < HEADER_LEN {
        return Err(CodedParseError::TooShort { len: bytes.len() });
    }
    let version = bytes[0] >> 4;
    if version != VERSION {
        return Err(CodedParseError::Version { found: version });
    }
    let flags = bytes[0] & 0x0F;
    // byte 1 is reserved: written zero, ignored on receive, so a future
    // version can spend it without this one rejecting the traffic.
    let ext_seq_num = u16::from_be_bytes([bytes[2], bytes[3]]);
    let unit = u16::from_be_bytes([bytes[4], bytes[5]]);
    let offset = u16::from_be_bytes([bytes[6], bytes[7]]);
    let data = &bytes[HEADER_LEN..];

    if data.is_empty() {
        return Err(CodedParseError::Empty);
    }
    let unit_start = flags & FLAG_UNIT_START != 0;
    if unit_start && offset != 0 {
        return Err(CodedParseError::StartNotAtZero { offset });
    }
    if offset as usize + data.len() > MAX_CODED_UNIT_BYTES {
        return Err(CodedParseError::UnitOverflow {
            offset,
            len: data.len(),
        });
    }

    Ok(CodedPayload {
        header: CodedHeader {
            version,
            unit_start,
            unit_end: flags & FLAG_UNIT_END != 0,
            frame_end: flags & FLAG_FRAME_END != 0,
            ext_seq_num,
            unit,
            offset,
        },
        data,
    })
}

/// Writes a header and its coded bytes into `buf`, returning bytes written.
pub fn build_into(
    buf: &mut [u8],
    header: &CodedHeader,
    data: &[u8],
) -> Result<usize, CodedBuildError> {
    if data.is_empty() {
        return Err(CodedBuildError::Empty);
    }
    if header.offset as usize + data.len() > MAX_CODED_UNIT_BYTES {
        return Err(CodedBuildError::UnitTooLong {
            len: header.offset as usize + data.len(),
        });
    }
    let needed = HEADER_LEN + data.len();
    if buf.len() < needed {
        return Err(CodedBuildError::BufferTooSmall {
            capacity: buf.len(),
            needed,
        });
    }

    let mut flags = 0u8;
    if header.unit_start {
        flags |= FLAG_UNIT_START;
    }
    if header.unit_end {
        flags |= FLAG_UNIT_END;
    }
    if header.frame_end {
        flags |= FLAG_FRAME_END;
    }
    buf[0] = (header.version << 4) | flags;
    buf[1] = 0;
    buf[2..4].copy_from_slice(&header.ext_seq_num.to_be_bytes());
    buf[4..6].copy_from_slice(&header.unit.to_be_bytes());
    buf[6..8].copy_from_slice(&header.offset.to_be_bytes());
    buf[HEADER_LEN..needed].copy_from_slice(data);
    Ok(needed)
}

/// What one built payload came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketizedUnit {
    /// Bytes written into the caller's buffer, header included.
    pub len: usize,
    /// Coded bytes in this payload, header excluded — what a sender counts
    /// when it reports the essence's bitrate.
    pub coded_len: usize,
    /// True iff this payload carries the unit's last byte.
    pub is_unit_end: bool,
}

/// Splits one coded unit across as many payloads as the budget needs.
///
/// The whole of ADR 0026 decision 2's block continuation, in one iterator.
/// A unit that fits goes out in one packet with `S` and `E` both set; a
/// 1592-byte unit through a 1200-byte budget goes out in two, and a
/// 32 KiB one through a 1200-byte budget goes out in twenty-eight — with no
/// upper bound in the format beyond [`MAX_CODED_UNIT_BYTES`], because C-01
/// established that no codec-side bound exists to rely on.
#[derive(Debug)]
pub struct UnitPacketizer<'a> {
    unit: u16,
    data: &'a [u8],
    payload_budget: usize,
    offset: usize,
}

impl<'a> UnitPacketizer<'a> {
    /// `payload_budget` is the whole RTP payload including [`HEADER_LEN`] —
    /// the same number a 2110-20 sender means by it.
    pub fn new(unit: u16, data: &'a [u8], payload_budget: usize) -> Result<Self, CodedBuildError> {
        if data.is_empty() {
            return Err(CodedBuildError::Empty);
        }
        if data.len() > MAX_CODED_UNIT_BYTES {
            return Err(CodedBuildError::UnitTooLong { len: data.len() });
        }
        if payload_budget <= HEADER_LEN {
            return Err(CodedBuildError::BudgetTooSmall {
                budget: payload_budget,
            });
        }
        Ok(Self {
            unit,
            data,
            payload_budget,
            offset: 0,
        })
    }

    /// True once every byte of the unit has been packetized.
    pub fn is_done(&self) -> bool {
        self.offset >= self.data.len()
    }

    /// How many payloads this unit will take, which a sender needs *before*
    /// it starts — the -21 pacer's grid is built from the per-frame packet
    /// count (ADR 0026 decision 2), and a unit that spans packets is
    /// precisely the reason that count is not just the encoder's.
    pub fn packet_count(&self) -> usize {
        let per_packet = self.payload_budget - HEADER_LEN;
        self.data.len().div_ceil(per_packet)
    }

    /// Builds the next payload into `buf`. `last_unit_of_frame` sets the
    /// frame-end flag on the payload that is also this unit's last.
    ///
    /// `ext_seq` is the caller's **32-bit** sequence number for this
    /// packet, exactly as on the uncompressed path
    /// ([`crate::scanline::Packetizer::next_into`]): a -22 payload does not
    /// own sequencing either, the RTP header carries the low 16 bits and
    /// this payload's Extended Sequence Number carries the high 16, and
    /// **the split is done here rather than by the caller**.
    ///
    /// It used to take the high half already shifted. S-03 found what that
    /// costs on the raw path — a caller passing a constant `0` while the
    /// RTP header advanced underneath, so the number a receiver rebuilds
    /// sawed back to zero every 65,536 packets and `FrameAssembler` read
    /// it as a sender restart — and T-02, migrating the raw path, flagged
    /// this as the same loaded gun in the same drawer: one correct caller
    /// today, and a second one would be S-03 again on the compressed path.
    /// Taking the whole counter is what makes the mistake unspellable.
    /// Pass the same value the RTP header's `sequence_number` is taken
    /// from and both halves are right by construction.
    pub fn next_into(
        &mut self,
        ext_seq: u32,
        last_unit_of_frame: bool,
        buf: &mut [u8],
    ) -> Result<Option<PacketizedUnit>, CodedBuildError> {
        if self.is_done() {
            return Ok(None);
        }
        let per_packet = self.payload_budget - HEADER_LEN;
        let room = buf.len().saturating_sub(HEADER_LEN).min(per_packet);
        if room == 0 {
            return Err(CodedBuildError::BufferTooSmall {
                capacity: buf.len(),
                needed: HEADER_LEN + 1,
            });
        }
        let take = room.min(self.data.len() - self.offset);
        let chunk = &self.data[self.offset..self.offset + take];
        let is_unit_end = self.offset + take == self.data.len();

        let header = CodedHeader {
            version: VERSION,
            unit_start: self.offset == 0,
            unit_end: is_unit_end,
            frame_end: is_unit_end && last_unit_of_frame,
            ext_seq_num: (ext_seq >> 16) as u16,
            unit: self.unit,
            offset: self.offset as u16,
        };
        let len = build_into(buf, &header, chunk)?;
        self.offset += take;
        Ok(Some(PacketizedUnit {
            len,
            coded_len: take,
            is_unit_end,
        }))
    }
}

/// What one pushed payload did to the assembler's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnitStep {
    /// Coded units abandoned because of this packet: either it announced a
    /// unit the open one could not have led to, or it skipped units
    /// outright. Each one is a hole the decoder will fill deterministically
    /// (the ABI's contract), never a torn frame.
    pub units_lost: u32,
    /// A whole coded unit is ready: read it from
    /// [`UnitAssembler::completed`] before the next push.
    pub complete: bool,
    /// The payload was not usable at all — a fragment that continued
    /// nothing. Counted separately from `units_lost`, which is about coded
    /// units, not packets.
    pub orphaned: bool,
}

/// Reassembles coded units from the payloads of one frame.
///
/// Deliberately *not* a frame lifecycle: [`crate::reassemble::FrameAssembler`]
/// already owns that, is already codec-agnostic (it reads sequence numbers,
/// timestamps and the marker bit and nothing else), and runs a -22 stream
/// unchanged. This type owns the one thing that is new — turning fragments
/// back into the codec's own packets — and is told where the frame
/// boundaries are by whoever owns the lifecycle.
///
/// # What it does about loss
///
/// The ABI promises the decoder tolerates loss: missing regions come back
/// filled deterministically rather than torn. So the honest thing for this
/// type to do with a damaged unit is **not hand it over**. A unit with a
/// hole in it is not a slightly-worse unit, it is coded bytes with a gap,
/// and feeding one to a decoder would be asking it to interpret rubbish.
/// A dropped unit is counted and the decoder simply never hears about it.
#[derive(Debug)]
pub struct UnitAssembler {
    /// Scratch for the unit being rebuilt. Allocated once, never grown.
    scratch: Vec<u8>,
    /// Bytes of `scratch` filled so far, when a unit is open.
    filled: usize,
    /// The unit index currently being rebuilt.
    open: Option<u16>,
    /// The next unit index expected to start, so skipped units are visible.
    next_unit: u16,
    units_completed: u64,
    units_lost: u64,
}

impl UnitAssembler {
    /// Allocates scratch for a unit of up to `max_unit_bytes`, capped at
    /// [`MAX_CODED_UNIT_BYTES`].
    ///
    /// Sized up front and never grown: a receiver allocating per unit at
    /// 928 units a frame and 60 frames a second would be allocating 55 000
    /// times a second on the hot path, which packet-model.md rule 1 forbids.
    pub fn new(max_unit_bytes: usize) -> Self {
        Self {
            scratch: vec![0u8; max_unit_bytes.clamp(1, MAX_CODED_UNIT_BYTES)],
            filled: 0,
            open: None,
            next_unit: 0,
            units_completed: 0,
            units_lost: 0,
        }
    }

    /// Bytes the scratch can hold: the largest coded unit this assembler
    /// will rebuild.
    pub fn capacity(&self) -> usize {
        self.scratch.len()
    }

    /// Whole coded units handed over since this assembler was made.
    pub fn units_completed(&self) -> u64 {
        self.units_completed
    }

    /// Coded units abandoned since this assembler was made.
    pub fn units_lost(&self) -> u64 {
        self.units_lost
    }

    /// The unit completed by the most recent [`push`](Self::push), valid
    /// until the next one.
    pub fn completed(&self) -> &[u8] {
        &self.scratch[..self.filled]
    }

    /// Start a new frame, abandoning any unit still open.
    ///
    /// Returns units lost by doing so — a frame that ended mid-unit lost
    /// that unit, and saying so is the difference between honest damage
    /// accounting and a silent hole.
    pub fn start_frame(&mut self) -> u32 {
        let lost = u32::from(self.open.is_some());
        self.units_lost += u64::from(lost);
        self.open = None;
        self.filled = 0;
        self.next_unit = 0;
        lost
    }

    /// Offer one payload to the assembler.
    pub fn push(&mut self, payload: &CodedPayload<'_>) -> UnitStep {
        let mut step = UnitStep::default();
        let header = &payload.header;

        if header.unit_start {
            // A unit still open when the next one starts never finished.
            if self.open.is_some() {
                step.units_lost += 1;
            }
            // Units between the last one we saw and this one are simply
            // gone — the packets carrying them were lost entirely.
            step.units_lost += u32::from(header.unit.wrapping_sub(self.next_unit));
            self.open = Some(header.unit);
            self.filled = 0;
        } else {
            // A continuation is only usable if it continues exactly what is
            // open, at exactly the byte we are waiting for.
            match self.open {
                Some(open) if open == header.unit && header.offset as usize == self.filled => {}
                Some(_) => {
                    step.units_lost += 1;
                    step.orphaned = true;
                    self.open = None;
                    self.filled = 0;
                    self.units_lost += u64::from(step.units_lost);
                    self.next_unit = header.unit.wrapping_add(1);
                    return step;
                }
                None => {
                    // Mid-unit packets for a unit whose start we never saw.
                    step.orphaned = true;
                    self.units_lost += u64::from(step.units_lost);
                    return step;
                }
            }
        }

        let end = self.filled + payload.data.len();
        if end > self.scratch.len() {
            // A unit bigger than this receiver will rebuild. Refused by
            // name rather than truncated into something a decoder would
            // read as valid: the ceiling is ours, and exceeding it is the
            // sender's business to hear about, not the decoder's to eat.
            step.units_lost += 1;
            step.orphaned = true;
            self.open = None;
            self.filled = 0;
            self.next_unit = header.unit.wrapping_add(1);
            self.units_lost += u64::from(step.units_lost);
            return step;
        }
        self.scratch[self.filled..end].copy_from_slice(payload.data);
        self.filled = end;

        if header.unit_end {
            self.open = None;
            self.next_unit = header.unit.wrapping_add(1);
            self.units_completed += 1;
            step.complete = true;
        }
        self.units_lost += u64::from(step.units_lost);
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(header: CodedHeader, data: &[u8]) -> (usize, CodedHeader, Vec<u8>) {
        let mut buf = [0u8; 256];
        let len = build_into(&mut buf, &header, data).expect("builds");
        let parsed = parse(&buf[..len]).expect("parses");
        (len, parsed.header, parsed.data.to_vec())
    }

    #[test]
    fn a_header_round_trips_every_field() {
        let header = CodedHeader {
            version: VERSION,
            unit_start: true,
            unit_end: false,
            frame_end: false,
            ext_seq_num: 0xBEEF,
            unit: 0x1234,
            offset: 0,
        };
        let (len, back, data) = round_trip(header, &[1, 2, 3, 4]);
        assert_eq!(len, HEADER_LEN + 4);
        assert_eq!(back, header);
        assert_eq!(data, vec![1, 2, 3, 4]);
    }

    #[test]
    fn the_wire_bytes_are_exactly_what_the_doc_comment_draws() {
        let mut buf = [0u8; 16];
        let header = CodedHeader {
            version: VERSION,
            unit_start: true,
            unit_end: true,
            frame_end: true,
            ext_seq_num: 0x0102,
            unit: 0x0304,
            offset: 0,
        };
        let len = build_into(&mut buf, &header, &[0xAA]).expect("builds");
        assert_eq!(
            &buf[..len],
            &[
                0x1E, // version 1, S|E|F set
                0x00, // reserved
                0x01, 0x02, // ext seq
                0x03, 0x04, // unit
                0x00, 0x00, // offset
                0xAA, // the coded byte
            ]
        );
    }

    #[test]
    fn a_version_we_do_not_speak_is_refused_by_name() {
        let mut buf = [0u8; 16];
        build_into(&mut buf, &CodedHeader::whole_unit(1, 0, true), &[9]).expect("builds");
        buf[0] = (2 << 4) | (buf[0] & 0x0F);
        assert_eq!(
            parse(&buf[..9]).unwrap_err(),
            CodedParseError::Version { found: 2 }
        );
    }

    #[test]
    fn malformed_payloads_are_values_not_panics() {
        assert_eq!(
            parse(&[0x10, 0, 0, 0]).unwrap_err(),
            CodedParseError::TooShort { len: 4 }
        );
        assert_eq!(
            parse(&[0x1E, 0, 0, 0, 0, 0, 0, 0]).unwrap_err(),
            CodedParseError::Empty
        );
        // S set, but the offset says this is not the start.
        assert_eq!(
            parse(&[0x18, 0, 0, 0, 0, 0, 0, 5, 1]).unwrap_err(),
            CodedParseError::StartNotAtZero { offset: 5 }
        );
    }

    #[test]
    fn building_refuses_what_it_cannot_carry() {
        let mut small = [0u8; 4];
        assert_eq!(
            build_into(&mut small, &CodedHeader::whole_unit(0, 0, false), &[1]).unwrap_err(),
            CodedBuildError::BufferTooSmall {
                capacity: 4,
                needed: 9
            }
        );
        let mut buf = [0u8; 32];
        assert_eq!(
            build_into(&mut buf, &CodedHeader::whole_unit(0, 0, false), &[]).unwrap_err(),
            CodedBuildError::Empty
        );
        assert_eq!(
            UnitPacketizer::new(0, &[1, 2, 3], HEADER_LEN).unwrap_err(),
            CodedBuildError::BudgetTooSmall { budget: HEADER_LEN }
        );
    }

    #[test]
    fn a_unit_that_fits_goes_out_whole() {
        let unit = vec![0x5A; 100];
        let mut p = UnitPacketizer::new(3, &unit, 1200).expect("a packetizer");
        assert_eq!(p.packet_count(), 1);
        let mut buf = [0u8; 1200];
        let built = p.next_into(7, true, &mut buf).unwrap().unwrap();
        assert_eq!(built.coded_len, 100);
        assert!(built.is_unit_end);
        assert!(p.is_done());

        let parsed = parse(&buf[..built.len]).expect("parses");
        assert!(parsed.header.unit_start && parsed.header.unit_end);
        assert!(parsed.header.frame_end, "the last unit closes the frame");
        assert_eq!(parsed.data, &unit[..]);
        assert!(p.next_into(8, true, &mut buf).unwrap().is_none());
    }

    #[test]
    fn the_frame_end_flag_is_only_on_the_last_unit_of_the_frame() {
        let unit = vec![1u8; 10];
        let mut buf = [0u8; 64];
        let mut p = UnitPacketizer::new(0, &unit, 64).unwrap();
        let built = p.next_into(0, false, &mut buf).unwrap().unwrap();
        assert!(!parse(&buf[..built.len]).unwrap().header.frame_end);
    }

    #[test]
    fn a_unit_assembler_rebuilds_what_a_packetizer_split() {
        let unit: Vec<u8> = (0..1592u32).map(|i| (i % 251) as u8).collect();
        let mut p = UnitPacketizer::new(0, &unit, 1200).expect("a packetizer");
        let mut asm = UnitAssembler::new(MAX_CODED_UNIT_BYTES);
        assert_eq!(asm.start_frame(), 0);

        let mut buf = [0u8; 1200];
        let mut complete = None;
        // The whole 32-bit counter now, stepping by one per packet exactly
        // as a sender's does; the packetizer takes the high half for the
        // payload header itself.
        let mut seq = 0u32;
        while let Some(built) = p.next_into(seq, true, &mut buf).unwrap() {
            seq += 1;
            let parsed = parse(&buf[..built.len]).expect("parses");
            let step = asm.push(&parsed);
            assert_eq!(step.units_lost, 0);
            if step.complete {
                complete = Some(asm.completed().to_vec());
            }
        }
        assert_eq!(complete.as_deref(), Some(&unit[..]));
        assert_eq!(asm.units_completed(), 1);
        assert_eq!(asm.units_lost(), 0);
    }

    #[test]
    fn a_frame_that_ends_mid_unit_reports_the_unit_it_lost() {
        let unit = vec![7u8; 3000];
        let mut p = UnitPacketizer::new(0, &unit, 1200).unwrap();
        let mut asm = UnitAssembler::new(MAX_CODED_UNIT_BYTES);
        asm.start_frame();
        let mut buf = [0u8; 1200];
        // One fragment of three, then the frame ends.
        let built = p.next_into(0, true, &mut buf).unwrap().unwrap();
        asm.push(&parse(&buf[..built.len]).unwrap());
        assert_eq!(asm.start_frame(), 1, "the open unit never finished");
        assert_eq!(asm.units_lost(), 1);
    }

    #[test]
    fn a_unit_larger_than_the_scratch_is_refused_not_truncated() {
        let unit = vec![3u8; 900];
        let mut p = UnitPacketizer::new(0, &unit, 512).unwrap();
        // A receiver that only ever expected 600-byte units.
        let mut asm = UnitAssembler::new(600);
        asm.start_frame();
        let mut buf = [0u8; 512];
        let mut lost = 0;
        while let Some(built) = p.next_into(0, true, &mut buf).unwrap() {
            let step = asm.push(&parse(&buf[..built.len]).unwrap());
            lost += step.units_lost;
            assert!(!step.complete, "a unit it cannot hold never completes");
        }
        assert_eq!(lost, 1);
        assert_eq!(asm.units_completed(), 0);
    }

    #[test]
    fn skipped_units_are_counted_when_the_next_one_starts() {
        let mut asm = UnitAssembler::new(1024);
        asm.start_frame();
        let mut buf = [0u8; 64];
        // Unit 0 arrives whole; units 1 and 2 are lost entirely; unit 3
        // arrives whole.
        for unit in [0u16, 3] {
            let len = build_into(
                &mut buf,
                &CodedHeader::whole_unit(unit, unit, unit == 3),
                &[1, 2, 3],
            )
            .unwrap();
            let step = asm.push(&parse(&buf[..len]).unwrap());
            assert!(step.complete);
            if unit == 3 {
                assert_eq!(step.units_lost, 2, "units 1 and 2 never arrived");
            }
        }
        assert_eq!(asm.units_lost(), 2);
        assert_eq!(asm.units_completed(), 2);
    }

    #[test]
    fn a_continuation_for_a_unit_we_never_saw_start_is_orphaned() {
        let mut asm = UnitAssembler::new(1024);
        asm.start_frame();
        let mut buf = [0u8; 64];
        let header = CodedHeader {
            version: VERSION,
            unit_start: false,
            unit_end: true,
            frame_end: false,
            ext_seq_num: 0,
            unit: 4,
            offset: 600,
        };
        let len = build_into(&mut buf, &header, &[9, 9]).unwrap();
        let step = asm.push(&parse(&buf[..len]).unwrap());
        assert!(step.orphaned);
        assert!(!step.complete);
        assert_eq!(asm.units_completed(), 0);
    }

    #[test]
    fn packet_count_is_known_before_any_packet_is_built() {
        // The number the -21 pacer's grid needs at frame start.
        let unit = vec![0u8; 1592];
        let p = UnitPacketizer::new(0, &unit, 1200).unwrap();
        assert_eq!(p.packet_count(), 2);
        let p = UnitPacketizer::new(0, &unit, 8008).unwrap();
        assert_eq!(p.packet_count(), 1);
        let p = UnitPacketizer::new(0, &unit, 208).unwrap();
        assert_eq!(p.packet_count(), 8);
    }

    #[test]
    fn the_unit_ceiling_is_refused_at_both_ends() {
        let too_big = vec![0u8; MAX_CODED_UNIT_BYTES + 1];
        assert_eq!(
            UnitPacketizer::new(0, &too_big, 1200).unwrap_err(),
            CodedBuildError::UnitTooLong {
                len: MAX_CODED_UNIT_BYTES + 1
            }
        );
    }
}
