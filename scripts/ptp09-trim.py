#!/usr/bin/env python3
"""PTP-09: drop the 30 s trend from every once-a-second /api/v1/ptp line
but the last, in a run folder's engine.jsonl and brain.jsonl — the
trend repeats 29/30 of itself each second. Runs on the machine that
fetched the folder (never on lab-brat, which has no python3).

    scripts/ptp09-trim.py <run folder> ..."""
import json
import os
import sys

for folder in sys.argv[1:]:
    for name in ("engine.jsonl", "brain.jsonl"):
        path = os.path.join(folder, name)
        if not os.path.exists(path):
            continue
        lines = open(path).read().splitlines()
        out = []
        for i, line in enumerate(lines):
            stamp, _, body = line.partition(" ")
            try:
                d = json.loads(body)
            except ValueError:
                out.append(line)
                continue
            if i != len(lines) - 1:
                d.pop("trend", None)
            out.append(stamp + " " + json.dumps(d, separators=(",", ":")))
        open(path, "w").write("\n".join(out) + "\n")
