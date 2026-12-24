# LAT-01 — pyrowave path latency, raw beside compressed (20260924-214757)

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
[lunalux-pattern] shown 2686 / repeated 2 / skipped 4; upload 0.96 ms copy + 0.08 ms submit (worst 3.17 / 4.89) over 2686 frames
[lunalux-pattern (pyrowave)] shown 2370 / repeated 318 / skipped 319; upload 1.02 ms copy + 0.05 ms submit (worst 2.54 / 0.82) over 2370 frames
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
| `pattern.log` | the sender: both streams' stats, once a second. Send errors (errno 61) in its first second or two are the wall not listening yet, not loss |
| `wall.log` | the multiviewer |
| `wall.png` | the wall, as shown, 40 s in |
| `machine-read.txt` | `scripts/lat01-read-wall.py wall.png` |

## Agent run (LAT-01 session), not the acceptance

A 45 s unattended run on loopback (the cap), snapshot late on purpose: at
40 s, raw 2407 against compressed 2406 — the same 1 frame the 20 s run
read at 10 s, so no creep between the two points. The source never
slipped (0 skipped, 0 dropped on both streams). The compressed tile was
re-shown or skipped on ~12% of refreshes (318/319 of ~2690) against the
raw tile's 2/4: steady at 1 frame, with a one-refresh wobble to 2.
Encode 6.6 ms mean, 17.2 ms worst — one frame over a 16.7 ms period, and
absorbed by the sender's lookahead (no slot skipped).

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/lat-01-20260924-214757/`.*
