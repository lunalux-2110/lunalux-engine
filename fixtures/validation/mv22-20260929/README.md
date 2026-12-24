# MV-22 evidence — 2026-09-29

Each `the-brain-*` folder is one 45 s `scripts/lx11-linux-resend.sh` run
(its `run.txt`, the wall's closing lines in `wall.txt`, the tile-4
pattern's own log in `pattern.txt`). The full folders, with run logs and
layer counters, are on the-brain under `~/lunalux/scratch/lx11/`.

| run | build | shape | raw -20 late | PyroWave late |
|---|---|---|---|---|
| 211306 | branch, no GSO | 2x2, 60 fps | 46.8 % | 0.09 % |
| 211439 | branch, no GSO | 2x2, 60 fps | 25.0 % | 0.13 % |
| 211548 | branch, no GSO | 2x2, 60 fps (threads sampled) | 33.5 % | 0.04 % |
| 213500 | branch, no GSO | 2x2, 60 fps (pacer profiled) | 33.2 % | 0.03 % |
| 212328 | branch, no GSO | tile 4 from the converter, no local pattern | 12.6 % | 0.02 % |
| 213836 | GSO | 2x2, 60 fps | 0.0007 % | 0.03 % |
| 214245 | GSO | 2x2, 60 fps | 0 % | 0.02 % |
| 214332 | GSO | 2x2, 60 fps | 0.0006 % | 0.03 % |
| 214010 | GSO | outputs at 30 fps | 0 % | 0.01 % |
| 214057 | GSO | `--rate half` (window paced to deadlines) | 0.058 % | 0.04 % |
| 214419 | GSO | `--pattern-rows`: 10.7 Gb/s offered to a 10 GbE link | 0.46 %, ~1 M dropped at the socket | 0.04 % |

`pacer-report.txt` / `pacer-children.txt`: `perf record -g` of the raw
re-send's pacer thread for 10 s during run 213500 (no GSO) — 93 % of it in
`sendmmsg`, per-datagram skb, route and qdisc work. `threads-a/b.txt`:
every wall thread's CPU ticks 5 s apart in that run.

`prawnstar-synthetic-raw.txt`: the Mac, `--synthetic 3 --resend20`, 45 s,
idle machine: 0 of 11.6 M packets late.

*Raw logs: `lunalux-evidence`, `engine/fixtures/validation/mv22-20260929/`.*
