#!/usr/bin/env python3
"""Summarise one P-06 run directory into per-second deltas and windows.

Reads the sender's L-01 log (`tx-log.jsonl`), the viewer's (`rx-log.jsonl`)
and the machine sampler's CSV, and prints the three things the brief asks
to be compared: when lateness starts, what the pacer's own mechanism
counters were doing when it did, and whether the machine was drawing less
power (throttling) or simply not running the thread (scheduling).

Usage: python3 scripts/p06-report.py <run-dir> [window_secs]
"""
import json
import sys
import os


def sender_rows(path):
    rows, prev = [], None
    for line in open(path):
        d = json.loads(line)
        if d.get("kind") != "sender_tick":
            continue
        p, t = d["pacer"], d["tx"]
        if prev:
            pp, pt = prev["pacer"], prev["tx"]
            db = p["bursts"] - pp["bursts"]
            dspin = p["spin_ns"] - pp["spin_ns"]
            rows.append({
                "t": d["elapsed_ms"] / 1000.0,
                "bursts": db,
                "missed": p["missed_boundaries"] - pp["missed_boundaries"],
                "skipped": p["sleeps_skipped"] - pp["sleeps_skipped"],
                "res_lost": p["reservation_lost"] - pp["reservation_lost"],
                "res_checks": p["reservation_checks"] - pp["reservation_checks"],
                "late": t["packets_late"] - pt["packets_late"],
                "pkts": t["packets"] - pt["packets"],
                "late_ns_max": t["late_ns_max"],
                "berr_max": p["boundary_error_ns_max"],
                "emit_duty": (p["emit_ns_total"] - pp["emit_ns_total"]) /
                             max(1, db * p["burst_period_ns"]),
                "spin_rate": (p["spin_iterations"] - pp["spin_iterations"]) * 1000.0 /
                             max(1, dspin),
            })
        prev = d
    return rows


def machine(path):
    out = {}
    if not os.path.exists(path):
        return out
    for i, line in enumerate(open(path)):
        if i == 0:
            continue
        f = line.strip().split(",")
        if len(f) >= 5:
            try:
                out[int(f[0])] = (float(f[1]), float(f[3]), float(f[4]))
            except ValueError:
                pass
    return out


def main():
    run = sys.argv[1]
    win = float(sys.argv[2]) if len(sys.argv) > 2 else 15.0
    tx = os.path.join(run, "tx-log.jsonl")
    print(f"== {run}")

    if os.path.exists(tx):
        rows = sender_rows(tx)
        m = machine(os.path.join(run, "machine.csv"))
        pw = sorted(m.values())
        print(f"-- sender: {len(rows)} ticks"
              + (f" · power {min(v[0] for v in m.values()):.0f}"
                 f"-{max(v[0] for v in m.values()):.0f} mW"
                 f" · temp {min(v[1] for v in m.values()):.1f}"
                 f"-{max(v[1] for v in m.values()):.1f} C" if m else ""))
        print(f"{'window':>13} {'pkts/s':>9} {'late':>9} {'late%':>7} "
              f"{'missed':>7} {'noSleep':>8} {'resLost':>8} "
              f"{'duty':>6} {'spin/us':>8}")
        b = 0.0
        while b < (rows[-1]["t"] if rows else 0):
            w = [r for r in rows if b <= r["t"] < b + win]
            if w:
                pk = sum(r["pkts"] for r in w)
                la = sum(r["late"] for r in w)
                print(f"{b:5.0f}-{b+win:<7.0f} {pk/max(1e-9,win):9.0f} {la:9d} "
                      f"{100.0*la/max(1,pk):6.2f}% {sum(r['missed'] for r in w):7d} "
                      f"{sum(r['skipped'] for r in w):8d} "
                      f"{sum(r['res_lost'] for r in w):8d} "
                      f"{sum(r['emit_duty'] for r in w)/len(w):6.3f} "
                      f"{sum(r['spin_rate'] for r in w)/len(w):8.1f}")
            b += win
        first = next((r for r in rows if r["late"] > 0), None)
        print(f"-- first late packet at t={first['t']:.1f}s" if first
              else "-- no late packet in the whole run")

    rx = os.path.join(run, "rx-log.jsonl")
    if not os.path.exists(rx):
        return

    # Per stream, in windows, the three receive-side numbers P-06 cares
    # about: wire loss, reassembly damage, and frames the GPU could not
    # take. The last one is a display ceiling and not a network fault, so
    # it is kept in its own column rather than summed with the others.
    keys = ("packets_lost", "frames_damaged", "frames_dropped_consumer",
            "frames_completed")
    per = {}
    for line in open(rx):
        d = json.loads(line)
        if d.get("kind") != "receiver_tick":
            continue
        per.setdefault(d.get("name", "?"), []).append(d)

    for name, ticks in per.items():
        # The join transient is a lifecycle artifact, not a steady-state
        # loss: `*_at_join` counters exist to keep it out of these, and
        # the first tick is dropped so the ramp is out of the windows too.
        ticks = ticks[1:]
        print(f"-- receiver {name!r}: {len(ticks)} ticks")
        print(f"{'window':>13} {'fps':>7} {'lost':>9} {'damaged':>8} "
              f"{'consumerDrop':>13}")
        base = ticks[0]
        b = 0.0
        end = ticks[-1]["elapsed_ms"] / 1000.0
        while b < end:
            w = [t for t in ticks if b <= t["elapsed_ms"] / 1000.0 < b + win]
            if w:
                first, last_ = w[0], w[-1]
                d = {k: last_.get(k, 0) - first.get(k, 0) for k in keys}
                print(f"{b:5.0f}-{b+win:<7.0f} "
                      f"{d['frames_completed']/max(1e-9, win):7.1f} "
                      f"{d['packets_lost']:9d} {d['frames_damaged']:8d} "
                      f"{d['frames_dropped_consumer']:13d}")
            b += win
        tot = {k: ticks[-1].get(k, 0) - base.get(k, 0) for k in keys}
        print(f"   total: lost={tot['packets_lost']} "
              f"damaged={tot['frames_damaged']} "
              f"consumer_drop={tot['frames_dropped_consumer']} "
              f"frames={tot['frames_completed']}")


main()
