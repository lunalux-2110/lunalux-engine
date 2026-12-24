#!/bin/bash
# LX-10: many 4K compressed streams into one wall on a Linux box — measured.
#
# Run on the Linux machine itself (a terminal on the Linux box, or over ssh):
#
#   bash scripts/lx10-many-4k.sh --tiles 4 --sdp a.sdp --sdp b.sdp        # 4 tiles, a b a b
#   bash scripts/lx10-many-4k.sh --tiles 12 --sdp a.sdp --sdp b.sdp --bin DIR --codec-dir DIR
#   bash scripts/lx10-many-4k.sh --analyze DIR                            # the table again
#
# One wall (`lunalux-multiview`, no NMOS, no re-send) with N tiles, filled
# round-robin from the SDPs given — so two 4K60 sources make any number of
# 4K60 receive sessions, each with its own reader, session thread, decoder
# and GPU frames, while the link carries only the distinct flows. Every
# session receives and decodes every frame of its stream, so the work this
# box does is N streams' worth; only the NIC's share is not.
#
# What it prints, per tile, from the wall's own closing lines: packets lost
# (the sequence numbers' count, the join excluded), the receive queue's
# drops, frames dropped because the decoder was still busy (LX-10's
# counter — a whole frame, never a packet), and the decode's mean and worst
# with how long frames waited for it. Beside it: the GPU's clocks and
# utilisation once a second, and the kernel's UDP receive-buffer drops for
# the run. Everything lands in ~/lunalux/scratch/lx10/runs/<stamp>-<label>/
# (or under $RUNS).
#
# Since LX-15 it also reads every thread's scheduling class 8 s in (`ps -L`)
# and prints them by name: the decode threads (`lunalux-coded-d…`) should
# read FF 22, below the sessions' FF 25 and the readers' FF 30.
#
# Holds the machine's gate lock for the run (scripts/lib-gate-lock.sh), so a
# gate on this box waits instead of loading every core under it.
set -u

TILES=4
DURATION=30
IFACE=ens6
BIN="$HOME/.local/bin"
CODEC_DIR="$HOME/.local/share/lunalux/codecs"
LABEL=""
ANALYZE=""
SDPS=()
while [ $# -gt 0 ]; do
    case "$1" in
        --tiles) TILES="$2"; shift 2 ;;
        --sdp) SDPS+=("$2"); shift 2 ;;
        --duration) DURATION="$2"; shift 2 ;;
        --iface) IFACE="$2"; shift 2 ;;
        --bin) BIN="$2"; shift 2 ;;
        --codec-dir) CODEC_DIR="$2"; shift 2 ;;
        --label) LABEL="$2"; shift 2 ;;
        --analyze) ANALYZE="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

analyze() {
    python3 - "$1" <<'EOF'
import re, sys
out = sys.argv[1]
text = open(f"{out}/wall.txt", errors="replace").read()
run = open(f"{out}/run.txt").read() if __import__("os").path.exists(f"{out}/run.txt") else ""
print(run.strip())
first = re.findall(r"\] (\d+) frames ok, (\d+) damaged, (\d+) dropped \((\d+) consumer, (\d+) no buffer\); "
                   r"(\d+) packets placed, (\d+) lost in \d+ events; rx (\d+) packets, (\d+) drops", text)
decode = re.findall(r"\] decode ([\d.]+) ms mean, ([\d.]+) worst; waited ([\d.]+) ms mean, ([\d.]+) worst; "
                    r"(\d+) frames dropped, decoder behind", text)
if not first:
    print("  no closing lines in wall.txt — the wall did not finish; its last lines:")
    for line in text.strip().splitlines()[-8:]:
        print("   ", line)
    sys.exit(1)
print()
print(f"  {'tile':>4} {'frames ok':>9} {'damaged':>7} {'placed':>9} {'lost':>6} {'rx drops':>8} "
      f"{'dec. behind':>11} {'decode mean/worst ms':>21} {'waited mean/worst ms':>21}")
tot = dict(ok=0, damaged=0, placed=0, lost=0, drops=0, behind=0)
means = []
for i, f in enumerate(first):
    ok, damaged, _, _, _, placed, lost, _, drops = map(int, f)
    d = decode[i] if i < len(decode) else None
    behind = int(d[4]) if d else 0
    dec = f"{float(d[0]):6.2f} / {float(d[1]):6.2f}" if d else "--"
    wait = f"{float(d[2]):6.2f} / {float(d[3]):6.2f}" if d else "--"
    if d:
        means.append(float(d[0]))
    print(f"  {i + 1:>4} {ok:>9} {damaged:>7} {placed:>9} {lost:>6} {drops:>8} {behind:>11} {dec:>21} {wait:>21}")
    for k, v in (("ok", ok), ("damaged", damaged), ("placed", placed), ("lost", lost), ("drops", drops), ("behind", behind)):
        tot[k] += v
print(f"  {'all':>4} {tot['ok']:>9} {tot['damaged']:>7} {tot['placed']:>9} {tot['lost']:>6} {tot['drops']:>8} "
      f"{tot['behind']:>11}   decode mean of means {sum(means) / len(means) if means else 0:.2f} ms")
if not decode:
    print("  (no decode lines: a build from before LX-10, which has no decoder-behind counter)")

def snmp(tag):
    try:
        lines = open(f"{out}/{tag}-snmp.txt").read().splitlines()
    except OSError:
        return None
    udp = [l.split() for l in lines if l.startswith("Udp:")]
    return dict(zip(udp[0][1:], map(int, udp[1][1:])))
a, b = snmp("before"), snmp("after")
if a and b:
    print(f"  kernel: Udp.RcvbufErrors +{b['RcvbufErrors'] - a['RcvbufErrors']:,}, "
          f"InErrors +{b['InErrors'] - a['InErrors']:,}, InDatagrams +{b['InDatagrams'] - a['InDatagrams']:,}")
try:
    a, b = ([int(x) for x in open(f"{out}/{t}-stat.txt").read().split()[1:]] for t in ("before", "after"))
    d = [y - x for x, y in zip(a, b)]
    idle = d[3] + d[4]
    print(f"  CPU: {100 * (sum(d) - idle) / sum(d):.0f} % busy over the run, all {__import__('os').cpu_count()} threads "
          f"(softirq {100 * d[6] / sum(d):.0f} %)")
except (OSError, ValueError, IndexError, ZeroDivisionError):
    pass
try:
    rows = [l.split(",") for l in open(f"{out}/gpu.csv") if l.strip()]
    util = [int(r[1].strip().rstrip(" %")) for r in rows]
    clock = [int(r[2].strip().split()[0]) for r in rows]
    print(f"  GPU: utilisation {sum(util) / len(util):.0f} % mean, {max(util)} % worst; "
          f"graphics clock {sum(clock) / len(clock):.0f} MHz mean, {min(clock)}-{max(clock)} over {len(rows)} s")
except (OSError, ValueError, IndexError, ZeroDivisionError):
    pass
try:
    from collections import Counter
    rows = [l.split(None, 3) for l in open(f"{out}/threads.txt").read().splitlines()[1:] if l.strip()]
    seen = Counter((r[3].rstrip("-0123456789"), r[1], r[2]) for r in rows if len(r) == 4)
    print("  threads 8 s in (name, class, rtprio): " + "; ".join(
        f"{name} {cls} {prio} x{n}" for (name, cls, prio), n in sorted(seen.items()) if cls != "TS"))
except (OSError, IndexError):
    pass
EOF
}

if [ -n "$ANALYZE" ]; then
    analyze "$ANALYZE"
    exit $?
fi

[ ${#SDPS[@]} -gt 0 ] || { echo "give at least one --sdp" >&2; exit 2; }
[ -x "$BIN/lunalux-multiview" ] || { echo "no $BIN/lunalux-multiview" >&2; exit 1; }
if [ "$TILES" -le 4 ]; then LAYOUT=2x2; elif [ "$TILES" -le 9 ]; then LAYOUT=3x3; else LAYOUT=4x4; fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"

# shellcheck source=lib-gate-lock.sh
source "$(dirname "$0")/lib-gate-lock.sh"
gate_lock_acquire
echo "lx10-many-4k.sh (a $TILES-tile measurement) since $(date +%T)" > "$GATE_LOCK_INFO" 2>/dev/null

OUT="${RUNS:-$HOME/lunalux/scratch/lx10/runs}/$(date +%Y%m%d-%H%M%S)${LABEL:+-$LABEL}-$TILES"
mkdir -p "$OUT"
ARGS=(--layout "$LAYOUT" --no-nmos --iface "$IFACE" --duration "$DURATION"
      --codec-dir "$CODEC_DIR" --log "$OUT/wall.jsonl")
for ((i = 0; i < TILES; i++)); do
    ARGS+=(--sdp "${SDPS[i % ${#SDPS[@]}]}")
done
{
    echo "machine: $(hostname), $(uname -r); gpu: $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader 2>/dev/null)"
    echo "tiles: $TILES 4K compressed ($LAYOUT), from ${#SDPS[@]} flow(s), round-robin; $DURATION s; label ${LABEL:-none}"
    echo "binary: $BIN/lunalux-multiview; codecs: $CODEC_DIR"
    echo "flows: $(for s in "${SDPS[@]}"; do grep -m1 '^c=' "$s" | cut -d' ' -f3; done | tr '\n' ' ')"
} > "$OUT/run.txt"
sed 's/^/    /' "$OUT/run.txt"

nvidia-smi --query-gpu=timestamp,utilization.gpu,clocks.gr --format=csv,noheader -l 1 \
    > "$OUT/gpu.csv" 2>/dev/null &
SMI=$!
cat /proc/net/snmp > "$OUT/before-snmp.txt"
head -1 /proc/stat > "$OUT/before-stat.txt"
timeout $((DURATION + 60)) "$BIN/lunalux-multiview" "${ARGS[@]}" > "$OUT/wall.txt" 2>&1 &
TIMEOUT=$!
sleep 8
WALL=$(pgrep -P "$TIMEOUT" | head -1)
[ -n "$WALL" ] && ps -L -o tid,cls,rtprio,comm -p "$WALL" > "$OUT/threads.txt" 2>/dev/null
wait "$TIMEOUT"
echo "wall exit: $?" >> "$OUT/run.txt"
cat /proc/net/snmp > "$OUT/after-snmp.txt"
head -1 /proc/stat > "$OUT/after-stat.txt"
kill "$SMI" 2>/dev/null
gate_lock_release

echo "==> $OUT"
analyze "$OUT"
