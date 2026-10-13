# LunaLux Engine

The core of [LunaLux 2110](https://lunalux-2110.com): an open, cross-platform
suite for sending, receiving, and monitoring SMPTE ST 2110 video over IP —
developed ARM-Mac-first, licensed MIT OR Apache-2.0.

One Cargo workspace, layered bottom-up:

| Crate | What it is |
|-------|-----------|
| `crates/st2110-core` | Pure packet/pixel math: RTP, 2110-20 packetize/depacketize, pgroups. No I/O. |
| `crates/lunalux-sdp` | SDP parse/generate with 2110/IPMX attributes. |
| `crates/lunalux-timebase` | The clock abstraction (system / software PTP / ptp4l) + RTP time mapping. |
| `crates/lunalux-net` | Multicast UDP receive/send, pacing, platform fast paths. |
| `crates/lunalux-config` | Per-machine settings: interface, device, multicast ranges, registry, results. Every tool reads it; nothing is hardcoded to one bench. |
| `crates/lunalux-stream` | Sessions: streams in ⇄ frames out, multi-stream engine. |
| `crates/lunalux-nmos` | NMOS IS-04/IS-05, controller side: the client that drives a device, and DNS-SD discovery — finding nodes on the network instead of typing their addresses. |
| `crates/lunalux-nmos-node` | The other side: LunaLux's own IS-04 Node API, over this machine's senders and receivers (ADR 0018). |
| `crates/lunalux-view` | The window: received streams unpacked on the GPU and composed into one surface, and the layouts that say where each picture goes. `viewer-dev` and `lunalux-multiview` are both binaries over it. |
| `crates/lunalux-pcap` | Classic pcap reading + fixture-replay `PacketSource`s. Dev/tool concern, not engine-core — apps must not need it. |
| `crates/lunalux-log` | Opt-in run logs: one process lifetime, one self-contained JSON Lines file you can hand to someone on another machine. Off by default, and off costs the hot paths one atomic load. |
| `tools/lunalux-bench` | The engine — `lunalux`, on screen just "LunaLux" (ADR 0033) — and LunaLux Settings, the page it serves, whose Tests page runs the hardware tests. Also `LunaLux.app`'s menu-bar wrapper and the Settings/Sender window on the Mac. |
| `tools/lunalux-probe` | CLI analyzer: pcap/live → stats, PNG frame dumps. |
| `tools/lunalux-pattern` | Test pattern / static image sender, and the 2110-30 tone. |
| `tools/lunalux-timelab` | Rerunnable measurements of macOS clock, timer, socket-timestamp and PTP behaviour. |
| `tools/lunalux-viewer-dev` | Dev viewer: one or more streams in a window, pgroups → RGB on the GPU. |
| `tools/lunalux-multiview` | LunaLux Multiviewer: N streams into a layout in one window, with labelled tiles a controller can route to. |

Plus one directory that belongs to no crate:

| Directory | What it is |
|-----------|-----------|
| `shaders/` | The shared WGSL library (ADR 0004): GPU pixel-format conversion, written once and reused by every consumer, validated against the CPU reference in `st2110-core`. |

## Receiving several streams: one process, not several

On macOS every process that receives packets opens its own BPF capture
tap (ADR 0012), and a tap costs the kernel work on **every packet the
interface carries**, not only the ones that tap asked for. Two taps is
therefore not twice one stream's cost — it is twice the cost of *all*
the traffic on the wire.

So the rule for every tool here, and for anything built on
`lunalux-stream`:

- **Within a process, receive many streams with `Engine::add_receivers`.**
  One RX thread, one tap, N flows demuxed in userspace by `FlowId`. Each
  session still has its own frame pool, delivery queue and counters.
  `Engine::add_receiver` is for a single stream, or for one that must be
  isolated down to the RX thread.
- **Across processes there is no sharing, and nothing in this repo can
  add it.** Three `viewer-dev` processes are three taps; so are a
  `viewer-dev` and a `probe live` side by side. Watching three streams
  means one `viewer-dev` with three `--sdp` flags, and Bench's Watch
  button opens one window for however many channels are being watched
  (M4-14).

Measured on the bench at three 1080p60 flows: one tap and three taps are
indistinguishable today (0.10% and 0.09% loss) now that M4-10 batches BPF
reads — but three *processes* damaged 85% of frames where one process
damaged 0.9%. Consolidating is what matters; see
`fixtures/validation/m4-14-multiview/`.

Whether a shared receive daemon should lift the cross-process limit for
genuinely separate applications is open, and would need an ADR.

## Settings: nothing is hardcoded to one bench

Which network interface carries video, which device to talk to, which
multicast groups to send and receive on, where the NMOS registry is and
where results go are **this machine's settings**, not values compiled into
a tool:

| Platform | File |
|----------|------|
| macOS | `~/Library/Application Support/LunaLux/config.toml` |
| Linux and other Unix | `$XDG_CONFIG_HOME/lunalux/config.toml`, else `~/.config/lunalux/config.toml` |

It is commented TOML, so it can be read, edited, version-controlled and
copied to another machine — but nobody has to: **LunaLux Settings has a
System page** with a picker of this machine's real interfaces, and it
validates what you type (an interface that is not there refuses the save
and says what is; a device that does not answer saves anyway and says so).
LunaLux creates the file on first run with *discovered* values.

Four sources answer every setting, in this order:

1. an explicit command-line flag — the tools stay scriptable, and a flag
   always wins;
2. the settings file;
3. discovery (real interfaces enumerated, never a guess at `en5`) — and
   on a two-NIC machine the interface with **no default route on it**
   wins, because a 2110 media network is an island and the port that
   reaches the world is by construction the management port;
4. a built-in default — and where there is no honest default, such as the
   address of a device nobody has named, there is none.

`--config <PATH>` and `$LUNALUX_CONFIG` point a tool at a different file.
`lunalux --print-settings` prints what a run would actually use.

Tests never read a developer's settings file: library code takes an
explicit `Config`, and every test that starts a LunaLux binary points it
at a settings path that does not exist.

## Choosing a stream, before there is a registry

An ST 2110 plant answers "what streams are there?" from an NMOS IS-04
registry. LunaLux has no registry client yet (M6), so until then the
answer comes from whoever hands you an SDP — a device's own web page, an
email, a vendor's chat message. **Manual mode is the interim**, and the
suite says so out loud rather than leaving you to guess: LunaLux Settings
carries a *Manual mode* badge, and the System page spells out that
every address on the page came from the settings file and nothing was
discovered.

So a stream can be given three ways, and they are equal citizens:

| Where the SDP is | Settings | `probe live` | `viewer-dev` |
|------------------|-------|--------------|--------------|
| On your clipboard | paste it into the receiver panel | `probe live -` | `viewer-dev --sdp -` |
| Saved on this machine | pick it from the list | `--stream <name>` | `--stream <name>` |
| A file on disk | name the path | `probe live <path>` | `--sdp <path>` |

(`-` means "read the SDP from standard input", so
`pbpaste \| probe live -` joins whatever is on the clipboard.)

Pasted text is parsed as you type and **what LunaLux understood is shown
before anything is sent to a device**: the group and port a receiver would
join, the format, the rate, the reference clock, the source filter — plus
any parse warnings, which are shown rather than swallowed. Text that is
not usable is refused in one sentence naming the problem, including the
common near-miss of an audio-only transport file, which parses perfectly
well and is simply not video.

A stream that is understood can be kept by name. Saved streams are
ordinary `.sdp` files in a folder the settings file names — one per stream
— so one can be copied in or out with a file manager and read with any
editor. `--list-streams` shows what this machine has.

## Keeping a run's evidence: `--log`

Every tool can write one run's diagnostics to one file, and none of them
does unless asked. `--log` puts it in the default location under this
machine's results folder; `--log <path>` puts it where you say.

```sh
probe live cam1.sdp --log
viewer-dev --sdp cam1.sdp --sdp cam2.sdp --log
lunalux-pattern bars --size 1920x1080 --rate 60 --log
```

In LunaLux Settings it is a switch under System, next to the folder path
and a "Show in Finder" button, with a download link on the page. It takes
effect on the click — nothing is restarted — and an engine that is logging
tells the viewers and senders it launches to log too.

The file is **JSON Lines**: one object per line, `kind` first. The first
line is a header carrying the build, the machine, the settings as
resolved and every network interface as it stood at the start, so the
file means something on a machine that has never seen this one. After it
come the per-second counters each tool already prints — recorded as the
snapshot *struct*, not the line it rendered — and the state changes
between them: sessions joining and stopping, a signal lost and returned,
an interface going and coming back in the viewer card's own words,
patches made and refused, and anything that also reached stderr.

A run is a file. Starting a tool again starts a new one and rotates the
older ones away, keeping the last five per tool: a file is a complete
account of one run, never a sediment of several.

Off costs the hot paths one relaxed atomic load — records are not built
behind a closed gate. On costs a producer nothing it did not already pay:
a `Copy` snapshot goes onto a bounded queue and the writer thread does
the formatting and the disk. If the writer ever falls behind, records are
dropped and counted rather than blocking a media thread, and the file
says so in as many words. All of that is held to by tests rather than
promised here — `crates/lunalux-log/tests/` and `lunalux-net`'s
`no_alloc_steady_state.rs`, which makes every measurement twice, with
logging off and on.

Logs are never served on any non-loopback interface. Settings' download
link is on its localhost-only page; getting the file to another machine
is a file transfer, which is the point.

## Building

Stable Rust (via [rustup](https://rustup.rs)). Then:

```sh
cargo build            # everything
cargo test             # everything
cargo test -p st2110-core   # one crate
```

`scripts/test-gate.sh` is what a brief means by "the suite": the same
tests as `cargo test --workspace --all-features`, run through
[cargo-nextest](https://nexte.st) when it's installed (`brew install
cargo-nextest`) for per-test process parallelism, falling back to plain
`cargo test` otherwise — see CLAUDE.md for the measured difference.

The GPU tests (`crates/lunalux-view`) need a wgpu adapter — Metal on
macOS, Vulkan or DX12 elsewhere. Where there is none they skip with a
message saying the shader was **not** validated in that run, rather than
passing quietly.

## macOS: prompts that are asked once

**Where results go.**
A binary run from `target/` writes into this checkout's `fixtures/validation`.
An installed one (an `.app`, `~/Applications/LunaLux`, launchd) always writes to
`~/Library/Application Support/LunaLux/results`.
That holds even when `config.toml` names the checkout.
Before R-45, the installed wall wrote its log onto the Desktop, and macOS asked about the Desktop after every build.

**One signing identity per release Mac.**
Every build used to be signed ad hoc, so each install looked like a new app to macOS.
The Local Network prompt came back every time.
Run this once, in a terminal, on the Mac that runs `scripts/release.sh`:

```sh
bash scripts/make-signing-identity.sh
```

It puts a self-signed "LunaLux Dev" certificate in the login keychain.
`scripts/lib-build.sh` signs with it from then on.
Every build then has the same designated requirement, so macOS keeps its answers.
Without the identity, the build is signed ad hoc and prints a note saying so.
`dev-update.sh` also says so after installing an ad-hoc build.

**Clearing prompts that have piled up (lab-brat, 2026-09-27).**
Those prompts belong to old ad-hoc builds.
Answering them changes nothing for a signed build.

1. Quit the LunaLux apps.
2. Click **Don't Allow** on each Desktop prompt still on screen.
3. Clear the old Desktop answers, in Terminal:
   ```sh
   for id in org.lunalux.engine org.lunalux.bench org.lunalux.multiview org.lunalux.viewer; do
     tccutil reset SystemPolicyDesktopFolder "$id"
   done
   ```
4. Install a signed build (`dev-update.sh`).
   Open LunaLux, and allow **local network** once when asked.
5. Check it in System Settings → Privacy & Security → Local Network.
   LunaLux should be listed and on.
   Stale LunaLux rows under Files and Folders can be removed with the − button.

## Installing on Ubuntu (operators)

An Ubuntu operator installs one file, the way a Mac operator installs the
`.pkg` (ADR 0031):

```sh
sudo apt install ./lunalux_<version>_amd64.deb    # or double-click it
```

Then LunaLux Settings, Viewer, Multiview and Sender are in the app grid
with the Mac's icons. LunaLux (the engine, `lunalux.service`) starts at
login. The install grants PTP what it needs
(network capabilities, the `clock` group) and pulls in avahi and Vulkan.
`apt remove lunalux` takes it all away again.

`bash scripts/build-deb.sh` builds the package, on Linux or from a Mac
via `the-brain`; `scripts/deb/README.md` has what is in it and why. The
source build below stays the path for development and other distros, and
the two never share a file.

## Running on Linux

The engine builds and runs on Linux: the receive path is portable
`recvmmsg`, the viewer is wgpu on Vulkan, and `scripts/linux-gate.sh`
runs the whole suite on a real Linux box because CI is retired. What
follows is a vanilla Ubuntu machine from nothing to a picture.

**One time, prerequisites.** Only two, and the script names whichever is
missing:

```sh
sudo apt install git build-essential      # `cc` is the linker rustc calls
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Nothing else. The workspace builds with no system libraries — the one
dependency that would have wanted `libasound2-dev` (audio output) is
macOS-only for exactly that reason. A *desktop* Ubuntu already has the
Wayland/X11 and Vulkan pieces the viewer loads at runtime; a headless
box can build and test everything but will have no window to open.

**Then, every time:**

```sh
bash scripts/linux-dev-update.sh setup    # what this machine needs; changes nothing
bash scripts/linux-dev-update.sh          # clone or pull, build release, install
```

It clones into `~/lunalux/engine` on the first run (a checkout at the
older `~/lunalux-engine` is moved there) and installs the
binaries to `~/.local/bin` — user-space, no sudo, and Ubuntu's own
`~/.profile` puts that directory on `PATH` once it exists (log in again
after the first install). Uninstall is `rm` of those files.
`$LUNALUX_CHECKOUT` and `$LUNALUX_BIN_DIR` override both locations.
Where everything else lives on a Linux dev box is
[`docs/linux-dev-box.md`](docs/linux-dev-box.md).

The repository is private, so the first clone needs credentials once:
either `gh auth login` (the script will clone with `gh` if it is there)
or an SSH key on the account, with `LUNALUX_REPO_URL` set to the `git@`
form.

**Then a picture:**

```sh
viewer-dev --synthetic --duration 10          # no hardware: loopback test picture
viewer-dev --sdp stream.sdp --iface ens6      # a real stream
viewer-dev --sdp stream.sdp --fullscreen      # ...filling the monitor
```

Three things about Linux specifically that cost time if nobody says them:

- **Interface names are not Mac names.** A 2110 flow arrives on the media
  NIC (`ens6`, `enp3s0f0`, …), not the management one, and `--iface` with
  a name this host lacks now refuses by naming the ones it has. First-run
  discovery prefers the NIC with no default route, which is the media
  side on any normal 2110 topology.
- **Package installs must not go over the media NIC.** It has no route to
  the internet and it is not supposed to have one. Keep `apt`, `rustup`
  and `git` on the management interface.
- **A window presents at the display's refresh.** A 60 fps stream on a
  30 Hz panel shows every second frame, fullscreen or windowed, and the
  overlay's `display` line reports what was actually shown. A 4K
  monitor stuck at 30 Hz is often held there by its **cable**, not the
  panel: the-brain's showed 29.9 fps until a better DisplayPort cable
  let the same monitor run at 60 (LX-03 blamed the panel; LX-05
  corrected it). Check the display mode and the cable before suspecting
  the viewer.

`scripts/linux-gate.sh [host]` runs the suite on a Linux box over SSH
from a Mac — rsync the worktree, run `scripts/test-gate.sh` there, stream
the output back, exit with its status. Green there means the whole
default profile minus the `cfg`'d-out Darwin tests, with no exclusions.

## Project docs

Architecture, decisions, goals, interfaces, and roadmap live in the sibling
[`lunalux-meta`](../lunalux-meta/) repo. Start at its README. Contributors
(human or agent): read `CLAUDE.md` here before touching code.

## Status

M0 (skeleton). The crates are real but mostly empty; see
`../lunalux-meta/roadmap/milestones.md` for what lands when.
