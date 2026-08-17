# timelab run — 2026-08-17, Mac14,2 (MacBook Air M2)

Sidecar for `constraint-sweep.json`, per
`../lunalux-meta/goals/timing-research.md`'s rerunnable-experiments rule.
These are the numbers behind TR-02: which parameter of
`THREAD_TIME_CONSTRAINT_POLICY` the grant floor binds on, and what a granted
small-budget reservation actually delivers. The findings summary lives in
TR-02's SESSION-NOTES; the run it revises is `2026-08-16-mac14-2/sleep.json`
(TR-01).

## Machine and state

| | |
|---|---|
| Model | `Mac14,2` — MacBook Air, Apple M2 |
| CPUs | 8 logical: 4 performance + 4 efficiency |
| macOS | 26.6 (kernel 25.6.0), arm64 |
| Power | AC Power, Low Power Mode **off** |
| Load average at start | 1.95 / 2.63 / 4.16 (1/5/15 min) |
| mach timebase | 125/3 → 41.667 ns per tick (24 MHz counter) |

Same machine and same caveat as TR-01: a working laptop with an editor, a
browser and a shell open, not a quiesced bench. Medians are robust to that;
the maxima are not. The grant/reject results in phases 1–3 are unaffected by
load — they are kernel return codes, not timings — so only phase 4's pacing
distributions carry the noise.

## Files

| File | Command |
|---|---|
| `constraint-sweep.json` | `timelab constraint-sweep --json` |

All defaults, none overridden. That means: grid periods 3704 / 10000 /
25000 / 50000 / 100000 / 250000 / 1000000 / 10000000 ns × computations 1000
/ 5000 / 10000 / 25000 / 50000 / 100000 / 500000 ns × four `constraint`
modes (`computation`, `period/2`, `period`, `2*period`) × `preemptible`
both ways = 448 grid cells; seven bisections at one-mach-tick tolerance;
pacing at periods 25 / 50 / 100 / 200 / 500 / 1000 µs with declared budgets
10 / 25 / 50 / 100 µs, at budget-use fractions 0.1 / 0.5 / 1.5 plus a
pure-spin control row, 50,000 samples per run capped to 2 s of wall time,
200 warmup wakeups.

Total wall time: about 1 minute 45 seconds, almost all of it phase 4 — the
556 `thread_policy_set` calls in phases 1–3 take about a quarter of a
second between them.

## Reproducing

```
cargo run --release -p lunalux-timelab -- constraint-sweep --json
```

Release build matters for phase 4 only, where a debug build's loop overhead
would show up inside the spin margin.

## Reading the numbers

- `grid[]` is one `thread_policy_set` per entry: `requested` in
  nanoseconds, `requested_ticks` in the kernel's own unit (which is what it
  judged), `kern_return` plus `kern_return_text` from `mach_error_string`,
  and `readback_ticks` from `thread_policy_get` — `null` when the thread is
  not real-time, which is what a rejection must leave behind.
- `clamped` means granted **but** the read-back differs from the request.
  It is not an error: see the `model` block.
- `bisections[]` keep every probe, so the boundary can be re-derived rather
  than taken on trust. `boundary` is the adjacent granted/rejected pair,
  one mach tick apart; `null` means both ends of the range agreed and no
  boundary lies inside it.
- `model` is a falsifiable claim, not a summary: the computation limits come
  from the two `computation` bisections, and the rule built from them is
  checked against all 448 grid cells. `predicted` should equal `cells` and
  `clamped_to_half_constraint` should equal `clamped`. If a future macOS
  changes the *shape* of the check rather than its numbers, those two
  equalities break and the findings doc needs rewriting, not just its
  numbers.
- `pacing[]` runs the same deadline loop `timelab sleep` uses, so its
  `error_ns` is comparable with `sleep.json` row for row. `spin_margin_ns`
  is how much of each period the thread busy-waits, and therefore how much
  CPU it spends; `effective_computation_ns` is the budget the kernel put in
  force (which may exceed the request); `budget_used_fraction` is measured
  CPU per period over that budget. `pure_spin` marks the control row whose
  margin covers the whole period — a thread that never sleeps.
- `verdict.min_granted_period_ns` equal to `min_attempted_period_ns` means
  the sweep ran out of range before it ran out of grants, i.e. no period
  floor exists — not that 1 µs is the floor.
