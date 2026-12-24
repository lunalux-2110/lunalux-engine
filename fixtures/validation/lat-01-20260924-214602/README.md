# LAT-01 — pyrowave path latency, raw beside compressed (20260924-214602)

Machine: prawnstar. Pattern `latency` at 1920x1080@60, raw ST 2110-20 to
`127.0.0.1:20400`, pyrowave at 4 bpp to `127.0.0.1:20404`.
Wall: `lunalux-multiview --layout latency-pair`, raw left, compressed right.

## The reading

| | |
|---|---|
| **frames behind, read by eye (counter difference)** | **(pending — not read by a person)** |
| ruler steps between the bars | — |
| steady over the look | — |
| machine read of the snapshot | 1 frame(s) |
| the pair slipped at the source | no |



## The wall's own count of how steadily each tile was shown

A tile that repeats a frame on one refresh and skips one on the next is
momentarily one frame further behind, then back. Steady delay is these two
numbers staying small; a creeping one is them not pairing up.

```
[lunalux-pattern] shown 1158 / repeated 1 / skipped 4; upload 1.68 ms copy + 0.18 ms submit (worst 3.47 / 0.98) over 1158 frames
[lunalux-pattern (pyrowave)] shown 1157 / repeated 2 / skipped 2; upload 1.54 ms copy + 0.12 ms submit (worst 2.63 / 2.10) over 1157 frames
```

## What the number is

Both streams carry frame N in grid slot N (the pattern hands every frame to
both senders, and says so if that ever stops being true). So the offset
between the tiles is what the compressed path costs *after the source*:
reassembly to a whole coded frame, decode, and display. The encode happens
inside the sender's one-frame lookahead and is not in this number unless it
overruns a frame period, which the pattern reports as slipped slots.

## Files

| file | what it is |
|---|---|
| `raw.sdp`, `coded.sdp` | the two streams as the wall received them |
| `pattern.log` | the sender: both streams' stats, once a second |
| `wall.log` | the multiviewer |
| `wall.png` | the wall, as shown, 10 s in |
| `machine-read.txt` | `scripts/lat01-read-wall.py wall.png` |

## Agent run (LAT-01 session), not the acceptance

A 20 s unattended run on loopback, to prove the chain and the machine read
before the owner's look. Snapshot at 10 s: raw 627, compressed 626. The
numerals and the bar agree by eye in `wall.png` (step 27 against 26).
The wall's compressed tile counted 4298 packets lost and 3 frames damaged
in this run; the 45 s run beside it lost none. Not chased here — see the
brief's SESSION-NOTES.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/lat-01-20260924-214602/`.*
