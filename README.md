# LunaLux

**An open SMPTE ST 2110 engine for macOS and Ubuntu: send, receive, view and multiview video over IP.**

LunaLux turns a Mac or an Ubuntu machine into an ST 2110 device.
It sends test patterns, receives streams into windows, and builds multiviewer walls.
A wall can send its own picture back to the network as a new stream.
It speaks raw ST 2110-20 video and ST 2110-30 audio.
It works with Blackmagic 2110 IP converters and with OBS Studio.

Every sender and receiver is on NMOS (IS-04 discovery, IS-05 connection).
Any NMOS controller can route it, and LunaLux can route other vendors' devices.
Clocks follow PTP.
For 4K on a 10 GbE network there is PyroWave, a light wavelet codec carried as ST 2110-22.
Each machine runs one engine, and one page, **LunaLux Settings**, drives them all.

![A 2×2 LunaLux wall of four live test patterns](docs/images/wall-2x2.png)

*A 2×2 wall of four live patterns. Each tile is named by the machine that sends it.*

## Status

- **Version 0.4.0.** Pre-1.0: settings, routes and names may still change between releases.
- **Runs on** Apple Silicon Macs (macOS 11 or later) and Ubuntu 26.04 LTS (x86-64).
- **Not yet:** Windows, Intel Macs, ST 2022-7 redundancy, HDR. The builds are not notarized.
- **Certified** on the machines below, with 0 packets lost unless the row says otherwise.
- Every figure comes from a recorded run. [docs/bench.md](docs/bench.md) describes the test machines.

| Machine | Receives (raw 1080p60, 1,500-byte packets) | Sends |
|---|---|---|
| MacBook Air M4 (fanless), Thunderbolt 10 GbE adapter (Aquantia AQC113) | 3 feeds into a wall | Its wall's 4K PyroWave output at 60 fps, while receiving 2 feeds |
| Mac mini M1, built-in 10 GbE (Aquantia) | 2 feeds | One 1080p60 for 4.3 days: 0 frames dropped, 0.004 % late. A wall's 4K PyroWave output at 30 fps |
| Ubuntu, 8-core x86, Intel X540 10 GbE, NVIDIA RTX A6000 | 4 feeds. A wall of 3 converter feeds and a local pattern, with both re-sends, for 5 min | 1080p60 at 40 % of a core, 0 late. 4K50 raw. 4K60 raw is limited by the 10 GbE link |

The Macs' limit is the 10 GbE adapter's packet rate, not the CPU.
Traffic between LunaLux machines can use large packets or PyroWave, which barely count against it.
A converter's feeds always arrive in standard-size packets.
A fanless Mac that sends and receives at once warms up and slows after about 15 minutes. Long sending belongs on a machine with a fan.

## Install

Download from the [release page](https://github.com/lunalux-2110/lunalux-engine/releases).

**Mac:** `LunaLux-<version>.pkg`.
macOS blocks the first double-click, because the build is not notarized.
Open **System Settings → Privacy & Security**, click **Open Anyway**, then open the package again.
It installs LunaLux, LunaLux Settings, Viewer, Multiview and Sender into Applications.
To remove everything, open **LunaLux Uninstall**.

**Ubuntu 26.04:**

```sh
sudo apt install ./lunalux_<version>_amd64.deb
```

The apps appear in the app grid. LunaLux starts at login.
`sudo apt remove lunalux` takes it all away. More in [docs/linux.md](docs/linux.md).

**OBS Studio (Mac):** the plugin is a separate package, from
[lunalux-obs](https://github.com/lunalux-2110/lunalux-obs/releases).

**PyroWave:** a separate codec plugin, from
[lunalux-codec-pyrowave](https://github.com/lunalux-2110/lunalux-codec-pyrowave/releases).
Without it, everything works uncompressed.

## First stream

1. **Open LunaLux Settings.**
   On **System**, check that the network interface is the one on your media network.
2. **Start a pattern.**
   On **Test Pattern Sender**, pick a pattern on the first row and press **Start**.
3. **Open LunaLux Viewer and route it.**
   A window opens that says NO SIGNAL.
   In Settings, open **NMOS**. Under **Connections**, pick the pattern on the left and the Viewer window on the right. Press **Patch**.

The picture appears. A converter's outputs, an OBS output and another machine's patterns show up in the same list.

![LunaLux Settings, NMOS page: senders on the left, receivers on the right, routes patched between them](docs/images/settings-nmos.png)

*Settings → NMOS. Senders on the left, receivers on the right. Patch here, or let any controller do it.*

## Docs

| | |
|---|---|
| [docs/settings.md](docs/settings.md) | The Settings pages, the machine bar, the site token |
| [docs/linux.md](docs/linux.md) | Ubuntu: install, the service, a headless wall, tuning |
| [docs/api.md](docs/api.md) | The HTTP API, for automation |
| [docs/architecture.md](docs/architecture.md) | Engine, apps, nodes and codecs, in one page |
| [docs/building.md](docs/building.md) | Building from source and running the tests |
| [docs/bench.md](docs/bench.md) | The test machines, and the names the evidence uses for them |
| [CHANGELOG.md](CHANGELOG.md) | What changed in each release |
| [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md) | Sending a change; reporting a problem |

## The repos

| Repo | What | Licence |
|---|---|---|
| **lunalux-engine** (this one) | The engine, the apps, the command-line tools | MIT OR Apache-2.0 |
| [lunalux-obs](https://github.com/lunalux-2110/lunalux-obs) | OBS Studio plugin: an ST 2110 source and output | GPL-2.0-or-later |
| [lunalux-codec-pyrowave](https://github.com/lunalux-2110/lunalux-codec-pyrowave) | The PyroWave codec plugin, for ST 2110-22 | MIT |

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your choice.
The OBS plugin uses the engine under MIT, because GPLv2 cannot take Apache-2.0.
