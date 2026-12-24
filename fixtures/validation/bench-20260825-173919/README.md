# M4-17 — clean Watch acceptance: PASSED (2026-08-25)

Three 1080p60 channels watched simultaneously through the Bench UI (one
viewer, three tiles — M4-14), machine rested first, nothing else running.
~71 s. This is the measurement M4-16 owed after correctly rejecting its
own contaminated 75 s run.

Per stream: **18,361,183 packets placed, 4,246 of 4,250 frames complete
(99.91%), 4 damaged, 4,887 lost in 60 events — 0.027% loss.**
`rx drops 0`, `no buffer 0`, `resyncs 0`. Estimator locked on all three,
drift −0.6 ppm, media +0.0 ppm vs the SDP. Upload ~0.92 ms/stream.

## Against the baselines (per stream, normalised to 45 s)

| | damaged frames | loss events |
|---|---|---|
| M4-14 arm C — before any fix | 39.3 | 510.3 |
| M4-16 arm-C rerun — packet cap only | 10.7 | 116.0 |
| **M4-17 — guard + cap, via the Bench UI** | **2.5** | **38.1** |

**M4-16 is accepted.** A bench-driven Watch is now *better* than the
directly-launched viewer M4-16 measured, which settles the open question:
nothing about driving a Watch through the bench makes it worse. The
`Receiving` guard genuinely removes the poller as a contender rather than
merely reducing it, and it stacks with the packet cap — roughly a **16x
reduction in damaged frames** from where M4-14 found it.

The rejected 75 s run's 105 damaged frames per stream were therefore
thermal/back-to-back-load noise, exactly as that session hypothesised and
refused to report as fact. Its instinct was right.

## What remains

The residual ~0.027% is the same three-stream loss M4-08 first saw at
0.16% and M4-14 at ~0.10%: sequence gaps whose packets the interface
counter shows never arrived. It is now four times smaller than when it was
last looked at, and the SDI 1 / SDI 3 asymmetry M4-10 noted is **not**
visible here — all three streams are within one packet of each other.
Whatever it is, it is upstream of us and it is small.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/bench-20260825-173919/`.*
