# LunaLux Settings

Every machine runs one LunaLux engine.
**LunaLux Settings** is the page it serves: a window on the Mac, an app-grid launcher on Ubuntu.
It also answers in a browser, at `http://127.0.0.1:7810/` on the machine itself.

From one Settings window you can open every other LunaLux machine on the network.

## The machine bar

The top of every page says what this machine is doing:

- the network interface it uses for video, and its address;
- the build;
- badges for what needs a look: **Manual mode** (nothing was discovered), processes running, the PTP state;
- **Sending on** and **Receiving on**: every group this machine has on the air;
- one line of advice when something is wrong, such as "Plug the network cable into en5".

## The pages

| Page | What it is for |
|---|---|
| **Machines** | Every LunaLux machine on the network: version, PTP, what it sends and receives, MTU, whether it is headless. Open any machine's pages from here. Also **Groups in use** and the **Site token** |
| **NMOS** | **Connections**: every source on the network on the left, every destination on the right. Pick one of each and press **Patch**. Also this machine's device channels, and devices that have gone quiet |
| **Viewer** | LunaLux Viewer's windows. Watch a device channel, or point a receiver at a stream by pasting its SDP |
| **Test Pattern Sender** | Pattern rows. Each row is its own stream on its own group, with Start and Stop |
| **PTP clock** | The clock this machine follows: grandmaster, lock, offset. **Find grandmasters** scans every domain |
| **Tests** | Loopback check, soaks and earlier runs, with their evidence |
| **Timing** | Where each frame's time goes, from a run's log |
| **Utilization** | CPU, GPU, memory and bandwidth per network card |
| **System** | This machine's configuration, every LunaLux process running on it, the run log, and **Events** |

## Connections

Sources are anything that sends: pattern rows, walls' outputs, OBS outputs, converters' outputs, any other NMOS device.
Destinations are anything that receives: Viewer windows, wall tiles, OBS sources, converters' inputs.

- **Patch** routes the picture, and its sound follows unless you untick it.
- **Unpatch** takes the route away.
- A switch on each source turns it on or off (IS-05 `master_enable`). Amber means on, with no signal coming in.
- A compressed or large-packet source is not offered to a destination that cannot take it. The row says why.

Routing for a whole site moves to its own app, LunaLux NMOS Router, in a later release.
This page will then keep this machine's own routes only.

## Groups

A sender's multicast group is chosen when the sender is made.
LunaLux suggests a free one from the site's pool, and you may type any multicast address.
Before a new group is used, the engine checks every sender on the network, the converters' too.
If another sender has it, you are told who, and may use it anyway.
**Groups in use** shows every group on the network, red where two senders share one.

## The site token

Other machines open this machine's Settings through its network door.
The door wants the **site token**: one word, the same on every machine.

- Set it on **Machines → Site token**. **New token** makes one, like `bravefox`.
- Type the same word on every machine. It takes effect at once.
- A machine with no token cannot be opened from another machine.
- The machine's own keyboard never needs it.

[SECURITY.md](../SECURITY.md) says what the token protects, and what it does not.

## Events

**System → Events** lists what happened on each machine, newest first:
dropouts with their length and cause, senders started and stopped, routes made and broken, PTP changes, a busy CPU.
Filter by machine, kind or stream. Each machine keeps its last 1,000.

## The settings file

Everything on **System** is kept in one commented TOML file:

| | |
|---|---|
| Mac | `~/Library/Application Support/LunaLux/config.toml` |
| Linux | `~/.config/lunalux/config.toml` (or under `$XDG_CONFIG_HOME`) |

LunaLux writes it on first run, with discovered values.
On a machine with two networks, the one with no default route is taken as the media network.
You can edit the file by hand. Settings checks what you type: an interface that does not exist is refused.

Each setting comes from the first of these that has it:

1. a command-line flag;
2. the settings file;
3. discovery;
4. a built-in default (and where there is no honest default, none).

`--config <path>` or `$LUNALUX_CONFIG` points a tool at another file.
`lunalux --print-settings` prints what a run would use.

## Manual paths

Everything NMOS does can also be done by hand:
paste an SDP into a receiver, type an address into a sender, run a tool with flags.
These paths are permanent. They are how you debug, and how you work where there is no NMOS.

| SDP from | Settings | `lunalux-probe live` | `lunalux-viewer-dev` |
|---|---|---|---|
| The clipboard | paste it on **Viewer** | `probe live -` | `--sdp -` |
| Saved on this machine | pick it from the list | `--stream <name>` | `--stream <name>` |
| A file | type the path | `probe live <path>` | `--sdp <path>` |
