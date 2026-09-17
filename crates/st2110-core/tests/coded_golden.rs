//! Golden vectors for the ST 2110-22 payload format.
//!
//! Three things C-01 said would decide whether this format works, asserted
//! against bytes written out by hand rather than against the packetizer's
//! own opinion of itself:
//!
//! 1. **A coded block split across three packets**, header by header, byte
//!    by byte. If the continuation mechanism is wrong, this is where it
//!    shows, and a hand-written expectation is the only thing that can tell
//!    "the packetizer and the assembler agree" apart from "both are right".
//! 2. **The same block with its middle packet lost.** ADR 0026 and the
//!    codec ABI both promise loss is contracted, not catastrophic: the unit
//!    is dropped whole, the receiver says so, and the units around it are
//!    untouched.
//! 3. **1592 bytes through a 1200-byte boundary.** C-01's measured worst
//!    case — a coded 32×32 block larger than a standard MTU — arriving
//!    intact is the acceptance criterion the whole format exists for.
//!
//! The vectors are computed here from a stated rule rather than checked in
//! as files: the payload is `data[i] = (i * 7 + 11) mod 251`, which is
//! reproducible in one line in any language, and 251 being prime means no
//! period divides a packet boundary and hides a copy that lands at the
//! wrong offset.

use st2110_core::coded::{
    self, CodedHeader, CodedPayload, UnitAssembler, UnitPacketizer, HEADER_LEN, VERSION,
};

/// The rule the doc comment states. Any byte at any offset is checkable
/// against it by hand.
fn coded_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 7 + 11) % 251) as u8).collect()
}

/// Packetizes one unit and returns each payload's wire bytes.
fn packetize(unit_index: u16, unit: &[u8], budget: usize, last_of_frame: bool) -> Vec<Vec<u8>> {
    let mut p = UnitPacketizer::new(unit_index, unit, budget).expect("a packetizer");
    let mut out = Vec::new();
    let mut buf = vec![0u8; budget];
    // One whole 16-bit period per payload, so the *high* half — the field
    // these vectors pin — still reads 0, 1, 2. `next_into` takes the
    // caller's 32-bit counter and does the split itself since MV-05's
    // rider, and the golden bytes below are unchanged from when the caller
    // did the shift: the split moved, the wire did not. `scanline.rs`'s
    // golden vector says the same thing the same way.
    let mut seq = 0u32;
    while let Some(built) = p.next_into(seq, last_of_frame, &mut buf).expect("builds") {
        out.push(buf[..built.len].to_vec());
        seq = seq.wrapping_add(1 << 16);
    }
    assert_eq!(out.len(), p.packet_count(), "packet_count promised this");
    out
}

/// Feeds payloads to an assembler and collects whatever units come out.
fn assemble(asm: &mut UnitAssembler, packets: &[Vec<u8>]) -> (Vec<Vec<u8>>, u32) {
    let mut units = Vec::new();
    let mut lost = 0;
    for packet in packets {
        let parsed = coded::parse(packet).expect("a parseable payload");
        let step = asm.push(&parsed);
        lost += step.units_lost;
        if step.complete {
            units.push(asm.completed().to_vec());
        }
    }
    (units, lost)
}

/// A block split across exactly three packets, asserted header by header.
///
/// 300 bytes of coded data through a budget of 108 (100 payload bytes after
/// the 8-byte header) is three packets: 100, 100, 100.
#[test]
fn a_block_split_across_three_packets_is_exactly_these_bytes() {
    let unit = coded_bytes(300);
    let packets = packetize(5, &unit, HEADER_LEN + 100, false);
    assert_eq!(packets.len(), 3);

    // Packet 1: S set, E clear, offset 0.
    assert_eq!(
        packets[0][..HEADER_LEN],
        [
            (VERSION << 4) | 0b1000, // S
            0x00,                    // reserved
            0x00,
            0x00, // ext seq 0
            0x00,
            0x05, // unit 5
            0x00,
            0x00, // offset 0
        ]
    );
    assert_eq!(&packets[0][HEADER_LEN..], &unit[0..100]);

    // Packet 2: neither S nor E, offset 100.
    assert_eq!(
        packets[1][..HEADER_LEN],
        [
            (VERSION << 4), // no flags: the middle of a block
            0x00,
            0x00,
            0x01, // ext seq 1
            0x00,
            0x05,
            0x00,
            0x64, // offset 100
        ]
    );
    assert_eq!(&packets[1][HEADER_LEN..], &unit[100..200]);

    // Packet 3: E set, offset 200. F is clear: not the frame's last unit.
    assert_eq!(
        packets[2][..HEADER_LEN],
        [
            (VERSION << 4) | 0b0100, // E
            0x00,
            0x00,
            0x02, // ext seq 2
            0x00,
            0x05,
            0x00,
            0xC8, // offset 200
        ]
    );
    assert_eq!(&packets[2][HEADER_LEN..], &unit[200..300]);

    // And the round trip: the assembler gives back exactly what went in.
    let mut asm = UnitAssembler::new(4096);
    asm.start_frame();
    let (units, lost) = assemble(&mut asm, &packets);
    assert_eq!(units, vec![unit]);
    // Five, not zero, and correctly so: this vector's block is number 5,
    // and a frame whose first block to arrive is number 5 has lost blocks
    // 0 through 4 outright. Counting them is the behaviour — a receiver
    // that reported no loss here would be hiding four missing blocks
    // behind the fact that it never saw a packet from them.
    assert_eq!(lost, 5);
}

/// The same three packets with the middle one lost.
///
/// The contracted outcome: the unit is dropped whole and counted, the
/// receiver never hands a holed unit to a decoder, and the *next* unit is
/// unaffected — which is the difference between a dropped block (the
/// decoder's deterministic fill) and a torn frame.
#[test]
fn a_lost_middle_packet_drops_its_block_and_nothing_else() {
    let unit = coded_bytes(300);
    let next_unit = coded_bytes(64);
    let mut packets = packetize(0, &unit, HEADER_LEN + 100, false);
    packets.remove(1); // the wire ate it

    let mut asm = UnitAssembler::new(4096);
    asm.start_frame();

    let first = coded::parse(&packets[0]).expect("parses");
    assert!(!asm.push(&first).complete, "a start is not a finish");

    // The third packet continues a unit at offset 200 while the assembler
    // is waiting for byte 100. It cannot be used, and saying so is the
    // whole point.
    let third = coded::parse(&packets[1]).expect("parses");
    let step = asm.push(&third);
    assert!(!step.complete);
    assert!(step.orphaned);
    assert_eq!(step.units_lost, 1);
    assert_eq!(asm.units_completed(), 0, "no holed unit reached a decoder");

    // Block 1 arrives whole afterwards and is delivered normally.
    let following = packetize(1, &next_unit, HEADER_LEN + 100, true);
    let (units, lost) = assemble(&mut asm, &following);
    assert_eq!(lost, 0, "loss does not leak into the next block");
    assert_eq!(units, vec![next_unit]);
    assert_eq!(asm.units_lost(), 1);
    assert_eq!(asm.units_completed(), 1);
}

/// C-01's measured worst case: a 1592-byte coded block, which is larger
/// than a standard 1500-byte MTU, carried over a 1200-byte payload boundary
/// and arriving byte-identical.
///
/// The brief calls this the acceptance criterion, so it is asserted at the
/// payload level (here) as well as end to end through a real session.
#[test]
fn the_1592_byte_block_survives_a_1200_byte_boundary() {
    let unit = coded_bytes(1592);
    let packets = packetize(0, &unit, 1200, true);

    assert_eq!(packets.len(), 2, "1592 bytes in 1192-byte payloads");
    assert_eq!(packets[0].len(), 1200);
    assert_eq!(packets[1].len(), HEADER_LEN + (1592 - 1192));
    for packet in &packets {
        assert!(
            packet.len() <= 1200,
            "no packet exceeds the boundary that was asked for"
        );
    }

    // The frame-end flag lands on the last packet and nowhere else.
    assert!(!coded::parse(&packets[0]).unwrap().header.frame_end);
    assert!(coded::parse(&packets[1]).unwrap().header.frame_end);

    let mut asm = UnitAssembler::new(coded::MAX_CODED_UNIT_BYTES);
    asm.start_frame();
    let (units, lost) = assemble(&mut asm, &packets);
    assert_eq!(lost, 0);
    assert_eq!(units.len(), 1);
    assert_eq!(units[0], unit, "1592 bytes in, 1592 bytes out, identical");
}

/// The same block at every boundary C-01 tabulated, plus the jumbo case
/// that makes the problem disappear. The format has no opinion about which
/// of these a deployment chooses; it only has to be right at all of them.
#[test]
fn the_worst_block_reassembles_at_every_boundary_c01_measured() {
    let unit = coded_bytes(1592);
    for budget in [700usize, 900, 1200, 1400, 8000] {
        let packets = packetize(0, &unit, budget, true);
        let expected = 1592usize.div_ceil(budget - HEADER_LEN);
        assert_eq!(packets.len(), expected, "at a {budget}-byte boundary");

        let mut asm = UnitAssembler::new(coded::MAX_CODED_UNIT_BYTES);
        asm.start_frame();
        let (units, lost) = assemble(&mut asm, &packets);
        assert_eq!(lost, 0, "at a {budget}-byte boundary");
        assert_eq!(units[0], unit, "at a {budget}-byte boundary");
    }
}

/// A whole frame of blocks, one packet lost from the middle of each of two
/// of them, with everything else intact: the shape a real lossy link
/// produces, and the counters a session would publish from it.
#[test]
fn a_frame_of_blocks_accounts_for_every_one_of_them() {
    let budget = 1200;
    // Sized so that the blocks losing a packet have a *middle* packet to
    // lose: at a 1200-byte boundary these run from one packet to six.
    let units: Vec<Vec<u8>> = (0..12).map(|i| coded_bytes(1200 + i * 700)).collect();

    let mut wire: Vec<Vec<u8>> = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let last = index == units.len() - 1;
        let mut packets = packetize(index as u16, unit, budget, last);
        // Blocks 3 and 8 lose a middle packet, when they have one.
        if (index == 3 || index == 8) && packets.len() >= 3 {
            packets.remove(1);
        }
        wire.extend(packets);
    }

    let mut asm = UnitAssembler::new(coded::MAX_CODED_UNIT_BYTES);
    asm.start_frame();
    let (delivered, lost) = assemble(&mut asm, &wire);

    assert_eq!(lost, 2, "two blocks holed, two blocks dropped");
    assert_eq!(delivered.len(), 10);
    // Every block that survived is byte-identical; none is a neighbour's.
    let expected: Vec<&Vec<u8>> = units
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 3 && *i != 8)
        .map(|(_, u)| u)
        .collect();
    for (got, want) in delivered.iter().zip(expected) {
        assert_eq!(got, want);
    }
    assert_eq!(asm.units_completed(), 10);
    assert_eq!(asm.units_lost(), 2);
}

/// Reordering is not loss. A packet that arrives late but before its unit
/// was given up on is not something this format can use — the assembler is
/// strictly in-order by design — so the honest behaviour is to drop the
/// unit and say so, not to appear to work and deliver scrambled bytes.
#[test]
fn an_out_of_order_fragment_drops_its_block_rather_than_scrambling_it() {
    let unit = coded_bytes(300);
    let mut packets = packetize(0, &unit, HEADER_LEN + 100, true);
    packets.swap(1, 2);

    let mut asm = UnitAssembler::new(4096);
    asm.start_frame();
    let (delivered, lost) = assemble(&mut asm, &packets);
    assert!(delivered.is_empty(), "no scrambled unit was handed over");
    assert_eq!(lost, 1);
}

/// A payload built by hand, from the header layout in the module docs, is
/// read back as the module's own writer would have written it. This is the
/// vector that would catch an endianness or field-order change.
#[test]
fn a_hand_written_payload_parses_to_the_documented_fields() {
    let mut bytes = vec![
        (VERSION << 4) | 0b0110, // E and F, no S: the last fragment of a block
        0x00,                    // reserved
        0xAB,
        0xCD, // ext seq 0xABCD
        0x00,
        0x2A, // unit 42
        0x04,
        0x00, // offset 1024
    ];
    bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    let CodedPayload { header, data } = coded::parse(&bytes).expect("parses");
    assert_eq!(
        header,
        CodedHeader {
            version: VERSION,
            unit_start: false,
            unit_end: true,
            frame_end: true,
            ext_seq_num: 0xABCD,
            unit: 42,
            offset: 1024,
        }
    );
    assert_eq!(data, &[0xDE, 0xAD, 0xBE, 0xEF]);

    // And writing those fields back produces the same bytes.
    let mut out = [0u8; 32];
    let len = coded::build_into(&mut out, &header, data).expect("builds");
    assert_eq!(&out[..len], &bytes[..]);
}
