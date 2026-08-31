#!/usr/bin/env python3
"""Reduce P-01's run folders to the table the brief asks for.

Per-thread CPU comes from `ps -M` sampled once a second: the process line
is the main (generation) thread, and of the two spawned threads the busier
one is always lunalux-tx. The last 20 samples are averaged, so the first
seconds of socket setup and pool fill are not in the figure.
"""
import json, glob, re, sys, statistics

def summarize(folder):
    lines = [l for l in open(f"{folder}/stats.jsonl") if l.startswith("{")]
    if not lines:
        return None
    last = json.loads(lines[-1])
    mains, txs, sends = [], [], []
    for block in open(f"{folder}/threads.txt").read().split("\n\n")[-21:]:
        rows = [r for r in block.strip().split("\n") if r.strip()]
        proc = [r for r in rows if r.startswith("engineer")]
        thr = [r for r in rows if re.match(r"^\s+\d+\s+[\d.]+", r)]
        if not proc or len(thr) < 2:
            continue
        mains.append(float(proc[0].split()[3]))
        vals = sorted(float(r.split()[1]) for r in thr)
        sends.append(vals[0])
        txs.append(vals[-1])
    mean = lambda v: statistics.mean(v) if v else 0.0
    fps = last["frames_sent"] / last["elapsed_s"]
    return {
        "case": folder,
        "fps": fps,
        "skipped": last["slots_skipped"],
        "late_pct": 100 * last["tx_packets_late"] / max(last["tx_packets"], 1),
        "per_syscall": last.get("tx_datagrams_per_syscall", 1.0),
        "gen": mean(mains),
        "tx": mean(txs),
        "packetize": mean(sends),
        # Generation cost normalised per frame, so a sender that dropped to
        # 43 fps is not credited with being cheap.
        "gen_per_60fps": mean(mains) * 60.0 / fps if fps else 0.0,
    }

rows = [r for r in (summarize(d) for d in sorted(sys.argv[1:] or glob.glob("ab-*"))) if r]
hdr = f"{'case':18} {'fps':>5} {'skip':>5} {'late%':>7} {'dg/sys':>7} {'gen%':>6} {'gen@60':>7} {'tx%':>6} {'pkt%':>6} {'total%':>7}"
print(hdr)
print("-" * len(hdr))
for r in rows:
    print(f"{r['case']:18} {r['fps']:5.1f} {r['skipped']:5d} {r['late_pct']:7.2f} "
          f"{r['per_syscall']:7.1f} {r['gen']:6.1f} {r['gen_per_60fps']:7.1f} {r['tx']:6.1f} "
          f"{r['packetize']:6.1f} {r['gen']+r['tx']+r['packetize']:7.1f}")
