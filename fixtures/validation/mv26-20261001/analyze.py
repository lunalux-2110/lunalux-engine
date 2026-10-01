#!/usr/bin/env python3
# MV-26: one run folder's slow decodes, by when they happened (see ab.sh).
#   python3 analyze.py RUN_DIR
import re, sys
d = sys.argv[1]
text = open(f"{d}/wall.txt", errors="replace").read()
stamps = [(float(t), rest) for t, rest in re.findall(r"MV26DBG ([\d.]+) (.*)", text)]
render = next((t for t, r in stamps if r.startswith("rendering on")), None)
downs = [t for t, r in stamps if r.startswith("shutdown begins")]
close = next((t for t, r in stamps if r.startswith("close asked")), None)
down = close if close is not None else (downs[-1] if downs else None)
slow = [(t, float(re.search(r"([\d.]+) ms", r).group(1))) for t, r in stamps if r.startswith("slow decode")]
start = [ms for t, ms in slow if down is None or t < down]
early = [ms for t, ms in slow if render is not None and t < render + 1.0 and (down is None or t < down)]
tear = [ms for t, ms in slow if down is not None and t >= down]
mid = len(start) - len(early)
behind = sum(int(x) for x in re.findall(r"(\d+) frames dropped, decoder behind", text))
lost = sum(int(x) for x in re.findall(r"placed, (\d+) lost", text))
fmt = lambda xs: f"{len(xs)} (worst {max(xs):.0f} ms)" if xs else "0"
print(f"  decoder behind {behind}; lost {lost}; slow decodes: start-up {fmt(early)}, steady {mid}, teardown {fmt(tear)}"
      + ("" if render else "  [no 'rendering on' stamp]"))
