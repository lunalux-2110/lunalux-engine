# MV-32 — a difference tile routed from Connections, machine to machine

prawnstar sent `pattern gradient` (1080p60) to `239.20.32.1:5004` on en5.
On lab-brat (en0), wall 1 (`MV-32 source`, headless) showed it and sent it
on twice, as two NMOS senders: `MV-32 raw` (ST 2110-20, `239.20.32.3`) and
`MV-32 PyroWave` (ST 2110-22 at 1 bpp, `239.20.32.2`). Wall 2 (`MV-32
check`, headless) was one difference tile. `run.sh` is the script.

| when | what | |
|---|---|---|
| 04:52:01 | lab-brat's Connections lists `lab-brat · MV-32 check · Difference · A` and `· B` | `connections-before.json`, `ids.txt` |
| 04:52:02 | raw → A, PyroWave → B, through `POST /api/connections/patch` | `route-*.json` |
| | live, matched by RTP timestamp, **PSNR Y 37.6 dB**; 0 lost, 0 damaged | `wall2.log`, `wall2-api-routed.json` |
| 04:52:20 | A unpatched: NO SIGNAL — A; the page shows A empty, B routed | `unroute-a.json`, `wall2-api-a-unrouted.json` |
| 04:52:27 | A patched again: live, PSNR Y 37.6 dB | `route-raw-to-a-again.json` |
| 04:52:40 | the snapshot: mid-grey at ×4, structure where 1 bpp spent its bits | `wall2.png` |

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv-32-lab-brat-20261013-045115/`.*
