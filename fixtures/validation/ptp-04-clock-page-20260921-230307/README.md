# PTP-04 acceptance — the clock page, driven against the house grandmaster

**prawnstar (M4 Mac), en5 → grandmaster `7C-2E-0D-FF-FE-1B-A4-74` on
domain 127, 2026-09-21.**

Every screenshot is a real render of the real page by headless Chrome
against a real `lunalux-bench` following the real bench clock. Nothing
here is a mock-up. The Bench under test ran on its own ports
(7822/7823) with its own config file, so this machine's own settings were
never touched.

| # | File | What it shows |
|---|---|---|
| 01 | `01-off.png`, `01-status-off.json` | **PTP off.** One grey word, one sentence about what that means for what this machine sends, and the switch. The live grid, the trend and the grandmaster panel are *absent* rather than full of dashes — an empty grid reads as a broken page, not as an off switch. |
| 02 | `02-acquiring.png`, `02-apply-on.json` | **Switched on from the page's own route.** Amber `SETTLING`, "Tracking the grandmaster, a little outside the lock band", the header chip appears from every tab, and the trend is already drawing 7 s of real offset while the clock converges. |
| 03 | `03-locked.png`, `03-status-locked.json` | **Locked.** Green `LOCKED`, live signed offset **−28.2 µs**, worst-in-window 28.2 µs, **3.32 ppm**, path delay **193.3 µs**, one step, and a **241-reading, 30-second** offset trend ranging −31.3 to +8.4 µs. The action is now a red **Stop**. |
| 04 | `04-grandmaster-fields.txt` | The grandmaster **in full**, every field ADR 0030 §8 asks for: clock ID, port, domain, version, priority1/2, class, accuracy, variance, steps-removed, time source — and the timescale, spelled out as "arbitrary — this master's time is a counter since it started" (PTP-01's finding, on the page rather than in a commit message). |
| 05 | `05-apply-off.json`, `05-status-off-again.json` | **Switched off again from the page.** The service reports itself off and the shared clock region is unlinked — checked on disk, not inferred. |
| 06 | `06-bad-nic.png`, `06-status-bad-nic.json` | **A PTP NIC this machine does not have.** Red `NOT RUNNING` carrying the service's own words ("interface en99 has no IPv4 address to join on"), the picker keeping `en99 — not on this machine` visible because it is the reason nothing started, and the blocking problem in full. Not a dead page. |
| 07 | `07-apply-bad-nic-refused.json` | And **applying** that NIC is refused by name, with the list of interfaces this machine actually has. |

## What the numbers are and are not

The clock's *quality* is PTP-01's measurement and nothing here re-measures
it. −28.2 µs is one instant in one 30-second window on a busy laptop; the
trend beside it is the honest picture, and across the captures in this
folder the live offset ranged roughly ±30 µs with excursions past 100 µs
while the servo was still settling. That is PTP-01's ±50 µs give or take a
run, on software timestamps, and the page says so in the words underneath.

## The four defects these renders found

Reading the page's source could not have found any of them.

1. **The whole page was dead** for twenty minutes on a `const` that
   shadowed its own function's parameter — with all 36 page tests green,
   because they read the source as text and a syntax error satisfies text
   perfectly. `the_pages_javascript_parses` now parses the inline script
   through `jsc` and fails on exactly that input.
2. **The trend was a staircase.** The service published only the *worst*
   offset over five seconds, which is a max-hold; a trend of it cannot
   show a clock settling. It now publishes the live signed offset too.
3. **The page said "the master has gone quiet"** every time a healthy
   macOS clock crossed its own 50 µs lock band — constantly, on a platform
   measured at ±50 µs. Holdover now means the master has actually gone.
4. **Three tiles read "not yet"** beside a chart plotting a hundred
   microseconds of real offset, because the service hid the offset, the
   bound and the frequency until the first lock.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/ptp-04-clock-page-20260921-230307/`.*
