# P-10 — loopback evidence (prawnstar, 2026-10-12)

A Bench built from `task/P-10-pattern-sound`, on its own ports (7850 page,
7851 node), label `P-10 scratch`, interface `lo0`, send range 239.99.41.x —
the owner's LunaLux untouched. Run under the machine's gate lock by
`p10-scratch-run.sh <dir>` with `scratch-config.toml` in `<dir>`.

Pattern 1, a 1280x720 grid with Tone (SDI embed), then Tone off, on, off, on
by Apply, then Stop. `loopback-tone-cycle.txt` is the run's own record:

- the picture's `lunalux-pattern` kept one pid (61245) through all four
  changes of sound; each Tone on was a new `lunalux-pattern tone`;
- the node showed `Pattern 1/Audio` 188–247 ms after Tone on and dropped it
  68–116 ms after Tone off;
- picture and sound files carry one `o=` line (one session, how
  Connections pairs them);
- after Stop the row says `stopped` with an empty message (one word on the
  page) and is still set to the grid with SDI-embed tone.

No receiver was routed (nothing loops back on loopback multicast). The
converter steps are the owner's: see the brief's SESSION-NOTES.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/p10-20261012/`.*
