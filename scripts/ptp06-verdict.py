#!/usr/bin/env python3
"""PTP-06 — turn a follower report into the number the brief asks for.

Three modes, all reading files the run already wrote rather than
measuring anything themselves:

    ptp06-verdict.py <hardware-run.txt>
        The acceptance: is the steady-state |offset| from master
        sub-microsecond? Exits 0 if it is.

    ptp06-verdict.py --compare <hardware-run.txt> <software-run.txt>
        The honest platform line — the same follower, the same NIC, the
        same grandmaster, stamped two ways (ADR 0027 §5).

    ptp06-verdict.py --region <host-clock.log>
        What a *second process* reading the shared region sees, which is
        the servo's error plus the cost of leaving the NIC's clock. This
        is the number a sender is actually given, so it is the one the
        acceptance has to hold as well.

Kept out of the shell script because parsing a report with `awk` is how a
threshold silently stops being checked.
"""

# `X | None` annotations, on the Python that ships with macOS.
from __future__ import annotations

import re
import sys

# The sub-microsecond bar. LX-01 saw sub-20 ns on this hardware; the
# brief asks for "well inside a microsecond", and this is that, stated
# once so both the shell script and a person reading the folder can see
# what it was.
SUB_US_NS = 1_000.0

UNITS = {"ns": 1.0, "us": 1e3, "µs": 1e3, "ms": 1e6, "s": 1e9}


def to_ns(value: str, unit: str) -> float:
    return float(value) * UNITS[unit]


def field(text: str, label: str) -> float | None:
    """`label 37 ns` / `label 1.20 us`, out of a follower report."""
    m = re.search(
        rf"{re.escape(label)}\s+(-?[\d.]+)\s+(ns|us|µs|ms|s)\b", text
    )
    return to_ns(m.group(1), m.group(2)) if m else None


def abs_offsets(text: str) -> dict[str, float]:
    """The `|offset|  median .. p95 .. p99 .. max ..` line."""
    m = re.search(
        r"\|offset\|\s+median\s+(-?[\d.]+)\s+(\S+)\s+"
        r"p95\s+(-?[\d.]+)\s+(\S+)\s+"
        r"p99\s+(-?[\d.]+)\s+(\S+)\s+"
        r"max\s+(-?[\d.]+)\s+(\S+)",
        text,
    )
    if not m:
        return {}
    g = m.groups()
    return {
        "median": to_ns(g[0], g[1]),
        "p95": to_ns(g[2], g[3]),
        "p99": to_ns(g[4], g[5]),
        "max": to_ns(g[6], g[7]),
    }


def mechanism(text: str) -> str:
    m = re.search(r"\((hardware|software) timestamps\)", text)
    return m.group(1) if m else "unknown"


def read(path: str) -> str:
    with open(path, encoding="utf-8", errors="replace") as fh:
        return fh.read()


def verdict_one(path: str) -> int:
    text = read(path)
    spread = abs_offsets(text)
    if not spread:
        print(f"no steady-state offsets in {path} — the run produced no samples")
        return 1
    mech = mechanism(text)
    delay = field(text, "path delay   median")
    print(f"mechanism:    {mech}")
    print(f"|offset|      median {spread['median']:.0f} ns   "
          f"p95 {spread['p95']:.0f} ns   p99 {spread['p99']:.0f} ns   "
          f"max {spread['max']:.0f} ns")
    if delay is not None:
        print(f"path delay:   {delay:.0f} ns")
    # p99 rather than max: one sample interrupted by the scheduler is
    # not the clock's precision, and max over ~320 samples is exactly
    # that sample. p99 is what a sender lives with.
    ok = spread["p99"] < SUB_US_NS
    print(f"sub-microsecond (p99 < {SUB_US_NS:.0f} ns): {'yes' if ok else 'NO'}")
    if mech != "hardware":
        print("but the run was not on hardware timestamps, so this is not PTP-06's number")
        return 1
    return 0 if ok else 1


def verdict_compare(hw_path: str, sw_path: str) -> int:
    hw, sw = abs_offsets(read(hw_path)), abs_offsets(read(sw_path))
    if not hw or not sw:
        print("one of the two runs produced no samples; no comparison to draw")
        return 1
    print("the same follower, the same NIC, the same grandmaster:")
    print(f"  hardware timestamps   |offset| p99 {hw['p99']:.0f} ns")
    print(f"  software timestamps   |offset| p99 {sw['p99']:.0f} ns")
    if hw["p99"] > 0:
        print(f"  hardware is {sw['p99'] / hw['p99']:.0f}x tighter on this box")
    return 0


def verdict_region(path: str) -> int:
    """The error a *reader of the shared region* is given."""
    errors, mechs = [], set()
    for line in read(path).splitlines():
        if "locked=true" not in line:
            continue
        m = re.search(r"error_us=([\d.]+)", line)
        if m:
            errors.append(float(m.group(1)) * 1000.0)
        m = re.search(r"mechanism=(\w+)", line)
        if m:
            mechs.add(m.group(1))
    if not errors:
        print(f"no locked readings in {path}")
        return 1
    worst = max(errors)
    print(f"region readings: {len(errors)} locked, mechanism {'/'.join(sorted(mechs))}")
    print(f"published error: median {sorted(errors)[len(errors) // 2]:.0f} ns   "
          f"worst {worst:.0f} ns")
    print("  (the servo's own error plus the PHC-to-CLOCK_MONOTONIC_RAW bridge)")
    ok = worst < SUB_US_NS
    print(f"sub-microsecond (worst < {SUB_US_NS:.0f} ns): {'yes' if ok else 'NO'}")
    return 0 if ok else 1


def main(argv: list[str]) -> int:
    if len(argv) >= 4 and argv[1] == "--compare":
        return verdict_compare(argv[2], argv[3])
    if len(argv) >= 3 and argv[1] == "--region":
        return verdict_region(argv[2])
    if len(argv) >= 2 and not argv[1].startswith("--"):
        return verdict_one(argv[1])
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
