# M5-01a acceptance — a 2110-30 tone, sent and received (2026-09-12)

Implementation session, dev M2 (`prawnstar`), loopback. Phase 1 of the
M5-01 brief: audio flows, loopback-proven. Phase 2 (RTCP SR consumption,
A/V pairing, measured skew, `viewer-dev` audio out) is not in this
evidence and was not built.

## The acceptance, in one line

**30 s of a 2110-30 tone: 30,014 packets sent, 30,014 delivered, 0 lost,
0 damaged, 30,014 verified sample-for-sample, every counter on both sides
zero.** `acceptance-30s.txt` is the run, in `--release`, which the report
line states so a debug number can never be mistaken for it.

| | |
|---|---:|
| duration | 30.0 s |
| packets sent / delivered | 30,014 / 30,014 |
| audio delivered | 30.014 s |
| packets lost (net) | **0** |
| payload errors, parse errors, duplicates, resyncs | **0** |
| pool exhaustion, RX drops, consumer drops | **0** |
| sender drops / late / send errors | **0 / 0 / 0** |
| Sender Reports | 30 (one a second, as declared) |
| arrival→delivery latency | p50 167 µs, p99 335 µs |

"Verified sample-for-sample" means the consumer recomputed what each
packet *should* contain from that packet's own RTP timestamp and the
`a=mediaclk:direct=` offset in the sender's SDP, and compared every
sample. The generator it compares against is transcribed independently
from `crates/st2110-core/tests/vectors/README.md`, not imported from the
sender — a test that imported the sender's generator would be a test of
whether the code equals itself.

## What is on the wire

`tone.sdp` and `wire-check-tone.txt` are the release binary driven end to
end (`lunalux-pattern tone --dest … --duration 10`), with an independent
Python listener counting datagrams:

```
packets=10018 rtcp=11 sizes=[300] rate=1000.1 pkt/s over 10.02s
seq gaps: {1: 10017}
rtp timestamp steps: {48: 10017}
```

Every datagram 300 bytes (12 B RTP header + 288 B of 48 stereo L24 sample
frames), exactly 1000 packets a second, every sequence gap 1, every RTP
timestamp step 48. That last column is the one worth dwelling on: a
2110-30 payload has no header of any kind, so a receiver's *only*
structural evidence is the sequence number and its only timing evidence
is the timestamp step. Both are exact here.

The description is the whole of what a receiver on another machine gets:

```
m=audio 45906 RTP/AVP 97
a=rtcp:45907
a=rtpmap:97 L24/48000/2
a=ptime:1
a=ts-refclk:localmac=64-4B-F0-14-1F-50
a=mediaclk:direct=0
```

Note what is *not* there: no `a=fmtp`. Depth, sample rate and channel
count are what `a=rtpmap` means, and an empty fmtp line would say nothing.

## Both essences from one sender

`both-essences.txt` is the case the `--with-tone` path exists for: one
sender session emitting 64x4p60 video and an L24 tone at once, received
by two independent sessions configured from one description. Video and
audio both clean, neither essence's packets disturbing the other's on the
shared TX queue.

**What this does not measure: the skew between them.** That is Phase 2 —
it needs the RTCP Sender Report *reader*, which does not exist yet. What
Phase 1 establishes is the arrangement the measurement will be made on:
one session, one epoch, two essences whose RTP timelines are both
functions of it, and one description declaring `a=mediaclk:direct=` for
each. The claim "they cannot drift apart" is structural (see
`the_two_essences_are_two_readings_of_one_clock` in
`crates/lunalux-stream/src/sender.rs`), not yet measured on the wire.

## Caveats, stated

- **Loopback only.** No NIC, no switch, no third-party device has seen
  this audio. Interop with the Blackmagic converter's 2110-30 is
  unattempted.
- **Stereo only.** Wider essences are implemented and unit-tested up to
  the 64-channel ceiling, but nothing wider than 2 channels has been on a
  wire. `channel-order` fmtp exotica is out of scope per the brief.
- **1 ms packets.** 125 µs is implemented and unit-tested; not run.
- The listener is a Python script, so its own scheduling bounds how
  precisely it can attribute arrival times. It is counting and parsing
  datagrams, not measuring pacing — the sender's own `late` and
  `missed boundaries` counters are the pacing instrument, and they are 0.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-12-m5-01a-audio-loopback/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-12-m5-01a-audio-loopback/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-12-m5-01a-audio-loopback/`.*
