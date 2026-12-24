# PTP-01 — a follower that locks, measured on a Mac (2026-09-20)

Evidence for `../../../../lunalux-meta/workflow/task-briefs/archive/PTP-01-a-follower-that-locks-measured-on-mac.md`.
Produced by `lunalux-ptpwatch` (this branch), against the house
grandmaster `7c:2e:0d:ff:fe:1b:a4:74` on PTP domain 127 — the Blackmagic
converter at 10.0.0.2, `clockClass` 248, ARB timescale, internal
oscillator.

## What is here

| file | what it is |
|---|---|
| `brain-sim1.txt` … `brain-sim5.txt` | the-brain (`ens6`, Intel X540, **hardware** timestamps) — the reference |
| `mac-sim1.txt` … `mac-sim5.txt` | prawnstar (`en5`, **software** timestamps) — the target |
| `mac-openloop.csv` | 45 s with the servo disabled (`--kp 0 --ki 0 --median 1`): the Mac's raw noise and free-running drift |
| `mac-closed.csv` | 45 s of the oscillating tuning, kept because it is the evidence for the damping rule |

`brain-simN` and `mac-simN` with the same `N` were **started within one
second of each other against the same grandmaster**, which is the only
way the comparison means anything. Pairs 1–3 ran a Mac binary predating a
reporting change, so their Mac reports lack the `|offset|` line; the
servo tuning was identical and the numbers are comparable. Pairs 4 and 5
are the canonical ones — identical binaries both ends.

Each run is 45 s, the project's standing agent-attended cap.

## The headline

| | the-brain (hardware) | prawnstar (software) |
|---|---|---|
| lock | 100% of window, 3.8 s | 100% of window, 2.5–3.7 s |
| median offset (the bias) | −8 … −20 **ns** | −12.8 … +16.0 **µs** |
| offset stddev | 113 … 132 ns | 7.2 … 14.8 µs |
| \|offset\| p99 | 328 … 534 ns | 22.4 … 32.8 µs |
| peak-to-peak | 643 … 808 ns | 33.8 … 76.2 µs |
| path delay | 5.25 µs, stable | 141 … 168 µs |
| frequency wander | 0.07 … 0.11 ppm | 0.5 … 1.3 ppm |

Software timestamping on this Mac costs **roughly 50× in offset** against
the hardware-timestamped Linux reference on the same wire, same second,
same grandmaster.

## Re-deriving it

    # the reference (needs CAP_NET_ADMIN and CAP_NET_BIND_SERVICE)
    sudo ptpwatch --interface ens6 --timestamps hardware --seconds 45 --machine the-brain

    # the target (needs no privilege at all)
    ptpwatch --interface en5 --seconds 45 --machine prawnstar

The `--csv` flag adds every steady-state sample, which is how
`mac-openloop.csv` was made.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-01-follower/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-01-follower/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-20-ptp-01-follower/`.*
