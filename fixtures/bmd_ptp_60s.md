# bmd_ptp_60s

PTP traffic from the same Blackmagic 2110 IP Converter 3x3G session as
`bmd_1080p60_colorbars`, captured for the timing research track — see that
fixture's `.md` for the shared network/device setup.

## Capture

- Converter set as PTP **grandmaster** (not follower-only), domain **127**,
  `clock class 248` (free-running, no external time ref plugged into the
  box).
- Multicast groups `224.0.1.129`, UDP ports 319 (event) and 320 (general).
- Command:
  ```
  sudo tcpdump -i en5 -B 65536 -s 0 -w bmd_ptp_60s.pcap \
    'udp port 319 or udp port 320'
  ```
  Ran ~62s, stopped with SIGINT. Exit stats: **732 packets captured, 0
  dropped by kernel.**
- No trim needed — file is 78 KB as captured, well under the 50 MB target.

## Content

Sync + Announce messages only were observed (no Delay_Req/Delay_Resp —
expected, since nothing on this segment is acting as a PTP slave/follower
requesting them). Cadence: sync ~8/s (`log message interval: 253` ≈
2^-3 s), announce ~4/s (`log message interval: 254` ≈ 2^-2 s), consistent
with the 732-packet/60s count.

## Provenance

- Capture date: 2026-08-16.
- SHA256: `c029cc16dea590a5399f53815564fa84f6c718fad5ced8789c937b94c02c7681`
