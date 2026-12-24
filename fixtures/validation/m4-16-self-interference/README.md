# M4-16 — the bench damages the streams it is showing you

Bench, 2026-08-25. Blackmagic device on `en5` (10GbE), the same three
1920x1080p60 senders M4-14 used (`239.10.10.1/2/3`). Continues
`fixtures/validation/m4-14-multiview/`, whose arm C
(`C-one-process-three-streams.txt`) is the "before" baseline this brief
diagnosed: 40/39/39 damaged frames and 510/511/510 loss *events* — three
independent streams whose event counts agree to within one, which no
per-stream cause produces. That correlation is what this fix targets.

## What changed

1. `receiving::Receiving` — a count-and-guard both a Run's measurement and
   a Watch's viewer now take for exactly the span they are actually
   pulling packets, replacing the `measuring: Arc<AtomicBool>` Watch never
   touched. `App::refresh_status` stands its own arrival sample down
   entirely while either is active.
2. `arrival::sample` stops at `ENOUGH_PACKETS` (50) rather than always
   waiting out its full window, so a *live* channel's own presence check
   finishes in low single-digit milliseconds instead of up to 150 ms —
   this is what still helps a receiver Bench does not know about (below).

## Confirmed on real hardware: a Watch pauses the panel entirely

Over the same HTTP API the page uses, against the real device:

| | `arrival_paused` | `arriving_packet_rate` |
|---|---|---|
| idle (nothing receiving) | `false` | 2900–3100 (per-channel) |
| 3-channel Watch live | **`true`** | `null` (all 3 channels) |
| Watch stopped | `false` | 1700–3000 again |

This is the direct fix for the bug as diagnosed: while a Watch is live,
`App`'s own status poller cannot contend with it at all — not "less
often", not "a shorter burst" — zero, because it never calls
`arrival::sample` in the first place. There is no longer a mechanism by
which Watch's own panel can damage the picture it is showing.

## Confirmed on real hardware: arm C rerun, packet-cap alone

`arm-c-rerun-after-fix.txt` — the *exact* arm C command
(`viewer-dev --sdp SDI1.sdp --sdp SDI2.sdp --sdp SDI3.sdp --iface en5
--duration 45`) with `lunalux-bench` idling in the background exactly as
it was for the original measurement (no Watch active — the poller cannot
know about a receiver started outside it, so this run isolates what the
`ENOUGH_PACKETS` cap alone buys):

| | damaged frames | packets lost | loss events |
|---|---|---|---|
| **before** (M4-14 arm C) | 40 / 39 / 39 | 25,343 / 20,411 / 20,402 | 510 / 511 / 510 |
| **after** (this rerun) | 11 / 10 / 11 | 12,433 / 4,497 / 12,431 | 115 / 116 / 117 |

Loss events fell ~4.4x and damaged frames ~3.7x from the packet cap alone,
even in the one case (an external, Bench-unaware receiver) the `Receiving`
guard cannot help. The per-stream event counts (115/116/117) are still
close to each other — expected, and out of scope here: the poller still
runs on its regular 3 s cadence and still touches all three groups within
the same short window each cycle, it is just far shorter now. Eliminating
that entirely requires the receiver to register with `Receiving`, which
Bench's own Watch does (previous section) and an external process
necessarily cannot.

## Not confirmed: a timed, cooled-down Watch-through-the-UI measurement

`watch-through-bench-ui-inconclusive.txt` is `viewer-dev`'s own final
report from a Watch started through Bench's real `/api/watch/start`,
closed by simulating the window's close (`System Events` + Escape, since
`viewer-dev` has no way to be told to stop from outside and this is not a
`--duration` run). It is **not** trustworthy evidence and is kept here
only so the number is not silently lost:

- It ran for **~75 seconds** (4,521 frames at 60 fps), not the project's
  45 s cap — a mistake in how this session timed the window-close attempt,
  not an intentional longer run. The cap exists for a reason; this should
  not have happened, and the run should not be read as a 45 s result.
- It followed directly after the arm C rerun above with no cooldown
  between two back-to-back full-rate 10GbE receive sessions on the same
  laptop — a plausible confound (thermal or otherwise) that the original
  M4-14 arms were not run under, since they were spaced discrete
  measurements rather than chained.
- Its numbers (105/105/105 damaged frames, ~67,460 lost, 1,664–1,684
  events, all three streams within 1.2% of each other) are *worse* than
  the arm C baseline this brief exists to fix, despite `arrival_paused`
  being independently confirmed `true` for the whole of this run (previous
  section) — i.e. the mechanism this brief diagnoses cannot be the cause
  of this particular number.

**This needs a clean rerun**: a single Watch, started cold (no run
immediately before it), held for exactly 45 s, closed the same way. That
is flagged here rather than attempted again in this session — see
SESSION-NOTES in the task brief.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/m4-16-self-interference/`.*
