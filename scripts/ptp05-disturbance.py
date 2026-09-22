#!/usr/bin/env python3
"""Did running the scanner move the follower's offset?

PTP-05's acceptance is "offset before/after within noise", and the honest
way to answer that is not to compare two single readings — a
software-timestamped Mac wanders by tens of microseconds on its own, so
any two readings differ and neither difference means anything. So this
compares two *distributions*: a window with nothing else running against
a window with scans running back to back.

The test it applies is deliberately crude and stated rather than hidden:
the scanning window's spread must not exceed the quiet window's by more
than a factor of two, and the medians must sit within one quiet-window
standard deviation of each other. A scanner that actually perturbed the
follower — by stealing packets, by delaying its thread, by competing for
the socket — would blow through both by orders of magnitude, because it
would be changing the servo's input and not just adding jitter.

Usage:  ptp05-disturbance.py quiet.txt scanning.txt
Exit 0 when scanning is within noise of quiet.
"""
import statistics
import sys


def read(path):
    values = []
    for line in open(path):
        line = line.strip()
        if not line:
            continue
        try:
            values.append(float(line))
        except ValueError:
            pass
    return values


def describe(name, values):
    return (
        f"{name:9} n={len(values):>3}  median={statistics.median(values):>8.1f}us  "
        f"spread(sd)={statistics.pstdev(values):>7.1f}us  "
        f"min={min(values):>8.1f}  max={max(values):>8.1f}"
    )


def main(argv):
    quiet, scanning = read(argv[1]), read(argv[2])
    if len(quiet) < 5 or len(scanning) < 5:
        print(f"not enough samples: {len(quiet)} quiet, {len(scanning)} scanning")
        return 1

    print(describe("quiet", quiet))
    print(describe("scanning", scanning))

    quiet_sd = statistics.pstdev(quiet)
    scanning_sd = statistics.pstdev(scanning)
    shift = abs(statistics.median(scanning) - statistics.median(quiet))
    print()
    print(f"median shift      {shift:.1f} us")
    print(f"spread ratio      {scanning_sd / quiet_sd:.2f}x (scanning / quiet)")

    # A floor on the tolerance: on a quiet window that happened to be
    # unusually steady, one standard deviation can be a microsecond, and
    # holding a software-timestamped Mac to that would fail on the
    # weather. PTP-01 measured this platform at +/-50 us; a tenth of that
    # is the smallest shift worth calling a disturbance.
    tolerance = max(quiet_sd, 5.0)
    ok = True
    if shift > tolerance:
        print(f"FAIL: the median moved {shift:.1f} us, past the {tolerance:.1f} us tolerance")
        ok = False
    if scanning_sd > max(2 * quiet_sd, 10.0):
        print(f"FAIL: the spread grew from {quiet_sd:.1f} to {scanning_sd:.1f} us")
        ok = False
    if ok:
        print()
        print(f"Within noise: the median moved {shift:.1f} us against a "
              f"{tolerance:.1f} us tolerance, and the spread did not grow.")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
