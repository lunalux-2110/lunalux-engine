# LunaLux on Ubuntu

Ubuntu is a first-class platform for LunaLux, for operators as well as developers.
The package targets **Ubuntu 26.04 LTS** on x86-64.
Other distributions build from source ([building.md](building.md)).

## Install

Download `lunalux_<version>_amd64.deb` from the release page, then:

```sh
sudo apt install ./lunalux_<version>_amd64.deb
```

Double-clicking it works too.

You get LunaLux Settings, Viewer, Multiview and Sender in the app grid, with the same icons as on a Mac.
LunaLux, the engine, starts at login.

The install also does what a broadcast machine needs, so you never type `setcap` or `usermod`:

| What | Why |
|---|---|
| Network capabilities on `lunalux`, and the `clock` group | PTP with hardware timestamps |
| A larger socket receive buffer (16 MiB) | A busy wall rides out a short stall |
| The media card's interrupts on a few CPUs, LunaLux's receivers on the rest | A receiver beside the card's interrupt work loses packets |
| The media card's receive ring deepened to 2048 | Room for the card to wait |
| avahi, turned on | NMOS discovery (DNS-SD) |
| Vulkan and the window libraries | Viewer and Multiview |

[scripts/deb/README.md](../scripts/deb/README.md) has every file and every reason.

To remove it:

```sh
sudo apt remove lunalux
```

## The service

The engine runs as a systemd **user** service, `lunalux.service`, for whoever is at the desktop.

```sh
systemctl --user status lunalux     # is it running
journalctl --user -u lunalux        # its log
```

The app-grid launcher starts the service if it is not running, then opens Settings.
It never starts a second engine.

An engine started over SSH has no screen for a window.
Settings says so instead of opening nothing.

## A headless machine

A box with no screen, such as a blade in a rack, can run LunaLux and its walls by itself.
It boots, starts LunaLux, and brings its walls back as they were.
You configure it from Settings on any other machine.

### Turn it on

On the box, once, as the account LunaLux should run as:

```sh
sudo lunalux-headless on
```

From then on, at every boot:

- LunaLux starts as a system service, `lunalux-headless@<account>`. Nobody has to log in.
- Every wall set to **Start with this machine** comes up, routed as it was.
  A machine with no wall yet gets **Multiview 1**.
- If a wall stops, LunaLux starts it again.

`lunalux-headless status` checks it.
`sudo lunalux-headless off` turns it off. LunaLux then starts at the next desktop login, as before.

The desktop's service and the headless one never run together for the same account.

### Configure it from another machine

1. Open LunaLux Settings on any machine on the same network.
2. Under **Machines**, the box is tagged **headless**. Open its wall's page from there.
3. Set the layout, tile names, labels and outputs. **Look** shows what the wall shows now.

Route its tiles from **NMOS → Connections**, like any wall.
Patch its outputs to a converter, a projector or a Viewer.
A headless wall has no window: it *is* its outputs, and its tiles on NMOS.

### At boot

- The receive tuning runs first. Changing the ring drops the link for a few seconds; the engine waits for it.
- The engine waits for its media interface to have an address.
  Meanwhile Settings says "Waiting for ens6" (or your card's name).
  The node, PTP and the network listeners start within a quarter of a second of the address.
- A link that drops and comes back leaves the node up.

### Where things are

| What | Where |
|---|---|
| The service | `lunalux-headless@<account>.service`. `journalctl -u` it for the log |
| Settings and walls | the account's own: `~/.config/lunalux/config.toml`, `~/.config/lunalux/walls/` |
| A wall | `lunalux-multiview --wall <id> --headless`, started by the engine |

### By hand

```sh
lunalux --headless                                             # the engine, headless
lunalux-multiview --wall 1 --headless                          # one wall, no window
curl -o wall.png http://127.0.0.1:7820/api/v1/wall/snapshot    # its picture
```

## Three things that cost time if nobody says them

- **Interface names are not Mac names.** Video arrives on the media card (`ens6`, `enp3s0f0`, …), not the management one.
  A tool given a name this machine lacks says which names it has.
- **Keep package installs off the media network.** It has no route to the internet and should not have one.
- **A window shows frames at the display's refresh rate.** A 60 fps stream on a 30 Hz display shows every second frame.
  A 4K monitor stuck at 30 Hz is often held there by its **cable**. Check the cable before the viewer.

## Tuning

The package does the first two of these for you. The rest are your choice.

### Receive work on CPUs of its own

A network card's receive work runs on the CPU its interrupt goes to.
A LunaLux receiver on that CPU loses packets.
So the media card's interrupts go to a few CPUs, two cores per 10 Gb/s, and LunaLux's receivers run on the others.

```sh
lunalux-receive-cpus show                # where everything is (no root)
sudo lunalux-receive-cpus apply          # pin as the configuration says, now
sudo lunalux-receive-cpus unpin          # back on every CPU, rings back to their size
```

The configuration is `/etc/lunalux/receive-cpus.conf`. It is written once, and is yours after that.
For one process, `LUNALUX_RX_CPUS` takes `auto`, `off` or a CPU list.

Settings' **Machines** page shows the result, like "receive CPUs 0-1,8-9 · rings 2048".
It shows red when receive work is on every CPU, or when the ring is short.

### Real-time priority

LunaLux's timing threads run at `SCHED_FIFO`, ranked so that receiving always beats sending:

| Thread | Priority |
|---|---|
| Receive reader | 30 |
| Receive session | 25 |
| Sender pacer | 20 |
| What feeds a pacer | 15 |

The package grants the capability for this to LunaLux's own programs.
Without it, they run at ordinary priority, and a sender says so on its row in Settings.
`ps -L -o tid,cls,rtprio,comm -p <pid>` shows what the kernel granted (`FF` is real-time).

### A route for multicast (optional)

With no route for multicast, Linux looks one up for every message it sends.
A route on the media card saves that:

```sh
sudo ip route add 224.0.0.0/4 dev ens6       # until the next boot
```

Add it to the card's netplan or NetworkManager profile to keep it.
A box whose default route is already on the media network does not need it.

### Locking NVIDIA GPU clocks (optional)

The NVIDIA driver lowers the GPU's clocks when it is lightly loaded.
A 4K decode then takes about twice as long. It still fits inside a frame.
On a dedicated machine, where idle power does not matter, you can lock them:

```sh
sudo nvidia-smi -lgc 1200,2100     # lock graphics clocks to 1200–2100 MHz
sudo nvidia-smi -rgc               # undo
```

The lock does not survive a reboot.
To keep it, use a root unit such as `/etc/systemd/system/lunalux-gpu-clocks.service`:

```ini
[Unit]
Description=Lock the GPU clocks for LunaLux decode
After=nvidia-persistenced.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/nvidia-smi -lgc 1200,2100
ExecStop=/usr/bin/nvidia-smi -rgc

[Install]
WantedBy=multi-user.target
```

then `sudo systemctl enable --now lunalux-gpu-clocks.service`.
On a headless box, also turn on persistence mode: `sudo nvidia-smi -pm 1`.

The package does not do this. It raises idle power, and that is your call.

## PyroWave on Linux

The codec plugin is built from source on Linux; see
[lunalux-codec-pyrowave](https://github.com/lunalux-2110/lunalux-codec-pyrowave).
Put `lunalux-codec-pyrowave.so` in `~/.local/share/lunalux/codecs/`.
`lunalux-probe codecs` says what loaded, and why anything did not.

## Developing on Linux

[building.md](building.md) has the build and the gate.
[linux-dev-box.md](linux-dev-box.md) has where a source-built box keeps its files.
