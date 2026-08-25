# M4-10 — BPF read batching on the bench

Fourteen runs on 2026-08-24, all on this bench: a Blackmagic generator at
`10.0.0.2` sending real 1920x1080p60 (≈259k pkt/s per channel) into `en5`,
an Aquantia 10GBASE-T adapter, received by `lunalux-bench` over the BPF
path (ADR 0012). The question is what turning `BIOCIMMEDIATE` off buys and
what it costs.

Every run is 45 s except the first six, which are 30 s while the harness
was being built up. Nothing longer was run: the standing 45 s cap.

## Reading these folders

Each is a `lunalux-bench` run folder. Two keys in `manifest.json` are new
in M4-10 and are what these runs exist to record:

- `rx_thread` — what the RX thread's receive loop did, from
  `RxLoopSnapshot`: `cpu_duty_cycle` and `system_share` (the thread's own
  user/system CPU, via `thread_info`), `syscalls_per_packet`,
  `read_batch_mean`/`_max`, and `batch_age_mean_ns`/`_max_ns` — how long
  the oldest packet in a read had waited, which is the latency the
  batching trade buys its syscalls with.
- `rx_thread.reservation` — the real-time reservation actually in force,
  read back from the kernel rather than assumed (ADR 0009).

`receive_path_note` names the read mode, so no run's numbers can be
compared with another's by mistake.

## The runs

| folder | streams | mode | load | RX CPU | system | syscalls/pkt | loss | frames |
|---|---|---|---|---|---|---|---|---|
| `bench-20260824-210313` | 1 | immediate | — | 13.3% | 74% | 0.2992 | 0.000% | 2700/2700 |
| `bench-20260824-210418` | 1 | batched | — | 13.7% | 53% | 0.0128 | 0.000% | 2700/2700 |
| `bench-20260824-210644` | 3 | immediate | — | 36.4% | 71% | 0.3144 | 0.068% | 8085/8101 |
| `bench-20260824-210533` | 3 | batched | — | 22.4% | 37% | 0.0062 | 0.052% | 8085/8096 |
| `bench-20260824-211134` | 3 | immediate | 4 cores | 47.5% | 76% | 0.5574 | 0.134% | 7752/8100 |
| `bench-20260824-211024` | 3 | batched | 4 cores | 17.2% | 41% | 0.0065 | 0.052% | 8085/8098 |
| `bench-20260824-210801` | 3 | immediate | 8 cores | 53.2% | 77% | 0.5667 | 11.46% | 3398/8101 |
| `bench-20260824-210911` | 3 | batched | 8 cores | 22.0% | 40% | 0.0077 | 7.09% | 3089/8096 |
| `bench-20260824-211426` | 3 | batched | 4 cores | 17.5% | 41% | 0.0064 | 0.036% | 8084/8096 |

"Load" is a spinner per named core at ordinary priority, started 16 s into
the run and held for 30 s — a stand-in for the compositor work the owner
saw cost packets when a window was dragged during a run, and the nearest
reproducible thing to it a script can do. `bench-20260824-211426` is the
same case again with the new flow-scaled reservation in force.

The earlier six folders (`-205129` through `-205925`) are the same bench
before the instrument was finished; `-205129` was taken through a stale
server binary left running since 2026-08-21 and records only that one
stream is clean, which it also was on 2026-08-21.

## What they show

1. **Syscalls per packet fall by 23x at one stream and 51x at three.** The
   saving is smaller than loopback's 126x because a real NIC already hands
   BPF ~4 frames per read in immediate mode where `lo0` hands it one.
2. **At one stream the CPU saving is nil** (13.3% -> 13.7%); the system
   share falls (74% -> 53%) but the copy and parse work dominates. **At
   three streams it is real**: 36.4% -> 22.4%.
3. **Under CPU competition the difference is the whole result.** With half
   the machine busy, immediate mode damages 348 frames of 8100; batched
   damages 13 of 8098 and is indistinguishable from running with no load
   at all.
4. **A saturated machine still loses packets in both modes**, and loses
   them below LunaLux: the interface's own counter drops by the same
   millions. That is the research/04 dispatch ceiling under CPU pressure,
   not something a receive thread can fix.
5. **The latency cost is one poll cadence.** Frame arrival-to-delivery
   goes 16.30 ms -> 17.41 ms, and `batch_age_max_ns` never exceeds
   1.5 ms against the 1 ms cadence.
