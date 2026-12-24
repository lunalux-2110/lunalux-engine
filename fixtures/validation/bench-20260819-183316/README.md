# M2-10 bench evidence — the last 0.078% is gone

Date: 2026-08-19 · Branch `task/M2-10-session-queue` ·
Machine: MacBook Air (Mac14,2, M2, 4P+4E), macOS 26.6 (25G72),
Thunderbolt 10G on `en5`, Blackmagic sender at 10.0.0.2,
SDI 1 → 239.10.10.1:5004. `bench-run.sh` unchanged, 45 s (the standing
cap; the 600 s comparison below is M2-09's run, not a new one).

## What changed

M2-09 closed the receive path and left one thing lost: **every** remaining
dropped packet was `drops_queue_full`, the bounded RX → session queue
overflowing while the `lunalux-stream` session thread was not running.
M2-06 had given the RX thread a real-time reservation and left the session
thread at ordinary priority; M2-10 gives it one too, 100 µs of every
500 µs, sized from its measured duty cycle.

| | M2-09, 600 s | M2-09, 60 s | **this run, 45 s** |
|---|---|---|---|
| off the tap | 259,207 pkt/s | 259,200 pkt/s | 259,239 pkt/s |
| `drops_queue_full` | 122,003 | 3,366 | **0** |
| loss | 0.0784% | 0.039% | **0.000%** |
| frames complete | 35,941 of 35,999 | — | **2,700 of 2,700** |

## The 45 s run, in full

```
receive path        BPF tap (/dev/bpf*), /dev/bpf0 on en5,
                    Ethernet frames, 512 KiB kernel buffer, snaplen 1628
session thread      100 µs reserved per 500 µs period (constraint 200 µs)
elapsed             45.0 s
off the tap         11,667,988 pkt
placed              11,665,554 pkt
frames              2,700 complete of 2,700 assembled, 0 damaged
packets_lost        0   (0 loss events)
```

Every counter that is not zero is a named lifecycle artifact, not loss:

```
drops_queue_full              0   <- the whole point of this run
drops_bpf_kernel              0
drops_pool_exhausted          0
recv_errors / truncated       0
sequence_resyncs              0
parse errors (rtp/srd/place)  0
frames_dropped_partial_start  1   <- frame-model.md policy 6: the frame in
packets_dropped_no_frame  2,364      flight when we joined, and its packets
frames_damaged_at_teardown    1   <- policy 7: the frame in flight when we stopped
frames_dropped_consumer       1   <- Probe drains with try_recv_latest by design
rx_time_fallbacks    11,667,988   <- the BPF path's design, see M2-09's README
```

## The drain instrument, which is new here

`probe live` now reports what the session thread did between packets, so a
future full queue is explicable from the artifact instead of costing a
session. From the last JSON line's `drain` object:

```
iterations          415,469 drain passes
busy_ns             1.97 s of 45.0 s  -> 4.4% duty cycle
stalls (>2 ms)      0
stall_max_ns        0
queue_depth_max     241 of 4096 packets   (5.9%)
frame_handoff_max   8.6 µs over 2,701 frames
```

`queue_depth_max` is the headline: the queue that overflowed 189 times in
M2-09 never went past 6% full. `frame_handoff_max` is the frame channel's
`Mutex` — 8.6 µs, three orders of magnitude short of a stall, which is
what clears it as a suspect.

## The other directory

`bench-20260819-183138/` — the run immediately before this one, kept
because it is the same result with one honest wrinkle. `bench-run.sh`
found the SDI 1 sender switched off and turned it on, so the session
joined a stream that was starting up: one loss event of 2,598 packets and
one damaged frame inside the first 5 s, then 40 s of exactly zero. Its
`drops_queue_full` is 0 too, and its stall count is 0. Kept as the
evidence that the transient is a join artifact and not a steady-state
defect — the two runs are 90 seconds apart and differ only in whether the
sender was already streaming.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/bench-20260819-183316/`.*
