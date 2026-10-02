#!/bin/bash
# P-09: one pattern run under the-brain's gate lock. run.sh LABEL SECS [extra pattern flags...]
set -u
LABEL=$1; SECS=$2; shift 2
BIN=${BIN:-$HOME/.local/bin/lunalux-pattern}
OUT=$HOME/scratch/p09/runs/$(date +%H%M%S)-$LABEL; mkdir -p "$OUT"
exec 9>/tmp/lunalux-gate.lock
[ -n "${NOLOCK:-}" ] || flock -w 900 9 || { echo "no lock"; exit 75; }
[ -n "${NOLOCK:-}" ] || echo "P-09 pattern run $LABEL from $(hostname -s) since $(date +%H:%M:%S)" > /tmp/lunalux-gate.lock.info
if [ -n "${STRESS:-}" ]; then
  "$BIN" bars --size 1920x1080 --rate 60 --dest 239.20.31.91:5004 --iface ens6 --no-nmos --duration $((SECS+8)) $STRESS > "$OUT/stress.txt" 2>&1 &
  SPID=$!; sleep 3
fi
{ date; uptime; ps -eo pcpu,comm --sort=-pcpu | head -8; } > "$OUT/machine.txt"
echo "$BIN latency --size 1920x1080 --rate 60 --dest 239.20.31.90:5004 --iface ens6 --overlay ${OVERLAY:-off} --no-nmos --duration $SECS --interval 5 --log $OUT/run.jsonl $*" > "$OUT/cmd.txt"
"$BIN" latency --size 1920x1080 --rate 60 --dest 239.20.31.90:5004 --iface ens6 --overlay ${OVERLAY:-off} --no-nmos \
  --duration "$SECS" --interval 5 --log "$OUT/run.jsonl" "$@" > "$OUT/stdout.txt" 2> "$OUT/stderr.txt"
echo "exit $?" >> "$OUT/stderr.txt"
[ -n "${SPID:-}" ] && wait $SPID
flock -u 9
echo "== $OUT"; grep -h "skipped\|WARN\|ptp:" "$OUT/stdout.txt" "$OUT/stderr.txt" | tail -8
