# P-01 — what one 1080p60 send costs an M2 Air

Task brief: `lunalux-meta/workflow/task-briefs/archive/P-01-the-sender-stops-burning-a-core.md`
Machine: Mac14,2 (MacBook Air, Apple M2, 8 cores), macOS 26.6 · 2026-08-30
Harness: `scripts/p01-sender-cost.sh` — one `lunalux-pattern bars
--size 1920x1080 --rate 60`, 40 s, per-thread CPU sampled once a second
with `ps -M`, a 20 s `sample` profile, and the machine's own load
recorded beside them.

Three binaries, run **interleaved** so slow drift in the machine cannot
be mistaken for a result:

| name | commit | what it is |
|---|---|---|
| `before` | `70ec858` | one `send(2)` per datagram, pattern repacked every frame |
| `batch`  | `703fbee` | `sendmsg_x` batching only |
| `full`   | `9da2b41` | batching + `FrameCache` |

## Read this first: the machine was not idle

Twelve orphaned `/bin/zsh` busy-loops (PIDs 19134-19145, PPID 1) left
behind by an abandoned session's load generator had been burning **634%
CPU combined for three days and fourteen hours**. They were killed with
the owner's approval at 19:06. Every CPU measurement taken on this Mac
before then was made with roughly six of its eight cores already gone —
**including TR-04's "113% CPU, 96% of 48M packets late", the number that
opened this brief**. The first two baselines here
(`before-*-contended/`) were taken before the kill and are kept only as
evidence of the contamination.

`ab-*-p1`/`p2` ran while the machine was still busy recovering (load
12-20, another session compiling); `ab-*-p3`/`p4` ran on the settled
machine (load ~3). Both are kept, because the contended pair is the more
honest picture of the canary case the brief cares about.

## The 10GbE NIC (en5), settled machine

| case | fps | slots skipped | packets late | datagrams/syscall | generation | TX thread | packetize | total |
|---|---|---|---|---|---|---|---|---|
| before p3 | 60.0 | 0 | 0.53% | 1.0 | 13.9% | 78.6% | 5.0% | 97.5% |
| before p4 | 59.1 | 37 | 9.02% | 1.0 | 16.3% | 80.5% | 5.5% | 102.4% |
| batch p3 | 60.0 | 0 | **0.00%** | 54.5 | 13.7% | 59.9% | 5.2% | 78.8% |
| batch p4 | 59.9 | 3 | 0.24% | 54.4 | 14.3% | 60.4% | 5.6% | 80.2% |
| **full p3** | **60.0** | 2 | **0.01%** | 54.3 | **7.5%** | **59.6%** | 6.7% | **73.9%** |
| **full p4** | **60.0** | 0 | **0.02%** | 54.5 | **6.4%** | **62.1%** | 5.7% | **74.2%** |

CPU figures are percent of one core. "generation" is the main thread,
"TX thread" is `lunalux-tx`, "packetize" is `lunalux-sender-0`.

## The 10GbE NIC, machine under contention (the canary case)

| case | fps | slots skipped | packets late | TX thread | total |
|---|---|---|---|---|---|
| before p1 | 51.3 | 348 | 88.5% | 91.3% | 117.2% |
| before p2 | 43.7 | 646 | 90.4% | 91.9% | 121.3% |
| batch p1 | 59.2 | 32 | 27.6% | 86.0% | 121.6% |
| batch p2 | 59.1 | 35 | 25.4% | 83.4% | 117.9% |
| full p1 | 57.2 | 112 | 76.3% | 90.4% | 112.0% |
| full p2 | 58.7 | 52 | 35.3% | 83.2% | 101.3% |

Under load the old sender loses the frame grid outright — 43.7 fps and
646 skipped slots is a stream a receiver sees as missing frames. The
batched sender holds 59 fps through the same contention. Lateness is
still bad here for everyone; a busy machine is a busy machine.

## Loopback (lo0)

| case | fps | packets late | datagrams/syscall | generation | TX thread | total |
|---|---|---|---|---|---|---|
| before p1 | 60.0 | 0.00% | 1.0 | 13.2% | 50.5% | 68.3% |
| before p2 | 60.0 | 0.00% | 1.0 | 13.2% | 50.9% | 68.6% |
| full p1 | 60.0 | 0.00% | 54.3 | 6.3% | 44.3% | 55.9% |
| full p2 | 60.0 | 0.00% | 54.3 | 6.4% | 43.5% | 55.7% |

This is why M4-01 concluded batching was unnecessary and left it as a
seam: loopback never showed a late packet either way. It still costs a
quarter of the sender's CPU.

## bridge0: not measurable today

`bridge0-unavailable/attempt.txt`. The Thunderbolt bridge is
`status: inactive` with no IPv4 address — the second machine is not
plugged in — and the sender refuses it with "interface 'bridge0' has no
IPv4 address to join multicast on". The `bridge0` half of the brief's
acceptance is **outstanding** and needs a bench day with both machines.
en5 is a real NIC with a real driver queue and shows the same failure
TR-04 saw on bridge0, so it is a fair stand-in for the fix, not for the
acceptance.

## Where the time went (`sample`, TX thread, p3 runs)

| | inside the send syscall | sleeping at the burst boundary |
|---|---|---|
| before | 72.2% (`__sendto`) | 19.3% |
| batch | 46.6% (`sendmsg_x`) | 40.1% |
| full | 47.6% (`sendmsg_x`) | 41.2% |

That is the whole result in one table: the TX thread stopped living in
the kernel and started sleeping through 40% of every period. The
remaining `sendmsg_x` time is real per-datagram work — 260k datagrams a
second is ~317 MB/s copied into mbufs and handed to the driver — not
syscall overhead.

On the generation side `st2110_core::pgroup::pack` was the fourth-hottest
leaf in the whole process before (1593 samples) and is out of the top
seven after.

## Files

- `ab-<variant>-p<n>/` — the interleaved en5 runs
- `lo-<variant>-p<n>/` — the loopback runs
- `before-*-contended/` — baselines taken before the stray load was found
- `bridge0-unavailable/` — why the bridge0 half is outstanding
- `summarize.py` — reduces any of the above to the tables here
- each run folder: `stats.jsonl`, `threads.txt`, `sample.txt`, `env.txt`, `stream.sdp`

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-p-01-sender-cost/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-p-01-sender-cost/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-30-p-01-sender-cost/`.*
