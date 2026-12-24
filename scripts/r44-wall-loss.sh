#!/bin/bash
# R-44: the owner's wall, measured — per-tile loss against the kernel
# tap's own drop count, with kernel_task and CPU beside it.
#
#   bash scripts/r44-wall-loss.sh                  # 45 s, the agent-run cap
#   bash scripts/r44-wall-loss.sh --duration 300   # the owner's 5 minutes
#   bash scripts/r44-wall-loss.sh --no-resend      # the four tiles alone
#   bash scripts/r44-wall-loss.sh --rate half      # MV-20: every other frame
#   bash scripts/r44-wall-loss.sh --analyze DIR    # the table again, from a run's folder
#   bash scripts/r44-wall-loss.sh --resend-dest G:P # the output's group (TR-07)
#   bash scripts/r44-wall-loss.sh --resend-sdp FILE # its SDP, for a far receiver (TR-09)
#
# The wall is the one from the 2026-09-27 bench day: wall 1's saved routes
# (two 720p60 patterns from Mac B, two 1080p60 converter feeds) in one
# lunalux-multiview on this Mac, with the PyroWave output on at 3840x2160.
# The two patterns are started on Mac B over SSH for the run and stop
# on their own; the converters send all the time (standing topology).
#
# R-47 runs the same measurement on another Mac as the wall (Mac B),
# driven by scripts/r47-wall-envelope.sh: `--sdp-dir` gives the four tiles
# as tile1..4.sdp instead of this Mac's saved wall, `--no-patterns` leaves
# the senders to whoever drives the run, and `--out` puts the folder where
# the driver will fetch it. A Mac without the Command Line Tools (Mac B)
# has no working python3, so the clock probe falls back to perl and the
# table is left to `--analyze` on the machine that fetched the folder.
#
# The question every run answers is whether the loss is the kernel tap
# overflowing: `lost` next to `kernel-tap drops` per tile, with
# `debug.bpf_maxbufsize` and the buffer the tap was granted recorded
# beside them. Same numbers, same file, before and after the sysctl.
# Beside them, once a second, what this engine's Utilization page said
# (TOOL-06), so a run also answers "would the page have shown it?".
#
# The wall opens a window on this Mac's screen and is not advertised on
# NMOS (--no-nmos): the saved wall and its routes are not touched.
# Evidence goes to fixtures/validation/r44-<stamp>/.
#
# `--rate half` (MV-20) runs the wall at half rate: each tile keeps one
# frame in two and drops the rest before placement, and the output sends
# 30 fps unless `--resend-fps` says otherwise. Loss is still counted on
# every packet, so the table's percentages are of everything that
# arrived — placed, skipped and lost — at either rate.
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1

DURATION=45
RESEND=yes
LAB=${LUNALUX_MAC_B}
IFACE=en5
SDP_DIR=""
PATTERNS=yes
OUT=""
ANALYZE=""
CODEC_DIR=""
RESEND_SIZE=3840x2160
# Empty: the output follows the wall's rate (60, or 30 at half rate).
RESEND_FPS=""
RATE=full
# Where the PyroWave output goes. TR-07 moves it onto its own groups.
RESEND_DEST=239.20.2.9:20000
RESEND_SDP=""
while [ $# -gt 0 ]; do
    case "$1" in
        --duration) DURATION="$2"; shift 2 ;;
        --no-resend) RESEND=""; shift ;;
        --iface) IFACE="$2"; shift 2 ;;
        --lab) LAB="$2"; shift 2 ;;
        --sdp-dir) SDP_DIR="$2"; shift 2 ;;
        --no-patterns) PATTERNS=""; shift ;;
        --out) OUT="$2"; shift 2 ;;
        --analyze) ANALYZE="$2"; shift 2 ;;
        --codec-dir) CODEC_DIR="$2"; shift 2 ;;
        --resend-size) RESEND_SIZE="$2"; shift 2 ;;
        --resend-fps) RESEND_FPS="$2"; shift 2 ;;
        --rate) RATE="$2"; shift 2 ;;
        --resend-dest) RESEND_DEST="$2"; shift 2 ;;
        --resend-sdp) RESEND_SDP="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

# /usr/bin/python3 on a Mac without the Command Line Tools is a stub that
# pops the install dialog; only use it where the tools are installed.
have_python() {
    command -v python3 >/dev/null 2>&1 &&
        { [ "$(uname)" != Darwin ] || xcode-select -p >/dev/null 2>&1; }
}

analyze() {
python3 - "$1" <<'EOF'
import re, sys, statistics
out = sys.argv[1]
wall = open(f"{out}/wall.txt").read()
print()
for line in wall.splitlines():
    if "kernel buffer" in line:
        print("tap:", line.strip()[:240])
tile = re.compile(r"\[(.+?)\] .*?(\d+) packets placed, (\d+) lost in (\d+) events; "
                  r"rx (\d+) packets, (\d+) drops, (\d+) kernel-tap drops")
summary = tile.findall(wall)
# MV-20: at half rate a tile skips every other frame's packets before
# placing them; they arrived, so they count in what was sent.
skipped = {label: int(n) for label, n in re.findall(
    r"\[(.+?)\] half rate: \d+ frames \((\d+) packets\) skipped", wall)}
if not summary:
    print("no per-tile summary in wall.txt — see it for why")
for label, placed, lost, events, rx, drops, ktap in summary:
    placed, lost, ktap = int(placed) + skipped.get(label, 0), int(lost), int(ktap)
    pct = 100 * lost / max(placed + lost, 1)
    print(f"{label[:40]:40} lost {lost:>9} of {placed + lost:>10} ({pct:6.2f}%)  "
          f"kernel-tap drops {ktap:>9}"
          + (f"  ({skipped[label]:,} skipped for half rate)" if label in skipped else ""))
# Loss over time, per 30 s: the bench-day complaint was "fine for 30-45 s,
# then progressively worse", which a whole-run total hides.
import collections, json, os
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
        cur = (r["packets_lost"], r["packets_placed"] + r.get("packets_skipped_rate", 0),
               r["rx"]["drops_bpf_kernel"])
        b = buckets[int(r["uptime_ms"] / 30000)]
        for i in range(3):
            b[i] += cur[i] - prev[i]
        prev = cur
    expected += prev[0] + prev[1]
    print(f"  {name[:22]:22} " + " ".join(
        f"{k * 30:>4}s {100 * v[0] / max(v[0] + v[1], 1):5.1f}%{'' if not v[2] else f' kt{v[2]}'}"
        for k, v in sorted(buckets.items())))
# Did the packets reach the interface at all? The interface's own count
# against what the tiles' sequence numbers say was sent (other traffic
# makes this a slight overcount, never an under).
def ipkts(path):
    for line in open(path):
        f = line.split()
        if len(f) > 4 and f[2] != "<Link#" and "." in f[3]:
            return int(f[4])
# The wall's closing summary covers the whole run; the last per-second
# tick can stop seconds short of it, which hides the deficit (R-47).
if summary:
    expected = sum(int(placed) + int(lost) + skipped.get(label, 0)
                   for label, placed, lost, *_ in summary)
    delivered = sum(int(rx) for *_, rx, _, _ in summary)
seen = ipkts(f"{out}/netstat-after.txt") - ipkts(f"{out}/netstat-before.txt")
print(f"\ninterface counted {seen:,} packets in; the tiles' sequence numbers say "
      f"{expected:,} were sent — {max(expected - seen, 0):,} never reached the interface")
if summary:
    print(f"the tap handed the wall {delivered:,} packets")
ifname = open(f"{out}/machine.txt").read().split(" iface ")[1].split()[0]
def netif(path):
    # `skywalkctl interface`: a name line, a UUID line, then indented
    # "Key : value" lines for that interface.
    counts, cur = {}, None
    for line in open(path):
        if re.fullmatch(r"[0-9A-F-]{36}", line.strip()):
            continue
        if not line.startswith("\t"):
            cur = line.strip()
        elif cur == ifname and ":" in line:
            k, v = line.split(":", 1)
            counts[k.strip()] = int(v)
    return counts
if os.path.exists(f"{out}/skywalk-after.txt"):
    a, b = netif(f"{out}/skywalk-after.txt"), netif(f"{out}/skywalk-before.txt")
    print(f"skywalk netif {ifname}: rx {a.get('RxPackets', 0) - b.get('RxPackets', 0):,}, "
          f"drop {a.get('Drop', 0) - b.get('Drop', 0):,}")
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
# MV-19: the wall's own GPU budget, by stage — what its passes cost the
# GPU, per frame, averaged over the run (the codec's encode is not in it:
# it runs on the plugin's own queue; see the sender's "encode" figure).
budget = collections.defaultdict(list)
for line in open(f"{out}/wall.jsonl"):
    r = json.loads(line)
    if r.get("event") == "gpu_budget":
        for k, v in r.items():
            if k.endswith("_ms") or k in ("busy", "passes", "seconds"):
                budget[k].append(v)
if budget:
    keys = [k for k in ("tiles_ms", "clear_ms", "compose_ms", "words_paint_ms",
                        "words_burn_ms", "window_ms", "total_ms") if k in budget]
    print("\nGPU budget, ours (ms/frame, mean over %d s): " % len(budget["total_ms"]) +
          "  ".join(f"{k[:-3]} {statistics.mean(budget[k]):.2f}" for k in keys) +
          f"  | {100 * statistics.mean(budget['busy']):.0f} % of the GPU at "
          f"{sum(budget['passes']) / max(sum(budget['seconds']), 1e-9):.1f} passes/s")
for line in wall.splitlines():
    if "encode" in line and "re-send" in line:
        print(line.strip()[:240])
# What the Utilization page showed, per 30 s of the wall's own clock: the
# page is the operator's only window on this, so if a throttle is not in
# these columns the page could not have shown it.
ifname = open(f"{out}/machine.txt").read().split(" iface ")[1].split()[0]
util_file, start = f"{out}/utilization.jsonl", None
for line in open(f"{out}/machine.txt"):
    if line.startswith("wall_start_unix "):
        start = int(line.split()[1])
if os.path.exists(util_file) and start is not None:
    util = collections.defaultdict(list)
    for line in open(util_file):
        try:
            u = json.loads(line)
        except ValueError:
            continue
        k = int((u["at_unix_ms"] / 1000 - start) // 30)
        if k < 0:
            continue
        # By name: under load the page's document sometimes leaves the
        # media NIC out altogether (R-47), so "the first NIC" is not it.
        nic = next((n for n in u.get("nics") or [] if n.get("name") == ifname), {})
        gpu = (u.get("gpus") or [{}])[0]
        util[k].append((u["cpu"]["fraction"], gpu.get("fraction"),
                        nic.get("rx_bps"), gpu.get("clock_mhz")))
    if util:
        gone = sum(1 for xs in util.values() for x in xs if x[2] is None)
        print(f"Utilization page per 30 s (CPU / GPU / {ifname} in, Gb/s; GPU clock); "
              f"{ifname} missing from {gone} of {sum(map(len, util.values()))} samples:")
        for k, xs in sorted(util.items()):
            mean = lambda i: statistics.mean(x[i] for x in xs if x[i] is not None) \
                if any(x[i] is not None for x in xs) else None
            cpu, gpu, rx, clk = mean(0), mean(1), mean(2), mean(3)
            print(f"  {k * 30:>4}s  CPU {100 * cpu:5.1f}%  GPU "
                  f"{'  n/a' if gpu is None else f'{100 * gpu:5.1f}%'}  "
                  f"in {'n/a' if rx is None else f'{rx / 1e9:5.2f}'}  "
                  f"clock {'unknown' if clk is None else f'{clk:.0f} MHz'}")
EOF
}

if [ -n "$ANALYZE" ]; then
    analyze "$ANALYZE"
    exit $?
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${LUNALUX_BIN:-$HOME/Applications/LunaLux/bin}"
SUPPORT="$HOME/Library/Application Support/LunaLux"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="${OUT:-$ROOT/fixtures/validation/r44-$STAMP}"
mkdir -p "$OUT"
echo "r44: results in $OUT"

if [ -n "$SDP_DIR" ]; then
    for tile in 1 2 3 4; do
        cp "$SDP_DIR/tile$tile.sdp" "$OUT/" || exit 1
    done
else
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
fi

# Machine state the answer depends on.
{
    echo "stamp $STAMP"
    echo "build $(cat "$BIN/../VERSION" 2>/dev/null || echo unknown)"
    sysctl debug.bpf_maxbufsize debug.bpf_bufsize_cap
    sysctl hw.model machdep.cpu.brand_string
    echo "duration ${DURATION}s resend ${RESEND:-off} iface $IFACE rate $RATE"
    [ -z "$RESEND" ] || echo "resend $RESEND_SIZE at ${RESEND_FPS:-auto} fps, codec from ${CODEC_DIR:-$SUPPORT/codecs}"
} >"$OUT/machine.txt"
cat "$OUT/machine.txt"

# Mac B's two patterns, a little longer than the wall so the wall never
# sees them start or stop. `--no-nmos`: nothing to route, the SDPs are
# already here.
if [ -n "$PATTERNS" ]; then
    PATTERN_SECS=$((DURATION + 25))
    for n in 1 2; do
        ssh -o BatchMode=yes -o ConnectTimeout=5 "$LAB" \
            "~/Applications/LunaLux/bin/lunalux-pattern bars --size 1280x720 --rate 60 \
             --dest 239.21.30.$n:5031 --name '${LUNALUX_MAC_B} · Pattern $n' --no-nmos \
             --duration $PATTERN_SECS --interval 10" >"$OUT/pattern$n.txt" 2>&1 &
    done
    sleep 5
fi

# kernel_task and the wall, once a second, for the whole run.
top -l $((DURATION + 10)) -s 1 -n 12 -o cpu -stats pid,command,cpu >"$OUT/top.txt" 2>&1 &
TOP=$!
# A clock probe that needs no sudo: the same fixed piece of work every 2 s,
# timed. If the SoC throttles (a fanless Air under a wall's load), the
# work takes longer from the moment it does; `powermetrics` would say so
# directly but needs root. Only the step within a run means anything, so
# the perl fallback's different absolute numbers do not matter.
if have_python; then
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
else
perl -MTime::HiRes=time,sleep -e '
    $| = 1; my $start = time; my $end = $start + $ARGV[0];
    while (time < $end) {
        my $t = time; my $x = 0;
        $x += $_ * $_ for 1 .. 2_000_000;
        printf "%7.1f %8.1f\n", time - $start, 1000 * (time - $t);
        sleep 2;
    }' "$((DURATION + 10))" >"$OUT/clock-probe.txt" 2>&1 &
fi
PROBE_PID=$!
# The Utilization page's own document, once a second (the engine serves
# it on loopback; nothing is recorded if it is not running).
PORT="${LUNALUX_BENCH_PORT:-7810}"
(
    end=$((SECONDS + DURATION + 10))
    while [ "$SECONDS" -lt "$end" ]; do
        curl -s -m 1 "http://127.0.0.1:$PORT/api/v1/utilization" && echo
        sleep 1
    done
) >"$OUT/utilization.jsonl" 2>/dev/null &
UTIL=$!
netstat -I "$IFACE" -b >"$OUT/netstat-before.txt"
# Skywalk's own netif counters: what the OS saw and dropped above the
# driver, beside the interface count (macOS only; absent elsewhere).
skywalkctl interface >"$OUT/skywalk-before.txt" 2>/dev/null

WALL=("$BIN/lunalux-multiview" --layout 2x2 --iface "$IFACE" --no-nmos --stats on
      --duration "$DURATION" --log "$OUT/wall.jsonl")
[ "$RATE" = full ] || WALL+=(--rate "$RATE")
for tile in 1 2 3 4; do WALL+=(--sdp "$OUT/tile$tile.sdp"); done
if [ -n "$RESEND" ]; then
    WALL+=(--resend --no-resend-nmos --codec pyrowave --codec-dir "${CODEC_DIR:-$SUPPORT/codecs}"
           --resend-size "$RESEND_SIZE" --resend-dest "$RESEND_DEST")
    [ -z "$RESEND_FPS" ] || WALL+=(--resend-fps "$RESEND_FPS")
    [ -z "$RESEND_SDP" ] || WALL+=(--resend-sdp "$RESEND_SDP")
fi
echo "wall_start_unix $(date +%s)" >>"$OUT/machine.txt"
echo "r44: wall for ${DURATION}s…"
"${WALL[@]}" >"$OUT/wall.txt" 2>&1
echo "r44: wall exit $?"

netstat -I "$IFACE" -b >"$OUT/netstat-after.txt"
skywalkctl interface >"$OUT/skywalk-after.txt" 2>/dev/null
kill "$TOP" "$PROBE_PID" "$UTIL" 2>/dev/null
wait 2>/dev/null

if have_python; then
    analyze "$OUT"
else
    echo "r44: no python3 here; the table: bash scripts/r44-wall-loss.sh --analyze <this folder>"
fi
