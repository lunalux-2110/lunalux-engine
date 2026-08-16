# bmd_1080p60_colorbars

## Source

- Device under test: Blackmagic 2110 IP Converter 3x3G, firmware as shipped
  (checked out via its admin API on capture day; no firmware version string
  was recorded — note for next session).
- Content: static SMPTE-ish color bars from a hardware test pattern
  generator, into the converter's **SDI IN 1** (BNC marked IN, not loop-out).
  Static, not moving — the only whole-number-rate source available this
  session. A moving-image capture is still wanted per the task brief and is
  deferred to a follow-up session with a camera/deck source.
- Format: 1080p60 (the full-bandwidth primary format), confirmed on the
  converter's front LCD before capture.

## Network path

- Direct Cat6a, no switch: Mac Thunderbolt 10G adapter (`en5`,
  `10.0.0.100/24`) <-> converter RJ45 10GBASE-T (`10.0.0.2/24`). No IGMP
  join needed (direct link, nothing filters multicast).
- Video multicast: `239.10.10.1:5004`, RTP payload type 96.
- PTP: converter set as **grandmaster** (not follower-only), domain **127**.
  `clock class 248`, `priority1/2 127/128` — free-running, not GPS-locked,
  which is expected for a grandmaster with no external time reference
  plugged in.

## Sender enable — the actual surprise of this session

Setting the multicast address/port on sender ch1 in **Blackmagic Converters
Setup** (over USB-C) did **not** start transmission. NMOS mode was "auto".
`GET .../x-nmos/node/v1.3/senders/` showed the SDI-1-video sender
(`709b6c4f-e935-5b71-a323-8f93ceb872c7`) with `subscription.active: false`,
and both its IS-05 `staged` and `active` connection resources showed
`master_enable: false` despite the destination IP/port already being
correctly staged. No RTP packets reached the Mac (~2 min of targeted
`tcpdump host 239.10.10.1` — zero packets) until we PATCHed the sender:

```
curl -X PATCH \
  http://10.0.0.2:8090/x-nmos/connection/v1.1/single/senders/709b6c4f-e935-5b71-a323-8f93ceb872c7/staged/ \
  -H "Content-Type: application/json" \
  -d '{"master_enable": true, "activation": {"mode": "activate_immediate"}}'
```

After that, video flowed immediately. Whether Converters Setup has an
on-air toggle we simply didn't find, or master_enable is IS-05-only on this
device, is unresolved — worth checking next session. See SESSION-NOTES in
the task brief for the fuller writeup (this feeds M6/lunalux-nmos).

Also worth noting: the NMOS node API is **not** on port 80 (that's a
separate, undocumented Blackmagic `/admin/api/v1/...` REST API used by
Converters Setup itself). The real `x-nmos` node API is on **port 8090**,
discoverable via mDNS: `dns-sd -B _nmos-node._tcp local.` No NMOS registry
was found on the network (expected — direct node access doesn't need one).

## SDP

Retrieved via IS-05 transportfile, not the admin-API web UI:
`http://10.0.0.2:8090/x-nmos/connection/v1.1/single/senders/709b6c4f-e935-5b71-a323-8f93ceb872c7/transportfile/`
See `bmd_1080p60_colorbars.sdp` (saved verbatim, byte-for-byte from that
endpoint). Confirms `1920x1080`, `exactframerate=60` (whole-number, as
expected — this generator can't do fractional rates), `YCbCr-4:2:2`,
`depth=10`, `BT709`, `TP=2110TPN` (narrow), `PM=2110GPM`.

## Capture

```
sudo tcpdump -i en5 -B 65536 -s 0 -w bmd_1080p60_raw.pcap udp
```
(run for ~7s, stopped with SIGINT so it flushed cleanly). `tcpdump` exit
stats: **1,782,635 packets captured, 0 dropped by kernel.**

Validated pre-trim with `lunalux-probe info` / `stats`: single stream at
`239.10.10.1:5004`, PT 96, geometry `1920x1080` inferred correctly from
SRDs, `~60.12 fps`, no loss.

## Trim

Marker-bit (end-of-frame) packets were located with:
```
tshark -r bmd_1080p60_raw.pcap -d udp.port==5004,rtp -Y "rtp.marker==1" \
  -T fields -e frame.number
```
giving `..., 740, 5060, 9381, 13701, 18021, 22342, ...`. Cut the range
**741–22342** (record numbers, 1-indexed) with:
```
editcap -F pcap -r bmd_1080p60_raw.pcap bmd_1080p60_colorbars.pcap 741-22342
```
(`-F pcap` forces classic pcap output — Wireshark's `editcap` now defaults
to pcapng, which `lunalux-probe` doesn't read; M1 scope is classic pcap
only). Starting the range one packet past the frame-740 marker means the
committed file opens on a clean frame boundary. Result: **5 complete
frames, 21,602 records, 27 MB** (well under the 50 MB target).

## Post-trim validation

- `lunalux-probe info`: `239.10.10.1:5004`, PT 96, `1920x1080`, **5 frames,
  5 marker packets**, `~60.00 fps`.
- `lunalux-probe stats`: `loss: none`.
- `lunalux-probe dump --png`: all 5 frames decode to clean, full-width
  8-bar color bars — no tearing, no corruption. Visually verified.

## Provenance

- Capture date: 2026-08-16.
- SHA256 (committed pcap): `3b012d68a6f601c2bfa278bf7c103ba7852c865d42ab2706ed79d7ca1153b651`
- Raw (untrimmed, ~2.1 GB) capture kept locally, not in git.
