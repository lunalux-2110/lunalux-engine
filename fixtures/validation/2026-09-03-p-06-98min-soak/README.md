# P-06 98-minute soak — thermal confirmed on the fanless M2 (2026-09-03)

Architect ran it unattended on `prawnstar` (M2 Air, Mac14,2), analyzed
from the L-01 logs. Geometry: the original 2×RX+1×TX — SDI 1 (unit A) and
UnitB.01 (unit B) received *and displayed* in Bench viewer slots, plus a
moving-bars pattern sender. Clean start, no orphans, no contention for
the whole run (the P-06×R-35 lesson). `pattern.jsonl` / `viewer.jsonl`
are the raw records; the spin clock-probe P-06 added is what settled it.

## The answer: thermal throttling is real at this timescale

The pacer's free clock-rate probe (`spin_iterations`/`spin_ns` →
turns/µs) fell steadily as the run went long, and lateness tracked it:

| min | late pkts | missed bnd | turns/µs | vs cold |
|----:|----------:|-----------:|---------:|--------:|
|  0–15 |        0 |       0 |  51.1 |   0%   |
|  20 |   217,565 |   9,816 |  45.4 | −11%   |
|  30 | 4,060,253 |  20,225 |  42.9 | −16%   |
|  70 | 3,629,434 |  18,042 |  41.4 | −19%   |
| 100 |    25,135 |   9,559 |  37.7 | **−26%** |

- **Clean for ~15 minutes** — 0 late, 0 missed boundaries, clock at 51
  turns/µs. Then thermal throttling engages: the clock drops and the
  *first* late packets appear at minute ~21, at the exact moment the
  clock first sags. By minute 100 the clock is down **26%**.
- The mechanism is P-06's: a lower clock lengthens the pacer's per-burst
  emit time, its *tail* crosses the 1 ms period, and boundaries are
  missed. The clock probe makes it visible; nothing else in the log does.

## But it is NOT the reported failure — R-35 still explains that

- **Overall late: 0.80%** (12.46M of 1.55B), and **bursty** — some 5-min
  windows lose 4M packets, others zero. The reported failure was **3.6%
  sustained** for 98 minutes. This clean run is a quarter of that, and
  intermittent rather than continuous.
- So the reading stands: **thermal alone (this run) ≈ 0.80% bursty; the
  original 3.6%-sustained was thermal PLUS R-35's orphan** doubling the
  receive load. Corroborated by the receive side here — **58**
  consumer-drops over 98 min, against **4,629** in the orphan-contaminated
  session. No orphan, a quarter the lateness, a fraction the consumer
  drops.
- `reservation_lost: 0` throughout — the RT reservation held even at −26%
  clock; ADR 0009's demotion never fired (P-06's catch-up-rule finding).

## Receiver over 98 min (2×1080p60, displayed)
`packets_lost 106,747 · frames_damaged 250 (~0.035% of frames) ·
frames_dropped_consumer 58 · packets_dropped_no_frame 268` — modest, and
consistent with a machine that is throttling but not orphan-contaminated.

## Consequences

1. **The 150 s sender certification was too optimistic.** "One 1080p60
   stream, indefinitely, 0 late" is true for ~15 minutes on this fanless
   machine, then thermal-limited. The envelope needs a *time* axis.
2. **TR-05 (jumbo) is now a thermal lever, not just a throughput one.**
   Fewer datagrams → less `sendmsg_x` CPU → less heat → the throttle
   onset moves out or disappears. This is the highest-value follow-up.
3. A fanned machine (the M1 Mini, a desktop) is where long-duration
   sending belongs; the M2 Air is a ~15-minute-clean sender or a
   short-take source. That is the honest role.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-06-98min-soak/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-06-98min-soak/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-p-06-98min-soak/`.*
