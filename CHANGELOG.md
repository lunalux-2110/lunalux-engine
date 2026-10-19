# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added — 2026-10-14
- OBS-22: a restarted sender resumes its flows from where the last left off —
  `lunalux_sender_finish` reports where each flow ended and
  `LlSenderConfig::continue_from` starts each flow's sequence there and asks
  for its source port.

### Fixed — 2026-10-14
- PTP-09: a Mac's clock keeps its PTP lock when the machine gets busy — no
  lock loss while software acquisition swings; late Syncs are named as the
  network's, not a grandmaster jump; walls sized to fit the link.
- R-52: page polls have a one-second floor and back off when they fail; one
  failed first load no longer stops all the polls.

### Changed — 2026-10-14
- R-41: the 0.3 → LunaLux product rename — LunaLux.app (process `lunalux`,
  `org.lunalux.engine`), LunaLux Sender, `lunalux.service`; the installers
  retire the 0.3 names (`lunalux-bench` and `lunalux-bench.service` stay as
  aliases for one release); every page route moves under `/api/v1` (the 0.3
  paths keep answering for one release, deprecated); the Tests tab is Bench
  and no word on screen says Bench.

### Added — 2026-10-13
- TOOL-09: System → Events — every machine's events, newest first (time,
  machine, what, stream, cause, with filters). The bench notes once a second
  what changed — dropouts with their length and cause, senders, routes, PTP,
  a busy CPU — and serves them at `/api/v1/events`; a picture's dropouts are
  counted where the screen judges them and travel in the receiver's report.
- N-29: sender groups — every row carries its own group (kept beside its
  settings); the engine suggests and checks groups (`lunalux_group_suggest`,
  `lunalux_group_check`); a changed group is checked against every sender on
  the network and the reserved groups and refused naming who has it; Groups
  in use is red whenever two senders share a group.
- MV-32: difference tile — a wall tile with its own A and B receivers, held
  and subtracted, never drawn; two senders matched by picture (a 32x18 luma
  thumbnail per held frame); the wall logs its difference tiles' verdicts and
  PSNR (`lat01 --difference`).
- MV-31: the wall's sound is a mix — any tiles' channels summed to stereo
  (1/n a side so it never clips), on the speakers and the sound output; the
  wall's page gets a Sound panel with the mix as a tiles × channels matrix of
  checkboxes, applied on the click.

### Changed — 2026-10-13
- UI-09: nouns, not sentences — section prose becomes hover help; "This
  machine is Sending on / Receiving on"; Settings is System; no box or bench.

### Fixed — 2026-10-13
- The MV-31 × MV-32 and TOOL-09 × UI-09 merges: the difference tile's Side
  aliased beside the mix's, the saved field count, the render check's summary.

### Added — 2026-10-12
- N-31: a route follows its sender — the engine hands every receiver the
  sender's new description within a second; two senders on one group are
  named on the row and the tile, not left to glitch; the route-settle hitch
  measured.
- N-28: everything is named by its host — node, device, senders, receivers,
  Viewer windows, walls' tiles and outputs; this machine on every platform.
- V-07: Viewer and wall chrome — Cmd+F / Super+F fullscreen, the menu stays
  open while used, sound can be turned off, windows reopen where they were.
- LX-18: the engine waits for its card — node, PTP and the network listeners
  start when the link has an address; boot order; a bare `--log` works for a
  wall.
- P-10: a pattern's sound is a sender of its own — Tone moves only the sound;
  a row's status comes from the node; rows keep their settings; pattern
  defaults (`lunalux-pattern --size` and `--rate` default to 1920x1080 at 60).

### Changed — 2026-10-12
- N-27: on/off is IS-05 `master_enable` — on, no signal in is amber; a
  heading with every sender on shows on.
- R-51: Settings behaves like a Mac window — reload, file pickers, whose page
  it is always visible, Back, Quit takes Settings with it.
