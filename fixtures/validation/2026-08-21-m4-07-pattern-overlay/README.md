# M4-07 pattern overlay — acceptance evidence, 2026-08-21

`lunalux-pattern bars --size 1920x1080 --rate 60` sent to `127.0.0.1` over
loopback; `lunalux-viewer-dev --sdp ... --snapshot` captured what a real
receiver decoded, GPU pgroup-to-RGB path and all — the same evidence route
`viewer-dev --snapshot` was built for in M3.

## What ran

```
lunalux-pattern bars --size 1920x1080 --rate 60 --dest 127.0.0.1:6502 \
    --name demo-sender --moving --overlay bottom-right --duration 10

viewer-dev --sdp pattern.sdp --duration 6 --snapshot overlay-bottom-right.png \
    --snapshot-after 2
```

## `overlay-bottom-right.png`

The identity/clock overlay, legible at 1080p: sender name, hostname +
source IP (`prawnstar.localdomain 127.0.0.1` — the address `TxSocket::open`
resolved via `connect`+`getsockname`, not a guessed interface address),
destination `group:port`, `1920x1080 @ 60` + essence, and a running
`HH:MM:SS.mmm` clock beside the frame number, with a small lit segment
underneath that sweeps one step per frame — the thing to watch for
liveness when the text itself is too small to read. `--overlay
bottom-right` was used for this shot only so it wouldn't sit under
`viewer-dev`'s own dev HUD, which defaults to the same top-left corner;
`--overlay top-left` (the pattern's own default) works identically, just
underneath that unrelated panel in this particular viewer.

## `overlay-off.png`

Same command with `--overlay off`: plain SMPTE bars, no burnt-in block —
the pixels the golden-vector self-interop tests still see.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-07-pattern-overlay/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-07-pattern-overlay/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-07-pattern-overlay/`.*
