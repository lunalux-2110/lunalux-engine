# P-05 — what transmitting costs the receiver, and where the packets die

2026-09-01, owner's bench. Netgear M4300-96X, converter at 10.0.0.2
feeding 1080p60 into `en5` (CalDigit Connect-10G, Aquantia AQC113, PCIe
3.0 x4 behind a 40 Gb/s Thunderbolt link) on a fanless MacBook Air M2.
`viewer-dev` on every arriving stream, 45 s per run, arms alternated in
neighbouring pairs. 25 runs; `scripts/p05-tx-rx-contention.sh` ran all of
them.

## The headline

**Transmitting does not cost the receiver CPU. It costs it ingress
capacity on the same adapter, and only once three streams are already
arriving.** Three 1080p60 streams are 778k packets/s (~8.0 Gb/s of wire)
and that alone is at the limit of what this adapter delivers — it loses
0.05–0.56% with nothing being sent. A sender on the same adapter pushes it
past that edge; a sender on a *different* adapter costs nothing at all.
(The 8.7–10.0% figures further down belong to the two *control* arms,
whose senders differ in packet size and frame rate — not to the plain
1080p60 sender, which topped out at 4.05%.)

| geometry | receive only | + one 1080p60 sender on `en5` |
|---|---|---|
| 1 stream arriving | — | **0.000%** |
| 2 streams arriving | **0.000%** (n=2) | **0.000%** (n=2) |
| 3 streams arriving | 0.047–0.559% (n=7) | 0.160–4.054% (n=7) |

Every one of the seven neighbouring three-stream pairs shows the sender
costing between **×2.9 and ×21**, and the tightest pairs — run back to
back on a quiet machine — reproduce 2026-08-31's figure almost exactly:

| pair | receive only | receive + send | ratio |
|---|---|---|---|
| rx-5 / rxtx-5 | 0.056% | 0.160% | ×2.9 |
| rxtx-6 / rx-6 (reversed) | 0.047% | 0.232% | ×4.9 |
| **mean of that block** | **0.052%** | **0.196%** | **×3.8** |
| *(2026-08-31, for comparison)* | *0.054%* | *0.149%* | *×2.8* |

## Where the packets die: not anywhere we own

The converter offers a **rock-constant 778.0 ± 0.3 kpps** in every arm —
receive-only, transmitting, catastrophic. The variable is purely how much
of it arrives. Every counter on the path from the wire to the application
reads zero in every run, including the 10% ones:

- `netstat -ibd -I en5`: **Ierrs 0, Drop 0** — the driver's input queue
  (`net.link.generic.system.rcvq_maxlen`, 256 here) never overflowed and
  the NIC reported no input error.
- **`0 kernel-tap drops`** — the BPF buffer never overran. This rules out
  the shared-tap headroom theory this task started with: three flows share
  one 512 KiB tap (`engine.rs`, "one tap, filtered to every configured
  flow"), which is ~0.5 ms of slack rather than the ~1.6 ms the constant's
  doc comment quotes for a single flow. Tempting, and wrong — measured.
- `rx … 0 drops` — no pool exhaustion, no queue-full, no truncation.

The packets are discarded **before this machine's driver counts them**,
inside the adapter or at the switch port feeding it. Which of those two it
is cannot be settled from this Mac: the macOS Aquantia driver publishes no
ring/miss counters (`ioreg -c AppleEthernetAquantiaAqtion` is bare), and
the M4300's own port counters need the switch's credentials. **That is the
one question in this brief left open, and it needs the switch.**

## The controls

**It is the adapter, not the machine.** Sending the same 1080p60 stream
out `bridge0` instead of `en5`, while still receiving three streams on
`en5`, costs nothing — twice:

| run | sender | loss | its receive-only neighbour |
|---|---|---|---|
| ctl-other | on `bridge0` | **0.031%** | rx-4, 0.052% |
| ctl-other2 | on `bridge0` | **0.053%** | rx-7, 0.069% |

The TX thread does identical work in that arm: same real-time
reservation, same pacing, same `sendmsg_x` batches, same cores. Only the
adapter differs, and the cost vanishes. **This clears P-01's real-time
reservation, and CPU/scheduling generally, as the mechanism** — the
suspect this brief asked to have cleared.

For the record, the reservations the two threads actually ask for, since
the brief asked whether they compete: the TX thread declares **550 µs of
computation per 1 ms period** (`EMIT_BUDGET_*` plus the spin margin — a
figure its own doc comment flags as measured on *loopback*, the expensive
case), and a three-flow RX thread declares **169.5 µs per 500 µs**. They
do overlap on paper. They are not what is happening here.

**Packets or bits: unresolved, and honestly so.** The two arms meant to
separate them contradicted each other across repeats, because the
episodic variance below is larger than the effect they were sizing:

| arm | sender | first run | repeat |
|---|---|---|---|
| ctl-dense | 442 kpps, 2.4 Gb/s (`--payload-budget 604`) | 0.325% | 9.99% |
| ctl-half | 130 kpps, 1.3 Gb/s (30 fps) | 0.101% | 8.69% |

`ctl-dense` was never a clean control anyway: at 442 kpps the **sender
itself cannot pace**, reporting 92% and 91% of packets late in the two
runs. That is a real finding about `--payload-budget` and worth its own
look, but it means the arm measures a thrashing sender, not a dense one.

## The episodic variance, which is large and unexplained

Loss at three streams moves in blocks of minutes that swamp single runs:
the first six runs of the day sat at 0.13–4.05%, the middle block at
0.03–0.33%, and one late block reached 8.7–10.0% before recovering to
0.069% in the next run. No thermal warning was ever recorded (`pmset -g
therm`), and the converter's offered rate never moved. The one
long-lived LunaLux process on the machine — a `lunalux-bench` up for
2h21m — was checked and cleared: idle at 0.1% CPU, no channels, and
holding no UDP or BPF descriptor (`lsof`), so not P-01's orphaned-load-
generator problem returning. This is the owner's working desktop, not a quiet bench —
WindowServer alone was at 25% with Safari, VS Code and three viewer
windows live — and that is the most likely source.

**It does not threaten the finding**, because the paired design controls
for it: within every adjacent pair the sender costs 3–20×, in 7 pairs out
of 7. It does mean no single run's *absolute* number should be quoted.

## What this means for the app-family plans

`goals/app-family.md` plans several senders running during a show while
streams arrive. On this hardware:

- **Two arriving streams plus a sender is free** — zero lost packets in
  four runs, not "low", zero.
- **Three arriving streams is already the edge**, sender or no sender.
- **A sender on a second adapter is free** at three streams too. If the
  Mac needs to both watch three streams and originate, a second NIC is
  the lever that works today, and it is a bigger lever than anything in
  our code.

There is **no software fix here to measure a before/after against**: the
loss happens upstream of every counter LunaLux owns, and the one change
that removes it is which adapter the sender uses. Jumbo frames would cut
the ingress packet rate about sixfold and are the obvious next thing to
try (TR-05's `--payload-budget`, plus MTU on the switch and the
converter), but that needs the converter reconfigured and the switch
touched, and is its own brief.

## Files

`sdp/` — the three converter streams. One folder per run, named for its
arm; each holds `env.txt` (including `pmset -g therm`), `receiver.err`,
`netstat-ib-{pre,post}.txt`, `netstat-s-{pre,post}.txt`, `threads.txt`,
and `tx.jsonl`/`tx.err` where the arm had a sender.

Converter note: SDI 2 and SDI 3 video senders were dark at the start of
this session and were activated over IS-05 (with the owner's go-ahead) to
restore the 08-31 geometry, then returned to inactive at the end.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-p-05-tx-rx-contention/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-p-05-tx-rx-contention/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-01-p-05-tx-rx-contention/`.*
