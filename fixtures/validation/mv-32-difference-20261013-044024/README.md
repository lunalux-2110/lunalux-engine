# MV-32 — pyrowave at 1 bpp, its difference from the raw stream (20261013-044024)

Machine: prawnstar. Pattern `gradient` at 60 fps, raw ST 2110-20 to
`127.0.0.1:20400` (the difference tile's A), pyrowave at 1 bpp to `127.0.0.1:20404` (its B).
Wall: `lunalux-multiview --layout difference`: one tile, A − B, mid-grey where they agree.

| | |
|---|---|
| **last PSNR the tile said** | **PSNR Y 44.7 dB** |
| what the grey showed, by eye | — |



## What the tile said, as it said it

```
difference tile Difference: NO SIGNAL — A and B have no signal
difference tile Difference: NO SIGNAL — A and B share no frame in the last 6
difference tile Difference: live, matched by RTP timestamp, no PSNR yet
difference tile Difference: live, matched by RTP timestamp, PSNR Y 44.7 dB
```

## Files

| file | what it is |
|---|---|
| `raw.sdp`, `coded.sdp` | A and B, as the wall received them |
| `pattern.log` | the sender: both streams' stats, once a second |
| `wall.log` | the multiviewer |
| `wall.png` | the wall, as shown, 12 s in |

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-32-difference-20261013-044024/`.*
