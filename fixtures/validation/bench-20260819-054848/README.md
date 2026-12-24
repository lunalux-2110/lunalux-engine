# M2-09 bench evidence — 1080p60 clean over the BPF receive path

Date: 2026-08-19 · Branch `task/M2-09-bpf-receive` · ADR 0012 ·
Machine: MacBook Air, macOS 26.6 (25G72), Thunderbolt 10G on `en5`,
Blackmagic sender at 10.0.0.2, SDI 1 → 239.10.10.1:5004.

**This is the M2 exit.** The same bench, the same stream, the same
`bench-run.sh`, before and after:

| | socket path (research/04, 2026-08-18) | BPF path (this run) |
|---|---|---|
| offered | 259,200 pkt/s | 259,200 pkt/s |
| reached our receiver | ~125,000 pkt/s | **259,200 pkt/s** |
| loss | **41–52%** | **0.078%** |
| frames complete | ~43 of 60 per second | **35,941 of 35,999** |

## The three directories

- `bench-20260819-054848/` — this one. 600 s, the headline.
- `bench-20260819-054644/` — 60 s, the first clean run.
- `bench-20260819-054010/` — 60 s, **a failure worth keeping**: the BPF
  path selected and receiving nothing at all, because the frame walk
  treated `bh_hdrlen` as 20 when Ethernet's is 18. Kept because "the tap
  is healthy and we still see zero packets" is a diagnostic shape worth
  recognising again, and because it is what the counters look like when a
  receive path is silently discarding everything.

## What the 600 s run measured

```
receive path        BPF tap (/dev/bpf*), /dev/bpf0 on en5,
                    Ethernet frames, 512 KiB kernel buffer, snaplen 1628
elapsed             600.0 s
off the tap         155,524,424 pkt  (259,207 pkt/s — the full wire rate)
delivered           155,399,055 pkt
frames              35,941 complete of 35,999 assembled (58 damaged)
LOSS                0.0784%  (189 events)
```

Counters, from the last JSON line:

```
drops_bpf_kernel      0   <- the tap never overran: BIOCGSTATS, all 600 s
drops_pool_exhausted  0
drops_queue_full      122,003
truncated             0
drops_bad_checksum    0
packets_ignored_flow  0   <- the kernel filter and the parser agree exactly
recv_errors           0
rx_time_fallbacks     155,524,424  (= every packet; see below)
```

## Two numbers that need reading correctly

**`rx_time_fallbacks` equals the packet count, and that is expected.**
Darwin's BPF timestamps are wall-clock `timeval`s and there is no
`BIOCSTSTAMP` to ask for the monotonic domain, so rather than smuggle a
wall-clock stamp into `rx_time`, every packet on this path takes a
post-read clock read and every one is counted. On the socket path this
counter being large would mean something was wrong; here it is the design.

**The script's "kernel socket drops: 231,865" is contamination, not loss.**
That figure is `netstat -s -p udp` "dropped due to full socket buffers",
which is host-wide. `bench-check.sh` was run against the same group partway
through this measurement; its sampling socket cannot drain 259k pkt/s and
overflowed. None of it belongs to the receive path under test — which is on
BPF and holds no socket that traffic is delivered to. The authoritative
kernel-side number for this path is `drops_bpf_kernel`, which is **0**.
Don't run anything that joins the group during a bench run.

## Where the remaining 0.078% went

All 122,003 of it is `drops_queue_full`: the bounded RX → session queue
(4096 packets, ~15.8 ms at this rate) filled while the `lunalux-stream`
session thread was elsewhere, 189 times in 10 minutes. Nothing was lost in
the kernel, in the tap, or in `lunalux-net`. **The bottleneck has moved up
a layer** — that is a `lunalux-stream` sizing/scheduling question and is
recorded in the M2-09 SESSION-NOTES rather than fixed here.

Note also that `cargo test` and `cargo clippy` ran on this machine during
part of this measurement, so it is a mildly loaded run rather than an idle
one. That makes the result stronger, not weaker, but it is why the loss is
not identical to the quieter 60 s run (0.039%).

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/bench-20260819-054848/`.*
