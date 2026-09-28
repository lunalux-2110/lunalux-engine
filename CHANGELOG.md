# Changelog

All notable changes to the LunaLux engine are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## [Unreleased]

### Added

- **N-10 (2026-09-26):** An all-audio receiver is IS-04 audio; IS-05 reads its own essence.
- **OBS-11 (2026-09-26):** A planar 4:4:4 door on the FFI sender — the C ABI takes planar
  4:4:4 frames straight into the codec's surfaces.
- **N-13 (2026-09-27):** Receivers report what they get — through the node service,
  viewer windows, wall tiles, and the C ABI.
- **MV-07 (2026-09-27):** Wall tiles advertise what they can decode.
- **N-14 (2026-09-27):** Watch windows and audio receivers report too — audio receivers
  through their own C ABI entry point, Watch windows with their own counters.
- **MV-13 (2026-09-27):** A tile follows a raster change — a re-routed tile refits exactly
  like a fresh route.
- **MV-10 (2026-09-27):** The multiviewer is an application — LunaLux Multiview.app with
  saved walls, a settings page, and an API; a wall killed and reopened inside its lease
  comes back routed; a Linux app-grid launcher.
- **MV-09 (2026-09-27):** UMDs name the source and the host, on the window and on the
  wire alike — one renderer for a tile's UMD, an unrouted tile says NO SIGNAL.
- **UI-04 (2026-09-27):** Tone is a checkbox on every pattern row; a pattern row's audio
  is orthogonal to its picture; CLI patterns advertise over NMOS by default.
- **LX-07 (2026-09-27):** Bench is an app you can open, on both platforms — LunaLux
  Bench.app on macOS, the app grid and desktop session on Linux.
- **UI-05 (2026-09-27):** The multicast group is yours to choose — a pattern row sends to
  any typed-in group.
- **R-40 (2026-09-27):** BPF devices are provisioned, not found — `/dev/bpf0-31` at boot;
  Bench warns when a machine has fewer than 8 usable.
- **OBS-12 (2026-09-27):** `lunalux_version()` and the version in the attach reply.
- **OBS-15 (2026-09-27):** The sender's reservation crosses the FFI; the audio ring and
  frame queue are sized by the host.
- **N-15 (2026-09-28):** A sender survives the clock locking — keeps its cadence when the
  clock steps; a restarted row keeps its request.
- **R-44 (2026-09-28):** The capture buffer grows with the tap — a boot daemon raises the
  capture-buffer ceiling; a tap asks for what its flows may need and says what it got;
  `r44-wall-loss.sh` measures a wall's per-tile loss.
- **LX-12 (2026-09-28):** The Ubuntu package behaves like an app — one GPU start-up at a
  time, reentrant tear-downs.
- **UI-07 (2026-09-28):** Apply is instant and complete — routes first; Apply is offered
  only when the card differs from what the row is sending; `lunalux-pattern --sdp-only`
  writes the file a run would send under, and sends nothing.
- **OBS-17 (2026-09-28):** `LlSenderConfig::audio_only` — a sender that carries the sound
  alone.
- **R-43 (2026-09-28):** LunaLux Settings is a window; the engine is the menu-bar item
  "LunaLux". The engine quits cleanly on SIGTERM and says what is on air.
- **UI-06 (2026-09-28):** Connections uses the screen — two lists that scroll on their
  own; a patch can route the picture alone (`follow_audio`).
- **MV-18 (2026-09-28):** One UMD shape for every source — device · source over
  group:port · sender.
- **MV-17 (2026-09-28):** The wall's menu you can find — a MENU button, its own menu bar,
  ⌘, opens Settings.
- **LX-09 (2026-09-26):** The Linux receive path keeps up — 1080p60 and 4K60 PyroWave at
  default clocks.
- **V-05 (2026-09-26):** A viewer window is a TV on the desk — empty, named, renamed,
  retargeted — and so is the wall.
- **TOOL-06 (2026-09-26):** Utilization in the product — the engine measures its own CPU,
  GPU, memory, and per-NIC bandwidth, on a Utilization page.
- **LAT-01 (2026-09-25):** See the delay — a latency pattern, raw beside PyroWave in the
  wall, with a wall preset and a bench script.
- **OBS-09 (2026-09-25):** An FFI audio receive path — the C ABI receives ST 2110-30
  audio.
- **OBS-10 (2026-09-25):** The coded sender and receiver cross the FFI — ST 2110-22 over
  the C ABI; receivers declare what they can decode; Connections never offers a
  compressed flow to a receiver that cannot decode it.

### Changed

- **N-09 (2026-09-26):** A host's own read (`Node::read`) leaves a due activation for the
  host.
- **N-11 (2026-09-26):** A Bench restart brings its senders back; patched is not
  receiving — Connections says "no signal, not receiving" when a patched source stops.
- **MV-08 (2026-09-27):** A coded tile recovers from a loss burst on its own — resumes
  after a wedged sequence space, not a restart.
- **UI-04 (2026-09-27):** Start on a live row restarts it (Apply) with one generator.
- **TOOL-07 (2026-09-27):** One gate at a time per machine.
- **TEST-03 (2026-09-27):** One port allocator for every test (`lunalux-ports`); a coded
  session that joins mid-frame drops that frame, never calls it Complete.
- **R-42 (2026-09-28):** The BPF setup never asks — no interactive prompt on re-run.
- **R-45 (2026-09-28):** One signing identity, so macOS asks once; an installed binary
  never writes into a development checkout.
- **TEST-04 (2026-09-28):** The gate is a result again — test-gate.sh doc-tests no longer
  hide behind the first failure; warm-up margins for mediaclk and Bonjour.

### Fixed

- **TEST-02 (2026-09-26):** Three gate flakes — registry node expiry timing, a free port
  the kernel never hands out, latency_pair binding its receivers before the stream
  starts.
- **restart_keeps_on_air (2026-09-26):** Keeps both waits — V-05's `until()` and N-11's
  `until_launched()`.
- **LX-07 (2026-09-27):** A Bench with no display says so instead of opening nothing.
- **UI-05 (2026-09-27):** Wall re-sends refuse the 224.0.0.x control block.
- **R-43 (2026-09-28):** check-package no longer stops the building account's LunaLux.
