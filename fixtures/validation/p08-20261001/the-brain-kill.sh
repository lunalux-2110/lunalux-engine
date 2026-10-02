#!/usr/bin/env bash
# P-08 on the-brain: a pattern's parent kill -9'd -> the pattern stops.
# Run ON the-brain with this branch's binary:  bash the-brain-kill.sh BIN
# Two shapes: Settings' (--no-nmos: _exit) and a terminal's (advertised on
# the installed engine's node: clean stop, off the node). ~10 s, loopback.
set -u
BIN=$1
# The node's own IS-04 list, not the engine document: that one is a
# routing poll a few seconds old.
NODE=${NODE:-http://10.0.0.155:7811}
engine_has() { curl -s --max-time 2 "$NODE/x-nmos/node/v1.3/senders" | grep -c "$1"; }
for shape in no-nmos advertised; do
  sleep 60 & PARENT=$!
  args=(bars --size 64x36 --rate 30 --dest 127.0.0.1:45999 --sdp-out /dev/null --duration 30 --watch-parent "$PARENT")
  if [ "$shape" = no-nmos ]; then args+=(--no-nmos); else args+=(--label "P-08 parent test"); fi
  "$BIN" "${args[@]}" >/dev/null 2>"/tmp/p08-$shape.err" & CHILD=$!
  sleep 2
  echo "== $shape: pattern $CHILD watching $PARENT; on the node: $(engine_has 'P-08 parent test')"
  t0=$(date +%s.%N); kill -9 "$PARENT"; wait "$CHILD"; code=$?; t1=$(date +%s.%N)
  echo "   parent kill -9'd; pattern exited $code after $(echo "$t1 - $t0" | bc) s; on the node: $(engine_has 'P-08 parent test')"
  echo "   it said: $(grep parent "/tmp/p08-$shape.err")"
  rm -f "/tmp/p08-$shape.err"
done
pgrep -fl "lunalux-pattern bars --size 64x36" || echo "no pattern left running"
