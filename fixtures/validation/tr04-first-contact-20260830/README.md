# TR-04 first contact — two Macs over Thunderbolt bridge

2026-08-30, captured live on the M2 MacBook Air ("prawnstar", the dev
machine) while the test was still up; the M4 MacBook Air had already left
the network by capture time, so its sender-side counters are missing and
the receive-side evidence is the owner's viewer-overlay screenshot plus
this machine's cumulative counters. Both machines ran the installed
v0.1.6.

## What the owner observed

- M4 → M2: heavy loss (viewer: 15,727,868 placed / 3,752,453 lost —
  ~19% — in 16,274 loss events; 1341 frames ok / 3162 damaged).
- M2 → M4: mostly clean (~3 damaged frames in 45 s).
- Bidirectional: works, M2 leg worse.

## The three findings

### 1. The M2's *sender* cannot hold the grid (and nobody noticed by watching)

`lunalux-pattern` on the M2: **113.6% CPU**, and the demo reports
**46,030,907 of 48,052,116 packets late** — 96%. Throughput was fine
(bridge0 delta: 290k pkt/s / 2.93 Gb/s out, nominal for this geometry —
which is why the M4's picture looked clean), but the pacer is in
perpetual catch-up. ADR 0008's burst pacing is effectively absent on this
path. Late-but-delivered looks fine on a monitor and is still wrong on
the wire: the M4's "few damaged frames" are the visible edge of it.

The TX path was hardware-proven on this same machine — but on `en12` and
loopback, never through `bridge0`. Sending through the bridge costs more
per packet than either, and the M2 has no thermal or core headroom to
absorb it while also displaying and receiving.

### 2. The M2's receive loss has the input-queue signature

The loss is bursty: 16,274 events averaging **~230 packets per bite**.
`net.link.generic.system.rcvq_maxlen` on this machine is **256**. At
~290k pkt/s inbound, a stall of ~0.8–1 ms fills a 256-slot driver input
queue and everything beyond it drops — upstream of BPF, which is why our
tap honestly reports **0 drops** while a fifth of the stream is missing.
Same class as the long-standing "three-stream residual" (packets the
interface counter never saw), scaled up by a machine with far less
scheduling headroom.

Untested but implied: raising `rcvq_maxlen` (bench-script experiment,
save/restore) should change the event size; jumbo frames should shrink
the packet rate ~6× and take the queue out of the firing line entirely.

### 3. The clock number the free-running bet has waited for

**−36.3 ppm drift between the two Airs** (viewer overlay, "settling"),
media offset +0.0 ppm against the SDP's 60 fps. 36 ppm ≈ 3.1 s/day. The
viewer's cadence adaptation absorbed it: 820 repeated / 184 skipped
display frames over 4296 shown. First measurement of our sender and our
receiver on genuinely independent clocks — ADR 0006/0010's bet, working,
with a number attached.

## What the next bench day should run (scripted, both machines)

1. Unidirectional M4→M2 and M2→M4 separately, layered netstat brackets
   on both ends (member interface included — bridge0 counts almost
   nothing inbound), sender stats captured from the sending machine.
2. The `rcvq_maxlen` experiment on the M2, save/restore.
3. **The jumbo-frame run** (TR-04's designed headline): MTU 9000 both
   ends, payload budget raised to match — expected to fix findings 1 and
   2 at once.
4. Headless receive (probe, no viewer) on the M2 to apportion the stall
   budget between display and network.

---

## ADDENDUM (2026-08-31, from P-01): these numbers were contaminated

P-01's profiling found **twelve orphaned shell busy-loops** (an abandoned
session's load generator whose `kill` did not take) burning **~634% CPU
for 3 days 14 hours** on this eight-core machine — spanning every
measurement above. Finding 1's "113% CPU, 96% late" was taken through
roughly six stolen cores; the clean post-kill baseline was ~100% of a
core and 0.5-9% late, since fixed by P-01 to ~74% and 0.01-0.02%.

**Finding 2 (receive loss, the input-queue signature) is suspect for the
same reason**: the ~0.8-1 ms stalls that overflow a 256-slot queue are
exactly what six stolen cores produce. The mechanism is real; the
magnitude needs re-measuring on a settled machine before any rcvq/jumbo
conclusions are drawn. Finding 3 (the -36.3 ppm clock drift) stands —
drift is a ratio of counted timestamps, not a load measurement.

The p01 harness now records load average beside every run so this class
of contamination is visible in the evidence rather than in retrospect.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/tr04-first-contact-20260830/`.*
