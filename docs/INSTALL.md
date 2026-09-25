# Installing LunaLux

LunaLux runs on **macOS (Apple Silicon)** and **Linux**. Pick the path that
matches what you're doing:

| You are… | macOS | Linux |
|---|---|---|
| An operator — just run it | `.pkg` installer below | `.deb` package below |
| A developer — keep a machine on the latest release | `scripts/dev-update.sh` | `scripts/linux-dev-update.sh` |
| Setting up a scripted / terminal install | release tarball + `install.sh` | (dev-update script) |
| Hacking on the source | build from source | build from source |

## macOS

### Operators: the `.pkg` installer

Download `LunaLux-<version>.pkg` from the repo's GitHub Releases page and
double-click it. It installs **LunaLux Bench** and **LunaLux Viewer** to
`/Applications`, the `lunalux-probe` and `lunalux-pattern` command-line
tools to `/usr/local/bin`, an uninstaller, and the one-time packet-capture
permission — all inside the single password prompt macOS itself asks for.

**The first double-click will be blocked.** The build isn't notarized by
Apple yet, so macOS calls it malware. This is expected, not a finding
about LunaLux:

1. Double-click `LunaLux-<version>.pkg`. macOS blocks it — click **Done**.
2. Open **System Settings → Privacy & Security**, scroll to the Security
   section near the bottom. You'll see the blocked installer named with an
   **Open Anyway** button. Click it. (The button only appears *after* the
   block in step 1 — don't go looking for it first.)
3. Enter your password or use Touch ID, then click **Open** on the final
   confirmation. Right-click → Open no longer bypasses this on current
   macOS; the Settings route is the only one.

The installer then runs normally. You may also see a prompt asking whether
"Installer" can access your Documents/Desktop/Downloads folder — that's
macOS asking on behalf of the Installer app for whichever folder holds the
download, and happens with installers generally. LunaLux reads nothing
there; it's safe to allow.

To uninstall: open **LunaLux Uninstall** from Applications. One password
prompt removes everything — both apps, the CLI tools, the capture-permission
group, and its LaunchDaemon.

### Developers: the dev-channel updater

For a dev machine you want kept on the latest release, without the `.pkg`'s
Gatekeeper friction:

```sh
bash scripts/dev-update.sh setup   # first run: says what it will do
bash scripts/dev-update.sh         # installs/updates ~/Applications/LunaLux
```

It needs the GitHub CLI authenticated once per machine (the repo is
private): `brew install gh && gh auth login`. It installs to
`~/Applications/LunaLux` — user-writable, so no admin password — and a CLI
download carries no quarantine flag, so Gatekeeper never fires.

One thing it does *not* do is packet capture (see below): that permission is
machine state, set up once by the `.pkg`, or by hand with
`sudo bash setup-macos-bpf-capture.sh` from an unpacked tarball. Without it,
receiving still works over the plain socket path.

Uninstall: `rm -rf ~/Applications/LunaLux`. Nothing else to forget.

### Release tarball (terminal installs)

Each release also ships `lunalux-<version>-macos-arm64.tar.gz` — the same
build, for developers and scripted setups. Extract it and run:

```sh
./install.sh                 # CLIs -> /usr/local/bin, apps -> /Applications
./install.sh --user          # CLIs -> ~/.local/bin, apps -> ~/Applications
./install.sh --uninstall     # remove what install.sh put in place
```

It copies `lunalux-bench`, `lunalux-probe`, `lunalux-pattern`, and
`lunalux-viewer-dev`, both `.app` bundles, grants the packet-capture
permission, clears the quarantine flag on what it installs, and checks its
work. The only step needing your password is the capture permission. Safe
to re-run — it repairs or refreshes without asking twice. (Build it
yourself with `bash scripts/release.sh` from a checkout.)

### Packet-capture permission (one-time, macOS)

LunaLux needs packet-capture permission on macOS to receive high-rate
ST 2110 streams: the normal socket path drops packets under real load on
Apple's network stack, so it reads packets the way `tcpdump`/Wireshark do —
through the kernel's BPF capture devices, which are root-only until granted
otherwise. The `.pkg` and `install.sh` both handle this; by hand:

```sh
sudo bash scripts/setup-macos-bpf-capture.sh
```

This adds your account to an `access_bpf` group and installs a small
LaunchDaemon (`org.lunalux.chmodbpf`) that keeps `/dev/bpf*` readable by
that group across reboots. Then **restart VS Code and your terminals**
(group membership applies at login) and verify without sudo:

```sh
tcpdump -i en0 -c 1
```

It grants packet capture only — the same mechanism Wireshark's own
"ChmodBPF" installer uses, deliberately preferred over sudo-based capture.

### From source

Prerequisites: the Xcode command line tools (`xcode-select --install` —
rustc needs the system linker) and stable Rust via
[rustup](https://rustup.rs). Then:

```sh
cargo build            # everything
cargo test             # everything
```

Apple Silicon only. The GPU tests need a Metal adapter; where there is
none they skip with a message saying the shader was *not* validated, rather
than passing quietly.

### First run on macOS

**LunaLux Bench** — double-click it in Applications. It picks a free port,
starts the bench server, and opens your browser on it; a menu-bar item shows
it's running and quits it cleanly (no orphaned process holding the port).

**LunaLux Viewer** — double-click it. It opens on whichever video channel
this machine's configured device is currently sending, asks which one if
more than one is live, or explains what's missing if it can't tell.

Both stay full command-line tools too — `lunalux-bench` and
`lunalux-viewer-dev` are the exact binaries the apps wrap. A stream arrives
on the media NIC, not the management one: pass `--iface` with this host's
interface name (`en0`, `en6`, …), and first-run discovery prefers the NIC
with no default route. Try the loopback picture first — no hardware needed:

```sh
lunalux-pattern bars --size 1920x1080 --rate 60   # sends a test pattern
lunalux-probe live --width 1920 --height 1080     # joins it and reports stats
```

## Linux

### Operators: the `.deb` package

```sh
sudo apt install ./lunalux_<version>_amd64.deb    # or double-click it
```

LunaLux Bench and LunaLux Viewer land in the app grid with the Mac's icons,
Bench starts at login, the install grants PTP what it needs (network
capabilities, the `clock` group) and pulls in avahi and Vulkan.
`apt remove lunalux` takes it all away again. (`bash scripts/build-deb.sh`
builds the package; `scripts/deb/README.md` documents what's in it and why.)

### Developers: the dev-update script

**One time, prerequisites.** Only two:

```sh
sudo apt install git build-essential      # `cc` is the linker rustc calls
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Nothing else — the workspace builds with no system libraries. A *desktop*
Ubuntu already has the Wayland/X11 and Vulkan pieces the viewer loads at
runtime; a headless box builds and tests everything but has no window to
open.

**Then, every time:**

```sh
bash scripts/linux-dev-update.sh setup    # what this machine needs; changes nothing
bash scripts/linux-dev-update.sh          # clone or pull, build release, install
```

It clones into `~/lunalux-engine` on the first run and installs the
binaries to `~/.local/bin` — user-space, no sudo. Ubuntu's own `~/.profile`
puts that directory on `PATH` once it exists (log in again after the first
install). `$LUNALUX_CHECKOUT` and `$LUNALUX_BIN_DIR` override both
locations. The repo is private, so the first clone needs credentials once:
`gh auth login` (the script clones with `gh` if present) or an SSH key with
`LUNALUX_REPO_URL` set to the `git@` form.

**Then a picture:**

```sh
viewer-dev --synthetic --duration 10          # no hardware: loopback test picture
viewer-dev --sdp stream.sdp --iface ens6      # a real stream
viewer-dev --sdp stream.sdp --fullscreen      # ...filling the monitor
```

### From source

Same as macOS: stable Rust via rustup, then `cargo build`. On Linux the
linker comes from `build-essential` (see prerequisites above).

### Three Linux things that cost time if nobody says them

- **Interface names are not Mac names.** A 2110 flow arrives on the media
  NIC (`ens6`, `enp3s0f0`, …), not the management one, and `--iface` with a
  name this host lacks now refuses by naming the ones it has.
- **Package installs must not go over the media NIC.** It has no route to
  the internet and isn't supposed to have one. Keep `apt`, `rustup`, and
  `git` on the management interface.
- **A window presents at the display's refresh.** A 60 fps stream on a 30 Hz
  panel shows every second frame; the overlay's `display` line reports what
  was actually shown. A 4K monitor stuck at 30 Hz is often held there by its
  **cable**, not the panel — check the display mode and the cable before
  suspecting the viewer.

## Uninstalling

| Path | How |
|---|---|
| macOS `.pkg` | Open **LunaLux Uninstall** in Applications |
| macOS dev channel | `rm -rf ~/Applications/LunaLux` |
| macOS tarball | `./install.sh --uninstall` (add `--user` if installed with it) |
| Linux `.deb` | `apt remove lunalux` |
| Linux dev script | `rm` the files it installed in `~/.local/bin` |
