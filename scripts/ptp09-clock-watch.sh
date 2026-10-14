#!/bin/bash
# PTP-09: what a Mac's PTP clock does for 45 s, and why it leaves lock.
#
#   scripts/ptp09-clock-watch.sh <machine> <label> [interface]
#
#   machine   prawnstar (this Mac) or lab-brat (over ssh)
#   label     what else the machine is doing: idle, wall, cpu, cpu-step;
#             `cpu` loads every core (`yes`) for the run: a busy machine;
#             `cpu-step` loads them from 15 s to 30 s;
#             `wall` runs a 2x2 wall here of patterns sent from the other Mac
#             (machine to machine), on 239.21.39.1-4:5031: two 1080p60 and
#             two 720p60, ~7.6 Gb/s, bench day's wall 1; `wall-full` is four
#             1080p60, ~10.4 Gb/s — more than a 10G port carries
#   interface the PTP NIC; default: en5 on prawnstar, en0 on lab-brat
#
# Side by side, for the same 45 s:
#
#   host.txt      the machine's own clock — the engine's follower, read from
#                 the shared region (`ptpwatch --host-clock --events`), every
#                 250 ms, with one `event` line per lock lost, regained, step
#   engine.jsonl  the engine's /api/v1/ptp once a second (state, filtered
#                 offset, path delay, frequency; the last has 30 s of trend)
#   follower.txt  a follower of this branch (`ptpwatch --interface ... --events
#                 --csv`): one line per event as it happens, the summary, and
#                 every sample with the facts that explain it (the Sync's gap,
#                 how late it was read, the grandmaster's own time jump, the
#                 newest raw path delay)
#   brain.txt     the-brain's hardware-stamped follower on the same
#                 grandmaster, once a second (its /api/v1/ptp, read-only): the
#                 reference — a grandmaster that moves, moves there too
#
# The machine's gate lock is held for the run (scripts/ptp09-on-machine.sh).
# Nothing is installed: on lab-brat the binary runs from
# ~/lunalux/scratch/PTP-09. Evidence:
# fixtures/validation/ptp09-<machine>-<label>-<time>/.
set -u
cd "$(dirname "$0")/.."

MACHINE=${1:?machine: prawnstar or lab-brat}
LABEL=${2:?label: idle, wall, cpu, ...}
SECS=45
case "$MACHINE" in
    prawnstar) IFACE=${3:-en5} ;;
    lab-brat) IFACE=${3:-en0} ;;
    *) echo "unknown machine $MACHINE" >&2; exit 2 ;;
esac
STAMP=$(date +%Y%m%d-%H%M%S)
OUT="fixtures/validation/ptp09-$MACHINE-$LABEL-$STAMP"
SCRATCH="lunalux/scratch/PTP-09"
mkdir -p "$OUT"

cargo build --release -q -p lunalux-ptpwatch || exit 1

BRAIN_PID=""
cleanup() {
    [ -n "$BRAIN_PID" ] && kill "$BRAIN_PID" 2>/dev/null
    wait 2>/dev/null
}
trap cleanup EXIT INT TERM HUP

# the-brain, once a second, for the run. A GET; nothing there changes.
watch_brain() {
    local end=$(( $(date +%s) + SECS + 2 ))
    while [ "$(date +%s)" -le "$end" ]; do
        printf '%s ' "$(date +%s)"
        ssh -o ConnectTimeout=3 the-brain "curl -s -m 1 127.0.0.1:7810/api/v1/ptp" \
            2>/dev/null || printf '{}'
        echo
        sleep 1
    done
}

# `wall`: four patterns from the other Mac, started first and outlasting
# the run (R-50: a receiver starts after its sender is sending), and the
# SDPs the wall here reads. The installed binaries; nothing is installed.
case "$MACHINE" in
    prawnstar) OTHER=lab-brat OTHER_IFACE=en0 ;;
    lab-brat) OTHER=prawnstar OTHER_IFACE=en5 ;;
esac
PATTERN_PID=""
stop_patterns() {
    [ -n "$PATTERN_PID" ] && kill "$PATTERN_PID" 2>/dev/null
    if [ "$OTHER" = lab-brat ]; then
        ssh lab-brat "pkill -f '[P]TP-09 pattern'" 2>/dev/null
    else
        pkill -f '[P]TP-09 pattern' 2>/dev/null
    fi
    true
}
case "$LABEL" in
    wall) SIZES=(1920x1080 1920x1080 1280x720 1280x720) ;;
    wall-full) SIZES=(1920x1080 1920x1080 1920x1080 1920x1080) ;;
    *) SIZES=() ;;
esac
if [ ${#SIZES[@]} -gt 0 ]; then
    PAT='~/Applications/LunaLux/bin/lunalux-pattern'
    run_other() {
        if [ "$OTHER" = lab-brat ]; then ssh lab-brat "$1"; else bash -c "$1"; fi
    }
    SEND=""
    for n in 1 2 3 4; do
        size=${SIZES[$((n - 1))]}
        run_other "$PAT bars --size $size --rate 60 --dest 239.21.39.$n:5031 \
            --iface $OTHER_IFACE --no-nmos --sdp-only" > "$OUT/tile$n.sdp" || exit 1
        SEND="$SEND $PAT bars --size $size --rate 60 --dest 239.21.39.$n:5031 \
            --iface $OTHER_IFACE --no-nmos --name 'PTP-09 pattern $n' \
            --duration $((SECS + 25)) --interval 10 &"
    done
    run_other "$SEND wait" > "$OUT/patterns.txt" 2>&1 &
    PATTERN_PID=$!
    trap 'cleanup; stop_patterns' EXIT INT TERM HUP
    sleep 5
fi

echo "==> $MACHINE, $LABEL, $SECS s on $IFACE -> $OUT"
case "$MACHINE" in
    prawnstar)
        watch_brain > "$OUT/brain.jsonl" &
        BRAIN_PID=$!
        bash scripts/ptp09-on-machine.sh "$PWD/target/release/lunalux-ptpwatch" \
            "$IFACE" "$MACHINE" "$LABEL" "$SECS" "$PWD/$OUT"
        ;;
    lab-brat)
        ssh lab-brat "mkdir -p ~/$SCRATCH" || exit 1
        scp -q target/release/lunalux-ptpwatch scripts/lib-gate-lock.sh \
            scripts/ptp09-on-machine.sh "lab-brat:$SCRATCH/" || exit 1
        if [ ${#SIZES[@]} -gt 0 ]; then
            ssh lab-brat "mkdir -p ~/$SCRATCH/out" && scp -q "$OUT"/tile?.sdp "lab-brat:$SCRATCH/out/" || exit 1
        fi
        watch_brain > "$OUT/brain.jsonl" &
        BRAIN_PID=$!
        ssh lab-brat "bash ~/$SCRATCH/ptp09-on-machine.sh ~/$SCRATCH/lunalux-ptpwatch \
            $IFACE $MACHINE $LABEL $SECS ~/$SCRATCH/out" || exit 1
        scp -q "lab-brat:$SCRATCH/out/*" "$OUT/" || exit 1
        ssh lab-brat "rm -rf ~/$SCRATCH/out"
        ;;
esac
wait "$BRAIN_PID" 2>/dev/null
BRAIN_PID=""
stop_patterns
python3 scripts/ptp09-trim.py "$OUT"

echo "==> events (follower)"
grep '^event' "$OUT/follower.txt" || echo "(none)"
echo "==> events (host clock)"
grep '^event' "$OUT/host.txt" || echo "(none)"
echo "==> $OUT"
