"""LX-17: LX-16's run driver (lx16-20261002/lx16-run.py), plus --ring N:
ens6's receive ring set to N descriptors for the run, inside the gate
lock, and put back to what it was after (in `finally`, also on a failed
run). `ethtool -G` resets the ixgbe link: the run waits for the carrier
and then SETTLE seconds before it starts. The pinning survives it
(checked, and recorded per run). MemAvailable is read before and after
the change: what the deeper ring holds.

LX-16's docstring follows.

LX-16: raw 1080p60 tiles on the-brain's wall, with each reader's CPU and
each flow's softirq CPU.

    python3 lx16-run.py one-sdi1|four OUTDIR [--bin PATH] [--env K=V ...]
                        [--taskset CPUS] [--no-perf]

  one-sdi1  converter A's SDI 1 on all four tiles of a 2x2.
  four      converter A's SDI 1-3 (LX-11's ~/lunalux/scratch/lx11/conv-a-sdi*.sdp)
            and a gradient the-brain sends to itself over the multicast loop
            (MV-29's a4: a fourth external 1080p60 would not fit the 10G link).

MV-29's driver (fixtures/validation/mv29-20261001/mv29-run.py), plus:
  - the-brain's gate lock is held for the whole run (other sessions' gates and
    runs queue behind it) and released after;
  - each RX queue's packets over the run, and the CPU its IRQ is on: where
    each flow's receive softirq ran;
  - `getcap` on the wall binary (a gate copy needs cap_sys_nice granted);
  - the own pattern's `tx ... drops` (the source's own loss, MV-29);
  - the wall's own lines, which (after LX-16) name each reader's CPUs and its
    flow's softirq CPU.
The wall runs 34 s; the whole run is under 45 s of stream.
"""
import json, os, subprocess, sys, time, urllib.request

KIND, OUT = sys.argv[1], sys.argv[2]
BIN = "~/.local/bin/lunalux-multiview"
ENV = []
TASKSET = ""
PERF = True
PERF_STAT = False
SIDE = ""
RING = 0
SETTLE = 10
args = sys.argv[3:]
while args:
    if args[0] == "--bin":
        BIN = args[1]; args = args[2:]
    elif args[0] == "--env":
        ENV.append(args[1]); args = args[2:]
    elif args[0] == "--taskset":
        TASKSET = args[1]; args = args[2:]
    elif args[0] == "--ring":
        RING = int(args[1]); args = args[2:]
    elif args[0] == "--side-pattern":
        SIDE = args[1]; args = args[2:]
    elif args[0] == "--perf-stat":
        PERF_STAT = True; args = args[1:]
    elif args[0] == "--no-perf":
        PERF = False; args = args[1:]
    else:
        sys.exit(f"unknown option {args[0]}")
os.makedirs(OUT, exist_ok=True)

HOST = "the-brain"
NODE = "http://10.0.0.155:7811"
NIC = "ens6"
REMOTE_OUT = "~/lunalux/scratch/lx17/run"
WALL = (" ".join(ENV) + " " + (f"taskset -c {TASKSET} " if TASKSET else "")
        + f"{BIN} --layout 2x2 --headless --duration 34").strip()
LABEL = os.path.basename(OUT.rstrip("/"))


def ssh(cmd, **kw):
    return subprocess.run(["ssh", HOST, cmd], capture_output=True, text=True, **kw)


def get(url):
    with urllib.request.urlopen(url, timeout=5) as r:
        return json.loads(r.read())


def patch(url, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method="PATCH",
                                 headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        return r.status, json.loads(r.read() or b"{}")


def counters():
    """Every layer's loss counters (LX-13), and each RX queue's packets."""
    out = ssh(f"nstat -az UdpRcvbufErrors UdpInDatagrams UdpInErrors IpInDiscards IpInReceives; "
              f"ethtool -S {NIC} | grep -E 'rx_missed_errors|rx_no_dma_resources|rx_no_buffer_count|"
              f"fifo_errors|rx_packets:|rx_queue_[0-9]+_packets'; "
              "echo SOFTNET; cat /proc/net/softnet_stat; echo STAT; grep -E '^cpu[0-9]' /proc/stat").stdout
    out, softnet = out.split("SOFTNET")
    softnet, stat = softnet.split("STAT")
    rows = [l.split() for l in softnet.strip().splitlines()]
    c = {"softnet_dropped": sum(int(r[1], 16) for r in rows),
         "softnet_squeezed": sum(int(r[2], 16) for r in rows)}
    for line in stat.strip().splitlines():
        p = line.split()
        c["softirq_ticks_" + p[0][3:]] = int(p[7])
    c["clock"] = time.time()
    for line in out.splitlines():
        parts = line.replace(":", " ").split()
        if len(parts) >= 2 and parts[1].isdigit():
            c[parts[0]] = int(parts[1])
    return c


def irq_cpus():
    """RX queue -> the CPU its IRQ is delivered to (effective affinity)."""
    out = ssh(f"for l in $(grep -E '{NIC}-TxRx-[0-9]+' /proc/interrupts | awk '{{print $1 $NF}}'); do "
              f"irq=${{l%%:*}}; q=${{l##*-}}; echo $q $(cat /proc/irq/$irq/effective_affinity_list)"
              f" $(cat /proc/irq/$irq/smp_affinity_list); done").stdout
    return {int(p[0]): (p[1], p[2]) for p in (l.split() for l in out.splitlines()) if len(p) == 3}


# The machine's gate lock, held in an ssh session for the run, so a gate or
# another session's measurement queues behind this one rather than spoiling it.
hold = subprocess.Popen(
    ["ssh", HOST, "flock -w 1800 /tmp/lunalux-gate.lock sh -c "
     f"'echo \"LX-17 run {LABEL} (lx17-run.py) since $(date +%H:%M:%S)\" > /tmp/lunalux-gate.lock.info; "
     "echo held; exec sleep 160.16'"],
    stdout=subprocess.PIPE, text=True)
waited = time.time()
print("waiting for the-brain's gate lock ...", flush=True)
if hold.stdout.readline().strip() != "held":
    sys.exit("could not take the-brain's gate lock")
print(f"lock held after {time.time() - waited:.0f} s", flush=True)


def ring_now():
    out = ssh(f"sudo -n ethtool -g {NIC}").stdout.split("Current hardware settings:")[-1]
    return int(next(l.split()[1] for l in out.splitlines() if l.startswith("RX:")))


def set_ring(n):
    """Set ens6's RX ring and wait for the link to come back."""
    ssh(f"sudo -n ethtool -G {NIC} rx {n}; for i in $(seq 150); do "
        f"[ \"$(cat /sys/class/net/{NIC}/carrier 2>/dev/null)\" = 1 ] && break; sleep 0.2; done")


def mem_available():
    return int(ssh("awk '/MemAvailable/ {print $2}' /proc/meminfo").stdout.strip() or 0)


old_ring = None


def release():
    if old_ring is not None and RING and ring_now() != old_ring:
        set_ring(old_ring)
        print(f"ring put back to {ring_now()}", flush=True)
    hold.kill()
    ssh("pkill -u $(id -u) -f '^sleep 160.16$' || true")


try:
    # A clean start: no wall or LX-16 pattern left from an earlier run, and
    # nothing building on the box while it measures.
    ssh(f"mkdir -p {REMOTE_OUT} && rm -f {REMOTE_OUT}/*; pkill -x lunalux-multivi; pkill -f '[l]abel LX-17'")
    ring_meta = {}
    if RING:
        old_ring = ring_now()
        mem_before = mem_available()
        set_ring(RING)
        time.sleep(SETTLE)
        ring_meta = {"ring_before": old_ring, "ring": ring_now(),
                     "mem_available_kib_change": mem_available() - mem_before}
        print(f"ring {old_ring} -> {ring_meta['ring']}, MemAvailable "
              f"{ring_meta['mem_available_kib_change'] / 1024:+.0f} MiB", flush=True)
    meta = {
        **ring_meta,
        "builds": ssh("pgrep -a 'cargo|rustc' || true").stdout.strip(),
        "getcap": ssh(f"getcap {BIN}").stdout.strip() or "(no capabilities)",
        "wall": WALL,
        "load": ssh("uptime; ps -eo pcpu,comm --sort=-pcpu | head -6").stdout,
        "irq": {str(q): v for q, v in irq_cpus().items()},
        "rss": ssh(f"sudo -n ethtool -x {NIC} | sed -n 3,4p").stdout,
        "rps": ssh(f"cat /sys/class/net/{NIC}/queues/rx-0/rps_cpus; "
                   "sysctl -n net.core.rps_sock_flow_entries").stdout.split(),
    }
    if meta["builds"]:
        print(f"WARNING: building on {HOST} during the run:\n{meta['builds']}")
    time.sleep(1)

    sources = []
    if KIND == "one-sdi1":
        sources = [ssh("cat ~/lunalux/scratch/lx11/conv-a-sdi1.sdp").stdout] * 4
    elif KIND == "four":
        for n in (1, 2, 3):
            sources.append(ssh(f"cat ~/lunalux/scratch/lx11/conv-a-sdi{n}.sdp").stdout)
        ssh(f"nohup ~/.local/bin/lunalux-pattern gradient --size 1920x1080 --rate 60 --moving "
            f"--dest 239.21.30.38:5038 --sdp-out {REMOTE_OUT}/own.sdp --duration 44 --no-nmos "
            f"--label LX-17 --interval 5 > {REMOTE_OUT}/own-pattern.txt 2>&1 &")
        started = time.time()
        own = ""
        while not own and time.time() - started < 10:
            time.sleep(0.3)
            own = ssh(f"cat {REMOTE_OUT}/own.sdp 2>/dev/null").stdout
        sources.append(own)
    else:
        sys.exit("one-sdi1|four")
    for i, s in enumerate(sources):
        open(f"{OUT}/tile{i + 1}.sdp", "w").write(s)

    # A sender on the box beside the wall, not routed to it: what a pattern
    # row or another session's pattern is (LX-16, runs o1, o7).
    if SIDE:
        ssh(f"nohup {' '.join(ENV)} {SIDE} gradient --size 1920x1080 --rate 60 --moving "
            f"--dest 239.21.30.48:5048 --duration 44 --no-nmos --label LX-17 --interval 5 "
            f"> {REMOTE_OUT}/side-pattern.txt 2>&1 &")
        time.sleep(2)
    before = counters()
    started = time.time()
    wall = subprocess.Popen(["ssh", HOST, WALL], stdout=open(f"{OUT}/wall.txt", "w"),
                            stderr=subprocess.STDOUT)

    tiles = []
    deadline = time.time() + 15
    while time.time() < deadline:
        try:
            receivers = get(f"{NODE}/x-nmos/node/v1.3/receivers")
            tiles = [r for r in receivers if r.get("format") == "urn:x-nmos:format:video"
                     and "Multiview" in json.dumps(r)]
            if len(tiles) >= 4:
                break
        except Exception:
            pass
        time.sleep(0.5)
    tiles.sort(key=lambda t: t["label"])
    devices = {d["id"]: d for d in get(f"{NODE}/x-nmos/node/v1.3/devices")}
    for i, tile in enumerate(tiles[:4]):
        controls = devices[tile["device_id"]]["controls"]
        conn = next(c["href"] for c in controls if "sr-ctrl" in c["type"]).rstrip("/")
        status, _ = patch(f"{conn}/single/receivers/{tile['id']}/staged", {
            "sender_id": None, "master_enable": True,
            "activation": {"mode": "activate_immediate"},
            "transport_file": {"type": "application/sdp", "data": sources[i]}})
        print(f"  PATCH {tile['label']}: {status}")

    pid = (ssh("pgrep -n -x lunalux-multivi").stdout.split() or [""])[0]
    # Once a second: each UDP socket's drops, NET_RX per CPU, and the CPU each
    # thread last ran on.
    ssh(f"""nohup bash -c 'for i in $(seq 30); do
  echo "t $(date +%s.%N)"
  awk "NR > 1 && \\$NF > 0 {{ print \\"udp\\", \\$2, \\$NF }}" /proc/net/udp
  grep NET_RX /proc/softirqs
  for t in /proc/{pid}/task/*; do echo "cpu $(basename $t) $(cat $t/comm | tr " " _) $(cut -d" " -f39 $t/stat) $(grep Cpus_allowed_list $t/status | cut -f2)"; done
  sleep 1; done' > {REMOTE_OUT}/samples.txt 2>&1 &""")
    time.sleep(6)
    SAMPLE = 15
    ssh(f"""
pid={pid}
snap() {{ date +%s.%N; for t in /proc/$pid/task/*; do echo "$(basename $t) $(cat $t/comm | tr ' ' _) $(awk '{{print $14+$15}}' $t/stat)"; done; }}
snap > {REMOTE_OUT}/cpu-before.txt
{('sudo -n perf stat -e syscalls:sys_enter_recvmmsg,syscalls:sys_enter_poll -p $pid -- sleep ' + str(SAMPLE) + ' 2> ' + REMOTE_OUT + '/perf-stat.txt') if PERF_STAT else ('sudo -n perf record -F 1999 -p $pid -o ' + REMOTE_OUT + '/perf.data -- sleep ' + str(SAMPLE) + ' 2> ' + REMOTE_OUT + '/perf-record.txt' if PERF else 'sleep ' + str(SAMPLE))}
snap > {REMOTE_OUT}/cpu-after.txt
""")
    wall.wait(timeout=60)
    after = counters()
    elapsed = time.time() - started

    hz = int(ssh("getconf CLK_TCK").stdout.strip() or 100)

    def cpu(name):
        lines = ssh(f"cat {REMOTE_OUT}/{name}").stdout.splitlines()
        return float(lines[0]), {l.split()[0]: (l.split()[1], int(l.split()[2])) for l in lines[1:]}
    (tb, b), (ta, a) = cpu("cpu-before.txt"), cpu("cpu-after.txt")
    span = ta - tb
    threads = sorted(((a[t][1] - b[t][1]) * 100 / hz / span, a[t][0], t) for t in a if t in b)
    with open(f"{OUT}/threads.txt", "w") as f:
        for pct, comm, tid in reversed(threads):
            if pct >= 0.5:
                f.write(f"{pct:6.1f} %  {comm:24} {tid}\n")
    if PERF and not PERF_STAT:
        ssh(f"cd {REMOTE_OUT} && sudo -n perf report -i perf.data --no-children --sort comm,sym "
            f"--stdio --percent-limit 0.4 2>/dev/null > perf-comm-sym.txt; "
            f"sudo -n perf report -i perf.data --no-children --comms lunalux-rx --sort sym --stdio "
            f"--percent-limit 0.3 2>/dev/null > perf-reader.txt")
        for name in ("perf-comm-sym.txt", "perf-reader.txt"):
            open(f"{OUT}/{name}", "w").write(ssh(f"cat {REMOTE_OUT}/{name}").stdout)
    for name in ("samples.txt", "own-pattern.txt", "perf-stat.txt", "side-pattern.txt"):
        open(f"{OUT}/{name}", "w").write(ssh(f"cat {REMOTE_OUT}/{name} 2>/dev/null").stdout)
finally:
    release()

delta = {k: after.get(k, 0) - before.get(k, 0) for k in before}
queues = {k: v for k, v in delta.items() if k.startswith("rx_queue_") and v > 1_000_000}
layers = {k: v for k, v in delta.items()
          if not k.startswith(("rx_queue_", "softirq_ticks_", "clock"))}
# Softirq time per CPU over the whole run (USER_HZ ticks), in % of that CPU.
hz_user = 100
softirq = {int(k.split("_")[2]): v * 100 / hz_user / delta["clock"]
           for k, v in delta.items() if k.startswith("softirq_ticks_")}

# Each reader's CPUs over the run, from the per-second samples.
readers = {}
allowed = {}
for line in open(f"{OUT}/samples.txt"):
    p = line.split()
    if len(p) >= 4 and p[0] == "cpu" and p[2] == "lunalux-rx":
        readers.setdefault(p[1], {}).setdefault(int(p[3]), 0)
        readers[p[1]][int(p[3])] += 1
        if len(p) >= 5:
            allowed[p[1]] = p[4]
busy = {tid for pct, comm, tid in threads if comm == "lunalux-rx" and pct > 5}

own_tx = [l.rstrip() for l in open(f"{OUT}/own-pattern.txt") if "drops" in l][-1:]
summary = [f"{LABEL}: {KIND}, run {elapsed:.1f} s, wall `{WALL}`",
           f"ring: {meta.get('ring', '(unchanged)')}"
           + (f" (MemAvailable {meta['mem_available_kib_change'] / 1024:+.0f} MiB)" if RING else ""),
           "irq CPUs: " + " ".join(f"q{q}:{v[0]}" for q, v in sorted(meta["irq"].items(), key=lambda kv: int(kv[0]))),
           f"binary: {meta['getcap']}",
           "layers: " + ", ".join(f"{k} +{v}" for k, v in layers.items()),
           "softirq: " + ", ".join(
               f"queue {k.split('_')[2]} -> CPU {meta['irq'].get(k.split('_')[2], ('?',))[0]} ({v / elapsed:,.0f}/s)"
               for k, v in sorted(queues.items())),
           "softirq time: " + ", ".join(f"CPU {c} {p:.0f} %" for c, p in sorted(softirq.items()) if p >= 3),
           "readers: " + "; ".join(
               f"{tid} on CPUs {','.join(str(c) for c in sorted(cs))}"
               + (f" (allowed {allowed[tid]})" if tid in allowed else "")
               for tid, cs in sorted(readers.items()) if tid in busy)]
for line in open(f"{OUT}/perf-stat.txt"):
    if "sys_enter_" in line:
        n, event = line.split()[0].replace(",", ""), line.split()[1]
        summary.append(f"{event.split(':')[1]}: {int(n) / 15:,.0f}/s")
side_tx = [l.rstrip() for l in open(f"{OUT}/side-pattern.txt") if "drops" in l][-1:]
if side_tx:
    summary.append("side pattern: " + side_tx[0].split("lunalux-pattern: ")[-1])
if own_tx:
    summary.append("own pattern: " + own_tx[0].split("lunalux-pattern: ")[-1])
for line in open(f"{OUT}/wall.txt", errors="replace"):
    if "frames ok" in line or "softirq" in line or "reader" in line.lower():
        summary.append("  " + line.split("lunalux-multiview: ")[-1].rstrip())
# A converter that was power-cycled has its senders off and says nothing
# (LX-17's first three runs): a tile that received no packet makes the run
# worthless, and the summary says so on its first line.
import re as _re
silent = [l for l in open(f"{OUT}/wall.txt", errors="replace")
          if "frames ok" in l and _re.search(r"rx 0 packets", l)]
if silent:
    summary.insert(0, f"INVALID: {len(silent)} tile(s) received no packet (is the source sending?)")
summary.append(f"threads (% of a core, {span:.1f} s mid-run):")
summary += ["  " + l.rstrip() for l in open(f"{OUT}/threads.txt")][:12]
json.dump(meta, open(f"{OUT}/meta.json", "w"), indent=1)
open(f"{OUT}/summary.txt", "w").write("\n".join(summary) + "\n")
print("\n".join(summary))
