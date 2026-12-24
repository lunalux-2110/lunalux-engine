#!/usr/bin/env python3
"""TR-07: every table from a tr07-<stamp> folder.

    python3 scripts/tr07-analyze.py DIR      (or: bash scripts/tr07-jumbo-runs.sh --analyze DIR)

Reads what scripts/tr07-jumbo-runs.sh wrote: each run's meta.txt, and per
machine the sender's and receiver's run logs (JSON Lines), top once a
second, the interface's counters, the once-a-second samples and the
fixed-work probe. Phase 2 also reads r44-wall-loss.sh's own folder.

The probe on an M-series Mac is bimodal (the thread lands on a
performance or an efficiency core: ~46 or ~75 ms on the Air, idle), so a
window's probe figure is its minimum — the fastest core at the clock of
the moment — which is what a throttle moves.
"""
import collections
import datetime
import glob
import json
import os
import re
import statistics
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from lib_fleet import fleet

_F = fleet()
MAC_A, MAC_B, LINUX = _F["LUNALUX_MAC_A"], _F["LUNALUX_MAC_B"], _F["LUNALUX_LINUX"]

OUT = sys.argv[1].rstrip("/")
HERE = os.path.dirname(os.path.abspath(__file__))


# ---------------------------------------------------------------- readers
def jsonl(path):
    rows = []
    if not os.path.exists(path):
        return rows
    for line in open(path, errors="replace"):
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            rows.append(json.loads(line))
        except ValueError:
            pass
    return rows


def epoch(iso):
    return datetime.datetime.fromisoformat(iso.replace("Z", "+00:00")).timestamp()


def meta(rd):
    m, path = {}, f"{rd}/meta.txt"
    if os.path.exists(path):
        for line in open(path):
            k, _, v = line.strip().partition(" ")
            m.setdefault(k, v)
            if k == "disturbed_by_bench":
                m["disturbed_by_bench"] = m.get("disturbed_by_bench", "") + " " + v
    m["disturbed"] = os.path.exists(f"{rd}/.disturbed")
    return m


def top_samples(path):
    """[(epoch or None, {command: cpu%}, cpu_line)] — Mac `top -l` or Linux `top -b`."""
    out = []
    if not os.path.exists(path):
        return out
    cur, when, cpu = None, None, {}
    linux = False
    for line in open(path, errors="replace"):
        if line.startswith("Processes:") or line.startswith("top - "):
            if cur is not None:
                out.append((when, cur, cpu))
            cur, when, cpu = {}, None, {}
            linux = line.startswith("top - ")
            continue
        if cur is None:
            continue
        s = line.strip()
        if re.match(r"\d{4}/\d\d/\d\d \d\d:\d\d:\d\d$", s):
            when = datetime.datetime.strptime(s, "%Y/%m/%d %H:%M:%S").timestamp()
            continue
        if s.startswith("CPU usage:"):
            m = re.findall(r"([\d.]+)% (user|sys|idle)", s)
            cpu = {k: float(v) for v, k in m}
            continue
        if s.startswith("%Cpu(s):"):
            cpu = {k: float(v) for v, k in re.findall(r"([\d.]+) (us|sy|ni|id|wa|hi|si|st)", s)}
            continue
        f = s.split()
        if linux:
            if len(f) >= 12 and f[0].isdigit():
                try:
                    cur[f[11]] = cur.get(f[11], 0.0) + float(f[8])
                except ValueError:
                    pass
        elif len(f) >= 3 and f[0].isdigit():
            try:
                val = float(f[-1])
            except ValueError:
                continue
            name = " ".join(f[1:-1])
            cur[name] = cur.get(name, 0.0) + val
    if cur is not None:
        out.append((when, cur, cpu))
    return out[1:]  # a Mac's first sample reads every process at 0


def proc_cpu(samples, prefix):
    return [sum(v for k, v in s.items() if k.startswith(prefix)) for _, s, _ in samples]


def present_mean(samples, prefix):
    """Mean CPU % of a process over the samples it was present in, less
    its first (start-up) one."""
    xs = [sum(v for k, v in s.items() if k.startswith(prefix))
          for _, s, _ in samples if any(k.startswith(prefix) for k in s)]
    xs = xs[1:] if len(xs) > 2 else xs
    return statistics.mean(xs) if xs else None


def kernel_while(samples, prefix):
    """kernel_task (Mac) or system+softirq in cores (Linux, 16 threads), over
    the samples the process was present in."""
    xs = []
    for _, s, cpu in samples:
        if not any(k.startswith(prefix) for k in s):
            continue
        if "kernel_task" in s:
            xs.append(s["kernel_task"])
        elif "sy" in cpu:
            xs.append((cpu.get("sy", 0) + cpu.get("si", 0)) * 16)
    xs = xs[1:] if len(xs) > 2 else xs
    return statistics.mean(xs) if xs else None


def ifcount(path):
    """(ipkts, ibytes, opkts, obytes) from a Mac `netstat -ibn -I` or the
    Linux counters file."""
    if not os.path.exists(path):
        return None
    text = open(path).read()
    if "rx_packets" in text:
        c = dict(l.split() for l in text.splitlines() if len(l.split()) == 2)
        return tuple(int(c[k]) for k in ("rx_packets", "rx_bytes", "tx_packets", "tx_bytes"))
    lines = text.splitlines()
    if len(lines) < 2:
        return None
    f = lines[1].split()
    if ":" in f[3]:
        return int(f[4]), int(f[6]), int(f[7]), int(f[9])
    return int(f[3]), int(f[5]), int(f[6]), int(f[8])


def ifdelta(d):
    a, b = ifcount(f"{d}/ifstat-after.txt"), ifcount(f"{d}/ifstat-before.txt")
    return tuple(x - y for x, y in zip(a, b)) if a and b else None


def samples(d):
    rows = []
    path = f"{d}/samples.txt"
    if os.path.exists(path):
        for line in open(path):
            if line.startswith("#"):
                continue
            f = line.split()
            try:
                rows.append([float(x) if x != "-" else None for x in f])
            except ValueError:
                pass
    return rows


def probe(d, name="probe.txt"):
    rows = []
    path = f"{d}/{name}"
    if os.path.exists(path):
        for line in open(path):
            f = line.split()
            if len(f) == 3:
                rows.append((float(f[0]), float(f[2])))
    return rows


def fmt(x, spec=".1f", none="—"):
    return none if x is None else format(x, spec)


def table(headers, rows):
    rows = [[str(c) for c in r] for r in rows]
    w = [max(len(h), *(len(r[i]) for r in rows)) if rows else len(h) for i, h in enumerate(headers)]
    print("| " + " | ".join(h.ljust(w[i]) for i, h in enumerate(headers)) + " |")
    print("|" + "|".join("-" * (x + 2) for x in w) + "|")
    for r in rows:
        print("| " + " | ".join(c.ljust(w[i]) for i, c in enumerate(r)) + " |")
    print()


def ticks(path, kind):
    return [r for r in jsonl(path) if r.get("kind") == kind]


# ------------------------------------------------------------- the runs
def run_dirs(prefix):
    return sorted(d for d in glob.glob(f"{OUT}/{prefix}*-*") if os.path.isdir(d) and re.match(r"p[1-5]-", os.path.basename(d)))


def host_dirs(rd):
    return [d for d in sorted(glob.glob(f"{rd}/*")) if os.path.isdir(d)
            and os.path.basename(d) in (MAC_A, MAC_B, LINUX)]


print(f"# TR-07 analysis — {os.path.basename(OUT)}\n")
if os.path.exists(f"{OUT}/idle-probe.txt"):
    print(f"First idle probe reading on {MAC_A}: {open(f'{OUT}/idle-probe.txt').read().strip()} ms\n")

# ---------------------------------------------------------------- runs list
print("## Every run\n")
rows = []
for rd in run_dirs("p"):
    m = meta(rd)
    ms = m.get("measure_start", "").split(" ", 1)
    rows.append([os.path.basename(rd), ms[1] if len(ms) > 1 else "—",
                 m.get("end", "").split(" ")[-1] + " s" if "length_s" in m.get("end", "") else "—",
                 m.get(MAC_A, "").replace("battery_c ", "").split(" ")[0] + " °C",
                 re.search(r"probe_start_ms ([\d.]+)", " ".join(f"{k} {v}" for k, v in m.items()))
                 .group(1) if "probe_start_ms" in " ".join(f"{k} {v}" for k, v in m.items()) else "—",
                 "warm" if "warm yes" in m.get("cooled_s", "") else "",
                 m.get("quiet_wait_s", "").split(" ")[0] or "—",
                 m.get("foreign_builds", "—"),
                 ("DISTURBED" + (f" (bench:{m['disturbed_by_bench']})" if m.get("disturbed_by_bench") else ""))
                 if m["disturbed"] else "no",
                 m.get("sdp", "")])
table(["run", "started", "length", "battery at start", "probe at start (ms)", "warm?",
       "waited for quiet (s)", "builds seen", "disturbed", "SDP"], rows)


# ---------------------------------------------------------------- phase 1
def sender_summary(path):
    t = ticks(path, "sender_tick")
    if len(t) < 3:
        return None
    a, b = t[1], t[-1]  # from the second tick: the first is start-up
    dt = (b["elapsed_ms"] - a["elapsed_ms"]) / 1000
    pk = b["tx"]["packets"] - a["tx"]["packets"]
    q = b["packets_queued"] - a["packets_queued"]
    return {
        "pps": pk / dt,
        "bytes_per_pkt": (b["payload_bytes"] - a["payload_bytes"]) / max(q, 1),
        "late": b["tx"]["packets_late"],
        "late_frac": b["tx"]["packets_late"] / max(b["tx"]["packets"], 1),
        "missed": b["pacer"]["missed_boundaries"],
        "emit_max_us": b["pacer"]["emit_ns_max"] / 1000,
        "emit_cores": (b["pacer"]["emit_ns_total"] - a["pacer"]["emit_ns_total"]) / (dt * 1e9),
        "calls_ps": (b["pacer"]["send_calls"] - a["pacer"]["send_calls"]) / dt,
        "per_call": pk / max(b["pacer"]["send_calls"] - a["pacer"]["send_calls"], 1),
        "drops": b["tx"]["drops_send_error"] + b["tx"]["drops_send_blocked"] + b["tx"]["pool_exhausted"],
        "packets": b["tx"]["packets"],
        "slots_skipped": b.get("slots_skipped", 0),
    }


def receiver_summary(path):
    t = ticks(path, "receiver_tick")
    if not t:
        return None
    b = t[-1]
    placed, lost = b["packets_placed"], b["packets_lost"]
    frames = b["frames_completed"] + b["frames_damaged"]
    ppf = (placed + lost) / max(frames, 1)
    dmg = b["frames_damaged"]
    lpd = lost / dmg if dmg else None
    return {
        "placed": placed, "lost": lost, "events": b["loss_events"],
        "frames": frames, "damaged": dmg,
        "damaged_edges": b["frames_damaged_at_join"] + b["frames_damaged_at_teardown"],
        "ppf": ppf, "lost_per_damaged": lpd,
        "frac_of_frame": (lpd / ppf) if lpd is not None else None,
        "bytes_per_pkt": b["rx"]["bytes"] / max(b["rx"]["packets"], 1),
        "truncated": b["rx"]["truncated"], "kernel_drops": b["rx"]["drops_bpf_kernel"],
        "pool": b["rx"]["drops_pool_exhausted"] + b["rx"]["drops_queue_full"],
        "rx_packets": b["rx"]["packets"],
    }


def path_note(d, name):
    path = f"{d}/{name}"
    if os.path.exists(path):
        for line in open(path, errors="replace"):
            if "receive path:" in line and ("snaplen" in line or "socket" in line.lower()):
                return line.strip().split("receive path: ", 1)[-1]
            if "receive path:" in line:
                last = line.strip().split("receive path: ", 1)[-1]
        return locals().get("last")
    return None


p1 = run_dirs("p1")
if p1:
    print("## Phase 1 — what a sender saves\n")
    s_rows, r_rows, paths = [], [], []
    for rd in p1:
        m = meta(rd)
        name = os.path.basename(rd)[3:]
        hd = host_dirs(rd)
        tx_d = next((d for d in hd if os.path.exists(f"{d}/tx-tx.jsonl")), None)
        rx_d = next((d for d in hd if os.path.exists(f"{d}/rx-rx.jsonl")), None)
        s = sender_summary(f"{tx_d}/tx-tx.jsonl") if tx_d else None
        r = receiver_summary(f"{rx_d}/rx-rx.jsonl") if rx_d else None
        dist = " (disturbed)" if m["disturbed"] else ""
        if s:
            tops = top_samples(f"{tx_d}/top.txt")
            cpu = present_mean(tops, "lunalux-pat")
            kern = kernel_while(tops, "lunalux-pat")
            pr = [ms for _, ms in probe(tx_d)]
            s_rows.append([name + dist, f"{s['pps'] / 1000:,.1f} k", f"{s['bytes_per_pkt']:,.0f}",
                           fmt(cpu, ".0f") + " %", fmt(s["emit_cores"] * 100, ".0f") + " %",
                           fmt(100 * s["emit_cores"] / (cpu / 100), ".0f") + " %" if cpu else "—",
                           fmt(kern, ".0f") + " %", f"{s['per_call']:.0f}",
                           f"{s['late']:,} ({100 * s['late_frac']:.2f} %)", f"{s['missed']:,}",
                           f"{s['emit_max_us']:,.0f}", s["drops"],
                           f"{min(pr):.0f}" if pr else "—"])
        else:
            s_rows.append([name + dist] + ["no sender record"] + [""] * 11)
        if r:
            tops = top_samples(f"{rx_d}/top.txt")
            cpu = present_mean(tops, "lunalux-pro")
            kern = kernel_while(tops, "lunalux-pro")
            ifd = ifdelta(rx_d)
            sent = r["placed"] + r["lost"]
            never = None
            if ifd and "loopback" not in name:
                never = max(sent - ifd[0], 0)
            r_rows.append([name + dist, f"{r['rx_packets']:,}", f"{r['bytes_per_pkt']:,.0f}",
                           f"{r['lost']:,} ({100 * r['lost'] / max(sent, 1):.3f} %)", r["events"],
                           f"{r['damaged']} of {r['frames']}", fmt(r["lost_per_damaged"], ".1f"),
                           fmt(None if r["frac_of_frame"] is None else 100 * r["frac_of_frame"], ".2f") + " %"
                           if r["frac_of_frame"] is not None else "—",
                           r["truncated"], r["kernel_drops"], r["pool"],
                           fmt(cpu, ".0f") + " %", fmt(kern, ".0f") + " %",
                           "—" if never is None else f"{never:,}"])
            paths.append(f"{name}: {path_note(rx_d, 'rx-rx.err') or '?'}")
        else:
            r_rows.append([name + dist, "NO RECEIVER RECORD"] + [""] * 12)
    print("### The sender\n")
    table(["run", "packets/s", "bytes/pkt", "sender CPU", "send call (emit)", "emit share of CPU",
           "kernel on sender", "pkts/syscall", "late", "missed bnd", "emit max µs", "send drops",
           "probe min ms"], s_rows)
    print("CPU is % of one core, from top once a second; on the Linux box 'kernel' is system + softirq "
          "across 16 threads, in % of one core. 'send call (emit)' is the pacer's own time in its "
          "send calls (emit_ns_total / elapsed).\n")
    print("### The receiver\n")
    table(["run", "rx packets", "bytes/pkt", "lost", "loss events", "damaged frames",
           "pkts lost per damaged frame", "of the frame", "truncated", "tap drops", "pool/queue drops",
           "receiver CPU", "kernel on receiver", "never reached iface"], r_rows)
    print("Receive paths:")
    for p in paths:
        print(f"- {p}")
    print()

# ---------------------------------------------------------------- phase 2
# TR-09's phase 4 is phase 2's wall, 30 minutes long: the same tables.
p2 = run_dirs("p2") + run_dirs("p4")
if p2:
    print("## The wall on Mac A, fed by jumbo (TR-07 phase 2; TR-09 phase 4, runs F and G)\n")
    for rd in p2:
        m = meta(rd)
        name = os.path.basename(rd)
        print(f"### {name}{' — DISTURBED' if m['disturbed'] else ''}\n")
        wall = f"{rd}/wall"
        if not os.path.exists(f"{wall}/wall.txt"):
            print("no wall record\n")
            continue
        r44 = subprocess.run(["bash", f"{HERE}/r44-wall-loss.sh", "--analyze", wall],
                             capture_output=True, text=True)
        print("```")
        print(r44.stdout.strip())
        print("```\n")
        start = None
        for line in open(f"{wall}/machine.txt"):
            if line.startswith("wall_start_unix "):
                start = int(line.split()[1])
        # Per 30 s: every tile's loss, packets that never reached en5,
        # kernel_task, the wall's CPU, the probe (min), the battery.
        tk = ticks(f"{wall}/wall.jsonl", "receiver_tick")
        # en5's own count, interpolated at each wall tick's time, so a
        # bucket's "sent" and "seen" cover exactly the same span.
        smp = [r for r in samples(f"{rd}/{MAC_A}") if r[2] is not None]

        def en5_at(t):
            if not smp or t < smp[0][0] - 2 or t > smp[-1][0] + 2:
                return None
            t = min(max(t, smp[0][0]), smp[-1][0])
            for a, b in zip(smp, smp[1:]):
                if a[0] <= t <= b[0]:
                    return a[2] + (b[2] - a[2]) * (t - a[0]) / max(b[0] - a[0], 1e-9)
            return None

        per = collections.defaultdict(lambda: [0, 0, 0, True])  # lost, sent, seen, seen-known
        persec = collections.defaultdict(lambda: [0, 0])
        prev, prev_t = {}, {}
        for r in tk:
            cur = (r["packets_lost"], r["packets_placed"] + r.get("packets_skipped_rate", 0) + r["packets_lost"])
            t_abs = epoch(r["at"])
            if r["name"] not in prev:  # the first tick is the baseline
                prev[r["name"]], prev_t[r["name"]] = cur, t_abs
                continue
            p, pt = prev[r["name"]], prev_t[r["name"]]
            prev[r["name"]], prev_t[r["name"]] = cur, t_abs
            t = t_abs - start
            acc = per[int(t // 30)]
            acc[0] += cur[0] - p[0]
            acc[1] += cur[1] - p[1]
            sec = persec[int(t)]
            sec[0] += cur[0] - p[0]
            sec[1] += cur[1] - p[1]
        # "seen": en5 over the span of each bucket's ticks, once per bucket.
        times = sorted({epoch(r["at"]) for r in tk})
        by_bucket = collections.defaultdict(list)
        for t in times:
            by_bucket[int((t - start) // 30)].append(t)
        last_t = times[0] if times else None
        for k in sorted(by_bucket):
            t_end = by_bucket[k][-1]
            a, b = en5_at(last_t), en5_at(t_end)
            if a is None or b is None:
                per[k][3] = False
            else:
                per[k][2] = b - a
            last_t = t_end
        tops = top_samples(f"{wall}/top.txt")
        kt = collections.defaultdict(list)
        wc = collections.defaultdict(list)
        for when, s, _ in tops:
            if when is None:
                continue
            k = int((when - start) // 30)
            kt[k].append(s.get("kernel_task", 0))
            wc[k].append(sum(v for n, v in s.items() if n.startswith("lunalux-multi")))
        pr = collections.defaultdict(list)
        cp = f"{wall}/clock-probe.txt"
        if os.path.exists(cp):  # r44's own probe: seconds since its start
            for line in open(cp):
                f = line.split()
                if len(f) == 2:
                    pr[int(float(f[0]) // 30)].append(float(f[1]))
        util = collections.defaultdict(list)
        if os.path.exists(f"{wall}/utilization.jsonl"):
            for line in open(f"{wall}/utilization.jsonl"):
                try:
                    u = json.loads(line)
                except ValueError:
                    continue
                g = (u.get("gpus") or [{}])[0].get("fraction")
                if g is not None:
                    util[int((u["at_unix_ms"] / 1000 - start) // 30)].append(g)
        temp = collections.defaultdict(list)
        for row in samples(f"{rd}/{MAC_A}"):
            if len(row) > 6 and row[6] is not None:
                temp[int((row[0] - start) // 30)].append(row[6])
        rows = []
        for k in sorted(per):
            if k < 0:
                continue
            lost, sent, seen, known = per[k]
            # en5 is sampled once a second on whole-second clocks and the
            # tiles' ticks land between, so a bucket can be off by a
            # second's traffic either way (measured: up to ~1 % on clean
            # runs whose totals say 0). Under 2 % of what was sent reads as
            # none; the run's own total (r44's line above) is exact.
            never = (int(max(sent - seen, 0)) if sent - seen > 0.02 * sent else 0) if known else None
            mean = lambda xs: statistics.mean(xs) if xs else None
            rows.append([f"{k * 30}s", f"{100 * lost / max(sent, 1):.2f} %",
                         "—" if never is None else f"{never:,}",
                         fmt(mean(kt.get(k)), ".0f") + " %", fmt(mean(wc.get(k)), ".0f") + " %",
                         fmt(None if not util.get(k) else 100 * mean(util[k]), ".0f") + " %",
                         fmt(min(pr[k]) if pr.get(k) else None, ".0f"),
                         fmt(mean(temp.get(k)), ".1f")])
        table(["30 s from", "loss, all tiles", "never reached en5", "kernel_task", "wall CPU", "GPU",
               "probe min ms (r44's)", "battery °C"], rows)
        onset = None
        secs = sorted(s for s in persec if s >= 0)
        for s in secs:
            win = [persec[x] for x in range(s, s + 30) if x in persec]
            lost, sent = sum(w[0] for w in win), sum(w[1] for w in win)
            if sent and lost / sent > 0.01:
                onset = s
                break
        print(f"Loss begins (first second whose next 30 s lose over 1 %): "
              f"{'never' if onset is None else f'{onset} s'}")
        rss = [l.split() for l in open(f"{rd}/{MAC_A}/wall-rss.txt")] if os.path.exists(
            f"{rd}/{MAC_A}/wall-rss.txt") else []
        rss = [int(x[1]) for x in rss if len(x) == 2]
        if rss:
            print(f"Wall resident memory: max {max(rss) / 1024:,.0f} MiB")
        # TR-09: what reached a far receiver of the wall's 4K output.
        far = f"{rd}/far-end/rx-far.out"
        if os.path.exists(far):
            # One JSON line a second, cumulative; the last is the run's.
            coded = []
            for line in open(far, errors="replace"):
                if line.startswith("{"):
                    try:
                        d = json.loads(line)
                    except ValueError:
                        continue
                    if isinstance(d.get("coded"), dict):
                        coded.append((d.get("elapsed_ms", 0) / 1000, d["coded"], d["coded"].get("decode") or d.get("decode") or {}))
            if coded:
                t, c, dec = coded[-1]
                first = next((tt for tt, cc, _ in coded if cc.get("packets_lost", 0) or cc.get("units_lost", 0)), None)
                print(f"Far end ({LINUX}, the wall's 4K output, {t:.0f} s): "
                      f"{c['frames_delivered']:,} frames delivered ({c['frames_delivered'] / max(t, 1):.1f}/s), "
                      f"{c['frames_damaged']} damaged, packets lost {c['packets_lost']:,} of "
                      f"{c['packets_placed'] + c['packets_lost']:,}, units lost {c['units_lost']:,}, "
                      f"refused {c['units_refused']}, dropped (decode {c['frames_dropped_decode']}, "
                      f"decoder behind {c['frames_dropped_decoder_behind']}, no buffer "
                      f"{c['frames_dropped_no_buffer']}); decode mean "
                      f"{dec.get('mean_ns', 0) / 1e6:.1f} ms; first loss "
                      f"{'never' if first is None else f'at {first:.0f} s'}")
            else:
                print("Far end (the Linux box, the wall's 4K output): no record")
            err = f"{rd}/far-end/rx-far.err"
            if os.path.exists(err):
                tail = [l.strip() for l in open(err, errors="replace") if l.strip()][-3:]
                if tail:
                    print("Far end, last words: " + " | ".join(t[:200] for t in tail))
        for h in (LINUX, MAC_B):
            for f in sorted(glob.glob(f"{rd}/{h}/tx-*.jsonl")):
                s = sender_summary(f)
                if s:
                    print(f"Sender {h} {os.path.basename(f)[3:-6]}: {s['pps'] / 1000:,.1f} kpps, "
                          f"{s['bytes_per_pkt']:,.0f} B/pkt, late {s['late']:,}, send drops {s['drops']}")
        print()

# ---------------------------------------------------------------- phase 3
def per_minute(tk, uptime_key):
    """Per-minute rows from sender ticks: late, missed, emit cores, turns/µs."""
    rows, by = [], collections.OrderedDict()
    for r in tk:
        by.setdefault(int(r[uptime_key] / 60000), r)  # the first tick of each minute
    keys = list(by)
    # The run's last tick closes the last, partial minute.
    if tk and tk[-1] is not by[keys[-1]] and tk[-1][uptime_key] - by[keys[-1]][uptime_key] >= 10000:
        by["last"] = tk[-1]
        keys.append("last")
    for a, b in zip(keys, keys[1:]):
        ra, rb = by[a], by[b]
        dt = (rb[uptime_key] - ra[uptime_key]) / 1000
        pk = rb["tx"]["packets"] - ra["tx"]["packets"]
        late = rb["tx"]["packets_late"] - ra["tx"]["packets_late"]
        sp_i = rb["pacer"]["spin_iterations"] - ra["pacer"]["spin_iterations"]
        sp_n = rb["pacer"]["spin_ns"] - ra["pacer"]["spin_ns"]
        rows.append({
            "min": a, "late": late, "late_frac": late / max(pk, 1),
            "missed": rb["pacer"]["missed_boundaries"] - ra["pacer"]["missed_boundaries"],
            "emit": (rb["pacer"]["emit_ns_total"] - ra["pacer"]["emit_ns_total"]) / (dt * 1e9),
            "turns": 1000 * sp_i / sp_n if sp_n else None,
            "pps": pk / dt,
        })
    return rows


def onset(rows, frac=0.0):
    return next((r["min"] for r in rows if r["late"] > 0 and r["late_frac"] > frac), None)


# TR-09's phase 5 is phase 3 with prawnstar also receiving: the same tables.
p3 = run_dirs("p3") + run_dirs("p5")
soak = os.path.join(HERE, "..", "fixtures", "validation", "2026-09-03-p-06-98min-soak", "pattern.jsonl")
if not os.path.exists(soak):
    soak = os.path.join(os.path.dirname(OUT), "2026-09-03-p-06-98min-soak", "pattern.jsonl")
if p3:
    print("## Does the throttle move (TR-07 phase 3; TR-09 phase 5, runs H and I: also receiving two)\n")
    summary = []
    for rd in p3:
        m = meta(rd)
        name = os.path.basename(rd)
        d = f"{rd}/{MAC_A}"
        tk = ticks(f"{d}/tx-tx.jsonl", "sender_tick")
        rows = per_minute(tk, "elapsed_ms")
        start = epoch(tk[0]["at"]) - tk[0]["elapsed_ms"] / 1000 if tk else 0
        pr = collections.defaultdict(list)
        for when, ms in probe(d):
            pr[int((when - start) // 60)].append(ms)
        temp = collections.defaultdict(list)
        for row in samples(d):
            if len(row) > 6 and row[6] is not None:
                temp[int((row[0] - start) // 60)].append(row[6])
        tops = top_samples(f"{d}/top.txt")
        cpu = collections.defaultdict(list)
        kt = collections.defaultdict(list)
        for when, s, _ in tops:
            if when is None:
                continue
            k = int((when - start) // 60)
            cpu[k].append(sum(v for n, v in s.items() if n.startswith("lunalux-pat")))
            kt[k].append(s.get("kernel_task", 0))
        rx = ticks(f"{rd}/{MAC_B}/rx-rx.jsonl", "receiver_tick")
        rxm = collections.OrderedDict()
        for r in rx:
            rxm.setdefault(int((epoch(r["at"]) - start) // 60), r)
        print(f"### {name}{' — DISTURBED' if m['disturbed'] else ''}\n")
        out = []
        for r in rows:
            k = r["min"]
            a, b = rxm.get(k), rxm.get(k + 1)
            lost = (b["packets_lost"] - a["packets_lost"]) if a and b else None
            dmg = (b["frames_damaged"] - a["frames_damaged"]) if a and b else None
            out.append([k, f"{r['pps'] / 1000:,.1f} k", f"{r['late']:,}", f"{r['missed']:,}",
                        f"{100 * r['emit']:.0f} %",
                        fmt(statistics.mean(cpu[k]) if cpu.get(k) else None, ".0f") + " %",
                        fmt(statistics.mean(kt[k]) if kt.get(k) else None, ".0f") + " %",
                        fmt(r["turns"], ".1f"), fmt(min(pr[k]) if pr.get(k) else None, ".0f"),
                        fmt(statistics.mean(temp[k]) if temp.get(k) else None, ".1f"),
                        "—" if lost is None else f"{lost:,}", "—" if dmg is None else dmg])
        table(["min", "packets/s", "late", "missed bnd", "send call", "sender CPU", "kernel_task",
               "turns/µs", "probe min ms", "battery °C", "lost at Mac B", "damaged"], out)
        o, o1 = onset(rows), onset(rows, 0.001)
        rsum = receiver_summary(f"{rd}/{MAC_B}/rx-rx.jsonl")
        total_late = tk[-1]["tx"]["packets_late"] if tk else 0
        total = tk[-1]["tx"]["packets"] if tk else 0
        print(f"Lateness begins: first late packet in minute {o if o is not None else 'never'}; "
              f"first minute over 0.1 % late: {o1 if o1 is not None else 'never'}. "
              f"Late over the run: {total_late:,} of {total:,} ({100 * total_late / max(total, 1):.3f} %).")
        if rsum:
            print(f"{MAC_B} received: lost {rsum['lost']:,}, damaged {rsum['damaged']} of {rsum['frames']} "
                  f"frames, {fmt(rsum['lost_per_damaged'], '.1f')} packets lost per damaged frame "
                  f"({fmt(None if rsum['frac_of_frame'] is None else 100 * rsum['frac_of_frame'], '.2f')} % of it)")
        # TR-09: the viewer's own counters, from its closing lines.
        vout = f"{rd}/{MAC_A}/viewer.err"
        if os.path.exists(vout):
            vl = [l.strip() for l in open(vout, errors="replace")
                  if "frames ok" in l or "display" in l]
            for l in vl:
                print(f"{MAC_A}'s viewer: {l.replace('viewer-dev: ', '')[:300]}")
        t0 = rows[0]["turns"] if rows else None
        tl = [r["turns"] for r in rows[-5:] if r["turns"]]
        if t0 and tl:
            print(f"Clock (pacer turns/µs): {t0:.1f} in minute 0, {statistics.mean(tl):.1f} over the last 5 "
                  f"({100 * (statistics.mean(tl) / t0 - 1):+.0f} %)")
        print()
        summary.append((name, o, o1, total_late, total, rows))
    if os.path.exists(soak):
        tk = ticks(soak, "sender_tick")
        rows = [r for r in per_minute(tk, "uptime_ms") if r["min"] < 30]
        print("### The P-06 soak, first 30 minutes (2026-09-03; the same moving 1080p60 sender, "
              "at 1208, while Mac A also received and displayed two 1080p60 streams)\n")
        table(["min", "packets/s", "late", "missed bnd", "send call", "turns/µs"],
              [[r["min"], f"{r['pps'] / 1000:,.1f} k", f"{r['late']:,}", f"{r['missed']:,}",
                f"{100 * r['emit']:.0f} %", fmt(r["turns"], ".1f")] for r in rows])
        o, o1 = onset(rows), onset(rows, 0.001)
        late = sum(r["late"] for r in rows)
        print(f"Soak: first late packet in minute {o}; first minute over 0.1 %: {o1}; "
              f"late in 30 minutes {late:,}.\n")
    if summary:
        print("### The runs against each other\n")
        table(["run", "first late (min)", "first >0.1 % (min)", "late over the run", "mean send call",
               "turns/µs min 0 → last 5"],
              [[n, "never" if o is None else o, "never" if o1 is None else o1,
                f"{tl:,} ({100 * tl / max(t, 1):.3f} %)",
                f"{100 * statistics.mean(r['emit'] for r in rows):.0f} %" if rows else "—",
                (f"{rows[0]['turns']:.1f} → {statistics.mean(r['turns'] for r in rows[-5:] if r['turns']):.1f}"
                 if rows and rows[0]["turns"] else "—")]
               for n, o, o1, tl, t, rows in summary])
