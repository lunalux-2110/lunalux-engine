#!/bin/bash
# P-09: one 40 s pattern run beside the standard 4-tile wall (lx11), all under one hold of the gate lock.
# wall.sh LABEL [pattern flags...]   (BIN= picks the pattern binary)
set -u
LABEL=$1; shift
exec 9>/tmp/lunalux-gate.lock
flock -w 900 9 || { echo "no lock"; exit 75; }
echo "P-09 pattern beside a wall ($LABEL) since $(date +%H:%M:%S)" > /tmp/lunalux-gate.lock.info
LOG=$HOME/scratch/p09/wall-$LABEL.log
GATE_LOCK_HELD=1 bash $HOME/lunalux/gate/P-09/scripts/lx11-linux-resend.sh --tile-sdps $HOME/scratch/p09/tiles --duration 60 > "$LOG" 2>&1 &
WALL=$!
for _ in $(seq 1 120); do pgrep -x lunalux-multivi >/dev/null && break; sleep 0.5; done
pgrep -x lunalux-multivi >/dev/null || { echo "the wall never started"; tail -20 "$LOG"; exit 1; }
sleep 8
NOLOCK=1 $HOME/scratch/p09/run.sh "$LABEL" 40 "$@"
wait $WALL
grep -E "^==> |lost|re-send —" "$LOG" | head -12
flock -u 9
