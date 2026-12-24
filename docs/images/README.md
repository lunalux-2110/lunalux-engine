# Screenshots

PNG, at most 400 KB each (the two Settings pages below are a little over; shrink them if it matters). The README and the docs link them from here.

| File | Shows | How it was taken |
|---|---|---|
| `wall-2x2.png` | A 2×2 LunaLux Multiview wall: four live test patterns (bars, a latency counter, grid, gradient), labels on | The wall's own snapshot (`GET /api/v1/wall/snapshot`), 1920 wide |
| `viewer.png` | A single tile showing colour bars, named by the machine that sends it, as a Viewer shows it | A one-tile wall's own snapshot |
| `settings-nmos.png` | LunaLux Settings, **NMOS** page, **Connections**: four pattern senders on the left, a Viewer window and a wall's tiles on the right, routes patched | Headless Chrome against the live engine, 1440×900 at 2×, scaled to 1920 wide |
| `settings-machines.png` | LunaLux Settings, **Machines**: the machine's row and the groups in use | Same |
| `settings-sender.png` | LunaLux Settings, **Test Pattern Sender**: Pattern 1 running | Same |

All taken 2026-12-24 on a Mac with its media interface on loopback and
NMOS announced on its Wi-Fi, which is why the pages say `lo0` and
`en0`. Still wanted, from the bench: the PTP page locked to a
grandmaster, and Connections with the converters in the list.

## How to take a Settings page

```sh
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --headless=new --disable-gpu \
  --hide-scrollbars --force-device-scale-factor=2 --window-size=1440,900 --virtual-time-budget=4000 \
  --user-data-dir=/tmp/shot-profile --screenshot=settings-nmos.png "http://127.0.0.1:7810/#connections"
sips -Z 1920 settings-nmos.png
```

Page names after `#`: `machines`, `connections`, `viewer`, `sender`, `ptp`, `tests`, `timing`, `utilization`, `events`, `system`.
A window with its title bar needs Screen Recording permission for the terminal: `screencapture -o -l <window-number> FILE`.
