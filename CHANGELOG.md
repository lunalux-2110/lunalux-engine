# Changelog

All notable changes to LunaLux Engine are documented here. Entries are
distilled from the merge history; the changelog is refreshed weekly.

## [Unreleased]

### Added

- Ubuntu `.deb` packaging: install once, run like a Mac. Build script,
  maintainer scripts, Bench's login service and launcher; every build
  checks itself (dash, binaries start, validators, prerm's process
  selection, bare-box `Depends`); docs for the `.deb` included (LX-06).
- Linux viewer desktop integration: window identity, launcher, Mac icons
  (LX-05).
- DNS-SD on Linux: the-brain is a first-class NMOS node. A name conflict
  renames on Avahi instead of losing a machine; `libdns_sd` linked on
  Linux with avahi-compat's two gaps reconciled (LX-04).
- Hardware timestamps make the Linux clock sub-microsecond; `ptpwatch`
  asks what a NIC can do, and a bench script proves it (PTP-06).
- PTP amplitude hysteresis so the Mac clock holds 'locked' (PTP-07).
- Channel ident blinks its number on the picture, not only beeps (AUD-02).
- Bench UI render harness kept (TOOL-02).
- `bench-pass.sh`: guided walkthrough of the human confirmations.
- A converter refusing 30 fps is named as that, not as a fault (OBS-06).
- Bench scripts unpatch on exit, so a dead sender cannot wedge the
  converter (TOOL-01).
- NMOS node: a resource that comes back already routed is told so by its
  registration (N-08).
- Node client says truthfully why there is no NMOS presence; a media-NIC
  seam for new receivers (OBS-08).
- Unpatch depends on the receiver's state, not a name match; a receiving
  row always offers Unpatch, whatever is selected (UI-03).

### Changed

- A client leaving keeps its routes and what is on air; only a removal
  forgets (N-08).
- A Bench restart — and a restart of the node's host — keeps what is on
  air (N-07).
- The paired re-route button drops the alignment floor (UI-03).

### Fixed

- Clippy clean on Linux: two pre-existing Linux-only lints.
- Bench script tells you to read the number, not count beeps (AUD-02).
- Operators are no longer shown Avahi's lecture to developers (LX-04).
- Mediaclk fallback is tested for what it promises; Sender Report pairs
  are taken at one instant (TEST-01).
