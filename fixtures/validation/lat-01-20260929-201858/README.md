# LAT-01 — pyrowave path latency, raw beside compressed (20260929-201858)

Machine: prawnstar. Pattern `latency` at 1920x1080@60, raw ST 2110-20 to
`127.0.0.1:20400`, pyrowave at 1 bpp to `127.0.0.1:20404`.
Wall: `lunalux-multiview --layout latency-pair`, raw left, compressed right,
their difference (raw − compressed, MV-12) centred beneath.

## The reading

| | |
|---|---|
| **frames behind, read by eye (counter difference)** | **(pending — not read by a person)** |
| ruler steps between the bars | — |
| steady over the look | — |
| machine read of the snapshot | 2 frame(s) |
| the pair slipped at the source | YES — see pattern.log |



## The wall's own count of how steadily each tile was shown

A tile that repeats a frame on one refresh and skips one on the next is
momentarily one frame further behind, then back. Steady delay is these two
numbers staying small; a creeping one is them not pairing up.

```
[prawnstar · Latency] shown 871 / repeated 8 / skipped 12; upload 0.00 ms copy + 0.13 ms submit (worst 0.34 / 6.96) over 871 frames
[prawnstar · Latency (pyrowave)] shown 872 / repeated 7 / skipped 12; upload 0.00 ms copy + 0.17 ms submit (worst 0.00 / 6.28) over 872 frames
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
| `wall.png` | the wall, as shown, 6 s in |
| `machine-read.txt` | `scripts/lat01-read-wall.py wall.png` |

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/lat-01-20260929-201858/`.*
