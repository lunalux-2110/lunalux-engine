# LX-03 — LunaLux shows a stream on Linux

2026-09-21. **The first picture ever rendered on the-brain**, and the
close of LX-01's MVP: *"receive and view a 2110 stream on Linux"*.

A real ST 2110-20 stream, generated on a Mac and sent over the 10GbE
media network, received and rendered on a Linux box's discrete GPU.

| | |
|---|---|
| sender | prawnstar (macOS 26.6), `lunalux-pattern` built from this branch, media NIC `en5` = 10.0.0.100 |
| stream | 1920x1080@60, YCbCr-4:2:2 10-bit, 2110GPM, to 239.21.10.30:5004 |
| receiver | the-brain (Ubuntu 26.04.1, kernel 7.0.0-31), media NIC `ens6` = 10.0.0.155 |
| viewer | `viewer-dev --fullscreen`, **installed by `scripts/linux-dev-update.sh` from a clean clone** |
| GPU | NVIDIA RTX A6000, Vulkan, driver 595.91.07 |
| display | LG 4K, 3840x2160@30 (its preferred mode), GNOME Wayland |

## What the run says

```
2108 frames ok, 0 damaged, 52 dropped (51 consumer, 0 no buffer, 1 partial start)
9109780 packets placed, 0 lost in 0 events
rx 9111088 packets, 0 drops, 0 kernel-tap drops, 0 resyncs
sender 59.9986 fps, drift -22.5 ppm, media +0.0 ppm vs the SDP (locked state)
upload 3.22 ms copy + 0.12 ms submit
```

Zero damaged frames, zero lost packets, zero receive drops, and the rate
estimator reached **locked** — over 35 seconds and 9.1 million packets.

## The one number to read carefully

`display 1023 shown / 1032 skipped` — the viewer presented about **30**
frames a second against a **60** fps stream, and that is the *monitor*,
not the viewer. This panel's preferred mode is `3840x2160@30`, and a
window presents at its display's refresh, so showing every second frame
is correct behaviour. The stream itself lost nothing, which is what the
`packets`/`rx` lines above are for.

The same panel offers `1920x1080@60` and `2560x1440@59.95`. Set one of
those before judging smoothness by eye.

## Files

| | |
|---|---|
| `viewer.png` | the acceptance snapshot — the full 3840x2160 screen, taken 20 s in |
| `synthetic-fullscreen.png` | the same viewer on the loopback synthetic source, no hardware involved |
| `viewer.log` | the viewer's own counters, as printed |
| `viewer.jsonl` | the L-01 run log: per-second overlay counters, session counters, transitions |
| `sender.log` | the sender's counters, once a second |
| `stream.sdp` | what the sender advertised, and what the viewer was given |
| `machines.txt` | both machines: OS, CPU, GPU, driver, NICs, which NIC holds the default route, display mode, Vulkan devices |

## Not in this folder

**A human has not looked at the monitor yet.** The owner was not at the
bench; the brief's owner-confirmed item is open by agreement. Everything
here is machine evidence. `scripts/lx03-viewer-check.sh` sends this same
stream, opens this same viewer fullscreen, and holds until they have
seen it.
