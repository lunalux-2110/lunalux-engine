# MV-25 — the coded sender takes a slot it can meet whole

the-brain, 2026-09-30, `scripts/lx11-linux-resend.sh --no-raw`: the 2x2
wall (converter A's SDI 1-3 and the box's own pattern) re-sending PyroWave
1080p60 only. Default GPU clocks throughout (the A6000 at P3/P8 as an
operator has it); nothing on the box was changed.

| folder | build | length | PyroWave packets late | first packet queued late | slots deferred / skipped | lead to slot, mean / min |
|---|---|---|---|---|---|---|
| `before-45s` | installed, `42946d8` (main's coded sender) | 45 s | 5,502 of 1,559,509 (0.353 %) | 276 frames | — / 9 | 9.977 / 0.166 ms |
| `after-45s` | this branch | 45 s | **0** of 1,562,380 | 0 | 1 / 2 | 16.524 / 5.278 ms |
| `after-5min` | this branch | 5 min | **0** of 10,525,342 | 1 (left within the late threshold) | 27 / 18 | 15.450 / 2.309 ms |
| LX-14's 5 minutes (`../lx14-20260930/lx13-5min-20260930-021342`) | `0.3.1+257` | 5 min, raw re-send also on | 31,310 of 10,502,319 (0.298 %) | 683 frames | — / 57 | 12.481 / 0.021 ms |

Each folder: `analysis.txt` (the script's printout), `wall.txt` (the
wall's closing lines), `wall.jsonl` (the run log; `coded_sender_tick`
carries `slots_deferred` from this branch on), `run.txt`, `gpu.csv`,
`layers/`.

The branch's binaries were release builds of this worktree in
`~/lunalux/scratch/mv25/bin` with `cap_sys_nice` (`sudo -n setcap`), run
with `--bin`; the installed build was not touched.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv25-20260930/`.*
