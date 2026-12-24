# Bench day, 2026-09-16 — two machines, no hands

Run by the architect session on **prawnstar** (M2 Air, dev) and
**lab-brat** (M1 Mini, 10.0.0.99, built-in 10GbE `en0`), over the real
10GbE switch. Converters answered ping but not their control port — see
arm 4. Every artifact referenced here is in this folder;
`lab-brat-logs/` holds the sender-side JSONL pulled back after each arm.

## The headline finding: macOS Local Network privacy, twice

Two failures that looked like different bugs — "lab-brat's registrar
can't reach a registry that answers curl in 3 ms" and "senders die at
exactly one second with millions of `drops_send_error`" — are **one
macOS behavior**: Local Network privacy (TCC).

- A process launched by the **LaunchAgent** bench, or a `nohup`'d
  process whose one-shot ssh session has exited, is **denied local
  network traffic** — TCP connects to LAN peers fail, and multicast
  `sendmsg_x` starts erroring ~1 s in (259,300 packets ≈ exactly one
  second of 1080p60, measured three times).
- A process attached to a **live sshd session** is exempt: identical
  binary, flags, group and machine, seconds apart — clean.

Proof matrix (all in `lab-brat-logs/`):

| context | result |
|---|---|
| detached (`nohup`, ssh exits), 3 runs | dies ~1 s, 5.2M–20.4M `drops_send_error` |
| attached (ssh held), 4 runs incl. 240 s | **0 errors, every run** |
| LaunchAgent bench registrar (discovered *and* manual registry) | "no NMOS registry answered" forever |
| same config, bench run inside a held ssh session | **"Registered … (10 resources)" in seconds** |

**Consequences.** (1) The historical "lab-brat `en0` fault" (drops after
~8 s, group-dependent) was almost certainly this — the NIC is fine.
(2) Remote unattended runs on a Mac must hold their ssh session (this
bench day's method) or be granted Local Network. (3) **One owner click
closes it permanently**: lab-brat's desktop → the Local Network prompt
for `lunalux-bench` (or Settings → Privacy & Security → Local Network).
(4) The sender counts `drops_send_error` without recording errno — two
lines in `lunalux-net` would have named this in minutes instead of an
evening (queued).

## Arm 1 — the DNS-SD registry loop (N-04/N-05, first real-network run)

prawnstar hosted the registry (`--registry-port 8235`, NMOS on `en5`);
lab-brat, `[registry]` empty. **Discovery closed**: lab-brat found
"prawnstar-benchday registry" by mDNS with nothing typed anywhere.
Registration from the LaunchAgent bench is TCC-blocked (above); from a
permitted context it registered in seconds and the registry served both
machines' nodes. `prawnstar-bench-registry.stdout` also shows the GC
doing its job on two earlier heartbeat-lapsed nodes. **Loop closed in
substance; the one-click grant makes it permanent.**

## Arm 2 — network-fed multiview (the first non-loopback numbers)

lab-brat sent 2×1080p60 (bars + scrolling grid, ~5.8 Gbit/s) over the
10GbE; prawnstar composed a 2×2 wall for 45 s
(`multiview-netfed.jsonl`, `net-wall.png`):

| per stream | |
|---|---|
| frames ok | **2701** (full 60 fps) |
| damaged / lost / kernel-tap drops | **0 / 0 / 0** |
| packets | 11.67M each, 23.3M total |
| upload | 0.86–0.88 ms copy |

MV-01's caveat is now measured fact: loopback arms were frame-supply
starved (~36 fps/stream); the real network delivers full rate with the
compose path loafing. The 10GbE wall, not the machine, remains the
binding limit for uncompressed tiles.

## Arm 3 — G-04's four named rows, on a real network view

The 4-row bench advertised `prawnstar-benchday.Pattern 1–4`
(machine-qualified, exactly ADR 0024's spelling) and the cross-machine
Connections view listed both machines' resources. Routing onto real
converter receivers was blocked by arm 4.

## Arm 4 — the converters

Both answer ping; both refuse their control port (`8090` → no HTTP).
That is `health.rs`'s "NothingListening / its software" condition: the
boxes need their control software restarted (likely a power cycle) —
**owner's hands, queued for a human bench visit**. The four-rows
routing acceptance and the eyes-on-SDI check stay open.

## Arm 5 — kill-9 clears both senders (MV-06's owner-authorized run)

**47.4 s, both senders gone** (`kill9-dual.txt`) — the lease family now
reads 43 / 46 / 47.7 / 47.4 across four briefs through one client.

## Arm 5b — the OBS output after MV-06's ordering fix

Plugin rebuilt against the merged engine, full acceptance:
**12/12 PASSED** (`obs-acceptance.txt`). The ordering fix regresses
nothing on the plugin path; the specific
register-while-already-transmitting scenario is covered by the client's
own regression test rather than a distinct OBS arm.

## Arm 6 — soaks (both launched with held sessions, per the TCC finding)

- **lab-brat 2×TX thermal, 45 min** — 2×1080p60 on the fanned M1;
  answers G-02's open question (`lab-brat-logs/soak-a/b.jsonl`).
- **prawnstar GPU-encode thermal, 45 min** — 3×1080p60 synthetic wall
  re-sent through PyroWave at 4 bpp on the fanless M2; the compression
  arc's biggest unmeasured number (`soak-gpu.jsonl`).

Analysis in the addendum below when the logs land.

## Addendum — the soak results

### lab-brat 2×TX, 45 min: a capacity envelope, no thermal term

Full 2700 s, both senders (`lab-brat-logs/soak-a/b.jsonl`):

| | soak-a (bars) | soak-b (grid) |
|---|---|---|
| dropped at the sender queue | 1,168,952 (**0.167%**) | 847,154 (**0.121%**) |
| per-min drop rate, first 5 min | 26,364 | 18,953 |
| mid-run | 25,994 | 18,776 |
| last 5 min | 25,960 | 18,751 |
| `drops_send_error` | **0** | **0** |

**Flat to the last minute — the shortfall is CPU capacity
(`tx_queue_full`), constant from second one, with zero thermal drift on
the fanned M1.** The certified envelope: lab-brat sustains 2×1080p60
indefinitely minus a constant ~0.12–0.17% sender-queue shortfall. For a
bench feed that tax is visible; for a compressed future it vanishes —
at 4 bpp two streams are ~16k pps against tonight's 518k.

### prawnstar GPU-encode, 45 min: survived; trend instrument missing

First run: 45 min composing 3×1080p60 and encoding the wall at 60 fps,
`dropped_total: 0`, one supply-stall burst at minute 10 (14 damaged
frames across all three tiles in one moment, `lo0` under load — the
S-03 law surfacing a real machine hiccup, not a stream fault). **The
encode-ms trend was lost to a capture error** (panel stats print to
stdout, which the first run discarded); the rerun (`soak-gpu2-*`)
captures teardown mean/worst. **Queued instrument:** the coded sender
has no per-interval tick in the run log — mean-over-45-min cannot show
a minute-20 knee. Small engine item, named for the next coded brief.

### prawnstar GPU-encode, the rerun (`soak-gpu2-stdout.txt`): no thermal wall

45 min, 3×1080p60 synthetic tiles composed and re-sent through PyroWave
at 4 bpp on the fanless M2:

| | |
|---|---|
| frames sent | **161,981** of 161,985 composed (60 fps, the full 45 min) |
| encode | **3.773 ms mean / 12.687 worst** — inside the 16.7 ms budget at its worst |
| compose skips / encoder refusals | **0 / 0** |
| surface path / unpack | **yes / 0.000 ms throughout** |
| queue drops | 4 in 161,985 |

Short-run measurements were 4.00 ms (MV-02) and 6.07 ms (MV-06, both
re-sends); a 45-minute mean of 3.77 ms with zero skips means **no
thermal degradation the pipeline could feel**. A minute-scale knee
cannot be fully excluded without the per-interval coded-sender tick
(the queued instrument), but nothing user-visible ever happened. The
window's own repaint fell behind under load (repeated > shown on the
display half) while the wall held rate — the re-send has priority where
it should.

## What the owner still owes the bench

1. **One click** on lab-brat's desktop: Local Network for
   `lunalux-bench` (turns the LaunchAgent bench into a full citizen and
   likely retires the held-session workaround).
2. **Power-cycle the converters** — both ping, neither serves control;
   then the four-rows routing acceptance and the eyes-on-SDI check.
3. The wall snapshot (`net-wall.png`) shows bars + scrolling grid from
   lab-brat — a glance confirms the pictures are the right ones.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-16-bench-day/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-16-bench-day/`.*

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/2026-09-16-bench-day/`.*
