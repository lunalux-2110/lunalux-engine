# bmd_720p60_colorbars

Second whole-number-rate capture for cadence variety, same session/device
as `bmd_1080p60_colorbars` — see that fixture's `.md` for the shared
network path, PTP setup, and the sender-enable/NMOS-port findings (all
still apply here; the sender stayed `master_enable: true` across the
format change, no re-enable needed).

## Source

- Same hardware test pattern generator, same static color bars, switched
  to output 720p60 into SDI IN 1. Front LCD confirmed 720p60 detected
  before capture.
- Multicast destination unchanged: `239.10.10.1:5004`, PT 96 — the
  converter kept the sender's transport params as-is across the format
  switch, only the SDP geometry/SSRC changed.

## SDP

Re-fetched after the format switch from the same IS-05 transportfile
endpoint (`.../senders/709b6c4f-.../transportfile/`). Confirms
`1280x720`, `exactframerate=60`, `YCbCr-4:2:2`, `depth=10`, `BT709`,
`TP=2110TPN`. See `bmd_720p60_colorbars.sdp`.

## Capture

```
sudo tcpdump -i en5 -B 65536 -s 0 -w bmd_720p60_raw.pcap udp
```
~7s, stopped with SIGINT. Exit stats: **785,271 packets captured, 0
dropped by kernel.**

Validated pre-trim with `lunalux-probe info`: `239.10.10.1:5004`, PT 96,
`1280x720` (inferred from SRDs, matches SDP), `~60.06 fps`.

## Trim

Marker packets located the same way as the 1080p60 fixture (`tshark -Y
"rtp.marker==1"`): `..., 1078, 2998, 4918, 6838, 8758, 10678, ...`. Cut
range **1079–10678** (record numbers, 1-indexed):
```
editcap -F pcap -r bmd_720p60_raw.pcap bmd_720p60_colorbars.pcap 1079-10678
```
Result: **5 complete frames, 9,600 records, 12 MB**.

## Post-trim validation

- `lunalux-probe info`: `1280x720`, **5 frames, 5 marker packets**,
  `~59.98 fps`.
- `lunalux-probe dump --png`: all 5 frames decode to clean, full-width
  color bars. Visually verified.

## Provenance

- Capture date: 2026-08-16.
- SHA256 (committed pcap): `0b2151a3471a5788981fe09bcf64501c2dc6f75f3059928bf2b3b13702402db8`
- Raw (untrimmed, ~958 MB) capture kept locally, not in git.
