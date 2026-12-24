#!/usr/bin/env bash
# R-50 — a join always takes. Join and leave one stream N times on a
# receiver, and count the joins that received nothing.
#
# Run on Mac A. Mac A sends; the receivers are driven over ssh:
#
#   bash scripts/r50-joins.sh RUN HOST PATH [HOST PATH ...]
#       HOST  Mac B | the Linux box
#       PATH  bpf | socket          (the Linux box has only the socket path)
#   Several HOST PATH pairs run at the same time, against the same sender.
#
#   bash scripts/r50-joins.sh --summary DIR     # the table for a run
#
# Environment:
#   R50_JOINS  joins per receiver (50)      R50_SECS  seconds each (5)
#   R50_DEST   group:port (239.20.50.1:5004 — R-50's own group)
#   R50_SIZE   (1280x720)   R50_RATE (50)
#   R50_PROBE_MAC, R50_PROBE_LINUX   the receivers' probe binary (default:
#              the installed one — ~/Applications/LunaLux/bin on Mac B,
#              ~/.local/bin on the Linux box), for a build not yet installed
#
# What a run leaves, under fixtures/validation/r50-<day>/<RUN>/:
#   tx.sdp tx.out tx.err             the sender (Mac A)
#   <host>-<path>/join-NN.jsonl      each join's stats lines (every 250 ms)
#   <host>-<path>/join-NN.err        what the probe said on stderr
#   <host>-<path>/times.txt          each join's start and end, wall clock
#   Mac B-<path>/igmp.txt         every IGMP packet on Mac B's link
#
# Rules kept: the sender has a --duration that covers the whole run,
# --no-nmos, a group nothing else uses, nothing toward a converter.
# Mac B runs inside this held ssh session (its Local Network privacy
# refuses a detached process) and never runs python3.
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1

HERE=$(cd "$(dirname "$0")/.." && pwd)
JOINS=${R50_JOINS:-50}
SECS=${R50_SECS:-5}
DEST=${R50_DEST:-239.20.50.1:5004}
SIZE=${R50_SIZE:-1280x720}
RATE=${R50_RATE:-50}
SSH=(ssh -o ConnectTimeout=10 -o BatchMode=yes)
TX_BIN=$HOME/Applications/LunaLux/bin/lunalux-pattern
TX_IFACE=en5

summary() {
    python3 - "$1" <<'EOF'
import json, os, sys
root = sys.argv[1]
for rx in sorted(d for d in os.listdir(root) if os.path.isdir(os.path.join(root, d))):
    dir_ = os.path.join(root, rx)
    joins = sorted(f for f in os.listdir(dir_) if f.startswith("join-") and f.endswith(".jsonl"))
    empty, firsts = [], []
    for name in joins:
        first, placed = None, 0
        for line in open(os.path.join(dir_, name)):
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if "packets_placed" not in row:
                continue
            placed = max(placed, row["packets_placed"])
            if first is None and row["packets_placed"] > 0:
                first = row.get("elapsed_ms")
        if placed == 0:
            empty.append(name[5:7])
        elif first is not None:
            firsts.append(first)
    firsts.sort()
    got = len(joins) - len(empty)
    line = f"{rx:18} {got:3} of {len(joins):3} received"
    if firsts:
        line += (f"   first stats line with packets: {firsts[0]}–{firsts[-1]} ms"
                 f" (median {firsts[len(firsts)//2]} ms)")
    if empty:
        line += "   NOTHING: joins " + " ".join(empty)
    print(line)
EOF
}

if [ "${1:-}" = "--summary" ]; then
    summary "$2"
    exit
fi

[ $# -ge 3 ] && [ $(( ($# - 1) % 2 )) -eq 0 ] || {
    sed -n 2,14p "$0"
    exit 2
}
RUN=$1
shift
OUT=$HERE/fixtures/validation/r50-$(date +%Y%m%d)/$RUN
mkdir -p "$OUT"

# Start from a known state: no stray pattern or probe on any of the three.
pkill -f lunalux-pattern 2>/dev/null
"${SSH[@]}" ${LUNALUX_MAC_B} 'pkill -f lunalux-probe; pkill -f lunalux-pattern; true'
"${SSH[@]}" ${LUNALUX_LINUX} 'pkill -f lunalux-probe; pkill -f lunalux-pattern; true'

"$TX_BIN" bars --size "$SIZE" --rate "$RATE" --dest "$DEST" --iface "$TX_IFACE" \
    --no-nmos --name "r50-$RUN" --sdp-only --sdp-out "$OUT/tx.sdp" >/dev/null 2>&1 || {
    echo "r50: could not write the SDP" >&2
    exit 1
}
# Long enough for every join plus each probe's start-up and the ssh trips.
TX_SECS=$(( JOINS * (SECS + 2) + 30 ))
"$TX_BIN" bars --size "$SIZE" --rate "$RATE" --dest "$DEST" --iface "$TX_IFACE" \
    --no-nmos --name "r50-$RUN" --duration "$TX_SECS" --json >"$OUT/tx.out" 2>"$OUT/tx.err" &
TX_PID=$!
trap 'kill $TX_PID 2>/dev/null' EXIT
sleep 2
kill -0 $TX_PID 2>/dev/null || {
    echo "r50: the sender did not start:" >&2
    cat "$OUT/tx.err" >&2
    exit 1
}
echo "r50 $RUN: sending $SIZE@$RATE to $DEST from ${LUNALUX_MAC_A} for up to ${TX_SECS}s"

# The receiver half, copied to the far machine and run there. Arguments:
# probe binary, interface, path, joins, seconds, whether to capture IGMP.
# It works in the folder it is given and leaves nothing behind but that.
cat >"$OUT/remote.sh" <<'REMOTE'
probe=$1 iface=$2 path=$3 joins=$4 secs=$5 igmp=$6 dir=$7
cd "$dir" || exit 1
now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
if [ "$igmp" = 1 ]; then
    tcpdump -i "$iface" -n -tt -l igmp >igmp.txt 2>igmp.err &
    tcpdump_pid=$!
    sleep 1
fi
: >times.txt
for i in $(seq -w 1 "$joins"); do
    start=$(now)
    LUNALUX_RX_PATH=$path "$probe" live tx.sdp --iface "$iface" --duration "$secs" \
        --interval 0.25 --json --no-audio >"join-$i.jsonl" 2>"join-$i.err"
    code=$?
    echo "$i $start $(now) exit=$code" >>times.txt
done
[ -n "${tcpdump_pid:-}" ] && kill "$tcpdump_pid" 2>/dev/null
sleep 0.5
rm -f remote.sh
tar -cf - .
cd / && rm -rf "$dir"
REMOTE

pids=()
while [ $# -ge 2 ]; do
    host=$1 path=$2
    shift 2
    case $host in
    ${LUNALUX_MAC_B}) probe=${R50_PROBE_MAC:-'$HOME/Applications/LunaLux/bin/lunalux-probe'} iface=en0 igmp=1 ;;
    ${LUNALUX_LINUX}) probe=${R50_PROBE_LINUX:-'$HOME/.local/bin/lunalux-probe'} iface=ens6 igmp=0 ;;
    *) echo "r50: unknown host $host" >&2; exit 2 ;;
    esac
    rx=$OUT/$host-$path
    mkdir -p "$rx"
    remote_dir=/tmp/r50-$RUN-$path
    (
        "${SSH[@]}" "$host" "rm -rf $remote_dir && mkdir -p $remote_dir" &&
            scp -q -o BatchMode=yes "$OUT/remote.sh" "$OUT/tx.sdp" "$host:$remote_dir/" &&
            "${SSH[@]}" "$host" "bash $remote_dir/remote.sh $probe $iface $path $JOINS $SECS $igmp $remote_dir" |
            tar -xf - -C "$rx"
        echo "r50 $RUN: $host $path done ($(ls "$rx" | grep -c '^join-.*jsonl') joins)"
    ) &
    pids+=($!)
done
for p in "${pids[@]}"; do wait "$p"; done
kill $TX_PID 2>/dev/null
wait $TX_PID 2>/dev/null
echo
summary "$OUT"
