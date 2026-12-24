# M4 milestone demo — ACHIEVED, 2026-08-21

**A Blackmagic 2110 IP Converter 3x3G decoded a LunaLux-generated ST 2110
stream and put the picture out of its SDI port. The owner watched it on a
monitor for the full ~45 seconds the sender ran.**

That is the M4 acceptance criterion — third-party interop, confirmed by a
human looking at a screen — and it closes the milestone.

## What ran

Architect session, live on the bench:

```
lunalux-pattern bars --size 1920x1080 --rate 60 --dest 239.20.20.1:6000 \
    --iface en5 --sdp-out pattern.sdp --moving --duration 60

lunalux-bench --port 7815      # then, from its API (same call the UI makes):
POST /api/receiver {"channel":"SDI 1","sdp_path":"<pattern.sdp>","on":true}
```

## Evidence

- `pattern-sender.log` — the full run: **3,571 frames, 15,428,352 packets,
  0 dropped, 0 late**, 60 RTCP Sender Reports, sustained ~2.5 Gb/s.
- `pattern.sdp` — what we told the box we were sending.
- The box's own `active` document immediately after the patch:
  `master_enable: true`, `transport_file.type: application/sdp` with our
  SDP stored verbatim, and `transport_params` the box resolved **itself**
  to `multicast_ip: 239.20.20.1`, `destination_port: 6000`.
- **The monitor.** The owner reports the moving colour bars appeared and
  looked correct for the whole run, and went black at the moment
  `--duration 60` expired.

## The finding that matters most

**A strict ST 2110 device locked to our free-running, IPMX-style sender.**
Our SDP declared exactly what we are and nothing more —
`ts-refclk:localmac=64-4B-F0-14-1F-50` (no PTP), `TP=2110TPW` (wide
sender, because ADR 0008 measured narrow to be unreachable in software on
macOS) — and a PTP-grandmaster broadcast converter accepted it and decoded
it cleanly to SDI anyway.

That is direct evidence for the bet ADR 0006/0010 made: honest
IPMX-shaped timing is not a second-class citizen on real 2110 equipment,
at least on this device. It is worth re-testing against other vendors
before it becomes a general claim (research/04's one-device caveat
applies), but as of today the project's central timing gamble has
survived contact with hardware.

## A wrong turn worth recording

Mid-session the architect concluded from a 12-second IGMP capture — 27
membership reports, all from the Mac, none from the box — that the box was
not joining our group and therefore not receiving. **That inference was
wrong.** On a direct cable there is no switch and no IGMP querier, so a
receiver has no reason to send membership reports; absence of IGMP proves
nothing on a point-to-point link. The picture was on the monitor at the
time. Recorded so nobody re-derives the same false negative from the same
capture.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-demo/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-demo/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-21-m4-demo/`.*
