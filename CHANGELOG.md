# Changelog

All notable changes to the LunaLux engine are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).

## [Unreleased]

### Added

- **R-47 (2026-09-28):** `r47-wall-envelope.sh` measures the wall's envelope on a
  machine with a fan — the step is the Air's heat, the level is the 4K output's
  GPU cost.
- **N-16 (2026-09-28):** Audio follows video for every sender pair — by the
  shared SDP session — and follows it off.
- **V-06 (2026-09-28):** LunaLux Viewer is an application — windows you create,
  name and keep.
- **R-46 (2026-09-29):** Capture setup from the app — a button and macOS's own
  password dialog.
- **N-12 (2026-09-29):** One network view — Machines page, the door and site
  token, groups in use, Patch at a time.
- **MV-20 (2026-09-29):** A half-rate mode for the wall — Rate: Full / Half,
  skipped frames dropped before a buffer is taken.
- **TR-07 (2026-09-29):** The jumbo runs, lights out — the measurement script
  and its analysis.
- **N-18 (2026-09-30):** An attached app says its version — attach carries the
  app's build and the library it linked.
- **MV-12 (2026-09-30):** A difference tile — two tiles subtracted on their
  10-bit samples, frames matched by strip or timestamp, PSNR in the corner.
- **N-21 (2026-09-30):** A sender that is switched off says so, and Settings
  turns it on — Turn on, Turn off, Turn all on.
- **MV-11 (2026-09-30):** The wall has sound — one tile heard at a time,
  metered, and a 2110-30 sound output.
- **OBS-18 (2026-09-30):** `LlSenderConfig::payload_budget` — a host can ask
  for large packets.
- **N-20 (2026-09-30):** Large packets are a sender's setting — a checkbox on
  patterns and the wall's raw output, refused toward a receiver that cannot
  take them; every source has a kind.
- **TR-10 (2026-09-30):** Large packets for the compressed output; a second
  shared capture for large flows routed to a running wall or Viewer.
- **C-13 (2026-09-30):** `r47-wall-envelope.sh --remote-env`.
- **MV-14 (2026-10-01):** A headless wall — a Linux box with no desktop boots
  into its walls.
- **MV-28 (2026-10-01):** One source on many tiles — a second tile joins the
  running flow as a consumer, and leaves alone.
- **LAT-02 (2026-10-02):** The stages a frame waits in, readable by a host —
  queue wait, lead, deferrals, decode wait, receive latency, the engine's
  clock over the C ABI.
- **OBS-19 (2026-10-02):** `probe live --sync-test` reads lip-sync off the
  wire; the sender says how far ahead it takes sound.
- **TOOL-05 (2026-10-02):** A Timing page in Bench — where each frame's time
  goes, from run logs and OBS stage budgets.
- **LAT-03 (2026-10-02):** Sound built per packet on a just-in-time lane; a
  live take for live producers.
- **TOOL-08 (2026-10-02):** OBS writes its stages — run logs over the C ABI,
  one stage vocabulary, a receive meter for compressed tiles.
- **OBS-20 (2026-10-02):** A coded sync reader; a quiet machine includes
  Spotlight; a live take placed from the median of its watched frames, room
  6 ms.
- **N-25 (2026-10-03):** A site token you can say — New token makes one
  lowercase adjective-animal word.
- **TR-09 (2026-10-03):** Two more jumbo phases — the wall for 30 minutes with
  a far receiver, and send-while-receiving at 1208 and 8000.

### Changed

- **LX-08 (2026-09-29):** the-brain has one tidy layout — `~/lunalux`, codecs
  in the XDG path, gate copies pruned.
- **MV-19 (2026-09-29):** The wall's 4K re-send costs less GPU — words painted
  on change, clear on a new shape, raw tiles copied by the GPU.
- **MV-16 (2026-09-29):** A tile says when the raster it was told is wrong; a
  patch disturbs only its own tile.
- **LX-11 (2026-09-29):** The wall re-sends on Linux — the Mac compositor on
  Vulkan, dma-buf planes, raw packed on the GPU.
- **MV-23 (2026-09-29):** No signal goes black at once — judged on frames
  arriving, one verdict a pass.
- **LX-13 (2026-09-29):** The Linux wall receives without loss — a reader per
  flow on the socket path; a Linux box hears its own multicast.
- **UI-08 (2026-09-30):** The PTP page reads cleanly — labelled rows, a
  hardware or software badge, one dim line when off.
- **LX-14 (2026-09-30, part 1):** A Linux sender's pacer and feeders run at
  real-time priority, below the receive readers; the installers grant
  `lunalux-pattern` the capability; the pattern's overlay redraws only what
  changes.
- **R-48 (2026-09-30):** No capture message names a terminal; off macOS the
  socket path is not a fallback.
- **MV-22 (2026-09-30):** The raw wall's frames leave on time — segmented
  sends on Linux; the coded sender no longer gives up on a frame part-way.
- **R-49 (2026-09-30):** No message names a terminal, anywhere; the .deb turns
  the discovery service on.
- **TR-08 (2026-09-30):** MAXUDP says what the standard says; a receiver
  advertises what it takes and refuses what it cannot; the receive pool
  scales with the packet size.
- **LX-14 (2026-09-30):** the-brain sends on time — the ceiling measured with
  segmented sends; the Linux updater grants with `sudo -n` first.
- **N-23 (2026-09-30):** One small switch on every source row, and no more
  buttons.
- **LX-10 (2026-09-30):** Decode off the session thread — a decoder that falls
  behind costs whole frames, counted, never packets.
- **MV-25 (2026-10-01):** A coded frame with less lead than its encode takes
  the next slot, whole and on time.
- **LX-15 (2026-10-01):** Each decoder is warm before its first frame, and
  its thread runs at real-time priority below the session.
- **MV-26 (2026-10-01):** The wall starts its tiles after its first frame, and
  stops them before its decoders and its GPU; one wgpu instance per process.
- **MV-27 (2026-10-01):** A wall follows its engine on Linux too — pidfd
  watch, and the wall leaves the node first.
- **MV-24 (2026-09-30):** The wall leaves the network when it is told to stop —
  one termination path shared with Viewer.
- **MV-29 (2026-10-02):** Tiles of one raw source share one reassembly; a
  wall's loop stops spinning a core.
- **LX-16 (2026-10-02):** Receive work on CPUs of its own — readers, sessions
  and pacers off the media NIC's interrupt CPUs; the installer pins them;
  readers keep unfilled buffers.
- **LX-17 (2026-10-03):** The installer deepens the media NIC's receive rings
  to 2048; only queue vectors count; Settings says the rings.
- **N-26 (2026-10-03):** Go easy on the converters — a steady pass asks a node
  6 things (was 32), no retries in the background, a slow node backed off,
  slower when nobody looks.
- **P-08 (2026-10-02):** A pattern follows its parent on Linux and keeps out
  of a group this machine sends to; LunaLux Viewer quits cleanly when its
  parent goes.

### Fixed

- **TEST-05 (2026-09-28):** Six flakes under sustained load root-caused —
  three in the product, three in the tests; the gate waits for a foreign
  build.
- **N-19 (2026-09-29):** A pattern stops when it is asked — the engine no
  longer passes its held signals to what it starts.
- **PTP-08 (2026-09-30):** The PTP thread does not spin — a transmit stamp is
  matched to its own Delay_Req, the error queue is drained, and a loop that
  reads nothing naps.
- **N-22 (2026-09-30):** A stopped pattern row stays stopped — the operator's
  Stop forgets a controller's remembered start; every start says who asked.
- **TEST-06 (2026-10-01):** A reader allocates before its spawn returns; a
  wall told to quit while opening no longer deadlocks; two tests judge what
  they claim.
- **TEST-07 (2026-10-01):** The gate cannot hang — scoped producers stop on
  unwind, nextest kills at 48 s, the gate prints its load.
- **P-09 (2026-10-02):** The pattern's skips were its frame loop — the
  latency counter paints a row a glyph at a time.
