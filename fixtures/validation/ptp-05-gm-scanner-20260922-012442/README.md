# PTP-05 acceptance — the cross-domain grandmaster scanner

**prawnstar (M4 Mac), en5, 2026-09-22. All steps PASS.**

Produced by `scripts/ptp05-scan-check.sh en5 127`, which runs its own
Bench on its own ports with its own config file and touches none of this
machine's settings.

## What it found

The converter's own grandmaster, on the domain it is actually on, with
every field ADR 0030 §9 asks for — and it did not have to be told the
domain to find it:

```
DOMAIN  GRANDMASTER              PRI1 PRI2 CLASS ACCUR STEP TIMESCALE SEEN   EVERY FROM
127     7C-2E-0D-FF-FE-1B-A4-74   127  128   248   254    0 ARB         20   250ms 10.0.0.2
```

| # | File | The finding |
|---|---|---|
| 01 | `01-scan-no-service.txt` | `lunalux-ptpwatch --scan` finds it **with no PTP service running at all**. That is the state the scanner exists for: "I don't know my domain" comes *before* anybody turns PTP on. |
| 02 | `02-bench.log` | A Bench with PTP on, so there is a real lock to disturb. |
| 03 | `03-scan-endpoint.json` | The same grandmaster over `GET /node-service/v1/ptp-scan` — identity, domain, priority1/2, class, accuracy, steps-removed, time source, announce interval, source address, and whether its timescale is traceable. |
| 04–07 | offsets + `07-disturbance.txt` | **The brief's question, measured.** |
| 08 | `08-scan-on-the-page.png` | The scanner on the PTP page: one row per grandmaster, and a **Use domain 127** button that fills the domain box in — which is the errand the operator came for. |

## Does scanning disturb the follower?

The brief's acceptance is "offset before/after within noise", and two
single readings cannot answer that — a software-timestamped Mac wanders
by tens of microseconds on its own, so any two readings differ. So the
script compares two **distributions**: 20 s of the live offset with
nothing else running, against 20 s with scans running back to back.

```
quiet     n= 20  median=   -28.0us  spread(sd)=   11.5us  min=   -35.1  max=    17.9
scanning  n= 20  median=   -25.1us  spread(sd)=   11.9us  min=   -34.8  max=     3.0

median shift      2.8 us
spread ratio      1.03x (scanning / quiet)
```

The median moved 2.8 µs against an 11.5 µs tolerance and the spread did
not grow. A scanner that really perturbed the follower — stealing
packets, delaying its thread, competing for the socket — would change the
servo's *input* and miss by orders of magnitude, not by a quarter of one
standard deviation.

## How the screenshot was taken

Headless Chrome renders the page and runs its JavaScript but cannot press
a button, and the scan is deliberately button-driven: a page that scanned
on a timer would be the permanent second listener the brief is at pains
to avoid. So `08` was captured through a small proxy that serves Bench
verbatim and appends one line to the HTML — a click on the scan button
once the page has loaded. The page, the script, the node service's
answers and the grandmaster on the wire are all real and unmodified; the
injection exists only so a screenshot can show a populated table, and is
not shipped code.

## What this run does not show

**Only one grandmaster was on this network.** The bench has a single
converter announcing, so the multi-domain case — the one the feature is
really for — is exercised by unit tests (`the_domain_is_read_from_the
_header_not_from_the_address`, `the_list_puts_the_nearest_best
_grandmaster_first`) and not by this hardware. A facility with two
domains would be the real proof, and nobody here has one.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/ptp-05-gm-scanner-20260922-012442/`.*
