# M4-13 — window-drag confirmation: PASSED (2026-08-25)

Visual check, SDI 1, 1080p60, 45 s, with the owner **dragging windows,
resizing and switching spaces throughout** — the compositor load M4-10's
CPU-spinner stand-in could not reproduce.

| tick | packets/s | lost | frames damaged | frames complete |
|---|---|---|---|---|
| 0 (join) | 256,382 | 12,516 | 14 | 286 |
| 1–8 | ~258,800 | **0** | **0** | 300–301 each |

Total: 11,654,708 packets, 2,686 frames complete, 14 damaged — **every one
of them in the first five seconds**. `drops_queue_full` zero throughout.
Verdict recorded by the tool itself: *"1920x1080p60 runs clean on this
machine."*

**The owner's original symptom is gone.** M4-10's poll-driven read cadence
(ADR 0016) fixed it, and this closes the confirmation M4-10 explicitly
left owed — a real compositor, not a spinner.

## The one thing left in the data

The join transient: 12,516 packets and 14 damaged frames in tick 0, ~48 ms
of stream, then nothing. That is the cost of joining mid-stream — expected
behaviour, but currently counted as *damage* rather than as a lifecycle
artifact, unlike its two siblings (`frames_dropped_partial_start`,
`frames_damaged_at_teardown`). See M4-15.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/bench-20260825-044502/`.*
