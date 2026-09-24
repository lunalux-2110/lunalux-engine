# LX-06 — the machine half, before any install

What could be proven about the `.deb` on the-brain (Ubuntu 26.04.1,
kernel 7.0.0-31) **without root**. Everything that needs root — the
capabilities landing, the `clock` group, the service starting for a real
login, PTP locking on hardware under it, the upgrade and the removal — is
the owner's run, `scripts/lx06-deb-check.sh`, which writes its own folder
beside this one.

| File | Shows |
|---|---|
| `01-first-build.txt` | The first build from the Mac: 1 m 45 s cold release compile on the-brain, the run-time-library cross-check, the control file (Depends as computed), 12.6 MB `.deb`. |
| `02-reproducible.txt` | Two builds of one commit give byte-identical packages. |
| `03-check-package.txt` | `scripts/deb/check-package.sh`, which every build now runs: maintainer scripts parse in `dash`, every binary starts, unit/udev/launchers validate, prerm's process selection, and the bare-box Depends simulation. |
| `04-contents.txt` | `dpkg-deb --info` and `--contents` of the final package. |
| `05-service-rehearsal.txt` | The packaged unit and launcher run as a temporary *user* unit: the launcher starts the service and opens the page in 0.27 s, a second click starts no second Bench, the service has the desktop's `WAYLAND_DISPLAY`, runs in `$HOME`, advertises its NMOS node. |

## The dependency acceptance, simulated

"A box missing avahi/Vulkan gets them via the depends" — the-brain has them
all, and has no LXD or container runtime a session can use without a
password. So `simulate-bare-install.py` strips avahi-daemon,
libavahi-compat-libdnssd1, libvulkan1, mesa-vulkan-drivers, xdg-utils and
libxkbcommon-x11-0 from a copy of the dpkg status — and then everything that
removal leaves broken, until apt finds the stripped box consistent — and asks
`apt-get --simulate install ./lunalux_*.deb`. All six come back as NEW,
pulled in by the Depends. It is apt's own resolver on the real archive, but
it is a simulation, not a fresh VM.

## One finding for the architect

`dpkg-shlibdeps` puts `libc6 (>= 2.43)` in Depends, because the-brain runs
26.04. **This package installs on Ubuntu 26.04 and later only.** An operator
on 24.04 LTS (glibc 2.39) would be refused by apt, which is the honest
outcome, but may not be the intended one. Building on the oldest Ubuntu the
project supports would widen it.
