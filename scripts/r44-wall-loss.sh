#!/bin/bash
# R-44: the owner's wall, measured — per-tile loss against the kernel
# tap's own drop count, with kernel_task and CPU beside it.
#
#   bash scripts/r44-wall-loss.sh                  # 45 s, the agent-run cap
#   bash scripts/r44-wall-loss.sh --duration 300   # the owner's 5 minutes
#   bash scripts/r44-wall-loss.sh --no-resend      # the four tiles alone
#
# The wall is the one from the 2026-09-27 bench day: wall 1's saved routes
# (two 720p60 patterns from lab-brat, two 1080p60 converter feeds) in one
# lunalux-multiview on this Mac, with the PyroWave output on at 3840x2160.
# The two patterns are started on lab-brat over SSH for the run and stop
# on their own; the converters send all the time (standing topology).
#
# The question every run answers is whether the loss is the kernel tap
# overflowing: `lost` next to `kernel-tap drops` per tile, with
# `debug.bpf_maxbufsize` and the buffer the tap was granted recorded
# beside them. Same numbers, same file, before and after the sysctl.
#
# The wall opens a window on this Mac's screen and is not advertised on
# NMOS (--no-nmos): the saved wall and its routes are not touched.
# Evidence goes to fixtures/validation/r44-<stamp>/.
set -u

DURATION=45
RESEND=yes
LAB=lab-brat
IFACE=en5
while [ $# -gt 0 ]; do
    case "$1" in
        --duration) DURATION="$2"; shift 2 ;;
        --no-resend) RESEND=""; shift ;;
        --iface) IFACE="$2"; shift 2 ;;
        --lab) LAB="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${LUNALUX_BIN:-$HOME/Applications/LunaLux/bin}"
SUPPORT="$HOME/Library/Application Support/LunaLux"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$ROOT/fixtures/validation/r44-$STAMP"
mkdir -p "$OUT"
echo "r44: results in $OUT"

# The four tiles, from wall 1's saved routes: what the owner's wall shows.
python3 - "$SUPPORT/nmos-node-state.active.json" "$OUT" <<'EOF' || exit 1
import json, sys
state, out = sys.argv[1], sys.argv[2]
receivers = json.load(open(state))["receivers"]
for tile in range(1, 5):
    sdp = receivers.get(f"lunalux-multiview:{tile}", {}).get("activation", {}) \
        .get("transport_file", {}).get("data")
    if not sdp:
        sys.exit(f"r44: wall 1 tile {tile} has no saved route in {state}")
    open(f"{out}/tile{tile}.sdp", "w").write(sdp)
EOF

# Machine state the answer depends on.
{
    echo "stamp $STAMP"
    echo "build $(cat "$BIN/../VERSION" 2>/dev/null || echo unknown)"
    sysctl debug.bpf_maxbufsize debug.bpf_bufsize_cap
    sysctl hw.model
    echo "duration ${DURATION}s resend ${RESEND:-off}"
} >"$OUT/machine.txt"
cat "$OUT/machine.txt"

# lab-brat's two patterns, a little longer than the wall so the wall never
# sees them start or stop. `--no-nmos`: nothing to route, the SDPs are
# already here.
PATTERN_SECS=$((DURATION + 25))
for n in 1 2; do
    ssh -o BatchMode=yes -o ConnectTimeout=5 "$LAB" \
        "~/Applications/LunaLux/bin/lunalux-pattern bars --size 1280x720 --rate 60 \
         --dest 239.21.30.$n:5031 --name 'lab-brat · Pattern $n' --no-nmos \
         --duration $PATTERN_SECS --interval 10" >"$OUT/pattern$n.txt" 2>&1 &
done
sleep 5

# kernel_task and the wall, once a second, for the whole run.
top -l $((DURATION + 10)) -s 1 -n 12 -o cpu -stats pid,command,cpu >"$OUT/top.txt" 2>&1 &
TOP=$!
# A clock probe that needs no sudo: the same fixed piece of work every 2 s,
# timed. If the SoC throttles (a fanless Air under a wall's load), the
# work takes longer from the moment it does; `powermetrics` would say so
# directly but needs root.
python3 - "$((DURATION + 10))" >"$OUT/clock-probe.txt" 2>&1 <<'PROBE' &
import sys, time
end = time.monotonic() + float(sys.argv[1])
start = time.monotonic()
while time.monotonic() < end:
    t = time.perf_counter()
    x = 0
    for i in range(2_000_000):
        x += i * i
    print(f"{time.monotonic() - start:7.1f} {1000 * (time.perf_counter() - t):8.1f}", flush=True)
    time.sleep(2)
PROBE
PROBE_PID=$!
netstat -I "$IFACE" -b >"$OUT/netstat-before.txt"

WALL=("$BIN/lunalux-multiview" --layout 2x2 --iface "$IFACE" --no-nmos --stats on
      --duration "$DURATION" --log "$OUT/wall.jsonl")
for tile in 1 2 3 4; do WALL+=(--sdp "$OUT/tile$tile.sdp"); done
if [ -n "$RESEND" ]; then
    WALL+=(--resend --no-resend-nmos --codec pyrowave --codec-dir "$SUPPORT/codecs"
           --resend-size 3840x2160 --resend-dest 239.20.2.9:20000)
fi
echo "r44: wall for ${DURATION}s…"
"${WALL[@]}" >"$OUT/wall.txt" 2>&1
echo "r44: wall exit $?"

netstat -I "$IFACE" -b >"$OUT/netstat-after.txt"
kill "$TOP" "$PROBE_PID" 2>/dev/null
wait 2>/dev/null

python3 - "$OUT" <<'EOF'
import re, sys, statistics
out = sys.argv[1]
wall = open(f"{out}/wall.txt").read()
print()
for line in wall.splitlines():
    if "kernel buffer" in line:
        print("tap:", line.strip()[:240])
tile = re.compile(r"\[(.+?)\] .*?(\d+) packets placed, (\d+) lost in (\d+) events; "
                  r"rx (\d+) packets, (\d+) drops, (\d+) kernel-tap drops")
rows = tile.findall(wall)
if not rows:
    print("no per-tile summary in wall.txt — see it for why")
for label, placed, lost, events, rx, drops, ktap in rows:
    placed, lost, ktap = int(placed), int(lost), int(ktap)
    pct = 100 * lost / max(placed + lost, 1)
    print(f"{label[:40]:40} lost {lost:>9} of {placed + lost:>10} ({pct:6.2f}%)  "
          f"kernel-tap drops {ktap:>9}")
# Loss over time, per 30 s: the bench-day complaint was "fine for 30-45 s,
# then progressively worse", which a whole-run total hides.
import collections, json
ticks = collections.defaultdict(list)
for line in open(f"{out}/wall.jsonl"):
    r = json.loads(line)
    if r.get("kind") == "receiver_tick":
        ticks[r["name"]].append(r)
expected = 0
print("\nloss per 30 s (kt = kernel-tap drops):")
for name, rows in ticks.items():
    buckets = collections.defaultdict(lambda: [0, 0, 0])
    prev = (0, 0, 0)
    for r in rows:
        cur = (r["packets_lost"], r["packets_placed"], r["rx"]["drops_bpf_kernel"])
        b = buckets[int(r["uptime_ms"] / 30000)]
        for i in range(3):
            b[i] += cur[i] - prev[i]
        prev = cur
    expected += prev[0] + prev[1]
    print(f"  {name[:22]:22} " + " ".join(
        f"{k * 30:>4}s {100 * v[0] / max(v[0] + v[1], 1):5.1f}%{'' if not v[2] else f' kt{v[2]}'}"
        for k, v in sorted(buckets.items())))
# Did the packets reach the interface at all? en5's own count against what
# the tiles' sequence numbers say was sent (other traffic makes this a
# slight overcount, never an under).
def ipkts(path):
    for line in open(path):
        f = line.split()
        if len(f) > 4 and f[2] != "<Link#" and "." in f[3]:
            return int(f[4])
seen = ipkts(f"{out}/netstat-after.txt") - ipkts(f"{out}/netstat-before.txt")
print(f"\ninterface counted {seen:,} packets in; the tiles' sequence numbers say "
      f"{expected:,} were sent — {max(expected - seen, 0):,} never reached the interface")
import os
probe_file = f"{out}/clock-probe.txt"
probe = [l.split() for l in open(probe_file) if l.strip()] if os.path.exists(probe_file) else []
if probe:
    print("clock probe (fixed work, ms) per 30 s: " + " ".join(
        f"{int(float(t)) // 30 * 30}s:{ms}" for t, ms in probe[::15]))
kt, wall_cpu = [], []
for line in open(f"{out}/top.txt"):
    f = line.split()
    if len(f) >= 3 and f[1] == "kernel_task":
        kt.append(float(f[-1]))
    elif len(f) >= 3 and f[1].startswith("lunalux-multi"):
        wall_cpu.append(float(f[-1]))
for name, xs in (("kernel_task", kt[1:]), ("lunalux-multiview", wall_cpu[1:])):
    if xs:
        print(f"{name:18} CPU mean {statistics.mean(xs):6.1f}%  max {max(xs):6.1f}%  "
              f"({len(xs)} samples)")
EOF
