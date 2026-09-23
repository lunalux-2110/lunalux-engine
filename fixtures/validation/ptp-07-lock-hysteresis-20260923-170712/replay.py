"""Replay a ptpwatch --csv run through the old and new lock detectors.

The detector labels the servo and never steers it, so the filtered
offsets in a recorded run replay to exactly the verdict each detector
would have given live, on the same samples. Both replays start in the
state the live run was in at the first steady-state sample.

    python3 replay.py after-mac-60s.txt
"""
import csv, sys

def load(path):
    lines = open(path).read().splitlines()
    head = next(i for i, l in enumerate(lines) if l.startswith("local_ns"))
    return list(csv.DictReader(lines[head:]))

def detect(offsets, lock_ns, unlock_ns, run, start_locked):
    locked, n, out = start_locked, 0, []
    for x in offsets:
        a = abs(x)
        if locked:
            if a > max(unlock_ns, lock_ns):
                locked, n = False, 0
        else:
            n = n + 1 if a <= lock_ns else 0
            locked = n >= run
        out.append(locked)
    return out

for path in sys.argv[1:]:
    rows = load(path)
    xs = [float(r["filtered_offset_ns"]) for r in rows]
    live = [r["state"] == "LOCKED" for r in rows]
    a = sorted(abs(x) for x in xs)
    print(f"{path}: {len(xs)} steady-state samples, |filtered offset| "
          f"p95 {a[int(.95*len(a))]/1e3:.1f} us, max {a[-1]/1e3:.1f} us, "
          f"{sum(v > 50e3 for v in a)} samples past 50 us, {sum(v > 75e3 for v in a)} past 75 us")
    for name, verdict in [
        ("live (this binary)", live),
        ("old: 50 us, no hysteresis", detect(xs, 50e3, 50e3, 20, live[0])),
        ("new: 75 us, unlock 150 us", detect(xs, 75e3, 150e3, 20, live[0])),
    ]:
        flips = sum(1 for p, q in zip(verdict, verdict[1:]) if p != q)
        print(f"  {name:28s} locked {100*sum(verdict)/len(verdict):5.1f}%   flips {flips}")
