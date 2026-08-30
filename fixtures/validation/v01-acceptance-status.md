# V-01 / M6-04 live acceptance — 2026-08-30, bench partially back

The dev bench (build v0.1.6-9, with V-01 and the dev-pairing fix) ran on
`en5` with a scratch config: both nodes discovered, ours showing
**Viewer 1–4 as routable destinations** for the first time, the
converter's 9 senders and 9 receivers listed.

**Blocked on signal, not on code.** The converter's IS-04 reports every
video flow as 0x0 — no SDI input sees the test pattern generator, so the
box publishes no transport file and the controller honestly refuses to
offer its senders ("is not describing a video stream"). SDI 1's sender
was enabled to check (master_enable did not conjure a description) and
restored to off, as found.

When a real signal reaches an input, the whole acceptance is three
clicks in Connections: box sender → Viewer 1 → window (no-signal card,
then picture) → unpatch. Nothing further needs building.
