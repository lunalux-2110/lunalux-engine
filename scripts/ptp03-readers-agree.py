#!/usr/bin/env python3
"""Do two readers of this machine's PTP clock see the same clock?

PTP-03's point is that a host has ONE follower and every tool reads it.
Two processes each running their own follower would produce two estimates
that are *close* — that is what makes the failure hard to see, and why
this compares the published estimate itself rather than derived times.

The three numbers that make up the affine map (`anchor_raw_ns`,
`anchor_ptp_ns`, `freq_ppb`) are written once by one follower and read
verbatim by everybody. If two readers ever print the same anchor with a
different ptp time or frequency, they are not reading one page. And the
`writer_pid` they report must be the same single process.

Usage:  ptp03-readers-agree.py reader-a.log reader-b.log
Exit 0 when they agree.
"""
import sys


def readings(path):
    out = []
    for line in open(path):
        if not line.startswith("raw_ns="):
            continue
        fields = {}
        for token in line.split():
            if "=" in token:
                key, value = token.split("=", 1)
                fields[key] = value
        if "anchor_raw_ns" in fields:
            out.append(fields)
    return out


def status_line(path):
    """The node service's PTP status, in one line for a terminal."""
    import json

    s = json.load(open(path))
    gm = s.get("grandmaster") or {}
    return (
        f"gm={gm.get('identity', '-')} domain={s.get('domain')} "
        f"offset={s.get('offset_us')}us path_delay={s.get('path_delay_us')}us "
        f"freq={s.get('freq_ppm')}ppm class={gm.get('clock_class')} "
        f"steps_removed={gm.get('steps_removed')} traceable={gm.get('traceable')}"
    )


def main(argv):
    if argv[1] == "--status":
        print(status_line(argv[2]))
        return 0
    a, b = readings(argv[1]), readings(argv[2])
    if not a or not b:
        print(f"no readings: {len(a)} and {len(b)}")
        return 1

    print(f"reader A: {len(a)} readings   reader B: {len(b)} readings")

    pids = {r["writer_pid"] for r in a} | {r["writer_pid"] for r in b}
    if len(pids) != 1:
        print(f"FAIL: more than one publisher: {sorted(pids)}")
        return 1
    print(f"one publisher: pid {pids.pop()}")

    # Every anchor either process saw must map to exactly one ptp time and
    # one frequency. A second follower would publish its own anchors, so
    # even one anchor with two answers is the failure.
    estimates = {}
    conflicts = 0
    for reading in a + b:
        key = reading["anchor_raw_ns"]
        value = (reading["anchor_ptp_ns"], reading["freq_ppb"])
        if key in estimates and estimates[key] != value:
            print(f"FAIL: anchor {key} read as {estimates[key]} and as {value}")
            conflicts += 1
        estimates[key] = value
    if conflicts:
        return 1

    shared = {r["anchor_raw_ns"] for r in a} & {r["anchor_raw_ns"] for r in b}
    print(f"{len(estimates)} distinct anchors published, {len(shared)} seen by both")
    if not shared:
        # Not a failure on its own — two readers sampling a fast publisher
        # can miss each other — but it means the strongest check did not
        # run, and a script should not call that a pass in silence.
        print("WARN: the readers never sampled the same publish; "
              "anchors were still globally consistent")

    states = {r["state"] for r in a + b}
    print(f"states seen: {sorted(states)}")
    gms = {r["gm"] for r in a + b}
    print(f"grandmasters named: {sorted(gms)}")
    if len(gms) != 1:
        print("FAIL: the readers do not agree on the grandmaster")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
