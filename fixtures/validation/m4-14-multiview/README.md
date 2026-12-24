# M4-14 — where the cost of watching three streams actually is

Bench, 2026-08-25. Blackmagic device on `en5` (10GbE), three senders at
1920x1080p60, ~259,000 packets per second each. Every run is 45 seconds,
the project's cap. Mac: Apple M2, macOS 26.6.

The owner's finding was that clicking **Watch** on SDI 1, 2 and 3 gave
"constant damaged frames". The brief named two suspects — three BPF taps
(known and quantified by M4-08) and three GPU pipelines (never measured)
— and asked which it was before either was optimised.

## The four arms

Each varies exactly one thing from the arm above it.

| | process | taps | windows | loss | damaged frames |
|---|---|---|---|---|---|
| **A** headless, shared RX | 1 | 1 | 0 | **0.10%** | 54 of 8,097 (0.7%) |
| **D** headless, per-session RX | 1 | 3 | 0 | **0.09%** | 62 of 8,099 (0.8%) |
| **B** three viewers (before) | 3 | 3 | 3 | **1.74%** | 6,853 of 8,111 (**85%**) |
| **C** one viewer (after) | 1 | 1 | 3 tiles | **0.10% / 0.19%** | 76 of 8,107 · 118 of 8,106 |

- **A** `bench-20260825-045345` — the bench's Multi-stream check.
- **D** `bench-20260825-045655` — the same, with
  `LUNALUX_BENCH_RX_WIRING=per-session`, the M4-08 A/B arm.
- **B** `B-three-processes-SDI-*.txt` — three `viewer-dev --sdp … --duration 45`
  processes started together, which is what Bench Watch used to do.
- **C** `C-one-process-three-streams.txt` and `.png` — one `viewer-dev`
  with three `--sdp` flags. Two runs; the PNG is from the first.

## What it says

**The taps are not the cost any more.** A against D is the tap count
alone — one versus three, nothing else changed — and they are the same
run: 0.10% and 0.09%, 54 and 62 damaged frames. M4-08 measured three taps
at 37.6% loss and *zero* complete frames; M4-10's read batching (0.0073
syscalls per packet, RX thread at 24% duty cycle) has since made the
per-tap cost disappear at this offered load. The brief's "known,
quantified, and the dominant suspect" is no longer either dominant or a
suspect at three 1080p60 streams.

**The windows were the cost.** B is the only arm with windows in it, and
it is the only bad one: 85% of frames damaged where the same three
streams headless damage 0.7% of them. All three of B's windows were
drawing at full rate (2,680 frames shown each over 45 s), so this is not
an occluded window redrawing slowly — it is three processes each running
a GPU pipeline and an RX thread against the same machine.

**One process fixes it.** C is three pictures on screen at the same loss
as no pictures at all: 0.10% against A's 0.10%, and 76 damaged frames
against A's 54 — the residue is the join transient, the same thing M4-13
saw. A second C run measured 0.19% and 118 damaged, which is the spread
of this measurement rather than a different answer. Against B that is
**58x fewer damaged frames**.

Note that C shares one tap *and* one RX thread *and* one render loop with
its three streams, so it does not separate "three processes" from "three
windows". What A/D and B/C together establish is that the fix is
consolidation, and that it is not the tap count doing the work.

## What a frame costs to put on the GPU

`upload-profile.txt`, from `viewer-dev --profile-upload` — headless, 240
frames per arm. Research 06 item 3 listed this path as unmeasured.

| | 1920x1080 (5.18 MB) | 3840x2160 (20.74 MB) |
|---|---|---|
| `write_buffer` (what the viewer does) | 0.63 ms mean, 0.78 p99 | 2.46 ms mean, 2.78 p99 |
| persistent staging buffer | 0.56 ms mean, **2.34 p99** | 1.41 ms mean, **3.99 p99** |
| upload + unpack + GPU wait | 1.26 ms mean, 3.80 p99 | 4.04 ms mean, 4.98 p99 |

- At 1080p one stream's whole trip to the GPU is **1.26 ms**, 7.6% of a
  60 fps period. Three streams is 23% of the period — real, and
  affordable, which is why C works.
- At 4K it is **4.04 ms**, 24% of a period for *one* stream. Three 4K
  streams would not fit, and that is before the 10 GbE wall research 06
  already documented for 4K60.
- **The persistent staging buffer is not worth taking.** It wins on the
  mean at 4K (1.41 against 2.46 ms) and roughly ties at 1080p, but loses
  badly on the tail in both — 2.34 ms p99 against 0.78 at 1080p. The tail
  is what drops a frame, so `write_buffer` stays.

The live path measures higher than the profile — around 0.95 ms for the
copy alone in C, against 0.63 ms headless — because three streams are
contending and the machine is also taking in 780,000 packets a second.
That figure is reported per stream on the overlay and in the exit report,
so it never has to be guessed at again.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/m4-14-multiview/`.*
