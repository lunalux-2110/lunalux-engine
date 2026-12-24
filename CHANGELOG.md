# Changelog

What changed in each LunaLux release.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versions follow [Semantic Versioning](https://semver.org/); before 1.0, a minor release may change settings, routes and names.

## [Unreleased]

Nothing yet.

## [0.4.0] — 2026-12-24

### Changed — new names

- **LunaLux Bench is now LunaLux.** It is the menu-bar item on a Mac and the process `lunalux`. On Linux the service is `lunalux.service`.
- **LunaLux Settings** is its page, in a window of its own. The tests are its **Tests** page.
- **LunaLux Viewer**, **LunaLux Multiview** and **LunaLux Sender** are the apps. Sender is new.
- Installing 0.4 removes `LunaLux Bench.app`. `lunalux-bench` and `lunalux-bench.service` still work for this release, and say what they are now called.
- **Every API route is under `/api/v1/`.** The old `/api/…` paths answer through 0.4 with a `Deprecation` header, and go in the next release.
- macOS asks once more for Local Network access, because the name is new.

### Added

- **LunaLux Viewer is an app.** Its windows are yours: create, name and keep them. Each one is on NMOS, says NO SIGNAL until routed, and reopens where it was.
- **LunaLux Multiview is an app,** with saved walls, a settings page and an API.
  - A wall's sound is a mix: any tiles' channels, summed to stereo, on the speakers and as an ST 2110-30 output.
  - Difference tiles: two sources subtracted, with PSNR, to compare a raw picture with its compressed copy.
  - One source can feed several tiles.
  - A half-rate mode, for machines that cannot hold a 4K output at full rate.
  - On Linux, walls re-send their picture, and a headless machine boots into its walls.
- **LunaLux Sender**: the test pattern sender in a window of its own.
- **Machines page.** Every LunaLux engine on the network, with its version, PTP, MTU and what it sends. Open any machine's pages from here.
- **Site token.** One word, the same on every machine, lets one machine open another's Settings. **New token** makes one you can say, like `bravefox`.
- **Groups belong to senders.** Each sender carries its own group. LunaLux suggests a free one, checks a new one against every sender on the network, and names who has it. **Groups in use** turns red when two senders share one.
- **Large packets** (8,000-byte payloads) are a per-sender option between LunaLux machines on a jumbo network. Receivers say what they take, and Connections refuses what cannot work.
- **Turn senders on and off** from Connections. A sender that is on with nothing coming in shows amber.
- **Events** (System → Events, and `/api/v1/events`): dropouts, routes, senders and PTP, on every machine, newest first.
- **Utilization** and **Timing** pages: what the machine is spending, and where each frame's time goes.
- **Latency pattern**, with a wall preset, to read the delay between two tiles of one source.
- A pattern's tone is its own sender, and audio follows video for every sender pair.
- macOS packet-capture setup from Settings, with macOS's own password dialog.
- PTP shows how often it lost lock in the last hour, and why.
- For host applications such as the OBS plugin: audio receive, compressed send and receive, sound-only senders, large packets, stage timings, and a sender that resumes its sequence after a restart.

### Changed

- Every machine, sender and receiver is named by its host first: `studio-mac · Pattern 1`.
- The engine brings back its senders and nodes when it restarts.
- Connections uses the screen: two lists that scroll on their own, one switch per source, and a patch can route the picture without its sound.
- A tile or window with no signal goes black at once. It never freezes on its last picture.
- The engine is gentler with converters: a steady pass asks a device 6 things instead of 32, and backs off from a slow one.
- On Linux, the installer keeps the network card's interrupts off LunaLux's receive CPUs and deepens its receive ring. Sends are segmented, and timing threads run at real-time priority.
- At boot on Linux, the engine waits for its network card to have an address.
- One signing identity per build machine, so macOS remembers its answers between updates.
- No message tells an operator to open a terminal.

### Removed

- Patching at a time. A patch with `at_unix_ms` is refused. Scheduled routing, if it returns, belongs to the coming LunaLux NMOS Router.
- The block of 16 send groups per machine. Groups are per sender.

### Fixed

- A Linux wall no longer loses packets when receiving several raw feeds.
- A compressed tile recovers from a burst of loss by itself.
- A Mac keeps its PTP lock when the machine gets busy.
- The PTP thread no longer spins a core.
- A stopped pattern row stays stopped, and a pattern stops when asked.
- Settings' pages back off when the engine does not answer, instead of flooding it.

## [0.3.1] — 2026-09-26

### Added

- **The Ubuntu package** (`.deb`): install once, and LunaLux runs as it does on a Mac. Apps in the app grid, the engine at login, PTP permissions granted.
- **Linux**: the viewer with its launcher and icons; NMOS discovery through avahi; batched send and receive.
- **PTP as a machine service**: one follower per machine, read by every LunaLux process. Hardware timestamps on Linux. A PTP page, and a scanner that finds grandmasters on every domain.
- **Audio to a converter in one gesture**: the 16-channel shape Blackmagic converters embed into SDI.
- **Channel identification**: a tone that beeps out each channel's number, which also blinks on the picture.
- **Latency pattern** and a raw-beside-PyroWave wall to see the delay.
- For host applications: audio receive, compressed send and receive, and 4:4:4 frames straight to the codec.
- A converter that refuses 30 fps is named as that, not as a fault.

### Changed

- An app leaving keeps its routes and what is on air. Only removing it forgets them.
- Restarting the engine keeps what is on air.
- Connections' buttons say **Patch** and **Unpatch**, and Unpatch follows the receiver's real state.

### Fixed

- A Mac's PTP clock holds "locked" instead of flickering.
- Test scripts unpatch when they exit, so a dead sender cannot hold a converter.

## [0.3.0] — 2026-09-19

The first release shipped as three pieces: the engine, the OBS plugin, and the PyroWave codec plugin.

### Added

- **NMOS end to end.** LunaLux joins any conformant registry (found by DNS-SD or typed, with failover between registries), and ships a registry of its own, tested with the AMWA suite.
- **OBS both ways**, in the separate plugin: an ST 2110 source, and an output that sends the program's picture and sound. Both are on NMOS.
- **The multiviewer.** Tiles in a layout, each one an NMOS receiver, patched live without disturbing the others. The wall re-sends its picture as its own stream, with labels.
- **Compression (ST 2110-22)** through codec plugins. With PyroWave, a 10 GbE link carries 11 to 170 1080p60 streams, depending on the picture, instead of 3.
- **Audio**: ST 2110-30 at L16 and L24, RTCP sender reports, and an A/V sync test pattern.
- **Named sender rows** in the test pattern sender.
- The Mac `.pkg` installs LunaLux Bench, Viewer, the command-line tools and an uninstaller.

## Earlier

0.1.0 (2026-08-28) to 0.2.8 (2026-09-06) were builds for the project's own test machines.
Their notes are on the [release page](https://github.com/lunalux-2110/lunalux-engine/releases).

[Unreleased]: https://github.com/lunalux-2110/lunalux-engine/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/lunalux-2110/lunalux-engine/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/lunalux-2110/lunalux-engine/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/lunalux-2110/lunalux-engine/releases/tag/v0.3.0
