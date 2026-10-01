# A headless machine: LunaLux with no desktop

A Linux box with no screen — a blade in a rack, or a machine whose desktop
is stopped — can run LunaLux and a multiviewer by itself (MV-14, ADR 0034).
It boots, starts LunaLux, and brings its walls back as they were.
You configure it from LunaLux Settings on any other machine.

## Turn it on

On the box, once, with the account LunaLux should run as:

    sudo lunalux-headless on

That's all. From now on, at every boot:

- LunaLux starts as a system service, `lunalux-headless@<account>`.
  Nobody has to log in.
- It starts the account's walls with no window.
  Each wall set to **Start with this machine** comes up, routed as it was.
  A machine with no wall yet gets **Multiview 1**.
- If a wall stops, LunaLux starts it again.

Check it with `lunalux-headless status`.
Turn it off with `sudo lunalux-headless off`.
LunaLux then starts at the next desktop login, as before.

## Configure it from another machine

Open LunaLux Settings on any machine on the same network.
Under **Machines**, the box is tagged **headless**.
Open its wall's page from there. Everything is on that page:

- layout and tile names;
- labels and the debug block;
- the outputs: on or off, size, codec, group and port;
- **Picture**: press **Look** to see what the wall shows now.

Route its tiles from Connections, as for any wall.
Patch its outputs to a converter, a projector or a Viewer.

A headless wall has no window.
It *is* its outputs, and its tiles on NMOS.

## What runs, and where

| What | Where |
|---|---|
| The service | `lunalux-headless@<account>.service` (`journalctl -u` it for the log) |
| The unit | `/usr/lib/systemd/system/lunalux-headless@.service` from the `.deb`; `/etc/systemd/system/` for a source build |
| Settings and walls | the account's own: `~/.config/lunalux/config.toml`, `~/.config/lunalux/walls/` |
| A wall | `lunalux-multiview --wall <id> --headless`, started by the engine |

The desktop's LunaLux (the user service) does not start while the
headless one runs for the same account, so the two never fight over the
page's port. The app-grid launcher opens the page on the headless engine
and leaves it running.

## By hand

Everything above is also a command, for a script or a first look:

    lunalux-bench --headless                          # the engine, headless
    lunalux-multiview --wall 1 --headless             # one wall, no window
    curl -o wall.png http://127.0.0.1:7820/api/v1/wall/snapshot   # its picture

A wall made with `--headless` starts with the machine.
On a desktop, the same setting is **Open at login**.
