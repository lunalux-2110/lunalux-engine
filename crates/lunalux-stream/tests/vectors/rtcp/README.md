# RTCP Sender Report golden vectors (M5-01b)

Datagrams as they arrive on an RTCP port, laid out **from RFC 3550 §6.4
directly** and built outside this codebase — so `lunalux_stream::rtcp::
parse_sender_report` is compared against the specification rather than
against `build_sender_report`, which is the only other implementation of
this format in the tree and would agree with a shared mistake.

That distinction is the whole reason these files exist. Our own sender
emits exactly one shape: a Sender Report with no reception report blocks,
followed by an SDES carrying one CNAME. The reports a receiver most wants
to read come from senders that are *not* this one, and those carry
reception report blocks, padding, packet types we have no opinion about,
and a Receiver Report ahead of the Sender Report. Half the files below
are shapes our sender cannot produce.

## The fields every valid vector carries

One synchronisation source, described identically everywhere so a wrong
offset in the reader shows up as a wrong *value*, not as a plausible one:

| Field | Value | Also written as |
| --- | --- | --- |
| SSRC | `0x5EA10C01` | 1 587 612 673 |
| NTP timestamp | `0xE9A42B8C_80000000` | 3 919 850 380.5 s since 1900 = 2024‑03‑19 15:19:40.5 UTC |
| RTP timestamp | `0x0112A880` | 18 000 000 — exactly 200 s at 90 kHz |
| packet count | 1 234 567 | |
| octet count | 1 728 000 000 | |

The NTP fraction is exactly `0x80000000`, i.e. half a second: a reader
that divides by 10⁹ somewhere instead of shifting by 32 gets a visibly
wrong answer rather than a slightly wrong one. The RTP timestamp is a
whole number of seconds at the video clock rate for the same reason.

## Layout, from the RFC

Every RTCP packet begins with the same four bytes:

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|V=2|P|  count  |      PT       |             length            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

`length` is the packet's size **in 32-bit words, minus one**, so a
28-byte Sender Report declares 6. `count` is `RC`, the number of
reception report blocks, in five bits. A Sender Report (PT=200) follows
that header with its SSRC and 20 bytes of sender info — NTP (8), RTP (4),
packet count (4), octet count (4) — and then `RC` blocks of 24 bytes
each. Receiver Report is PT=201, SDES is PT=202.

## The files

| File | Bytes | What it is |
| --- | ---: | --- |
| `sr_bare.bin` | 28 | A Sender Report alone: RC=0, no compound. The minimum. |
| `sr_sdes_compound.bin` | 68 | SR + SDES/CNAME — the shape a well-behaved sender emits, ours included. |
| `sr_two_report_blocks.bin` | 100 | RC=2, then SDES. A sender that also receives; the blocks must be skipped **by length**, and the SR's own fields must still read correctly behind them. |
| `sr_padded_compound.bin` | 56 | SR + an SDES with the P bit set and four pad bytes, the last of which is the count. |
| `rr_then_sr.bin` | 60 | A Receiver Report first, then the Sender Report. Legal per §6.1, and the case that proves the reader *walks* the compound instead of assuming the SR is at byte 0. |
| `bad_version.bin` | 28 | `sr_bare.bin` with V=1. |
| `truncated_sender_info.bin` | 20 | `sr_bare.bin` cut mid-sender-info: the declared length no longer fits. |
| `length_overrun.bin` | 28 | A length field claiming 244 bytes inside a 28-byte datagram. |
| `lying_report_count.bin` | 28 | RC=31 — 744 bytes of reception report blocks that are not there — inside a 28-byte packet. A reader that trusted `count` instead of `length` would read 744 bytes of somebody else's memory. |
| `rtp_not_rtcp.bin` | 300 | An ST 2110-30 media packet that arrived on the RTCP port. Version 2 and well-formed as RTP; it must be rejected for what it is, not parsed as a report. |

The five malformed files are the point of the exercise as much as the
five valid ones: conventions.md's rule is that malformed network data is
*expected* input, so each must come back as a named error with a position,
never a panic and never a plausible-looking report.

## How they were made

```python
import struct

def hdr(pt, count, words, padding=False):
    b0 = (2 << 6) | (0x20 if padding else 0) | (count & 0x1F)
    return bytes([b0, pt]) + struct.pack(">H", words)

def sender_info(ssrc, ntp, rtp, packets, octets):
    return struct.pack(">IQIII", ssrc, ntp, rtp, packets, octets)

def rr_block(ssrc, frac, cumulative, ext_seq, jitter, lsr, dlsr):
    loss = ((frac & 0xFF) << 24) | (cumulative & 0xFFFFFF)
    return struct.pack(">IIIIII", ssrc, loss, ext_seq, jitter, lsr, dlsr)

def sdes(ssrc, cname):
    chunk = struct.pack(">I", ssrc) + bytes([1, len(cname)]) + cname + b"\x00"
    while len(chunk) % 4:
        chunk += b"\x00"
    return hdr(202, 1, (4 + len(chunk)) // 4 - 1) + chunk

SSRC, NTP, RTP = 0x5EA10C01, 0xE9A42B8C_80000000, 0x0112A880
PKTS, OCTETS = 1_234_567, 1_728_000_000

bare = hdr(200, 0, 6) + sender_info(SSRC, NTP, RTP, PKTS, OCTETS)
```

`tests/rtcp_golden.rs` states these numbers again, in Rust, and demands
that `parse_sender_report` produce them from the bytes.
