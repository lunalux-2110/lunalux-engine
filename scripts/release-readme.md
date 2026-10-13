# LunaLux 2110 — macOS (Apple Silicon) build

This tarball is a self-contained build of LunaLux 2110: no Rust toolchain,
no repository checkout, no `cargo` required. It runs on any Apple Silicon
Mac (see VERSION for exactly what was built and when).

**Not a developer? Get `LunaLux-<version>.pkg` from the same release
instead.** It's a double-clickable installer — no terminal, nothing to
extract — that does everything below in one step (see that release's
notes for the one-time Gatekeeper workaround an unsigned `.pkg` needs).
This tarball and its `install.sh` are the terminal-based equivalent,
kept for developers and scripted setups.

## Install

```sh
./install.sh
```

Copies the CLI binaries below to `/usr/local/bin`, copies **LunaLux.app**,
**LunaLux Settings.app**, **LunaLux Viewer.app**, **LunaLux
Multiview.app** and **LunaLux Sender.app** to `/Applications`, grants this
Mac's one-time packet-capture permission, and checks it all worked. Needs
your password once, for the permission step. Add `--user` to install the
CLI to `~/.local/bin` and the apps to `~/Applications` instead (no admin
rights needed for either copy; the capture-permission step still asks for
your password, since that part is a machine-wide setting no matter who
installs).

Prefer to skip the script? Drag the five apps straight into
`/Applications` yourself — they are
ad-hoc signed and quarantine-cleared the same way either path ends up, and
double-clicking a freshly-downloaded one still needs the one-time
Gatekeeper override `install.sh` otherwise handles for you: macOS blocks
the first launch and calls it malware, and the only way through is
System Settings → Privacy & Security → Open Anyway (see the `.pkg`
release notes for the full sequence; right-click → Open no longer works
on current macOS). Either way, the packet-capture permission below is a separate,
one-time step only `install.sh` (or `setup-macos-bpf-capture.sh` by hand)
can grant — an app you only dragged into place will explain that itself
the first time it needs it and cannot get it.

Safe to run again — re-running repairs or refreshes an install without
asking anything twice.

To remove everything this installed: `./uninstall.sh` (or
`./install.sh --uninstall`; add `--user` if you installed with it).

## Using it

**LunaLux Settings** — double-click it in Applications. It is the page in
a window of its own: in the Dock, brought forward by a click, closed with
⌘Q. It starts LunaLux if it is not running.

**LunaLux** itself — the engine — is the item in the menu bar. It keeps
running when Settings is closed: patterns keep sending, windows keep
showing. Its menu has **Open Settings…** and **Quit LunaLux**, which asks
first when anything is on air and then stops everything cleanly, with no
orphaned process left holding the port. It is `LunaLux.app` in
Applications (before 0.4 it was `LunaLux Bench.app`; installing 0.4 removes
that one). If a different build is already running, it asks rather than
silently sharing the port with it.

**LunaLux Viewer** — double-click it in Applications. Your windows open
as you left them: names, places, and what was routed to each.
Each window is on the network by its name, ready to be routed to.
Nothing routed shows NO SIGNAL; the window stays.
⌘N makes another window, and asks its name first.
⌘, opens Viewer's own page — also **Settings…** in the menu bar.
There you make, rename, open, close and remove windows,
choose the one window whose sound plays, and turn on "Open at login".
Renaming a window keeps its route. A closed window is off the network
until you open it again. Closing the last one quits Viewer.
The ⚙ MENU button, F1, Esc and the hiding pointer work as on the wall.

**LunaLux Sender** — double-click it in Applications. It is LunaLux
Settings opened on the Test Pattern Sender: add a pattern, name it, give it
a group, start it.

**LunaLux Multiview** — double-click it in Applications. It opens your
wall as you left it: layout, names, fullscreen, outputs. Nothing routed
yet is fine — every tile says NO SIGNAL and is already on the network,
waiting to be routed to.
Its menu is the **⚙ MENU** button, top-left. It shows for the first
30 seconds, then whenever the pointer moves near that corner. F1 opens it too.
⌘, opens the wall's own page — also **Settings…** in the menu bar.
There you set the layout, the tile names and the wall's 2110 outputs,
and "Open at login", to bring it back by itself.
Esc leaves fullscreen. ⌘Q quits, and asks first while tiles show pictures.

All remain full command-line tools too — `lunalux`,
`lunalux-viewer-dev` and `lunalux-multiview` in the table below are the
exact same binaries the apps wrap, for scripting or development.

## What's here

| Binary | What it does |
|---|---|
| `lunalux` | The engine: serves LunaLux Settings (with its Bench tab of tests) and hosts this machine's nodes. Run it, then open the URL it prints. |
| `lunalux-bench` | 0.3's name for `lunalux`: says so and runs it. Gone in the release after 0.4. |
| `lunalux-probe` | CLI analyzer: pcap or live ST 2110 streams → stats and PNG frame dumps. |
| `lunalux-pattern` | Test-pattern / static-image ST 2110 sender. |
| `lunalux-viewer-dev` | LunaLux Viewer with no arguments; with `--sdp`, `--stream` or a pcap, those streams in a window. |
| `lunalux-multiview` | A wall of streams in a layout, routable over NMOS, re-sent as 2110 if asked. `--wall N` opens a saved wall; its page is on 7819+N. |

Things to try first:

```sh
lunalux                                          # serves LunaLux Settings — follow the URL it prints
lunalux-pattern bars --size 1920x1080 --rate 60   # sends on this machine's default multicast group
lunalux-probe live --width 1920 --height 1080     # joins that same default group and reports stats
```

(Both default to the first group of this machine's settings file — no
address needed until you want a different one; add `--dest`/`--addr` to
override it.)

`lunalux-pattern --help`, `lunalux-probe --help`, and `lunalux-viewer-dev
--help` describe every subcommand and flag; each tool also reads a
per-machine settings file (created on first run) so a real deployment
rarely needs to type an address twice — see `lunalux
--print-settings`.

## Why installing asks for your password

LunaLux needs packet-capture permission on macOS to receive high-rate
ST 2110 streams — the normal socket path drops packets under real load
(measured, not assumed) on Apple's network stack, so LunaLux reads packets
the way `tcpdump`/Wireshark do: through the kernel's BPF capture devices,
which are root-only until granted otherwise.

`install.sh` runs `setup-macos-bpf-capture.sh`, which:

- adds your account to a new `access_bpf` group, and
- installs a small LaunchDaemon (`org.lunalux.chmodbpf`) that, at every
  boot, creates `/dev/bpf0`–`/dev/bpf31` and makes them readable by that
  group. macOS creates those device files lazily, one at a time and
  root-only, so granting only the ones that exist at boot runs out after
  four or so captures.

This grants **packet capture only** — nothing that runs as root, and
nothing beyond what Wireshark's own "ChmodBPF" installer grants. It is not
a LunaLux-specific risk; it is the standard way any Mac packet-capture
tool gets permission without needing `sudo` on every run.

`./uninstall.sh` removes the LaunchDaemon.

## About the quarantine warning you didn't see

A binary downloaded from the internet or copied via AirDrop normally gets
Gatekeeper-quarantined, and macOS blocks it — calling it malware — until
you clear it via System Settings → Privacy & Security → Open Anyway.
These binaries are ad-hoc signed at build time, and `install.sh`
explicitly clears the quarantine flag on what it installs (and tells you
when it does) — so a plain `./install.sh` is the only step needed;
there's no separate Gatekeeper dance to do by hand.

## Future work (not in this release)

- **Real code signing / notarisation** — would need a Developer ID
  certificate and a notarisation step in CI; ad-hoc signing (what this
  build uses) is sufficient for two personal machines but does not clear
  Gatekeeper for wider distribution. Costed in R-16's SESSION-NOTES.
- **Windows / Linux packaging** — untested; Linux would differ mainly in
  the capture path (`AF_PACKET`/`PACKET_MMAP` instead of BPF, per ADR
  0012) and in not needing this permission step at all on some kernels.
  Windows packaging is unstarted. Neither has an app-bundle equivalent yet
  — a `.desktop` file and a menu-bar affordance (`libappindicator` or
  similar) would be Linux's; Windows would need a tray icon and an
  installer of its own kind entirely.
- **A GUI installer / Homebrew formula** — out of scope for this release.

## Building this yourself

From a checkout of `lunalux-engine`: `bash scripts/release.sh`.
