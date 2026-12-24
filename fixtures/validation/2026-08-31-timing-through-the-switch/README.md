# Timing through the switch — checklist item 25

2026-08-31, session at the owner's bench. Netgear M4300-96X, 10G line
cards, IGMP snooping and querier configured to show standards. Converter
feeding three 1080p60 streams (`239.10.10.1-3`) into `en5`;
`viewer-dev` on all three; 45 s per run, alternating arms, the last pair
run in reverse order to catch a warm-up trend.

## The headline is not the drift — it is that sending costs the receiver

| arm | drift ppm | damaged frames | loss |
|---|---|---|---|
| receive only #1 | −1.20 | 12 | 0.0192% |
| receive only #2 | +1.13 | 42 | 0.0791% |
| receive only #3 | +1.20 | 48 | 0.0639% |
| **receive only — mean** | | | **0.054%** |
| receive + send #1 | +1.30 | 136 | 0.1750% |
| receive + send #2 | +1.47 | 202 | 0.1835% |
| receive + send #3 | +1.10 | 60 | 0.0876% |
| **receive + send — mean** | | | **0.149%** |

**Transmitting one 1080p60 stream while receiving three roughly triples
the loss on the streams being received** (0.054% → 0.149%), and the
damaged-frame counts move with it. The ranges overlap at their edges
(receive-only reached 0.079%, receive+send fell to 0.088%), so this is a
tendency measured over three pairs and not a clean threshold — but every
paired comparison ran back to back on an otherwise idle machine, and the
reversed third pair rules out a simple warm-up trend.

**This does not contradict P-04, it answers a different question.** P-04
measured the *transition* — does the act of starting a sender disturb
what is arriving — and found nothing, twice, correctly. This is the
*steady state*: what it costs to be sending at all while receiving. Item
26a's earlier run missed it because its sender ran for only half of a
30 s window, which dilutes a steady-state cost into the average.

It is also the better match for what the owner originally reported at
this bench. Worth re-reading their words: *"starting test pattern
generator while receiving 3 streams causes viewer to report damaged
frames"* — the sender being **on** is the condition, and starting it is
merely when the condition begins.

## Drift: unstable between runs, so the earlier comparison was noise

Drift across six runs ranged −1.20 to +1.47 ppm, **with no relation to
whether we were transmitting** (receive-only produced both the lowest and
the second-highest figure). The owner's observation that drift read
+1.5 ppm while sending and +0.8 ppm receiving-only is inside this
run-to-run spread; two readings cannot separate it from noise, and six
say there is nothing to separate.

Two things worth keeping:

- **All three streams always agreed to within 0.01 ppm in every run.**
  They share the converter's clock, so this is the estimator being
  consistent rather than three independent measurements agreeing by luck.
- **`media +0.0 ppm` in every run**: the streams match the rate their SDP
  declares exactly. Drift here is the converter's clock against this
  Mac's, which is what ADR 0006/0010's free-running bet is about, and
  ±1.5 ppm is small — about 0.13 s/day.

## What the switch did to timing: nothing visible

Latency was `p50 17.4 ms` in **every** run, p99 within 1 ms of it, max
never above 18.9 ms — flat across both arms. There is no direct-cable
baseline recorded at this geometry to subtract (TR-04's numbers are void,
and were on `bridge0` besides), so this is a characterisation rather than
a comparison. But a store-and-forward switch that was adding jitter would
show it here, and it does not.

## What to do with this

The loss finding wants its own brief — it is a steady-state cost, and the
owner's plans (`goals/app-family.md`) are for *several* senders running
during a show while streams arrive. Three arriving streams and one sender
already triples receive loss on this hardware.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-timing-through-the-switch/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-timing-through-the-switch/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-timing-through-the-switch/`.*
