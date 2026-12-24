# PTP-07 — lock-state hysteresis, measured on prawnstar (2026-09-23)

prawnstar (M4 Mac), `en5`, software timestamps, against the house
grandmaster `7c:2e:0d:ff:fe:1b:a4:74` on domain 127. Each run is 60 s,
the window the PTP-07 brief asks for (`--long-run`). The first 120
samples (15 s) are acquisition and are excluded, so each steady-state
window is 360 samples.

| file | what it is |
|---|---|
| `before-mac-60s.txt` | `main` binary: 50 µs band, no exit hysteresis |
| `after-mac-60s.txt` | this branch: 75 µs to lock, unlocks past 150 µs |
| `replay.py` | replays a run's filtered offsets through both detectors |
| `replay-result.txt` | its output on both runs |

## The comparison is on the same samples

The lock detector labels the servo and never steers it. So a run's
recorded `filtered_offset_ns` column replays through *any* detector and
gives exactly the verdict that detector would have given live. The
old-versus-new comparison below is on identical samples, not on two runs
an hour apart on a wire whose noise changes by the hour.

| run | \|offset\| p95 / max | samples past 50 µs | old detector | new detector |
|---|---|---|---|---|
| before | 43.8 / 47.5 µs | 0 | 100% locked, 0 flips | 100% locked, 0 flips |
| after  | 39.4 / 51.2 µs | 1 | **94.4% locked, 2 flips** | **100% locked, 0 flips** |

In the "after" run, one filtered sample 1.2 µs past the old band would
have cost 2.5 s of SETTLING: one flip out, then 20 samples to earn the
lock back. That is the waffle the bench pass saw, at small scale.

## What this does not show

This was a quiet afternoon: max 51 µs. The 2026-09-23 bench pass saw
±50–85 µs on a busier machine. At that amplitude the old detector
flips on every excursion. The new one holds until past 150 µs. The
unit test `a_software_lock_holds_through_normal_mac_wander` drives a
±85 µs, 16 s swing through both and asserts exactly that. No synthetic
CPU load was added to reproduce bench day, because load on this shared
dev machine makes other sessions' liveness tests fail falsely. The
busy-bench confirmation is the PTP page, eyes-on.

## Re-deriving it

    ptpwatch --interface en5 --seconds 60 --long-run --machine prawnstar --csv > run.txt
    python3 replay.py run.txt

`--lock-band-us 50 --unlock-band-us 50` makes this branch's binary run
the old detector live.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/ptp-07-lock-hysteresis-20260923-170712/`.*
