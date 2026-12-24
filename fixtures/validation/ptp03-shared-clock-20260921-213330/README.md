# PTP-03 acceptance — one follower, one clock, two processes reading it

**prawnstar (M4 Mac), en5 → the bench grandmaster
`7C-2E-0D-FF-FE-1B-A4-74` on domain 127, 2026-09-21. All steps PASS.**

Produced by `scripts/ptp03-shared-clock-check.sh en5 127`, which runs its
own Bench on its own ports with its own config file and touches none of
this machine's settings.

## What it shows

| # | File | The finding |
|---|---|---|
| 01 | `01-sender-refusal.log` | With PTP off, `lunalux-pattern --ptp` **refuses** and names the missing service (ADR 0030 §7). It does not quietly free-run, which is how a converter comes to accept our video and silently decline our audio. |
| 02 | `02-reader-with-no-service.log` | So does a reader. |
| 04 | `04-ptp-status.json` | The service locked: **offset 45.5 µs, path delay 192.0 µs, −6.8 ppm**, grandmaster class 248, steps-removed 0, `traceable: false` (the bench GM runs an arbitrary timescale — PTP-01's finding, unchanged). |
| 05 | `05-ptp-ports.txt` | **One** process on this machine holds UDP 319/320 — ADR 0030 §1, measured rather than asserted. |
| 06, 07 | `06-reader-a.log`, `07-reader-b.log` | Two `ptpwatch --host-clock` processes, 21 readings each, every one locked. |
| 08 | `08-readers-agree.txt` | **22 distinct anchors published, 20 seen by both, one publisher pid, one grandmaster.** The comparison is of the published estimate itself (`anchor_raw_ns`, `anchor_ptp_ns`, `freq_ppb`), not of derived times — two followers would produce estimates that are merely *close*, which is what makes that failure hard to see. |
| 09, 10 | `09-sender.log`, `10-sender.sdp` | A sender launched against the already-locked service **had its clock 0.09 s after launch** and declared `a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127` with `a=mediaclk:direct=0`. PTP-01 measured a follower *acquiring* in 2.5–3.7 s; 0.09 s is not an acquisition, it is a read (ADR 0030 §2). |
| 11–13 | settings off, status, refusal | PTP switched off **from the settings page's own route**, the way an operator does: the service reports itself off, the region is unlinked, and a `--ptp` sender refuses again. |
| 15 | `15-sender-freerunning.sdp` | A sender that never asked for PTP declares `ts-refclk:localmac`, exactly as it always did. |
| 16 | `16-ptp-ports-after.txt` | Empty: a clean quit leaves no PTP port open. |

## What it does not show

The clock's *quality* is PTP-01's measurement and is unchanged by this
brief. The 45.5 µs here is one five-second window on a busy machine;
earlier runs the same hour read 30.8 µs and 53.4 µs, and one read
126.5 µs while the servo was still settling. All of that sits inside
PTP-01's ±50 µs give or take a run, and none of it is a new measurement
of the follower. What this folder measures is the **sharing** of it.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/ptp03-shared-clock-20260921-213330/`.*
