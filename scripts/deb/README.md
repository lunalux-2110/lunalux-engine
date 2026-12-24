# The Ubuntu .deb

The Ubuntu operator release (LX-06, ADR 0031): one file, installed by
double-click or `sudo apt install ./lunalux_*.deb`, after which LunaLux runs
the way it does on a Mac. `scripts/build-deb.sh` builds it from these files.

The source build stays the path for other distros, and for development:
`scripts/linux-dev-update.sh`. The two never share a file.

## What the install does for the operator

The operator never types `setcap`, `usermod` or `apt install avahi`.

| Need | Why | Done by |
|---|---|---|
| `CAP_NET_ADMIN`, `CAP_NET_BIND_SERVICE` on `lunalux` | PTP hardware timestamps (`SIOCSHWTSTAMP`) and the event port 319 (PTP-06). The follower runs inside the engine. | `postinst`, on **every** install and upgrade: replacing a file erases its capabilities. |
| The `clock` group | `/dev/ptp*` is `root:clock 0660` (PTP-06). | `postinst` adds whoever installed: `SUDO_USER`, `PKEXEC_UID`, or the person at the desktop for an App Center install. |
| Access to `/dev/ptp*` **now** | A new group only applies at the next login. | `70-lunalux-ptp.rules` tags the clocks `uaccess`, so the active desktop user gets them at once by ACL. It also sets `root:clock 0660`, which older Ubuntu does not. |
| `net.core.rmem_max` of 16 MiB | Linux clamps each receive socket's buffer to it, and Ubuntu ships 208 KiB. A busy wall then has ~1 ms of room to ride out a stall; LunaLux asks for 8 MiB a stream (16 MiB granted). LX-13 measured the difference on a 16-thread Linux box. Settings warns on a machine below it. | `60-lunalux.conf`, read at every boot; `postinst` applies it now. Only raises: a larger running value is kept, and an admin's later-sorting file wins. |
| Receive work on CPUs of its own | A NIC's receive softirq runs where its queue's interrupt goes, and a receiver on that CPU loses packets (MV-29, LX-16). | `lunalux-receive-cpus setup` in `postinst`: pins every interface up at 10 Gb/s or more to two cores per 10 Gb/s, and tells irqbalance to leave them; `lunalux-receive-cpus.service` does it again at every boot. LunaLux keeps its receivers on the other CPUs. `/etc/lunalux/receive-cpus.conf` is written once and is the operator's after that. `prerm` puts them back on every CPU. LX-17: the same script deepens each pinned interface's receive ring (`rx_ring=`, default 2048) and `prerm`'s unpin puts it back; `ethtool` is a Depends for it. |
| DNS-SD | `libdns_sd.so.1` from `libavahi-compat-libdnssd1`, which talks to `avahi-daemon` (LX-04). | `Depends`; `postinst` enables and starts `avahi-daemon` when it is off (R-49: Settings says installing LunaLux again turns discovery on). |
| Vulkan for the viewer | wgpu loads `libvulkan.so.1` and a driver. | `Depends: libvulkan1, mesa-vulkan-drivers \| vulkan-icd` |
| Windowing libraries | winit loads Wayland/X11/xkbcommon/EGL at run time. | `Depends`. `build-deb.sh` fails if the binaries name one that is not covered. |
| LunaLux at login | The Mac's login item. | `lunalux.service`, a systemd **user** service, enabled for every account. Its 0.3 name, `lunalux-bench.service`, is an alias for one release; an upgrade from 0.3 stops the engine running under the old unit and removes its login link (R-41). |
| LunaLux at boot, with no desktop | A headless box (MV-14): no login to start the user service. | `lunalux-headless@.service`, a systemd **system** service. Off until `sudo lunalux-headless on`; see `docs/headless.md`. |

## Files

| File | Installed as |
|---|---|
| `postinst`, `prerm`, `postrm` | `DEBIAN/` — `maint-common.sh` is pasted into each at `#LUNALUX_COMMON#` |
| `lunalux.service` | `/usr/lib/systemd/user/` |
| (printed by `lunalux-headless unit /usr/bin/lunalux`) | `/usr/lib/systemd/system/lunalux-headless@.service` |
| `../assets/aliases/lunalux-bench` | `/usr/bin/` — 0.3's name for `lunalux`, for one release: says so and runs it |
| `70-lunalux-ptp.rules` | `/usr/lib/udev/rules.d/` |
| `60-lunalux.conf` | `/usr/lib/sysctl.d/` |
| `lunalux-receive-cpus` | `/usr/bin/`, and the unit it prints as `/usr/lib/systemd/system/lunalux-receive-cpus.service`; `test-receive-cpus.sh` is its test |

Beside them, from `scripts/assets/linux/`: the launchers — Viewer and
Multiview (LX-05), Settings and Sender and the `lunalux-settings-open` they
run (LX-07, R-41, shared with the source build) — and the `hicolor` icons. Every launcher's
`Exec` is made absolute (`/usr/bin/...`) at build time.

## The engine on Linux

LunaLux (the engine) is a background server, and LunaLux Settings is its
page. The service runs the engine for the logged-in desktop user, tied to
the graphical session so that viewers it opens get a screen. The app-grid
launcher starts the service if it is not running, waits for the page, and
opens it. It never starts a second engine.

An engine started outside the desktop (over ssh) has no screen for a viewer
(LX-07). It says so in Connections rather than opening nothing, and the
launcher replaces it with the service's: it hands the user manager the
desktop's display, asks that engine to stop, and restarts the service.

## Removing

`apt remove lunalux` stops LunaLux for every logged-in account (and with it
every window and sender it started), and closes anything else still
running from `/usr/bin`: a viewer opened from the app grid, a probe in a
terminal. It says what it stopped and closed, by account. A source build in
`~/.local/bin` is left alone. Then it deletes the files and reverts the udev
rule.

The package's binaries carry file capabilities, which makes their
`/proc/<pid>/` entries unreadable to the account that runs them — only
root can see which binary a process is running. `prerm` runs as root, so
this is no obstacle to it; a script that looks for LunaLux processes as the
operator must read command lines (`ps -eo args`) instead (LX-12).

`apt remove` leaves two things, and says so:

- **`clock` group membership.** It is the system's own group, and harmless.
  To leave it: `sudo gpasswd -d <account> clock`.
- **Each account's settings and results**: `~/.config/lunalux`,
  `~/.local/share/lunalux`. These are shared with a source build on the same
  account, as on the Mac.

## A box with both the .deb and a source build

They share no file. Three things meet:

- **PATH**: in a terminal, `~/.local/bin` comes first.
- **App grid**: `~/.local/share/applications` replaces `/usr/share/applications`
  for launchers of the same name, so the dev Viewer launcher wins.
- **The engine's service**: the source build installs its own
  `~/.config/systemd/user/lunalux.service` (LX-07), which outranks the
  package's for that account, so the engine that starts at login is the dev
  one. Remove that file (and `systemctl --user daemon-reload`) to go back
  to the package's.

`linux-dev-update.sh setup` reports all three when the package is installed.

They also share one settings folder, `~/.config/lunalux` — right for an
operator moving from one to the other, since routes and sending rows carry
over. It is why a freshly installed package can open a window at once: the
node remembers what a controller routed, and routes it again.
`scripts/lx06-deb-check.sh` sets that memory aside for its run, so the
check starts from a known state.

## Hosting

The `.deb` is a release artifact, like the Mac `.pkg`: attach
`dist/lunalux_<version>_amd64.deb` to the GitHub release. An apt repository
for one-command updates is a later option, not built (ADR 0031).
