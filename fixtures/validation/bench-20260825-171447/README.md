# M4-15 — join transient reclassified: PASSED (2026-08-25)

Visual check, SDI 1, 1080p60, 45 s, after moving the join transient's own
cost out of the health counters (`packets_lost_at_join`,
`frames_damaged_at_join` — siblings of `frames_dropped_partial_start` /
`frames_damaged_at_teardown`).

| | |
|---|---|
| packets received | 11,662,652 |
| packets lost | 0 (0.0%) |
| frames complete | 2,699 of 2,699 assembled |
| kernel socket drops | 0 |

Verdict recorded by the tool itself: *"1920x1080p60 runs clean on this
machine."*

This run's join happened to be clean: `frames_dropped_partial_start=1` (the
one frame policy 6 has always dropped), `packets_lost_at_join=0`,
`frames_damaged_at_join=0` — the new fields are present and correctly
report nothing, rather than being invisible. A separate 2 s `probe live`
run during this session caught a messier join live:
`packets_lost_at_join=2210`, `frames_damaged_at_join=1`,
`packets_lost=0`, `frames_damaged=0` — the same code path absorbing a real,
multi-frame transient entirely into its own counters. See M4-15's
SESSION-NOTES for the full characterisation (where the ~48 ms M4-13 saw
actually goes) and the bound that keeps this from hiding real, ongoing
loss indefinitely.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/bench-20260825-171447/`.*
