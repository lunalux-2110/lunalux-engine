"""MV-29: raw 1080p60 tiles on the-brain's wall, measured per thread.

    python3 mv29-run.py one|one-sdi1|four OUTDIR [--tiles N] [--no-perf]

  one   prawnstar sends one lunalux-pattern gradient (raw, 1080p60, moving) to
        239.21.30.28:5028; the first N tiles of a 2x2 wall on the-brain are
        PATCHed to it over IS-05 and the rest unrouted (default N = 4).
  one-sdi1  the same, from converter A's SDI 1 instead of prawnstar.
  four  four different raw 1080p60 sources: converter A's SDI 1-3 (SDPs from
        LX-11's ~/lunalux/scratch/lx11/conv-a-sdi*.sdp) and a gradient that
        the-brain sends to itself over the multicast loop (LX-13's
        configuration: a fourth external 1080p60 would not fit the 10G link).

The wall runs from this worktree's release build in the gate copy
(~/lunalux/gate/MV-29) for 34 s, in a held ssh session; nothing is saved.
While it runs: 15 s of `perf record` on the wall, CPU per thread over the
same 15 s (/proc), and the kernel's UDP counters before and after (nstat).
Everything lands in OUTDIR. <= 45 s a run.
"""
import json, os, re, subprocess, sys, time, urllib.request

KIND, OUT = sys.argv[1], sys.argv[2]
TILES = 4
PERF = True
args = sys.argv[3:]
while args:
    if args[0] == "--tiles":
        TILES = int(args[1]); args = args[2:]
    elif args[0] == "--no-perf":
        PERF = False; args = args[1:]
    else:
        sys.exit(f"unknown option {args[0]}")
os.makedirs(OUT, exist_ok=True)

# MV29_HOST=lab-brat MV29_NODE=http://10.0.0.99:7811 MV29_WALL_BIN=/tmp/mv29/lunalux-multiview
# runs the same wall on a Mac (BPF): no perf, /proc or nstat there, so only the wall's own lines.
HOST = os.environ.get("MV29_HOST", "the-brain")
NODE = os.environ.get("MV29_NODE", "http://10.0.0.155:7811")
LINUX = HOST == "the-brain"
GATE = "~/lunalux/gate/MV-29"
WALL_BIN = os.environ.get("MV29_WALL_BIN", f"{GATE}/target/release/lunalux-multiview")
WALL = f"{WALL_BIN} --layout 2x2 --headless --duration 34"
REMOTE_OUT = "~/lunalux/scratch/mv29/run" if LINUX else "/tmp/mv29/run"
PATTERN = os.path.expanduser("~/Applications/LunaLux/bin/lunalux-pattern")
RAW_SDP = f"{OUT}/raw.sdp"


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


def nstat():
    if not LINUX:
        return {}
    """Every layer's loss counters (LX-13's table): the NIC, the backlog, IP, the socket."""
    out = ssh("nstat -az UdpRcvbufErrors UdpInDatagrams UdpInErrors IpInDiscards IpInReceives; "
              "ethtool -S ens6 | grep -E 'rx_missed_errors|rx_no_dma_resources|rx_no_buffer_count|fifo_errors|rx_packets:'; "
              "echo SOFTNET; cat /proc/net/softnet_stat").stdout
    out, softnet = out.split("SOFTNET")
    rows = [l.split() for l in softnet.strip().splitlines()]
    counters = {"softnet_dropped": sum(int(r[1], 16) for r in rows),
                "softnet_squeezed": sum(int(r[2], 16) for r in rows)}
    for line in out.splitlines():
        parts = line.replace(":", " ").split()
        if len(parts) >= 2 and parts[1].isdigit():
            counters[parts[0]] = int(parts[1])
    return counters


# A clean start (reset-bench-to-known-good): no wall or MV-29 pattern left over
# from an earlier run, and nothing building on the box while it measures.
ssh(f"mkdir -p {REMOTE_OUT} && rm -f {REMOTE_OUT}/*; pkill -x lunalux-multivi; pkill -f '[l]abel MV-29'")
subprocess.run(["pkill", "-f", "label MV-29"])
builds = ssh("pgrep -a 'cargo|rustc' || true").stdout.strip()
with open(f"{OUT}/builds.txt", "w") as f:
    f.write(builds + "\n")
if builds:
    print(f"WARNING: building on {HOST} during the run:\n{builds}")
time.sleep(1)

sources = []
local_pattern = None
if KIND == "one-sdi1":
    # A source no other session's work can disturb: prawnstar was found
    # dropping its own packets while other sessions loaded it (runs m5, m7).
    # LX-11's converter SDPs live on the-brain, whichever machine runs the wall.
    sources = [subprocess.run(["ssh", "the-brain", "cat ~/lunalux/scratch/lx11/conv-a-sdi1.sdp"],
                              capture_output=True, text=True).stdout] * TILES
elif KIND == "one":
    local_pattern = subprocess.Popen(
        [PATTERN, "gradient", "--size", "1920x1080", "--rate", "60", "--moving",
         "--dest", "239.21.30.28:5028", "--sdp-out", RAW_SDP, "--duration", "44", "--no-nmos",
         "--label", "MV-29", "--interval", "5"],
        stdout=open(f"{OUT}/pattern.txt", "w"), stderr=subprocess.STDOUT)
    started = time.time()
    while not os.path.exists(RAW_SDP) and time.time() - started < 10:
        time.sleep(0.2)
    sdp = open(RAW_SDP).read()
    sources = [sdp] * TILES
elif KIND == "four":
    for n in (1, 2, 3):
        sources.append(ssh(f"cat ~/lunalux/scratch/lx11/conv-a-sdi{n}.sdp").stdout)
    # the-brain's own gradient, heard over the multicast loop (on by default on Linux).
    ssh(f"nohup ~/.local/bin/lunalux-pattern gradient --size 1920x1080 --rate 60 --moving "
        f"--dest 239.21.30.38:5038 --sdp-out {REMOTE_OUT}/own.sdp --duration 44 --no-nmos "
        f"--label MV-29 --interval 5 > {REMOTE_OUT}/own-pattern.txt 2>&1 &")
    started = time.time()
    own = ""
    while not own and time.time() - started < 10:
        time.sleep(0.3)
        own = ssh(f"cat {REMOTE_OUT}/own.sdp 2>/dev/null").stdout
    sources.append(own)
    sources = sources[:TILES]
else:
    sys.exit("one|one-sdi1|four")
for i, s in enumerate(sources):
    open(f"{OUT}/tile{i + 1}.sdp", "w").write(s)

before = nstat()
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
print(f"{len(tiles)} tile receivers: {[t['label'] for t in tiles]}")

devices = {d["id"]: d for d in get(f"{NODE}/x-nmos/node/v1.3/devices")}
for i, tile in enumerate(tiles[:4]):
    controls = devices[tile["device_id"]]["controls"]
    conn = next(c["href"] for c in controls if "sr-ctrl" in c["type"]).rstrip("/")
    url = f"{conn}/single/receivers/{tile['id']}/staged"
    if i < len(sources):
        body = {"sender_id": None, "master_enable": True,
                "activation": {"mode": "activate_immediate"},
                "transport_file": {"type": "application/sdp", "data": sources[i]}}
    else:
        body = {"master_enable": False, "activation": {"mode": "activate_immediate"}}
    status, _ = patch(url, body)
    print(f"  {'PATCH' if i < len(sources) else 'unroute'} {tile['label']}: {status}")

# By process name (comm is cut at 15 characters): `pgrep -f` with the command
# line would also match the shell ssh runs it in.
pid = ssh("pgrep -n -x lunalux-multivi").stdout.split()
pid = pid[0] if pid else ""
# Once a second for the rest of the wall: each UDP socket's drop counter
# (/proc/net/udp, last column) and the CPU each thread last ran on, so a
# burst of loss can be matched to what the reader was sharing a core with.
LINUX and ssh(f"""nohup bash -c 'for i in $(seq 30); do
  echo "t $(date +%s.%N)"
  awk "NR > 1 && \\$NF > 0 {{ print \\"udp\\", \\$2, \\$NF }}" /proc/net/udp
  grep NET_RX /proc/softirqs
  for t in /proc/{pid}/task/*; do echo "cpu $(basename $t) $(cat $t/comm | tr " " _) $(cut -d" " -f39 $t/stat)"; done
  sleep 1; done' > {REMOTE_OUT}/samples.txt 2>&1 &""")
# Let the joins settle, then look at the wall for 15 s.
time.sleep(6)
SAMPLE = 15
script = f"""
pid={pid}
snap() {{ date +%s.%N; for t in /proc/$pid/task/*; do echo "$(basename $t) $(cat $t/comm | tr ' ' _) $(awk '{{print $14+$15}}' $t/stat)"; done; }}
snap > {REMOTE_OUT}/cpu-before.txt
{'sudo -n perf record -F 1999 -p $pid -o ' + REMOTE_OUT + '/perf.data -- sleep ' + str(SAMPLE) + ' 2> ' + REMOTE_OUT + '/perf-record.txt' if PERF else 'sleep ' + str(SAMPLE)}
snap > {REMOTE_OUT}/cpu-after.txt
"""
if LINUX:
    ssh(script)
else:
    time.sleep(SAMPLE)

wall.wait(timeout=60)
if local_pattern:
    local_pattern.wait(timeout=60)
after = nstat()
elapsed = time.time() - started

# CPU per thread over the sample, in % of one core.
span = 0.0
open(f"{OUT}/threads.txt", "w").close()
if LINUX:
    hz = int(ssh("getconf CLK_TCK").stdout.strip() or 100)
    def cpu(name):
        lines = ssh(f"cat {REMOTE_OUT}/{name}").stdout.splitlines()
        rows = {}
        for line in lines[1:]:
            tid, comm, ticks = line.split()
            rows[tid] = (comm, int(ticks))
        return float(lines[0]), rows
    (tb, b), (ta, a) = cpu("cpu-before.txt"), cpu("cpu-after.txt")
    span = ta - tb
    threads = sorted(((a[t][1] - b[t][1]) * 100 / hz / span, a[t][0], t) for t in a if t in b)
    with open(f"{OUT}/threads.txt", "w") as f:
        for pct, comm, tid in reversed(threads):
            if pct >= 0.5:
                f.write(f"{pct:6.1f} %  {comm:24} {tid}\n")

    if PERF:
        ssh(f"cd {REMOTE_OUT} && sudo -n perf report -i perf.data --no-children --sort comm,sym "
            f"--stdio --percent-limit 0.4 2>/dev/null > perf-comm-sym.txt; "
            f"sudo -n perf report -i perf.data --no-children --sort comm --stdio 2>/dev/null > perf-comm.txt; "
            f"sudo -n perf report -i perf.data --no-children --comms lunalux-rx --sort sym --stdio "
            f"--percent-limit 0.3 2>/dev/null > perf-reader.txt")
        for name in ("perf-comm-sym.txt", "perf-comm.txt", "perf-record.txt", "perf-reader.txt"):
            open(f"{OUT}/{name}", "w").write(ssh(f"cat {REMOTE_OUT}/{name}").stdout)

    open(f"{OUT}/samples.txt", "w").write(ssh(f"cat {REMOTE_OUT}/samples.txt").stdout)
delta = {k: after.get(k, 0) - before.get(k, 0) for k in before}
summary = [f"{KIND}, {len(sources)} tile(s) routed, run {elapsed:.1f} s",
           "layers: " + ", ".join(f"{k} +{v}" for k, v in delta.items())]
for line in open(f"{OUT}/wall.txt", errors="replace"):
    if "frames ok" in line:
        summary.append("  " + line.split("lunalux-multiview: ")[-1].rstrip())
if LINUX:
    summary.append(f"threads (% of a core, {span:.1f} s mid-run):")
summary += ["  " + l.rstrip() for l in open(f"{OUT}/threads.txt")][:14]
open(f"{OUT}/summary.txt", "w").write("\n".join(summary) + "\n")
print("\n".join(summary))
