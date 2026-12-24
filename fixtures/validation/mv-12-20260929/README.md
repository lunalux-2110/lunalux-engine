# MV-12 — a difference tile, raw vs PyroWave (2026-09-29, agent run)

Machine: prawnstar (M2), loopback, 1920x1080@60. Other sessions were
building on this machine (load average 8–20). Not an owner's look: the
look is theirs, at the bench.

Each run: `lunalux-pattern image <frame> --codec pyrowave --codec-bpp N`
sends the same frames raw (ST 2110-20) and through PyroWave (ST 2110-22),
and `lunalux-multiview --layout latency-pair` shows raw, coded, and
**raw − coded** beneath them. `wall.jpg` is the wall's `--snapshot` at 8 s,
scaled to 1440 wide.

## The acceptance frames: a high-detail frame, gain ×4

`detail.png` is made by `scripts/make-detail.py` (zone plate, colour
checkers, noise, chirp). A static frame, so no pair can be mismatched.

| run | PSNR Y (last second) | what the difference shows |
|---|---|---|
| `detail-4bpp` | **36.9 dB** | near-flat grey; faint residue only in the zone plate's rings, the finest checkers and the noise |
| `detail-1bpp` | **21.8 dB** | obvious: the rings, the checkers smeared (and a band at their lower edge), the noise quadrant not kept |

## A smooth picture, gain ×16

The macOS Sonoma wallpaper (`sips` from
`/System/Library/Desktop Pictures/Sonoma.heic`, 1920 wide, cropped
to 1080). A smooth render is easy for the codec.

| run | PSNR Y | what the difference shows |
|---|---|---|
| `photo-4bpp` | 62.1 dB | noise only, even at ×16 |
| `photo-1bpp` | 57.4 dB | faint lines along the wave edges, at ×16 |

## LAT-01's pattern (`lat-01-20260929-*` beside this folder)

`scripts/lat01-latency-pair.sh`, now with the difference beneath.

- `lat-01-20260929-201315` — **the first run, and a finding.** The
  difference tile paired frames by RTP timestamp first. At 9 s the loaded
  machine missed slots on one stream (raw 3, compressed 5; pattern.log),
  so equal timestamps were frames two apart. The tile subtracted them
  (PSNR 16.1 dB, two bars and two digits in the picture). Also, the
  two-line UMD sat on the pattern's strip in that 16:9 layout, so the
  snapshot reader read the ruler (its "frame 11560461" is wrong).
  Both fixed: the strip now wins over RTP, and the pair's tiles are
  letterboxed with the UMD beneath the picture.
- `lat-01-20260929-201716` — 4 bpp, ×4: **67.4 dB, by frame strip**,
  flat grey with the numerals' edges faintly there. Source slipped again;
  the pair is still right.
- `lat-01-20260929-201858` — 1 bpp, ×4: 60.5 dB, by frame strip.
- `lat-01-20260929-201945` — 4 bpp, ×4: 67.4 dB, by frame strip.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-12-20260929/`.*
