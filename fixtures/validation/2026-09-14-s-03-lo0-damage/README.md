# S-03 — the `lo0` damage signature, diagnosed

Machine: **prawnstar**, MacBook Air (M2, fanless, `Mac14,2`), macOS 26.6.
Every arm is 15 s, inside the project's 45 s cap; no soak was run or
authorised.

## The finding in one line

The `--synthetic` generator wrote a **constant `0`** into the ST 2110-20
payload header's Extended Sequence Number while the RTP header's 16-bit
sequence number wrapped underneath it, so the 32-bit sequence number a
receiver rebuilds from the pair (RFC 4175) sawed back to zero every
**65,536 packets**. The assembler correctly reads a 65,535-packet
backward jump as the sequence space restarting: it resyncs, closes the
open frame damaged, and charges **no loss**, because a restart's gap is
unknowable and counting it would be fiction.

**It was never `lo0`, and never the pacing loop.** It was one argument.

## The law, measured

Damaged frames `== ` resyncs `== floor(packets / 65,536)`, in every
configuration, with `packets_lost == 0` throughout.

| arm | packets | ÷ 65,536 | resyncs | damaged |
|---|---:|---:|---:|---:|
| 1080p60, 1 stream | 3,373,148 | 51.5 | **51** | **51** |
| 1080p60, 3 streams (each) | 1,913,012 | 29.2 | **29** | **29** |
| 720p60, 1 stream | 1,499,883 | 22.9 | **22** | **22** |
| MV-01's archived `envelope-3.log` | 2,064,841 | 31.5 | — | **31** |
| **control:** real sender (`lunalux-pattern` → `probe live`) | 4,415,040 | 67.4 | **0** | **0** |

The last row is the one that localises it. `lunalux-stream::sender` — the
production TX path — crosses **67** wraps on the same `lo0`, at the same
geometry and rate, with zero resyncs and zero damage. It has always
carried both halves of the counter. So the defect was never in the send
path, the receive path, reassembly, or the interface: only in
`lunalux-view`'s in-process test generator.

## The log evidence

`before-1080p60-1stream.jsonl` is the S-01 run log of the flagged arm.
Its `frame_damaged` and `sequence_resync` events arrive at the *same
millisecond*, in equal counts, all run long, and the damage events say:

```
frame_damaged   1 frame(s) delivered with holes — 0 packet(s) missing
                packets_lost 0, loss_events 0, at_ext_seq null
sequence_resync the sequence space restarted 1 time(s)
```

**A frame damaged with zero packets missing** is the fingerprint of a
resync closing an open frame, not of anything lost in transit —
`at_ext_seq` is `null` because there was no loss event to point at.

## The second-order consequence, which is worse than the damage

A resync opens the continuation frame with `head_unproven == false` and
`missing == 0`, so when that frame's marker arrives it is delivered
**`Complete`** — while holding only the packets *after* the wrap, into a
freshly-cleared buffer. Every wrap therefore produced **two** bad frames:
one delivered damaged (counted) and one delivered whole with its head
missing (**not** counted). So `frames ok` on every past `--synthetic`
arm was over-counted by exactly the resync count — MV-01's "903 ok"
was 852 good frames and 51 headless ones.

## Re-baseline

| arm | before | after |
|---|---|---|
| `viewer-dev --synthetic --streams 1`, 1080p60 | 903 ok / **51 damaged** / 0 lost / **51 resyncs**; 78 consumer drops | **903 ok / 0 damaged / 0 lost / 0 resyncs**; 6 consumer drops |
| `viewer-dev --synthetic --streams 3`, 1080p60 | 512/505/504 ok, **28–29 damaged** each | **509/504/513 ok, 0 damaged** each |
| `lunalux-multiview --layout 3x3 --synthetic 3` | 552/548/546 ok, **31 damaged** each (MV-01) | **513/507/509 ok, 0 damaged** each |
| 720p60, 1 stream | 903 ok / **22 damaged** / **22 resyncs** | **906 ok / 0 damaged / 0 resyncs** |

Back-to-back before/after at three streams received 1.90M packets each
way, so **throughput is unchanged**; what moved is the damage columns,
to exactly zero. The earlier MV-01 envelope numbers (36.5 fps/stream)
sit ~7% above today's (33.9) — that is run-to-run variance on a fanless
M2 across sessions, not the fix, and the loopback caveat below is why
neither number should be read as capacity.

**The rate estimator now works on synthetic arms.** Before, each resync
reset it, so a 15 s arm ended `sender not measured (too few frames)`
with 51 resets; after, it reports `sender 60.0760 fps, media +0.0 ppm,
0 estimator resets`. A measurement that was impossible on these arms is
now merely settling.

## Why this hid for months

It is a function of packet count alone, not of geometry or rate. The
everyday development picture is 64x36 — 12 packets a frame — so the
first wrap arrives after **91 seconds** of running. Nobody ran the dev
viewer that long without also changing something. At 1080p60 it arrives
every 0.25 s.

## The loopback caveat, which the fix does not remove

These arms generate their own streams in-process on `lo0`, and M4-08
established that Darwin charges a `lo0` capture tap to the thread
handing the frame to `bpf_tap` — the **sender**. A `--synthetic` arm
therefore slows its own generators in a way a network-fed receiver never
is. Read stream counts and frame rates from them as a lower bound on
frame *supply*, never as receive or compose capacity. This now also
stands in `crates/lunalux-view/src/synthetic.rs`'s module docs.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-14-s-03-lo0-damage/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-14-s-03-lo0-damage/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-14-s-03-lo0-damage/`.*
