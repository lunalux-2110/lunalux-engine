#!/bin/bash
# P-09 on prawnstar: one 40 s latency pattern, no --ptp, alone or beside a 2x2 wall. run-mac.sh LABEL [wall]
set -u
S=$(cd "$(dirname "$0")" && pwd)
TILES=${TILES:-$S/tiles}
ENGINE="/Users/engineer/Desktop/Project 2110/worktrees/P-09"
BIN="${BIN:-$ENGINE/target/release/lunalux-pattern}"
LABEL=$1; WALL=${2:-}
OUT=$S/runs/$(date +%H%M%S)-$LABEL; mkdir -p "$OUT"
. "$ENGINE/scripts/lib-gate-lock.sh"
gate_lock_acquire
echo "P-09 pattern run $LABEL since $(date +%H:%M:%S)" > "$GATE_LOCK_INFO" 2>/dev/null
trap 'kill $WPID 2>/dev/null; gate_lock_release' EXIT
WPID=""
# A quiet Mac: no cargo or rustc for 20 s (a plain build takes no lock).
quiet=0; for _ in $(seq 1 600); do
  if pgrep -x cargo >/dev/null || pgrep -x rustc >/dev/null || pgrep -f "target/(debug|release)/deps/" >/dev/null || pgrep -x obs >/dev/null; then quiet=0; else quiet=$((quiet+1)); fi
  [ $quiet -ge 20 ] && break; sleep 1
done
[ $quiet -ge 20 ] || { echo "prawnstar never went quiet"; exit 75; }
if [ -n "$WALL" ]; then
  ~/Applications/LunaLux/bin/lunalux-multiview --layout 2x2 --no-nmos --iface en5 --duration 58 \
    --log "$OUT/wall.jsonl" --sdp $TILES/tile1.sdp --sdp $TILES/tile2.sdp --sdp $TILES/tile3.sdp --sdp $TILES/tile4.sdp \
    > "$OUT/wall.txt" 2>&1 &
  WPID=$!; sleep 10
fi
{ date; uptime; ps -Ao pcpu,comm -r | head -8 | awk '{print $1, $NF}'; } > "$OUT/machine.txt"
"$BIN" latency --size 1920x1080 --rate 60 --dest 239.20.31.92:5004 --iface en5 --no-nmos \
  --duration 40 --interval 5 --log "$OUT/run.jsonl" > "$OUT/stdout.txt" 2> "$OUT/stderr.txt"
[ -n "$WPID" ] && wait $WPID
tail -1 "$OUT/stdout.txt" | cut -c1-110
