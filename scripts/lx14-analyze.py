#!/usr/bin/env python3
"""LX-14: one table from lx14-sender-runs.sh's folders.

    python3 scripts/lx14-analyze.py DIR [DIR ...]

DIR is a run folder (it has a folder named for the Linux host) or a day folder holding runs.
Rows are runs; the columns are the brief's table plus what each thread of
the sender and the engine cost. CPU is % of one core (the Linux box has 16
threads; CLK_TCK is 100).
"""
import json
import os
import re
import sys
from collections import defaultdict

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from lib_fleet import fleet

_F = fleet()
MAC_A, MAC_B, LINUX = _F["LUNALUX_MAC_A"], _F["LUNALUX_MAC_B"], _F["LUNALUX_LINUX"]

HZ = 100


def last_json(path, key):
    """The last JSON object in a file that has `key` (a --json closing line)."""
    best = None
    try:
        for line in open(path, errors="replace"):
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                d = json.loads(line)
            except ValueError:
                continue
            if key in d:
                best = d
    except OSError:
        pass
    return best


def ticks(path):
    """[(sender_tick dict)] from the pattern's --log."""
    out = []
    try:
        for line in open(path, errors="replace"):
            if '"sender_tick"' in line:
                out.append(json.loads(line))
    except OSError:
        pass
    return out


def thread_cpu(path):
    """{comm: % of a core} over the file's span, threads with one name summed."""
    samples = defaultdict(list)  # tid -> [(t, ticks, comm)]
    try:
        for line in open(path):
            p = line.split()
            if len(p) < 6:
                continue
            samples[p[1]].append((float(p[0]), int(p[2]) + int(p[3]), " ".join(p[5:])))
    except (OSError, ValueError):
        return {}
    by_comm = defaultdict(float)
    for rows in samples.values():
        if len(rows) < 2:
            continue
        dt = rows[-1][0] - rows[0][0]
        if dt <= 0:
            continue
        name = re.sub(r"-\d*$", "", rows[-1][2])
        by_comm[name] += 100.0 * (rows[-1][1] - rows[0][1]) / HZ / dt
    return dict(by_comm)


def mean_mhz(path):
    xs = []
    try:
        for line in open(path):
            xs += [int(v) / 1000 for v in line.split()[1:]]
    except (OSError, ValueError):
        pass
    return sum(xs) / len(xs) if xs else None


def machine_busy(path):
    """% of all 16 threads busy, and softirq+system, over the span."""
    rows = []
    try:
        for line in open(path):
            p = line.split()
            rows.append([float(p[0])] + [int(v) for v in p[2:10]])
    except (OSError, ValueError, IndexError):
        return None, None
    if len(rows) < 2:
        return None, None
    a, b = rows[0], rows[-1]
    d = [y - x for x, y in zip(a[1:], b[1:])]
    total = sum(d)
    if total <= 0:
        return None, None
    idle = d[3] + d[4]
    return 100.0 * (total - idle) / total, 100.0 * (d[2] + d[6]) / total


def readback(path):
    """{thread: 'FF 20' | 'TS -'} from the +3 s block of ps -L."""
    out = {}
    try:
        block = open(path).read().split("# +30 s")[0]
    except OSError:
        return out
    for line in block.splitlines():
        p = line.split()
        if len(p) < 7 or p[0] == "TID":
            continue
        name = re.sub(r"-\d*$", "", p[6])
        cls = p[1] + (" " + p[2] if p[2] != "-" else "")
        out.setdefault(name, cls)
    return out


def node_kv(path):
    out = {}
    try:
        for line in open(path):
            k, _, v = line.strip().partition(" ")
            out.setdefault(k, v)
    except OSError:
        pass
    return out


def fmt(x, spec, unit=""):
    return "—" if x is None else format(x, spec) + unit


def run_row(d):
    tb, lb = os.path.join(d, LINUX), os.path.join(d, MAC_B)
    node = node_kv(os.path.join(tb, "node.txt"))
    tk = ticks(os.path.join(tb, "tx.jsonl"))
    row = {"run": os.path.basename(d.rstrip("/"))}
    row["start"] = node.get("start", "")[11:19]
    row["gov"] = node.get("governor_run", node.get("governor_before", "")).split()[-1:] or ["?"]
    row["gov"] = row["gov"][0]
    row["caps"] = node.get("caps") or "none"
    row["mhz"] = mean_mhz(os.path.join(tb, "freq.txt"))
    rb = readback(os.path.join(tb, "readback.txt"))
    row["rt"] = "tx {} · sender {} · producer {}".format(
        rb.get("lunalux-tx", "?"), rb.get("lunalux-sender", "?"), rb.get("lunalux-pattern", "?"))
    if tk:
        # Skip the first two seconds (the join, the first frames), as the
        # brief's table did for lab-brat.
        a = next((t for t in tk if t["elapsed_ms"] >= 2000), tk[0])
        b = tk[-1]
        dt = (b["elapsed_ms"] - a["elapsed_ms"]) / 1000 or 1
        pk = b["tx"]["packets"] - a["tx"]["packets"]
        calls = b["pacer"]["send_calls"] - a["pacer"]["send_calls"]
        emit = b["pacer"]["emit_ns_total"] - a["pacer"]["emit_ns_total"]
        missed = b["pacer"]["missed_boundaries"] - a["pacer"]["missed_boundaries"]
        bursts = b["pacer"]["bursts"] - a["pacer"]["bursts"]
        row.update({
            "pps": pk / dt,
            "us_per_pkt": emit / max(pk, 1) / 1000,
            "per_call": pk / max(calls, 1),
            "missed": missed, "marks": missed + bursts,
            "late": b["tx"]["packets_late"] - a["tx"]["packets_late"],
            "late_frac": (b["tx"]["packets_late"] - a["tx"]["packets_late"]) / max(pk, 1),
            "late_all": b["tx"]["packets_late"] / max(b["tx"]["packets"], 1),
            "emit_max_ms": b["pacer"]["emit_ns_max"] / 1e6,
            "send_cores": emit / (dt * 1e9),
            "slots_skipped": b.get("slots_skipped", 0),
            "sleeps_skipped": b["pacer"]["sleeps_skipped"],
        })
    cpu = thread_cpu(os.path.join(tb, "threads.txt"))
    row["cpu"] = sum(cpu.values()) if cpu else None
    row["cpu_tx"] = cpu.get("lunalux-tx")
    row["cpu_sender"] = cpu.get("lunalux-sender")
    row["cpu_main"] = cpu.get("lunalux-pattern")
    eng = thread_cpu(os.path.join(tb, "engine.txt"))
    row["engine"] = sum(eng.values()) if eng else None
    row["ptp"] = eng.get("lunalux-ptp") if eng else None
    row["busy"], row["sys_si"] = machine_busy(os.path.join(tb, "stat.txt"))
    rx = last_json(os.path.join(lb, "rx.out"), "packets_lost")
    row["rx"] = (f"{rx['packets_lost']:,} lost, {rx['frames_damaged']} dmg / {rx['frames_completed']}"
                 if rx else "—")
    lrx = last_json(os.path.join(tb, "local-rx.out"), "packets_lost")
    row["lrx"] = (f"{lrx['packets_lost']:,} lost, {lrx['frames_damaged']} dmg" if lrx else "")
    perf = os.path.join(tb, "perf-threads.txt")
    row["perf"] = os.path.exists(perf)
    return row


def table(rows):
    cols = [
        ("run", lambda r: r["run"]),
        ("start", lambda r: r["start"]),
        ("gov / MHz", lambda r: f"{r['gov']} {fmt(r['mhz'], '.0f')}"),
        ("pattern caps", lambda r: r["caps"]),
        ("threads' class (kernel)", lambda r: r["rt"]),
        ("pkts/s", lambda r: fmt(r.get("pps", None) and r["pps"] / 1000, ",.1f", " k")),
        ("send µs/pkt", lambda r: fmt(r.get("us_per_pkt"), ".2f")),
        ("pkts/call", lambda r: fmt(r.get("per_call"), ".0f")),
        ("marks missed", lambda r: f"{r['missed']:,} of {r['marks']:,}" if "missed" in r else "—"),
        ("late (after 2 s)", lambda r: f"{r['late']:,} ({100 * r['late_frac']:.2f} %)" if "late" in r else "—"),
        ("late (whole run)", lambda r: fmt(r.get("late_all", None) and 100 * r["late_all"], ".3f", " %")),
        ("emit max", lambda r: fmt(r.get("emit_max_ms"), ".2f", " ms")),
        ("sender CPU", lambda r: fmt(r["cpu"], ".0f", " %")),
        ("send call", lambda r: fmt(r.get("send_cores", None) and 100 * r["send_cores"], ".0f", " %")),
        ("tx / sender / producer", lambda r: " / ".join(fmt(r[k], ".0f") for k in ("cpu_tx", "cpu_sender", "cpu_main"))),
        ("box busy / sys+si", lambda r: f"{fmt(r['busy'], '.0f')} / {fmt(r['sys_si'], '.0f')} %"),
        ("engine (PTP)", lambda r: f"{fmt(r['engine'], '.0f')} ({fmt(r['ptp'], '.0f')}) %"),
        ("Mac B", lambda r: r["rx"]),
        ("local rx", lambda r: r["lrx"]),
    ]
    for r in rows:
        print(f"== {r['run']}")
        for name, f in cols[1:]:
            print(f"  {name:24s} {f(r)}")
    print()
    # A compact markdown table for notes.
    keep = ["run", "threads' class (kernel)", "gov / MHz", "send µs/pkt", "pkts/call", "marks missed",
            "late (after 2 s)", "sender CPU", "send call", "tx / sender / producer", "engine (PTP)", "Mac B"]
    sel = [c for c in cols if c[0] in keep]
    print("| " + " | ".join(c[0] for c in sel) + " |")
    print("|" + "---|" * len(sel))
    for r in rows:
        print("| " + " | ".join(str(c[1](r)) for c in sel) + " |")


def main(args):
    runs = []
    for a in args:
        if os.path.isdir(os.path.join(a, LINUX)):
            runs.append(a)
        else:
            runs += sorted(os.path.join(a, x) for x in os.listdir(a)
                           if os.path.isdir(os.path.join(a, x, LINUX)))
    rows = [run_row(d) for d in runs]
    rows.sort(key=lambda r: r["start"])
    table(rows)
    for d in runs:
        p = os.path.join(d, LINUX, "perf-threads.txt")
        if os.path.exists(p):
            print(f"\n== perf by thread: {os.path.basename(d)}")
            print("".join(l for l in open(p) if l.strip() and not l.startswith("#"))[:1500])


if __name__ == "__main__":
    main(sys.argv[1:] or ["."])
