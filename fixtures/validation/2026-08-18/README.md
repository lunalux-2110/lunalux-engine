M2-HW-01 live validation session, 2026-08-18 -- rerun after M2-06. Bench:
Blackmagic 2110 IP Converter 3x3G at `10.0.0.2` (node API port 8090), direct
Cat6a to a CalDigit Thunderbolt 10G adapter (`en5`, `10.0.0.100`) on a
MacBook Air (Mac14,2, Apple M2, 8 logical cores: 4P+4E), macOS 26.6 / kernel
25.6.0. Source: hardware test pattern generator, static 1920x1080@60 color
bars into all 3 SDI inputs -- same generator setup, same addresses as
2026-08-17 (239.10.10.1:5004 SDI 1, 239.10.10.2:5005 SDI 2, 239.10.10.3:5006
SDI 3, confirmed against freshly-fetched transportfiles at session start,
committed here as `sdi1.sdp`/`sdi2.sdp`/`sdi3.sdp`). Bench had reset to all
senders disabled since the last session; re-enabled via the documented IS-05
PATCH ritual (`master_enable: true` + `activation.mode: activate_immediate`),
confirmed flowing via `tcpdump` before every timed run. `lunalux-probe` and
`lunalux-timelab` built `--release` throughout, per M2-06's rerun
instructions.

**M2's acceptance bar is still NOT met on this hardware -- but the failure
is a different mechanism than 2026-08-17, and M2-06's fix is real and
working exactly as designed within its own scope.** Full story below;
short version: M2-06 eliminated the *socket-buffer-overflow* loss
2026-08-17 found (that counter reads exactly 0 across every run this
session), and it eliminated the *load-sensitivity* 2026-08-17 found (loss
under heavy artificial CPU load is statistically the same as loss at
idle). What remains is a ~52% loss ceiling on the single-stream headline
run that this session traced to a boundary **upstream of the IP stack's
own packet-received counter** -- i.e. upstream of everything `lunalux-net`
touches, and upstream of everything the M2-06 rerun instructions asked
this session to check.

## Files

- `sdi1.sdp` / `sdi2.sdp` / `sdi3.sdp` -- transportfiles fetched fresh from
  the box's NMOS connection API at session start.
- `headline_sdi1_1080p60.jsonl` -- the headline run: `probe live --duration
  600` on SDI 1 alone (SDI 2/3 confirmed `master_enable: false` before
  starting). **FAILS** the acceptance bar: 75,190,806 packets placed vs
  80,322,735 packets_lost over the full 10 minutes -- a steady 51.65% loss
  ratio (per-5s-tick mean over 119 ticks; stdev 0.50pp, range 50.87-54.21%
  -- markedly *more* stable than 2026-08-17's 71.9% mean / 1.2pp stdev).
  17,366 of ~36,000 expected frames completed (48.2%); 9,200 damaged.
  `rx.drops_pool_exhausted` stayed 0 throughout; `rx.drops_queue_full` was
  8,300 (~0.011% of the loss -- not the primary mechanism, see below).
  `parse_errors_rtp`/`parse_errors_srd`/`sequence_resyncs` all 0 -- every
  packet that did arrive was well-formed and in order.
- `netstat_{udp,ip,if}_{before,after}_headline.txt` -- three protocol
  layers bracketing the headline run's exact 600s window.
  `netstat -s -p udp`'s "dropped due to full socket buffers" -- the exact
  counter that caught 2026-08-17's 32.4M-packet loss -- shows **0** delta
  here (82,579,401 before and after, to the packet). `netstat -i -b -I en5`
  shows `Ierrs` at 0 throughout, same as last session -- still not wire
  loss.
- `link_layer_dispatch_check.txt` -- the layered read of those three files
  that finds where the loss actually is: en5's own Ipkts counter shows
  ~261,128 pkt/s arriving (the full expected 1080p60 rate, corroborated by
  a concurrent `tcpdump`/BPF capture during setup: ~259k pkt/s captured, 0
  kernel-side BPF drops), but `netstat -s -p ip`'s "total packets received"
  already shows only ~127,291 pkt/s -- about 49% of what the interface saw.
  UDP then delivers essentially everything IP handed it (98.5%), and the
  socket receives essentially everything UDP delivered. **The loss is
  concentrated almost entirely in the gap between the driver handing a
  frame to the interface and the IP stack's own receive counter
  incrementing** -- upstream of `ip_input`, upstream of `udp_input`,
  upstream of the socket-buffer-drop counter, and upstream of anything
  `lunalux-net`'s RX thread can see or count. `sysctl
  net.link.generic.system.rcvq_maxlen` (256, a small fixed-depth
  driver-to-protocol dispatch queue) is the standing candidate; this
  session found no corresponding drop counter for it and could not
  confirm it directly -- would need dtrace/Instruments on the kernel's
  `dlil` input path.
- `receive_path_check.txt` -- direct confirmation, via the real
  `RxSocket::bind` + `spawn_rx` path (not `probe live` itself, which
  surfaces neither value in its own stats), that the headline run used
  what M2-06 built: `recvmsg_x (Darwin batch)`, not the per-datagram
  fallback, and a granted `RxThreadPolicy { period_ns: 500000,
  computation_ns: 150000, constraint_ns: 300000 }` -- the exact 500/150/300
  µs reservation, not silently refused. Rules out "the fix path never
  engaged" as an explanation for the loss above.
- `rt_priority_loaded_sdi1.jsonl` / `rt_priority_loaded_uptime.txt` -- 60s
  single-stream run under the same artificial CPU load as 2026-08-17 (6
  `yes > /dev/null` processes; load average measured 8.93/5.79/4.03 at
  start, higher than 2026-08-17's 7.2-7.5). Loss ratio **50.28%** --
  statistically indistinguishable from the idle headline run's 51.65%.
  This is the answer to `lunalux-net`'s deferred RT-priority question, and
  it is now a clean "yes": the M2-06 reservation does exactly what it was
  built for -- loss no longer worsens under system load (2026-08-17: 71.9%
  idle -> 82.7% loaded, an 11pp degradation; this session: 51.65% ->
  50.28%, flat within noise). What remains is not a scheduling problem, so
  RT priority cannot reach it -- consistent with the dispatch-queue
  hypothesis above, which sits below anything thread priority governs.
- `multi_sdi1.jsonl` / `multi_sdi2.jsonl` / `multi_sdi3.jsonl` /
  `multi_stream_cpu.log` / `netstat_{udp,ip}_{before,after}_multi.txt` --
  all 3 channels live simultaneously, 60s (SDI 2/3 re-enabled for this item
  only, disabled again immediately after). Loss degrades further and the
  three streams remain remarkably tightly correlated: loss ratio 0.8694 /
  0.8695 / 0.8695, frame counts identical (428/428/428 of ~3600 expected).
  This reproduces 2026-08-17's 3-stream finding almost number-for-number
  (that session: 0.869 each, 441/442/441) *despite* a substantially
  different RX implementation underneath -- strong evidence the 3-stream
  ceiling is the same driver/dispatch-level bottleneck as the single-stream
  case, not scaled per-socket: aggregate `rx.packets` across all three
  (~101,525 pkt/s) sits close to the single-stream headline's own ceiling
  (~125,337 pkt/s UDP-delivered), consistent with one shared, roughly fixed
  aggregate ceiling that three sockets divide rather than three independent
  ceilings. Per-process CPU settled around ~26% each (~78% aggregate) --
  again far under the ~100% one process pins to alone, matching
  2026-08-17's shape (not CPU-bound in 3-stream mode) and confirming M2-06
  did not change this part of the picture. `netstat`'s socket-buffer-drop
  counter is 0 for this window too. **The "different, shared bottleneck
  under 3-stream load" question 2026-08-17 and M2-06 both left open is now
  answered: it is real, it reproduces almost exactly, and this session's
  evidence points at the same link-layer dispatch mechanism as the
  single-stream case** -- not a separate NIC/multicast-group-dispatch
  problem as 2026-08-17 speculated, since a genuinely separate mechanism
  would not be expected to divide the *same* aggregate rate this cleanly.
- `socket_ts_under_real_stream.jsonl` / `socket_ts.stderr.log` --
  `lunalux-timelab socket-ts` (defaults: 8 spin threads, one per logical
  CPU, + 2 flood threads for the loaded pass) run with the real SDI 1
  stream flowing on `en5` as background context, closing the research/01
  wire-path caveat ("wire path re-check scheduled with M2 hardware
  testing"). `SO_TIMESTAMP_MONOTONIC` (the mode `packet-model.md` actually
  specifies) stamp-to-userspace tail: idle p50 3,167ns / p99 7,417ns / max
  32,250ns; loaded p50 3,125ns / p99 8,833ns / max 108,583ns -- a ~3.4x
  tail degradation under load, much milder than 2026-08-17's ~166x (28,238ns
  -> 4.68ms). Caveat: this harness does not request the RX thread's RT
  reservation itself (it is a plain thread doing its own send/receive), so
  this improvement is not directly attributable to M2-06's specific fix --
  recorded as measured, without asserting the mechanism. One thing worth
  flagging rather than explaining away: the `"both"` pass (SO_TIMESTAMP +
  SO_TIMESTAMP_MONOTONIC set simultaneously) shows a far worse loaded max
  (2,389,292ns, 2.39ms) than either option alone under the same load --
  either a real interaction cost or a single outlier in 5,000 samples;
  not enough evidence here to say which.
- `latency_snapshot_sdi1.json` -- arrival-to-delivery latency, SDI 1, 45s,
  defaults, same standalone-harness caveats as 2026-08-17 (no crate code
  touched; `VideoFrame::arrival` + `TimeBase::now`, same pattern
  `cmd_live.rs` uses): p50 33.7ms, p90 35.7ms, p99 36.3ms, max 38.9ms over
  1,281 delivered-frame samples. Substantially lower than 2026-08-17's
  113.5ms p50 despite comparable loss (52.2% in this window vs 71.9% then)
  -- consistent with M2-06 shortening the per-operation cost even where it
  could not close the loss gap, but this is still **not a clean baseline**:
  loss is still ~52% and reassembly still stalls through it, so re-measure
  again once the dispatch-level ceiling above is fixed.

## What's now closed vs still open, relative to 2026-08-17 and M2-06

**Closed by M2-06, confirmed on real hardware this session:**
- Socket-buffer overflow (the 2026-08-17 mechanism) -- gone, 0 delta on
  every bracket.
- Load-sensitivity -- gone, loaded and idle loss are statistically flat.
- `recvspace` theory -- already killed on loopback by M2-06's own session;
  not re-tested here (no reason to, given the mechanism has moved).
- The wire-path `SO_TIMESTAMP_MONOTONIC` recheck research/01 asked for --
  done, numbers recorded, caveat closed.

**Still open, and now much better localized than 2026-08-17 could manage:**
- The real bottleneck sits between the NIC driver and the IP stack's own
  receive accounting -- a layer loopback testing cannot reach at all,
  which is exactly why M2-06's loopback numbers (blocking in `poll` ~70%
  of the time at full rate, ceiling "unknown and above" 680-720k pkt/s)
  did not predict this session's ~127k pkt/s real-NIC ceiling.
- The three-stream question 2026-08-17/M2-06 left open is now answered:
  same mechanism as single-stream, not a separate one, evidenced by the
  aggregate rate matching rather than scaling.
- `net.link.generic.system.rcvq_maxlen` is a plausible next place to look,
  named but not confirmed.

**Recommendation**: cut a fix brief scoped to *below* `lunalux-net`'s
current boundary -- this is very likely a kernel/driver dispatch-queue
question (`net.link.generic.system.*`, `rxpoll` tuning, or the `dlil`
input path), not a userspace receive-loop question, which is a different
kind of investigation than M2-06 was (profiling the kernel side, likely
via dtrace/Instruments, rather than profiling `lunalux-net`'s own code).
Whether any of it is even reachable from an unprivileged userspace
process (several `net.link.generic.system.*` sysctls looked
read-mostly/root-tunable in a quick check this session, not confirmed
either way) is itself an open question the fix brief should answer early.

## Bench state at session end

SDI 1 sender left enabled (matches the brief's own default single-stream
setup, and 2026-08-17's precedent); SDI 2/3 disabled via the same PATCH
ritual, confirmed `master_enable: false` after. All three still have
color bars configured at the generator.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-18/`.*
