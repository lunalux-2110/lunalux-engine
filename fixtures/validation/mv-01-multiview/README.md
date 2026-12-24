# MV-01 — the multiviewer walking skeleton, measured

Machine: **prawnstar**, MacBook Air (M2, fanless, `Mac14,2`), rendering on
the integrated GPU (`Apple M2`, Metal). Binary:
`target/release/lunalux-multiview`. Every arm is inside the project's 45 s
cap; no soak was run or authorised.

| file | what it was |
|---|---|
| `acceptance-2x2-three-streams.{log,png}` | 45 s, three 1080p60 in a 2x2, fourth tile empty |
| `acceptance-custom-layout.{log,png}` | 15 s, one large tile + three small, from a layout file |
| `acceptance-nmos-patch.{log,png}` | 40 s, one tile fed by hand and one routed to over IS-05 |
| `envelope-N.log` | 15 s each, N synthetic 1080p60 streams in a 3x3 |

## The loopback caveat, which changes how every number here reads

**These arms generate their own streams on `lo0`, so the senders are on the
same machine as the receiver and the composition.** That makes this a
measurement of *this Mac doing all three jobs at once*, not of a
multiviewer fed from the network — and M4-08 established that on `lo0`
Darwin charges the capture tap to the thread handing the frame to
`bpf_tap`, which is the **sender**. A loopback arm therefore slows its own
senders in a way a real one never does.

Read these as a lower bound on stream count. What they are good for is the
*split*: which counter moves first.

## The envelope

Per stream, 15 s, 1920x1080 at 60 fps, all in one process:

| streams | frames ok each | per-stream fps | **total fps** | repeats | consumer drops | packets lost | upload/frame |
|---|---|---|---|---|---|---|---|
| 1 | 902 | 60.1 | 60.1 | 6 | 55 | **0** | 0.95 ms |
| 2 | 811, 810 | 54.0 | 108.0 | 182 | 4 | **0** | 1.19 ms |
| 3 | 552, 548, 546 | 36.5 | 109.7 | 1012 | 5 | **0** | 1.36 ms |
| 4 | ~378 | 25.1 | 100.7 | 2005 | 8 | **0** | 1.66 ms |
| 5 | ~297 | 19.8 | 99.0 | 2922 | 0 | **0** | 1.89 ms |
| 6 | ~250 | 16.6 | 99.8 | 3773 | 0 | **0** | 1.85 ms |

**The total column is the finding.** From two streams upward this machine
delivers the same ~100–110 complete 1080p frames a second however they are
divided up. Adding a seventh tile does not add throughput; it subdivides
what there is. Each stream's *own* rate falls off the 60 fps target from
three streams on, which is what the repeat counter is counting — the pacer
had no new frame and showed the last one again.

**It is not the composition that runs out.** Three independent counters say
so, and they all say it at once:

- `packets lost` is **0** in every arm, as are `drops`, `kernel-tap drops`
  and `no buffer`. Nothing that arrived was thrown away.
- `consumer drops` — the display failing to keep up with frames it was
  given — is 0–8 per arm and **falls to zero** at five and six streams,
  which is the opposite of what a GPU ceiling looks like.
- Upload cost per stream grows gently (0.95 → 1.89 ms). At six streams
  that is ~11 ms of a 16.7 ms frame period *if every stream ran at rate* —
  affordable, and consistent with M4-14's 1.26 ms at 1080p.

So what saturates is the **frame supply**: senders and the receive path
sharing one fanless M2, exactly the "both at once works with no margin"
envelope P-06 certified for this machine. A multiviewer fed from the
network does not pay the sender half, and the number that will bind there
is the 10 GbE wall — three 1080p60 at ~2.7–3.0 Gb/s each — which is where
the brief expected to land and why C-01 exists.

## The acceptance arms

**Three 1080p60 in a 2x2, 45 s** (`acceptance-2x2-three-streams.log`):
0 packets lost, 0 drops, 0 kernel-tap drops on all three; 0 and 1 consumer
drops. Three tiles with pictures, the fourth an honest empty with its own
card, and a label on every tile. **95–96 frames of each ~1780 were
damaged**, and that is not this brief's doing — see below.

**The damaged frames are the synthetic sender on loopback, and they
predate this work.** Unmodified `viewer-dev` at the same geometry, same
duration, same machine:

```
viewer-dev --synthetic --streams 1 --width 1920 --height 1080 \
           --synthetic-fps 60 --duration 15
  → 903 frames ok, 51 damaged, 0 lost in 0 events, 51 resyncs
lunalux-multiview envelope-1 (identical arm)
  → 902 frames ok, 51 damaged, 0 lost in 0 events
```

Same numbers to within one frame, on a code path MV-01 does not touch. The
signature — zero packet loss, one sequence resync per damaged frame, a
constant ~5.3% of frames whatever the stream count — says the generator's
RTP sequence jumps rather than that anything was lost in transit. It wants
its own brief; M4-08 already recorded that `lo0` cannot carry 1080p60 at
rate, and this looks like the same wall from the other side.

**The custom layout** (`acceptance-custom-layout.png`) is
`tools/lunalux-multiview/layouts/one-plus-three.lmv` rendered as written:
`Programme` across the left three quarters, `Camera 1`–`3` stacked down the
right quarter at thirds, each picture letterboxed inside its own tile and
each tile carrying its label.

**Both doors at once** (`acceptance-nmos-patch.png`): tile 1 filled from
the command line, tile 2 filled by an IS-05 `activate_immediate` PATCH
against this machine's node with nothing typed into the tool — the routed
stream arrived with **0 damaged, 0 lost** — and tiles 3 and 4 still honest
empties.

## Identity and lifecycle, as run

Against a Bench on a scratch config hosting the node service:

| | |
|---|---|
| four tiles advertised as `multiview.Tile 1`…`4`, before anything was routed | PASS |
| IS-05 patch fills the tile, nothing typed | PASS |
| relabel a tile in the layout file → label moves, UUID `ea132d43…` unchanged | PASS |
| change a tile's *key* → a different resource (`62b8d4ac…`), untouched tiles keep theirs | PASS |
| a tile filled by hand survives a controller's "not receiving" and says why | PASS |
| `kill -9` → tiles gone in **40 s** (bound: 30 s lease + 15 s poll + 3 s sweep) | PASS |

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-01-multiview/`.*
