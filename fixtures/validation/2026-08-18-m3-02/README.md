# M3-02 — clock adaptation: measured evidence

Session 2026-08-18, branch `task/M3-02-clock-adaptation`. Task brief:
`../../../../lunalux-meta/workflow/task-briefs/archive/M3-02-clock-adaptation.md`
(full analysis is in its SESSION-NOTES; this directory is the raw
artefacts those notes cite).

## Bench

The same one M2-HW-01 left set up, unchanged by this session: Blackmagic
2110 IP Converter 3x3G at `10.0.0.2`, SDI 1 already IS-05 activated to
`239.10.10.1:5004`, direct Cat6a to a CalDigit TB 10G adapter (`en5`,
`10.0.0.100`) on a MacBook Air (Mac14,2, Apple M2), macOS 26.6. This
session only read the node API and joined the group — no device state was
changed.

## Headline

`viewer-dev --sdp sdi1.sdp --iface en5 --duration 600 --snapshot
m3_demo_bench.png --snapshot-after 500`, built `--release`:

```
sender 60.0000 fps, drift -0.8 ppm, media +0.0 ppm vs the SDP
  (locked, 7191 baseline frames, 0 estimator resets)
display 20745 shown / 13241 repeated / 4603 skipped / 0 schedule resyncs
latency p50 26.6ms p99 38.9ms max 74.9ms over 25914 frames
16802 frames ok, 9111 damaged, 82311513 packets lost of 155523591 (52.9%)
```

**−0.8 ppm is the project's first measurement of a real sender's clock
against ours** (the Blackmagic is PTP-locked to its own grandmaster; this
Mac free-runs), and the estimator held it through 82 million lost packets
without a single reset — which is what the M3-02 work is for.

The **10-minutes-without-loss** clause of M3's acceptance is **not met**:
the ~53% loss reproduces M2-HW-01's rerun (51.65%) and has the same
cause, which that session traced to the gap between the NIC driver and
the IP stack's own receive accounting — upstream of everything
`lunalux-net` can see. Not this brief's to fix and not touched by it.

## Files, and which build produced each

| file | build | notes |
|---|---|---|
| `sdi1.sdp` | — | fetched from the device's IS-04 manifest endpoint |
| `m3_demo_bench.log` | **HEAD** (`116ab31`) | the ten-minute run above |
| `m3_demo_bench.png` | **HEAD** (`116ab31`) | snapshot at 500 s into that run; the acceptance artefact |
| `loopback_drift_minus500.png` | *pre-fix* | see the warning below |
| `loopback_drift_minus500.log` | *pre-fix* | see the warning below |
| `loopback_drift_plus5000.png` | *pre-fix* | see the warning below |

**Warning on the three `loopback_drift_*` files.** They were produced
part-way through the session, *before* the two estimator corrections the
bench prompted (`96e8c11`, the frame count inferred from timestamps
rather than the index gap, and `116ab31`, the minimum-based scale seeded
from the SDP's declared rate). Their headline numbers — **+4936 ppm**
measured for a +5000 ppm sender over 45 s, and **−502.1 ppm** for a
−500 ppm sender over five minutes, both with `media +0.0 ppm` and zero
packets lost — are the right shape and were what motivated trusting the
design, but **they have not been reproduced at HEAD** and should not be
cited as HEAD behaviour without re-running:

```
viewer-dev --drift-test 5000 --duration 45  --snapshot <file>
viewer-dev --drift-test -500 --duration 300 --snapshot <file>
```

There is no `loopback_drift_plus5000.log`: that run's output was never
captured to a file, only read from the terminal. Re-running the command
above produces it.

The bench run in the table *was* re-run at HEAD after those fixes, so the
acceptance artefact itself is current.

## Anomaly, flagged not explained

The ten-minute run ended with 563 `frames_dropped_consumer`, all of them
after the 500 s snapshot (the overlay in the PNG shows 3 at that point).
The pacer logged **zero** schedule resyncs over the same window, and its
relief valve cannot miss a full queue while it is ticking — so the pacer
was not ticking, which points at M3-01's `no_drawable` back-off (a window
the compositor stops handing drawables to is deliberately redrawn at
10 Hz, and a session cannot help evicting then). Display sleep on an
unattended run is the obvious candidate. Unconfirmed. It is not a pacing
fault, but it should be confirmed rather than assumed.

## Caveat on the drift figure's precision here

Across ticks of a 45 s `probe live` run the drift read +234 (settling),
−7.7, then +22.2 ppm; the ten-minute runs settled near −0.8 and −3.5 ppm.
That spread is far wider than the ~1 ppm the mock-clock tests achieve,
and the cause is the loss itself: `arrival` is the stamp of the first
packet of the frame that *actually turned up*, so a missing frame head
slides the stamp by up to a frame period and that noise goes into the
fit. Sign and magnitude are trustworthy; a sub-ppm reading from this link
is not. Re-measure once the link is fixed.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18-m3-02/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18-m3-02/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18-m3-02/`.*
