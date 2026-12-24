# M7-01 — PTP reconnaissance, 2026-09-03

Bench evidence behind [`research/ptp-recon.md`](../../../research/ptp-recon.md).
Every run is 45 s or shorter (the project's cap on an unattended bench
run). Dev Mac `Mac14,2` (M2, macOS 26.6), media NIC `en5` (Thunderbolt
10GbE, 10.0.0.100), through the Netgear M4300-96X to a Blackmagic 2110 IP
Converter 3x3G at 10.0.0.2.

| File | What it is |
|---|---|
| `ptp-45s.pcap` | 45 s of every PTP frame on `en5` (`udp port 319 or 320 or ether proto 0x88f7`), 06:55 UTC. 529 packets, 0 dropped by the kernel. |
| `ptp-simultaneous.pcap` | 45 s capture taken *while* the live listener ran, 07:15 UTC — the same packets, stamped by the other clock. |
| `live-simultaneous.json` | `timelab ptp --iface en5 --secs 45 --json` over that same window: the mach-domain half of the comparison. |
| `report-live-mach-0714.txt` | An earlier standalone live run, 07:14 UTC. |
| `report-*-wallclock.txt` | The two captures plus the committed August fixture, replayed through `timelab ptp --pcap`. |
| `tcpdump-*.log` | Capture exit stats, to show nothing was dropped. |

Reproduce any of it with `timelab ptp --pcap <file>`; the numbers are
deterministic from the capture.

The headline the two 07:15 files exist to prove: **the same 45 seconds of
the same Sync stream measures −3.21 ppm against the mach domain and
−8.76 ppm against the wall clock.** The 06:55 capture, wall clock only,
reads +294 ppm — macOS was slewing that clock at the time. Which clock
you measure against is not a detail.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-m7-01-ptp-recon/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-m7-01-ptp-recon/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-03-m7-01-ptp-recon/`.*
