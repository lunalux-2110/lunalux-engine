# P-04 — what starting and stopping a sender costs the streams already arriving

Task brief: `lunalux-meta/workflow/task-briefs/archive/P-04-starting-a-sender-disturbs-the-receivers.md`
Machine: Mac14,2 (MacBook Air, Apple M2, 8 cores), macOS 26.6 · 2026-08-31
Harness: `scripts/p04-sender-startup.sh` · instrument:
`lunalux-pattern --startup-timing`

**The bench was not available for this work** — the owner is remote and
`en5`'s Thunderbolt adapter reads `status: inactive` with no address, so
every number here is loopback (`lo0`), as the brief directed. What that
costs the conclusions is set out under "What loopback cannot answer".

## Read this first: the disturbance does not reproduce here

Four arms, three 1920x1080p60 streams arriving into one
`viewer-dev` — the owner's own configuration and M4-14/M4-16's — 30 s each:

| arm | what happens | stream 1 | stream 2 | stream 3 |
|---|---|---|---|---|
| `quiet` | nothing; baseline | 0 damaged | 0 damaged | 0 damaged |
| `steady` | a 4th sender runs throughout | 0 damaged | 0 damaged | 0 damaged |
| `start` | a 4th sender **starts** at t=15 s | 0 damaged | 0 damaged | 0 damaged |
| `restart` | a 4th sender starts, **stops**, starts again | 0 damaged | 0 damaged | 0 damaged |

Zero damaged frames, zero lost packets, zero loss events, in every arm, on
every stream. The same two transitions watched at **100 ms resolution**
with `lunalux-probe` (`start-3-probe/`, `restart-3-probe/`) show the same
thing and rule out a transient that a 30 s total could have averaged away:
the worst single 100 ms interval in either run contains **0** damaged
frames.

So on this machine, at three streams, **the "before" side of the brief's
acceptance is already clean**, and there is no improvement to demonstrate
against it. What follows is what the transition actually costs, which is
the question underneath.

## Where the time goes (brief bullet 1)

`--startup-timing` prints one JSON line per run: each phase of
`lunalux-pattern`'s startup, and the teardown. Idle machine, 1080p60,
three runs (`transition-cost/rate-sweep.txt`):

| phase | cost | what it is |
|---|---|---|
| settings | 0.07 ms | reading `config.toml` |
| pattern | 0.002 ms | building the bars |
| config + engine | 0.006 ms | `SenderConfig`, `Engine::new` |
| **`add_sender`** | **3.5 ms** | sockets, the 16384-buffer TX pool, the 5-frame pool, the TX thread, the packetizing thread, **both real-time reservations** |
| sdp | 0.05 ms | generating and writing the SDP |
| **`FrameCache::new`** | **1.8 ms** | P-01's pack-once, paid once |
| first frame | 1.0 ms | `acquire` + render + `submit` |
| **to first frame** | **6.4 ms** | |
| **teardown** | **35.4 ms** | |

Under the full four-sender-plus-viewer load of the `start` arm the same
figures are 9.9–15.3 ms to first frame and 34.5–36.2 ms to stop.

Two things fall out of that table, and both contradict the brief's
starting assumption.

### There is no slam to ramp (bullet 3)

The brief proposes reaching rate over a few frames "if the measurement
supports it". It does not: the sender is *already* at exactly rate from
its first frame. Sampled at 100 ms from the very first interval:

```
 0.107s  FIRST     frames   7  queued   30272  tx   25985  late 0  skip 0
 0.207s  dt 0.100  frames+  6  queued+  27617  tx+  25856  (258560/s)  late+0  skip+0
 0.324s  dt 0.117  frames+  7  queued+  29671  tx+  30301  (258983/s)  late+0  skip+0
```

259,200 packets/s is the exact 1080p60 rate. Zero late packets and zero
skipped slots in the first second and every second after. The pacer's
per-packet `depart` times govern from frame 0, so the first frame is
spread across its active window exactly like the ten-thousandth. **A ramp
would be a change with no measured problem behind it**, so this session
did not write one.

### The stop costs five times the start, and it is a wait, not work

35 ms is the whole of `Engine::shutdown`, and it is the TX queue
(`DEFAULT_TX_QUEUE_CAPACITY` = 8192 packets) draining at the paced rate —
`Core::drain_transmit` waiting for packets already committed to depart,
which is `packet-model.md` rule 3 working as designed. The proof is that
it scales with the frame rate and nothing else:

| frame rate | packets/s | 8192 packets is | teardown measured |
|---|---|---|---|
| 24 | 103,680 | 79.0 ms | 82.9 / 84.9 / 85.3 ms |
| 30 | 129,600 | 63.2 ms | 67.6 / 67.5 / 68.7 ms |
| 60 | 259,200 | 31.6 ms | 35.4 / 35.8 / 35.2 ms |

Each row is the queue drain plus ~4 ms of finishing the frame in flight
and joining two threads. **The stop path is the expensive half of the
transition** — the brief suspected it in its last bullet and it is right,
though the cost is a paced wait rather than a burst, and it disturbed
nothing measurable here.

Its one visible consequence: a stop immediately followed by a start leaves
a hole of about 35 ms + 7 ms ≈ **2.5 frames** in *that* stream. Watched
directly (`lunalux-probe` on the restarting stream, 100 ms intervals) that
is one damaged frame at the seam and no resync:

```
   4.9s  placed   30240  ok   7  DAMAGED   0  ...
   5.1s  placed   22348  ok   4  DAMAGED   1  ...   <- stop, then start
   5.2s  placed   31697  ok   8  DAMAGED   0  ...
```

That is the "hiccup and missed marker frame" of the owner's second report,
and on loopback it is confined to the restarted stream: its neighbours in
the `restart` arm took no damage at all.

## Is it CPU, or is it the network stack? (bullet 2)

Neither, here — the machine is nowhere near the edge. Summed across every
LunaLux process during the `start` arm (four senders, one three-stream
viewer): **187% to 429% of 800%**. More than half the machine is idle at
the moment the fourth sender starts.

Note the load asymmetry, because it makes the null result stronger rather
than weaker: on the bench, three arriving streams cost this machine only
the receive side. Here it pays to *generate* all three as well, so the
loopback reproduction is carrying roughly four times the work of the
configuration that failed — and still shows nothing.

## What loopback cannot answer

`lo0` has no driver, no TX ring and no interrupt path. The second half of
the brief's bullet 2 — "a burst of packets competes for the same TX path
and the same driver queues the receivers are being fed through" — is
therefore not a question this evidence can answer either way. It is now
the *only* one of the brief's five hypotheses still standing:

- allocation burst competing for cores — **excluded** (6.4 ms total, half
  the machine idle);
- `FrameCache`'s first fill — **excluded** (1.8 ms, once);
- pool and queue allocation wanting warming (bullet 4) — **excluded** as a
  cause: it is 3.5 ms inside `add_sender`, and no packet is late because
  of it;
- a slam that wants ramping — **excluded** (at rate from frame 0);
- the shared NIC and driver queue — **untested, and now the hypothesis**.

Reproducing that needs the converter feeding three streams into `en5`
while a sender transmits out of it. `scripts/p04-sender-startup.sh` takes
`IFACE=en5` and will do it in one command on a bench day.

## Files

- `<arm>-3-viewer/` — the acceptance arms: `viewer-dev` on three streams,
  totals in `receiver.err`
- `<arm>-3-probe/` — the same transitions at 100 ms resolution
- `transition-cost/rate-sweep.txt` — startup and teardown at 24/30/60 fps
- each run folder: `env.txt` (machine and load before the run),
  `events.txt` (when each transition happened, wall clock), `bgN.jsonl`
  (each arriving stream's sender), `new.jsonl` + `new-timing.txt` (the
  sender under test), `threads.txt` (per-process CPU, once a second)
- `summarize.py` — reduces any run folder to the tables above

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-p-04-sender-startup/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-p-04-sender-startup/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-08-31-p-04-sender-startup/`.*
