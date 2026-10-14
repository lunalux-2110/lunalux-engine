#!/bin/bash
# PTP-09: the part of scripts/ptp09-clock-watch.sh that runs on the
# machine being measured — prawnstar from the worktree, lab-brat from
# ~/lunalux/scratch/PTP-09. Not run by hand.
#
#   ptp09-on-machine.sh <ptpwatch> <interface> <machine> <label> <seconds> <out>
#
# Holds the machine's gate lock for the run. `cpu` loads every core with
# `yes` for the run and stops them after; `cpu-step` loads them from 15 s
# to 30 s, so the run sees a machine get busy and go quiet again; `wall`
# (and `wall-full`) runs a 2x2 lunalux-multiview (the installed one) on the tile SDPs in
# $OUT/tile?.sdp for the run, from 5 s before it.
set -u
BIN=$1 IFACE=$2 MACHINE=$3 LABEL=$4 SECS=$5 OUT=$6
cd "$(dirname "$0")"
mkdir -p "$OUT"

source ./lib-gate-lock.sh
LOAD_PIDS=""
POLL_PID=""
finish() {
    for pid in $LOAD_PIDS $POLL_PID; do kill "$pid" 2>/dev/null; done
    wait 2>/dev/null
    gate_lock_release
}
gate_lock_acquire
# gate_lock_acquire sets its own EXIT trap; ours goes after it (N-31).
trap finish EXIT INT TERM HUP

if [ "$LABEL" = cpu ]; then
    for _ in $(seq "$(sysctl -n hw.ncpu)"); do
        yes > /dev/null &
        LOAD_PIDS="$LOAD_PIDS $!"
    done
    sleep 1
fi

if [ "$LABEL" = wall ] || [ "$LABEL" = wall-full ]; then
    WALL=(~/Applications/LunaLux/bin/lunalux-multiview --layout 2x2 --iface "$IFACE"
          --no-nmos --stats on --name "PTP-09 wall" --duration $((SECS + 8)))
    for tile in 1 2 3 4; do WALL+=(--sdp "$OUT/tile$tile.sdp"); done
    "${WALL[@]}" > "$OUT/wall.txt" 2>&1 &
    LOAD_PIDS="$LOAD_PIDS $!"
    sleep 5
fi

# The engine's own view once a second: `<unix s> <its /api/v1/ptp JSON>`.
(
    end=$(( $(date +%s) + SECS ))
    while [ "$(date +%s)" -lt "$end" ]; do
        printf '%s ' "$(date +%s)"
        curl -s -m 1 127.0.0.1:7810/api/v1/ptp || printf '{}'
        echo
        sleep 1
    done
) > "$OUT/engine.jsonl" 2>/dev/null &
POLL_PID=$!

date -u '+start %Y-%m-%dT%H:%M:%SZ' > "$OUT/marks.txt"
"$BIN" --host-clock --events --seconds "$SECS" > "$OUT/host.txt" 2>&1 &
HOST_PID=$!
if [ "$LABEL" = cpu-step ]; then
    (
        sleep 15
        pids=""
        for _ in $(seq "$(sysctl -n hw.ncpu)"); do
            yes > /dev/null &
            pids="$pids $!"
        done
        date -u '+load-on %Y-%m-%dT%H:%M:%SZ' >> "$OUT/marks.txt"
        sleep 15
        kill $pids
        date -u '+load-off %Y-%m-%dT%H:%M:%SZ' >> "$OUT/marks.txt"
    ) &
    LOAD_PIDS="$LOAD_PIDS $!"
fi
"$BIN" --interface "$IFACE" --events --csv --warmup-samples 0 --machine "$MACHINE" \
    --record "$OUT/wire.txt" --seconds "$SECS" > "$OUT/follower.txt" 2>&1
wait "$HOST_PID" "$POLL_PID" 2>/dev/null
POLL_PID=""
date -u '+end %Y-%m-%dT%H:%M:%SZ' >> "$OUT/marks.txt"
