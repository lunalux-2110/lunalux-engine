# timelab run — 2026-08-16, Mac14,2 (MacBook Air M2)

Sidecar for the three JSON files in this directory, per
`../lunalux-meta/goals/timing-research.md`'s rerunnable-experiments rule.
These are the numbers behind timing-research question 1 (macOS clock
behaviour); the findings summary lives in TR-01's SESSION-NOTES.

## Machine and state

| | |
|---|---|
| Model | `Mac14,2` — MacBook Air, Apple M2 |
| CPUs | 8 logical: 4 performance + 4 efficiency |
| macOS | 26.6 (kernel 25.6.0), arm64 |
| Power | AC Power, Low Power Mode **off** |
| Load average at start | ~2.7–2.9 (1/5/15 min) |
| mach timebase | 125/3 → 41.667 ns per tick (24 MHz counter) |

The load average is not zero: this is a working laptop with an editor, a
browser and a shell session open, not a quiesced bench machine. That is
deliberate — it is the environment LunaLux will actually run in — but it
means the tail figures (p99, max) include contention that a quiet machine
would not show. The medians are robust to it; the maxima are not.

Every file carries the same state block in its `machine` object, captured
at the moment that file's run started.

## Files

| File | Command |
|---|---|
| `clocks.json` | `timelab clocks --json --drift-secs 30 --drift-samples 301` |
| `sleep.json` | `timelab sleep --json --max-run-secs 5` |
| `socket-ts.json` | `timelab socket-ts --json` |

Defaults not overridden above: `clocks` used 1,000,000 reads in batches of
1000 with 50 warmup batches and 200,000 back-to-back reads for resolution;
`sleep` used the intervals 3704 / 10000 / 100000 / 1000000 ns, all five
methods, all three priorities, 50,000 samples per combination capped to 5 s
of wall time, 200 warmup wakeups, 100 µs spin margin; `socket-ts` used 5000
packets of 1440 bytes per pass at a 100 µs send interval, 200 warmup
packets, 8 spin threads and 2 flood senders for the loaded passes.

Total wall time: about four minutes, `sleep` accounting for most of it.

## Reproducing

```
cargo run --release -p lunalux-timelab -- clocks --json --drift-secs 30 --drift-samples 301
cargo run --release -p lunalux-timelab -- sleep --json --max-run-secs 5
cargo run --release -p lunalux-timelab -- socket-ts --json
```

Release build matters: the read-cost figures are of the OS call, and a debug
build's call overhead would swamp them.

## Reading the numbers

- Every distribution is `{n, min, p50, p90, p99, max, mean, stddev}` in
  nanoseconds. Warmup is already excluded.
- `sleep`'s `error_ns` is `actual_wakeup - deadline`; negative is early.
  `reanchors` counts wakeups after which the *next* deadline had already
  passed — the count of times the method could not keep up. `cpu_fraction`
  is measurement-thread CPU time over wall time.
- `clocks`' `min_step_ns` is only a resolution measurement when
  `repeat_fraction > 0`; otherwise it is an upper bound, and
  `min_step_is_upper_bound` says so.
- `socket-ts`' `granularity_ns` is the GCD of consecutive stamp deltas in
  the kernel's native unit, not the minimum delta — packets arrive 100 µs
  apart, so a minimum would measure the sender, not the clock.
- `SCM_TIMESTAMP` values are wall-clock and have to be mapped into the mach
  domain to be compared with anything; that mapping carries a few
  microseconds of error, which the `both` pass makes visible by measuring
  both stamps against the same packets. `SCM_TIMESTAMP_MONOTONIC` needs no
  mapping and its figures are the trustworthy ones.
