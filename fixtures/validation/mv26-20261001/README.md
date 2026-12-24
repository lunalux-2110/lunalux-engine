# MV-26 evidence — 2026-10-01

the-brain (RTX A6000, default clocks), one wall, no re-send, 20 s runs,
`scripts/lx10-many-4k.sh --tiles 4|8`, large-packet 4K60 PyroWave tiles
filled a, b, a, b from two wall re-sends:

- **a**: lab-brat (M1), converter A SDI 1–2, to 239.20.10.1:20000, 60 fps;
- **b**: prawnstar (M2 Air), converter A SDI 3 and 2, to 239.20.10.2:20000,
  ~40 fps. (Converter B's NMOS refused connections that day, so LX-10's
  converter B sources were not available.)

`main` is `4b02b82`; the branch builds are this branch at the two points
below. Both were built from source in `~/lunalux/scratch/mv26`, with
`dbg-patch.py` applied (never committed): a wall-clock stamp on every
decode over 20 ms, on `rendering on`, on `close asked` and on
`RunningSources::shutdown`. `cap_sys_nice` on both, so decode threads run
at FIFO 22 (each run's `threads.txt`).

- `runs-before-stop-receiving/` — branch at `5a8f0cc` (tiles after the
  first frame; engine stops tiles before destroying decoders).
- `runs/` — branch at `e4a9963` (and the window's tiles stop decoding
  before its GPU state goes).

`results.txt` is `analyze.py` over every run: frames dropped because the
decoder was behind (all tiles), packets lost, and the slow decodes split
by time — start-up (before `rendering on` + 1 s), steady, and teardown
(after `close asked`, or the last `shutdown begins` for a `--duration`
run, which the render thread ends itself). `ab.sh` is the runner.

`cpu-patch.py` is the lab-brat instrumentation (each decode and session
thread's CPU time and granted reservation); its results are in the
brief's SESSION-NOTES.

`lab-brat/`: the M1, a 4-tile wall (`--sdp` prawnstar's re-send ×4,
`cpu-patch.py` applied), before and after the reservations were resized
from CPU time. Only the first tile receives: on the Mac's one BPF tap two
compressed tiles of the same source get one route, which the installed
wall does too (a finding in the brief's notes, not this branch's). The
`MV26CPU` lines are each thread's granted reservation and its CPU time.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv26-20261001/`.*
