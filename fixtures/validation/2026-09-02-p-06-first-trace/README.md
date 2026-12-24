# P-06 first trace — M2, 2×1080p60 RX + 1×TX, run log on (2026-09-02)

Owner ran it; architect analyzed the L-01 logs. `pattern.jsonl` (sender)
and `viewer.jsonl` (the two received streams) are the raw records.

## Sender — the late waves have a clean onset

- **Seconds 0–80: perfectly clean.** 0 late, 0 missed pacer boundaries,
  ~260k pkt/s, logging on the whole time (so L-01's zero-cost claim holds
  here too).
- **At t≈82s it flips and stays flipped:** late 3.6k–11.3k pkt/s
  (1.3–4.3%), `late_ns_max` = 6.0 ms (~0.36 of a 60 fps frame), and —
  the mechanism — **`missed_boundaries` jumps from 0 to 42–144 per
  second**. The pacer wakes ~1000×/s; 4–14% of those wakeups are now
  late. Late packets are late because the scheduler did not run the pacer
  thread on time.
- It does **not** self-recover while the load continues.

**Leading hypothesis: thermal throttling on the fanless M2.** Clean for
80 s, then a step change that persists is the classic shape — thermal
headroom exhausts under sustained 2×RX+1×TX, the SoC throttles, and the
pacer loses its schedule. Not confirmed (needs `powermetrics`/temps, and
an RX-off toggle to separate load from heat) — that is P-06's first job.
Alternatives to rule out: a background daemon waking at ~80 s, or GPU/CPU
contention crossing a threshold.

## Receiver — a *second*, independent bottleneck

The two received streams are also losing, and not the same way:
- `frames_damaged`: **89** · `packets_lost`: **128,598**
- `frames_dropped_consumer`: **4,629** — frames dropped because the
  **GPU render thread could not keep up**, distinct from wire loss.

So the "occasional glitches" have two causes, both load-induced on the
M2: sender lateness (hurts the boxes decoding our pattern) and receiver
damage + consumer-drop (hurts what our own viewers display). The
consumer-drop points at the M2 integrated GPU rendering 2×1080p60 while
the CPU paces a send — a render-path limit P-06 should measure separately
from the pacer.

## For S-01

`frames_damaged` and `packets_lost` are only cumulative tick counters
here — there is no per-event record saying *when* a glitch happened or
how big. That is exactly the gap S-01 closes.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-first-trace/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-first-trace/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-first-trace/`.*
