M2-HW-01 live validation session, 2026-08-17. Bench: Blackmagic 2110 IP
Converter 3x3G at `10.0.0.2` (node API port 8090), direct Cat6a to a
CalDigit Thunderbolt 10G adapter (`en5`, `10.0.0.100`) on a MacBook Air
(Mac14,2, Apple M2, 8 logical cores: 4P+4E), macOS 26.6 / kernel 25.6.0.
Source: hardware test pattern generator, static 1920x1080@60 color bars
into all 3 SDI inputs. Video senders activated via IS-05 PATCH
(`master_enable: true` + `activation.mode: activate_immediate`), destinations
confirmed at 239.10.10.1:5004 (SDI 1), 239.10.10.2:5005 (SDI 2),
239.10.10.3:5006 (SDI 3) -- matching the addresses given at session start.

**Headline result: the M2 acceptance bar is NOT met on this hardware.**
Real, severe, sustained packet loss occurs even for a single isolated
1080p60 stream at complete machine idle. This is documented precisely
below per the brief's own fallback ("or the failure is documented precisely
enough to cut the fix brief").

## Files

- `headline_sdi1_1080p60.jsonl` -- the headline run: `probe live --duration
  600` on SDI 1 alone (SDI 2/3 senders deliberately disabled first -- see
  "Setup mistake" below). **FAILS** the acceptance bar: 43,730,624 packets
  placed vs 111,760,638 packets_lost over the full 10 minutes -- a steady
  71.9% loss ratio (per-5s-tick mean; range 66.4-74.1%, stdev 1.2pp across
  119 ticks -- notably *stable*, not bursty). Only 1,967 of ~36,000 expected
  frames completed (5.5%); 24,780 damaged. `rx.drops_pool_exhausted`,
  `rx.drops_queue_full`, `rx.recv_errors` are all 0 throughout: nothing our
  own app-level counters catch -- the loss is upstream of `recvmsg`.
- `netstat_udp_before_headline.txt` / `netstat_udp_after_headline.txt` --
  `netstat -s -p udp` "dropped due to full socket buffers" bracketing the
  headline run: 8,190,893 -> 40,580,629, a delta of 32,389,736 during this
  exact 600s window. This is the mechanism: kernel-level UDP socket-buffer
  overflow, which the `lunalux-net` goal doc explicitly counts as
  attributable to us ("socket-buffer overruns are ours; wire drops are
  not"). `netstat -i -b` shows `en5` `Ierrs` at 0 for the whole session --
  no NIC/hardware-level errors, so this is not wire loss.
- `rcvbuf_check.txt` -- direct check (via `RxSocket::bind`, the exact
  production code path) that the documented 8 MiB `SO_RCVBUF` request *is*
  granted in full on this machine. Rules out "buffer request silently
  failing" -- the loss happens despite getting the whole requested buffer.
- `rt_priority_loaded_sdi1.jsonl` -- 60s single-stream run under artificial
  CPU load (6 busy-loop processes, load average pushed from ~2.5 to
  ~7.2-7.5 on an 8-core machine). Mean loss ratio 82.7%, vs 71.9% idle in
  the headline run -- loss measurably worsens under load. A single `top`
  sample at idle (not saved as a file; see below) showed the probe process
  pinned at ~100-102% CPU (one full core) even with nothing else running --
  the single-threaded receive loop (no `recvmmsg`-equivalent batching on
  macOS, per `lunalux-net/src/rx.rs`'s own doc comment) looks CPU-bound at
  a throughput ceiling around 28% of what a 1080p60 stream needs, which is
  consistent with the very stable (not bursty) loss ratio above. This is
  the live-test evidence `lunalux-net`'s deferred "RT priority" open
  question asked for: default priority does not survive the full-rate
  stream, and does not survive it *even at idle*, degrading further under
  load. Whether elevated RT priority alone fixes this, or whether the
  single-core throughput ceiling needs batching/sharding regardless of
  priority, is an open question for the fix brief -- the evidence here
  doesn't distinguish the two cleanly.
- `socket_ts_under_real_stream.jsonl` -- `lunalux-timelab socket-ts`
  (defaults) run while the real SDI 1 stream was flowing on `en5` as
  background load (socket-ts itself measures over loopback). Idle SO_TIMESTAMP
  kernel-stamp-to-userspace-read tail: p50 336ns, p99 10,259ns, max 28,238ns.
  Loaded (timelab's own synthetic load, 8 spin threads + 2 flood threads,
  run while SDI 1 was also live): p50 -1,332ns, p99 7,256ns, **max
  4,679,955ns (4.68ms)** -- a ~166x worse tail than idle. Record this next
  to the loopback-only figures in `research/01-macos-clocks-and-timers.md`:
  a 4.68ms scheduling-latency spike under load is a real, measured data
  point supporting the RT-priority hypothesis above, though on its own it
  doesn't fully account for a sustained 71.9%+ loss ratio.
- `multi_sdi1.jsonl`, `multi_sdi2.jsonl`, `multi_sdi3.jsonl`,
  `multi_stream_cpu.log` -- all 3 channels live simultaneously, 60s each
  (SDI 2/3 senders re-enabled via IS-05 for this run only). All three
  degrade almost identically: loss ratio 0.869 on every stream, frame
  counts within 1 of each other (441/442/441 of ~3600 expected @60fps) --
  **no asymmetric cross-session interference**, the pain is shared evenly.
  But per-process CPU during this run settled around ~20-21% each (~63%
  aggregate across 3 processes) -- markedly *lower* than the ~100% single
  process pegged at in the idle single-stream case, even though loss is
  worse per-stream (86.9% vs 71.9%). Aggregate achieved packet rate across
  all 3 (~101.8k pkt/s) is higher than the single-stream case's ~72.8k
  pkt/s, but each individual stream gets less than half what it got alone.
  This shape mismatch (CPU-pegged singly, CPU-idle-ish but still lossy in
  aggregate) suggests a *different*, shared bottleneck under 3-stream load
  (NIC/kernel multicast dispatch across groups, most likely) than the
  single-stream CPU-bound-recv-loop story above. Not root-caused further
  here -- needs profiling tools (dtrace/Instruments or NIC driver counters)
  beyond this session's scope.
- `latency_snapshot_sdi1.json` -- arrival-to-delivery latency, SDI 1, 45s,
  defaults: p50 113.5ms, p99 134.6ms, max 172.7ms over 1,919 delivered-frame
  samples. **Caveat, important:** `SessionStatsSnapshot` (and `probe live`'s
  JSON stats) carry no latency field today, so this number came from a
  standalone ad hoc harness calling only existing public API
  (`VideoFrame::arrival` + `TimeBase::now`, the same pattern `cmd_live.rs`
  already uses) -- no crate code was modified or extended to get it. It is
  also almost certainly inflated by the packet-loss pathology above: frame
  reassembly has to wait through heavy loss before a frame can complete,
  which is arrival-to-*completion* delay bleeding into this
  arrival-to-*delivery* number. Re-measure once the throughput issue is
  fixed for a number that means what the brief actually wants.
- `sdi1.sdp` / `sdi2.sdp` / `sdi3.sdp` -- the transportfiles fetched from
  the box's NMOS connection API at session start, for reproducibility.

## Setup mistake, self-corrected

The first headline-run attempt was contaminated: all 3 senders were left
IS-05-activated (from confirming they matched the addresses given at
session start) when the single-stream headline run was launched, so it was
actually measuring against ~7.5 Gb/s of combined SDI1+2+3 traffic on the
wire, not the isolated ~2.5 Gb/s the brief's headline run wants. Caught via
the packet-rate math (observed rate implied 3x a single stream), killed the
run, disabled SDI 2/3 properly, and reran clean. One real gotcha found in
the process: PATCHing `staged` with `{"master_enable": false}` alone does
**not** take effect -- it needs its own `{"activation": {"mode":
"activate_immediate"}}` paired with it, exactly like the enable direction
M1-HW-01 already documented, just not previously confirmed for disable.
Worth adding to that ladder.

## Bench state at session end

SDI 1 sender left enabled (matches the brief's own default single-stream
setup); SDI 2/3 disabled. All three still have color bars configured at the
generator if a future session wants them.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-17/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-17/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-17/`.*
