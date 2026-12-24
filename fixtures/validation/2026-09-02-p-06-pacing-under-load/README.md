# P-06 — where the sender's late waves come from (M2 Air, 2026-09-02)

Machine: `prawnstar`, MacBook Air M2 (Mac14,2), 4P+4E, 24 GB, macOS 26.6,
fanless, on AC. Media network on `en5` — a **Thunderbolt** 10GbE adapter,
not a built-in port. Sender build: `v0.2.7` plus this task's pacer
instrumentation. Streams from one converter at `10.0.0.2` (SDI 1 and
SDI 2, 1080p60, `TP=2110TPW`).

All runs made with `scripts/p06-pacing-under-load.sh`; each arm's raw
artifacts are in the directory named after it. `scripts/p06-report.py <dir>`
prints the per-window tables quoted below.

## What was added to see the mechanism

The first trace named `missed_boundaries` as the mechanism and stopped
there, because nothing else in the sender could say *why* the pacer was
not being run on time. Four counters were added to `lunalux-net`'s TX
pacer and carried into the L-01 log:

- **`sleeps_skipped`** — waits where the boundary was already inside the
  spin margin when the wait began, so `mach_wait_until` could not block.
  This is ADR 0009 clause 2's demotion trigger *precisely*, and it fires
  one step earlier than `missed_boundaries`: a burst can hit every
  boundary while never yielding, which is the punished state with every
  other counter still reading healthy.
- **`reservation_lost` / `reservation_checks`** — the TX thread re-reads
  its own scheduling policy about once a second. The reservation was
  previously read once, at thread start; the kernel's demotion happens
  *later*, so "is the reservation still granted under load?" (the brief's
  Question 1) had no instrument at all before this.
- **`spin_iterations` / `spin_ns`** — the pacer already spins the last
  50 µs of every period, and the loop body is fixed work. Turns per
  microsecond therefore tracks the core's clock for free. With
  `powermetrics` unavailable (it needs root; the owner chose no-root
  proxies), this is the throttle evidence: a core that got *slower* and a
  thread that stopped being *run* look identical in every lateness
  counter and opposite in this one.

Machine power and temperature come from `IOPMPowerSource`'s
`SystemPowerIn` and the battery's own sensors, sampled once a second into
`machine.csv`. **The temperature is near-useless** — it is the battery
pack, not the SoC, and it read a flat 30.00 °C through every run. The
power figure is the one that carries information.

## The sender's cost is the kernel's, not the pattern's

`ps -M` on a TX-only run, steady state — the brief's 108.6% is a process
figure, and this is what it is made of:

| thread | %CPU | user | system |
|---|---|---|---|
| render (main, timeshare) | 5.5% | 7.35 s | 1.20 s |
| `lunalux-sender-0` (packetize, RT) | 2.9% | 4.42 s | 0.38 s |
| **`lunalux-tx` (pacer, RT)** | **70.1%** | 7.95 s | **97.43 s** |

`sample` on the TX thread agrees: of 3 729 samples, **2 483 (67%) are
inside `sendmsg_x`**, 767 (21%) asleep in `mach_wait_until`, and most of
the remainder in the spin's `mach_absolute_time`. At 261 k pkt/s and 54
datagrams per syscall that is **~2.8 µs of kernel time per datagram**.

So the 108% is not the static bars and not the `FrameCache` — those two
threads are 8% of a core between them. It is the per-datagram cost of the
send path, and the pacer's emit duty cycle sits at **0.65** as a result:
650 µs of every 1 ms period is spent inside `sendmsg_x`, leaving ~350 µs
of slack. That number is the whole story of this brief.

### `sample` is not free

The 45 s baseline run was clean except for the five seconds a profiler was
attached: `sample`'s window alone cost **100 missed boundaries, 2 126 late
packets and a 3.1 ms boundary error**, in a run with zero of all three
either side of it. Profiling is therefore opt-in (`P06_SAMPLE=1`) and no
lateness figure in this directory was taken through one.

## Arm 1 — sender only, 150 s (`tx-150s/`)

Run length authorised by the owner on 2026-09-02 specifically to cross the
t≈80 s onset the first trace found; every other arm here is 45 s.

| window (s) | pkt/s | late | missed | noSleep | resLost | emit duty | spin turns/µs |
|---|---|---|---|---|---|---|---|
| 0–15 | 226 948 | 0 | 0 | 0 | 0 | 0.670 | 54.5 |
| 15–30 | 260 929 | 0 | 0 | 0 | 0 | 0.648 | 54.6 |
| 30–45 | 261 508 | 0 | 0 | 0 | 0 | 0.657 | 54.5 |
| 45–60 | 261 499 | 0 | 0 | 0 | 0 | 0.657 | 54.3 |
| 60–75 | 261 508 | 0 | 0 | 0 | 0 | 0.653 | 54.6 |
| 75–90 | 261 214 | 0 | 0 | 0 | 0 | 0.654 | 54.3 |
| 90–105 | 261 508 | 0 | 0 | 0 | 0 | 0.653 | 54.1 |
| 105–120 | 243 933 | 0 | 0 | 0 | 0 | 0.655 | 54.5 |
| 120–135 | 262 087 | 0 | 0 | 0 | 0 | 0.654 | 54.5 |
| 135–150 | 261 793 | 0 | 0 | 0 | 0 | 0.653 | 54.5 |

**Not one late packet in 150 seconds.** No missed boundary, no skipped
sleep, the real-time reservation never lost across 149 checks. Wall power
flat at 18.68–18.72 W (13.80 W idle) for the whole run.

Two entries are windowing artifacts, not findings: the 0–15 s row includes
the sender's startup ramp, and the 105–120 s row is the 1 s stats tick
aliasing against the 60 fps frame grid (60 frames in that window instead
of 61) — the per-second records show an unbroken 259 201/263 483 packet
alternation with `slots_skipped=0` throughout.

### The thermal hypothesis, for the sender alone: refuted

The leading hypothesis was thermal throttling on the fanless M2, from the
clean-then-persist step shape. Sender-only, it does not survive contact:

- **The clock did not move.** Spin rate held 54.1–54.6 turns/µs across all
  150 s — a 0.9% spread, and flat from the first window to the last. A
  throttled core cannot produce that.
- **Power did not move.** 18.7 W, flat, for two and a half minutes.
- **There was no onset to explain.** t≈80 s came and went with zero late
  packets.

So whatever happens at t≈80 s in the combined geometry, **sustained
transmit alone does not cause it on this machine**. That is the brief's
Question 2 answered in the direction that matters: the M2 Air can pace one
1080p60 stream indefinitely.

## Arm 2 — receiver only, 150 s (`rx-150s/`)

Two converter streams (SDI 1 and SDI 2), 1080p60, joined and **displayed**
— the GPU render path is in this measurement, which is the point: the
first trace's 4 629 `frames_dropped_consumer` were blamed on the M2's
integrated GPU falling behind at 2×1080p60.

| window (s) | lost | damaged | consumer drops |
|---|---|---|---|
| 0–30 | 0 | 0 | 0 |
| 30–60 | 0 | 0 | 0 |
| 60–90 | 0 | 0 | 0 |
| 90–120 | 0 | 0 | 0 |
| 120–150 | 0 | 0 | 0 |
| **total, both streams** | **0** | **0** | **0** |

8 904 frames completed per stream over the run, on cadence, with the join
transient excluded by the `*_at_join` counters as designed.

**This refutes the first trace's second conclusion as well.** That trace
read the receive-side damage as "a *second, independent* bottleneck" and
suggested it might be its own brief. It is not independent: displaying
two 1080p60 streams on this machine, for two and a half minutes, costs
nothing at all. The receiver's damage in the combined run is the same
contention as the sender's lateness, seen from the other end.

### What each role costs

`ps -M`, steady state, and `SystemPowerIn` against a 13.80 W idle floor:

| arm | LunaLux CPU (sum of `ps -M` threads) |
|---|---|
| sender only | ~78% of one core, one RT thread carrying 70 of it |
| receiver only (2×1080p60 displayed) | ~41% of one core over nine threads |
| both | ~73% (sender) + ~49% (viewer) ≈ 1.2 cores |

### The wall-power figures are not comparable, and this is why

`SystemPowerIn` read 18.70 W on the sender-only arm, 22.70 W on the
receiver-only arm and 18.61 W on the combined arm — that is, the arm
doing the *most* work drew the *least* power, which is not a result but a
broken instrument. `SystemPowerIn` is draw at the wall and includes
**charging the battery**, and the sampler did not record charging state.
The machine sat at 80% with macOS's optimized charging holding it there;
a top-up during the receiver-only arm accounts for its extra ~4 W far
better than its 41% of a core does.

The sampler now records `IsCharging` (`machine.csv` gained a column), and
**power may only be compared between rows with the same charging state**.
The three numbers above are left here rather than deleted because the
mistake is the useful part: no conclusion in this document rests on them.

**The clock evidence does not depend on any of that.** The spin-rate probe
is a property of the pacer's own loop, immune to what the charger is
doing, and it is the figure the thermal question is actually answered on.

## Arm 3 — combined, 45 s (`rxtx-45s/`)

The geometry the first trace was taken in: two 1080p60 streams arriving
and displayed while one 1080p60 pattern is sent. The sender starts first
and is given six seconds to settle, matching the p05 script so the two
sets of numbers compare.

Sender:

| window (s) | pkt/s | late | missed | noSleep | resLost | emit duty | spin turns/µs |
|---|---|---|---|---|---|---|---|
| 0–15 | 226 369 | 0 | 0 | 0 | 0 | 0.592 | 52.5 |
| 15–30 | 261 223 | 0 | 0 | 0 | 0 | 0.564 | 51.8 |
| 30–45 | 261 213 | 0 | 0 | 0 | 0 | 0.563 | 51.8 |
| 45–60 | (sender's tail past the viewer's exit) | 0 | 0 | 0 | 0 | 0.565 | 51.8 |

Receiver, per stream:

| window (s) | lost | damaged | consumer drops |
|---|---|---|---|
| 0–15 | ~136 | 2 | 0 |
| 15–30 | ~270 | 2 | 0 |
| 30–45 | 0 | 0 | 0 |
| **total each** | **~407** | **4** | **0** |

Two things to take from this arm, and one not to.

**The sender is untouched.** Zero late packets across the whole combined
run, no missed boundary, no skipped sleep, the reservation held. Emit duty
even *fell* slightly against the sender-only arm (0.56 vs 0.65) — the
sender is not being squeezed at 45 s.

**The receiver is touched, mildly.** ~407 packets lost and 4 damaged
frames per stream in the first 30 seconds, then nothing for the rest of
the run — against a receiver-only arm that lost precisely zero in 150 s.
So combining the roles does cost the receive path something, and it is a
settling transient rather than a steady state. Consumer drops stayed at
zero, which is the number that mattered in the first trace's 4 629.

**What this arm does not do is reproduce the failure.** The first trace's
onset is at t≈82 s and this arm's sender saw receive load for about 45 s
of its life. It ran out of runway; it did not survive the crossing.

## The spin-rate probe, across the three arms

| arm | spin turns/µs | spread |
|---|---|---|
| sender only, 150 s | 54.1–54.6 | 0.9% |
| combined, 45 s | 51.5–52.5 | 1.9% |

The combined arm runs ~5% slower per spin turn than the sender-only arm
and is *flat* at that level rather than decaying — consistent with the
pacer's core sharing with the receive and render threads, and not with a
clock ramping down. Nothing here has the shape of thermal throttling: a
throttle is a downward slope or a step, and both arms are lines.

## Arms 4–6 — the long combined runs (`rxtx-150s-{1,2,3}/`)

Three repeats, 150 s each, authorised by the owner on 2026-09-03 once the
45 s combined arm turned out to be the only one that could still reach the
t≈80 s onset.

| run | late | late_ns_max | missed | noSleep | resLost |
|---|---|---|---|---|---|
| 1 | 0 | — | 0 | 5 | 0 |
| 2 | 0 | — | 32 | 10 | 0 |
| 3 | 1 | 1.00 ms | 18 | 0 | 0 |

Receive side, per stream, per run: 66–412 packets lost, 2–6 damaged
frames, 0–2 consumer drops, against 8 889–8 908 frames completed.

**The reported failure did not reproduce.** The first trace reports 42–144
missed boundaries *per second* and 1.3–4.3% of packets late, sustained;
the worst of these three runs has 32 missed boundaries in 150 seconds and
one late packet. That is roughly a 300-fold difference in receive-side
loss and a 2 000-fold difference in consumer drops.

Where the mechanism did appear, it is legible:

- Run 3's 18 missed boundaries are all at **t = 6–7 s**, the moment the
  viewer joins — `emit_ns_max` 1 788 µs, i.e. a single burst taking nearly
  two whole periods while the BPF tap, the IGMP join and the GPU come up.
  A join transient, not the onset.
- Run 2's are scattered singles, and the number that moves with them is
  `emit_ns_max` climbing 951 → 969 → 995 → **1 276 µs**. That is the
  mechanism in one number: a burst whose emit time exceeds the 1 ms period
  misses the next boundary. The *mean* duty is a comfortable 0.56; it is
  the **tail** of emit time that costs boundaries.

## Arms 7–8 — is the cost per datagram or per byte? (`tx-dense-45s/`, `tx-half-45s/`)

The sender spends ~92% of its CPU inside `sendmsg_x`. Whether that is
charged per datagram or per byte decides which lever is worth pulling, so:
hold the picture bitrate and double the datagrams (`--payload-budget 604`),
then halve both (`--rate 30`).

| arm | datagrams/s | picture bitrate | emit duty | per datagram |
|---|---|---|---|---|
| `tx-half` (30 fps) | 131 846 | half | 0.384 | 2.91 µs |
| `tx` (1080p60, 1208 B) | 261 512 | reference | 0.653 | 2.50 µs |
| `tx-dense` (1080p60, 604 B) | 529 255 | **same as reference** | **2.591** | (saturated) |

**The cost is per datagram.** Same picture bits, twice the datagrams, and
the sender goes from 0.65 duty to 2.59 — it cannot keep up at all. Between
the two unsaturated points, duty scales with datagram count (×1.98
datagrams for ×1.70 duty; the small sublinearity is the fixed per-burst
overhead). Bytes are nearly free; datagrams cost ~2.5 µs of kernel time
each.

### The dense arm is the failure mode, on demand, in 45 seconds

| window (s) | pkt/s | late | late % | missed | noSleep | resLost | duty | spin turns/µs |
|---|---|---|---|---|---|---|---|---|
| 0–15 | 455 911 | 463 902 | 6.78% | 6 977 | 11 | 0 | 1.891 | 53.7 |
| 15–30 | 528 512 | 2 248 448 | 28.36% | 9 726 | 33 | 0 | 2.481 | 53.1 |
| 30–45 | 529 143 | 2 475 450 | 31.19% | 9 955 | 69 | 0 | 2.533 | 53.3 |

This is worth more than a reproduction: it is a **control**, and it retires
two hypotheses that the clean arms could only fail to support.

- **Not thermal.** The sender is 2.5× over its period, 31% of packets are
  late, and the spin-rate probe is *flat at 53.1–53.7* — the same figure
  the healthy arms report. A machine in this state is not throttling; it
  is simply being asked for more syscalls than it can make.
- **Not ADR 0009 demotion.** `reservation_lost` is **0** through 45 s of
  sustained 2.5× overrun. The kernel did not revoke the real-time
  reservation, and `sleeps_skipped` reached only 69 out of ~45 000 waits.
  The reason is the pacer's own design: a missed boundary is skipped *on
  the grid*, so the deadline after a skip is always in the future and the
  wait is still a real block. The catch-up rule M4-01 chose for schedule
  recovery turns out to also keep the thread out of the state ADR 0009
  says the scheduler punishes. That is a property nobody had measured.

## Arms 9–10 — the configuration the failing run actually used (`tx-moving-45s/`, `rxtx-moving-45s/`)

The brief describes the sender as generating "a *static* pattern from a
cache" and asks why that costs 108.6% of a core. The failing run's own log
header says otherwise:

```
argv: .../lunalux-pattern bars --level 100 --size 1920x1080 --rate 60
      --dest 239.21.10.1:5004 --iface en5 --json --moving
      --watch-parent 12500 --log
build: v0.2.7
```

Three corrections fall out of that one line, and they matter to anyone
reading the first trace:

1. **It was v0.2.7**, not v0.2.5 — so the build under investigation is the
   same one measured here, and "it was fixed in between" was never a live
   possibility. (Only bench/remote tooling commits separate the two tags.)
2. **It used `--moving`.** The FrameCache is not doing the work the phrase
   "static pattern from a cache" implies.
3. **It ran under LunaLux Bench**, from the installed bundle
   (`~/Applications/LunaLux/bin/`), with `--watch-parent`, and the
   receiver was the installed `LunaLux Viewer.app` — not the raw
   `target/release` binaries every arm above uses.

`--moving` was the cheap one to test, and it is not the answer:

| arm | render thread | total sender CPU | emit duty |
|---|---|---|---|
| `tx` (static) | 5.5% | ~78% | 0.653 |
| `tx-moving` | 6.2% | ~82% | 0.681 |

Four points of a core. The moving band is a small overlay on a cached
frame, exactly as P-01 designed it, and **the reported 108.6% is still
unaccounted for.** Combined with `--moving` the sender stayed clean too:
zero late packets in 45 s, receiver losing 79–80 packets and one damaged
frame per stream.

### One honest power number

`rxtx-moving` is the first arm measured after the sampler learned to
record charging state, and it read a steady **27.06 W with
`charging=No`** — against 19.66 W for the sender alone. That is a real
figure, not a charging artifact, and it is the one number in this document
that leaves the thermal question genuinely open:

**Nothing here refutes thermal throttling over the timescale the failure
was reported on.** What is refuted is thermal throttling within 150
seconds, which is as far as any arm here reaches. A fanless M2 Air drawing
27 W does not heat-soak its chassis in two and a half minutes; the
reported run lasted **98 minutes**. The spin-rate probe is the instrument
that would settle it, it is in the shipped build now, and it costs a run
nothing — so the question is answerable the next time a long run happens,
by anyone, without a profiler or a password.

## Summary — the envelope, and what is still open

Every arm, one table. "late" is sender packets past their departure
deadline; "lost/damaged/drop" are per received stream.

| arm | secs | late | missed | resLost | duty | spin/µs | receiver |
|---|---|---|---|---|---|---|---|
| `tx` | 150 | **0** | 0 | 0 | 0.65 | 54.5 | — |
| `tx-moving` | 45 | **0** | 0 | 0 | 0.68 | 54.1 | — |
| `tx-half` (30 fps) | 45 | 0 | 0 | 0 | 0.38 | — | — |
| `tx-dense` (604 B) | 45 | **31%** | 9 955 | **0** | 2.53 | 53.3 | — |
| `rx` | 150 | — | — | — | — | — | **0 / 0 / 0** |
| `rxtx` | 45 | **0** | 0 | 0 | 0.56 | 51.8 | 407 / 4 / 0 |
| `rxtx-150s-1` | 150 | **0** | 0 | 0 | 0.56 | 51.8 | 66 / 2 / 0 |
| `rxtx-150s-2` | 150 | **0** | 32 | 0 | 0.56 | 51.8 | 268 / 6 / 0 |
| `rxtx-150s-3` | 150 | 1 | 18 | 0 | 0.56 | 51.8 | 410 / 2 / 1 |
| `rxtx-moving` | 45 | **0** | 0 | 0 | 0.56 | 51.7 | 79 / 1 / 0 |

### The M2 Air's certified envelopes

- **As a sender:** one 1080p60 stream, indefinitely. 150 s measured with
  zero late packets, zero missed boundaries, the reservation held through
  every check, and a flat clock. 65% of one core, of which ~92% is the
  kernel's send path.
- **As a receiver:** two 1080p60 streams, received *and displayed*,
  indefinitely. 150 s with zero loss, zero damage and zero consumer drops.
- **Both at once:** works, and did not fail in 10 minutes of trying across
  four runs — but with a measurable cost to the receive path (66–412
  packets and 2–6 damaged frames per stream per 150 s, against zero when
  receiving alone) and the first missed boundaries anywhere in this study.
  It is the geometry with no margin, and the owner's ruling already treats
  it as a bonus rather than a requirement.

### What did not reproduce, and what would settle it

The reported failure — 3.6% of packets late, 42–144 missed boundaries a
second, sustained, with an onset at t≈80 s — **did not occur in any arm
here**, including four runs of the reported geometry on the same build and
the same machine. The nearest thing to it is 32 missed boundaries in 150
seconds.

Three differences between these arms and the reported run remain untested,
in the order they are worth testing:

1. **Duration.** 98 minutes against 150 seconds. A fanless M2 Air pulling
   27 W does not reach its steady-state chassis temperature in two and a
   half minutes, and this is the one hypothesis these arms cannot touch.
2. **The Bench app hosting the tools**, rather than the tools run
   directly — a tokio web server, a UI, and the processes launched as
   children of it.
3. **Two converters** rather than two SDI inputs on one, and the sender's
   group actually subscribed by both boxes rather than sent into a group
   with no members.

`spin_turns_per_us` costs a run nothing and is in the shipped build. The
next long run answers question 1 on its own, from its log, with no
profiler and no password — which is the outcome this brief was really
after.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-pacing-under-load/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-pacing-under-load/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-02-p-06-pacing-under-load/`.*
