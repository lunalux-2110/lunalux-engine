#!/usr/bin/env python3
"""Reduce a P-04 run folder to the numbers in README.md.

    python3 summarize.py <run-folder>...

A `viewer` folder answers "did the streams already arriving take any
damage"; a `probe` folder answers the same question every 100 ms, which is
what says whether a transient was smoothed away by a 30 s total.
"""
import json, pathlib, re, sys


def viewer(folder):
    err = (folder / "receiver.err").read_text()
    for line in err.splitlines():
        m = re.search(r"\[(.+?)\] (\d+) frames ok, (\d+) damaged, .*?"
                      r"(\d+) lost in (\d+) events", line)
        if m:
            yield dict(ok=int(m.group(2)), damaged=int(m.group(3)),
                       lost=int(m.group(4)), events=int(m.group(5)))


def probe(folder):
    """Per-interval deltas, and the worst single interval."""
    prev = None
    worst = 0
    totals = dict(damaged=0, lost=0, events=0)
    for line in (folder / "receiver.jsonl").read_text().splitlines():
        if not line.strip():
            continue
        d = json.loads(line)
        cur = (d["frames_damaged"], d["packets_lost"], d["loss_events"])
        if prev is not None:
            delta = [c - p for c, p in zip(cur, prev)]
            totals["damaged"] += delta[0]
            totals["lost"] += delta[1]
            totals["events"] += delta[2]
            worst = max(worst, delta[0])
        prev = cur
    totals["worst_interval_damaged"] = worst
    return totals


def timing(folder):
    path = folder / "new-timing.txt"
    if not path.exists():
        return []
    return [json.loads(l) for l in path.read_text().splitlines() if l.startswith("{")]


for arg in sys.argv[1:]:
    folder = pathlib.Path(arg)
    print(f"== {folder.name}")
    if (folder / "receiver.jsonl").exists():
        print("   receiver (100 ms intervals):", probe(folder))
    else:
        for i, s in enumerate(viewer(folder), 1):
            print(f"   stream {i}: {s}")
    for t in timing(folder):
        print(f"   extra sender: to first frame {t['to_first_frame_ms']:.1f} ms, "
              f"teardown {t['teardown_ms']:.1f} ms "
              f"(add_sender {t['add_sender_ms']:.1f}, frame_cache {t['frame_cache_ms']:.1f})")
