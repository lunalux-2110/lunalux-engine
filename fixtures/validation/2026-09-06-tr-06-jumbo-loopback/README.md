# TR-06 first result — the jumbo lever, measured on loopback (2026-09-06)

Architect, dev M2 (`prawnstar`). **Loopback (`lo0`, MTU 16384) —
deliberately: it needs no sudo, no switch config, and removes every
network variable, so it isolates exactly the thing P-06 said mattered,
the *per-datagram kernel send cost*.** Paired 45 s arms, same picture
(1920x1080@60 bars), only `--payload-budget` differs.

| | 1208 (today's default) | 8000 (jumbo) | change |
|---|---:|---:|---:|
| datagram rate | 257,704 pkt/s | 38,777 pkt/s | **6.65× fewer** |
| bytes/datagram | 1,220 | 8,005 | 6.6× larger |
| **sender CPU** | **57.1%** | **20.0%** | **2.9× less** |
| frames/s | 59.7 | 59.7 | unchanged (correct) |
| packets late | 6,301 | 838 | 7.5× fewer |
| missed boundaries | 260 | 248 | ~same |

## What this establishes

**P-06's thesis is confirmed and the lever is real.** Holding the picture
identical and cutting the datagram count 6.65× cut sender CPU from 57.1%
to 20.0% — the same experiment P-06 ran *in the costly direction*
(`--payload-budget 604` doubled datagrams and collapsed the sender), now
run in the cheap direction with the symmetric result. The cost is per
datagram, not per byte, and jumbo is the way to pay less of it.

**It is therefore also a thermal lever, which is the bigger prize.** The
98-minute soak showed the fanless M2 throttling after ~15 min under a
sender at ~65% of a core. A sender at 20% instead of 57% is a different
thermal proposition entirely; whether that moves or removes the onset is
the next measurement (a jumbo re-run of the soak).

## What it does NOT yet establish

- **Nothing on the wire.** Loopback has no NIC, no switch, no converter.
  The 10GbE path may not reproduce this cleanly.
- **The converters almost certainly cannot receive it.** Their SDP
  declares **no `MAXUDP` at all**, which per ST 2110-20 means the 1460
  default — they neither advertise nor imply jumbo. So the lever likely
  applies **Mac↔Mac only** (multiviewer re-send, screen capture,
  machine-to-machine test traffic), not to converter-bound streams.
  Confirm by raising a Mac NIC to 9000 and DF-pinging a converter.
- **The cost of jumbo is unmeasured**: a lost datagram now destroys ~6.6×
  as much picture. Damaged-frame *size* should grow even as frequency
  falls. Needs a real lossy path to see.

## Reproduce

```sh
./target/release/lunalux-pattern bars --rate 60 --level 100 \
  --size 1920x1080 --dest 239.66.6.6:5004 --iface lo0 --multicast-loop \
  --duration 45 --payload-budget 1208 --log     # then again with 8000
```

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-06-tr-06-jumbo-loopback/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-06-tr-06-jumbo-loopback/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-06-tr-06-jumbo-loopback/`.*
