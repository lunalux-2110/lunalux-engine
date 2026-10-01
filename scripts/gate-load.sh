#!/bin/bash
# TEST-05's load, as a command, so "under load" names the same thing on
# every machine (TEST-07).
#
#   bash scripts/gate-load.sh start [-j N]   # two loaders, N cargo jobs each
#   bash scripts/gate-load.sh status         # are they running; the load now
#   bash scripts/gate-load.sh stop [--clean] # stop them (and delete their builds)
#
# Each loader is a copy of this tree, without `target/` or `.git`, under
# ~/lunalux/scratch/gate-load/<n>, looping TEST-05's recipe:
#
#   touch crates/st2110-core/src/lib.rs && cargo build --workspace --all-features --tests -j N
#
# The `touch` is the point: without it a loop is a no-op after its first
# build and the load never arrives (TEST-05). Each loader has its own
# `target/` (about 15 GB), because two builds sharing one wait on cargo's
# lock instead of loading the machine.
#
# `-j` defaults to half this machine's hardware threads, so the two loaders
# together ask for one job per thread on any machine. TEST-06 found the
# unbounded recipe gave load 40-50 on prawnstar (8 threads) and 85-125 on
# the-brain (16), which made "it failed under load" impossible to compare.
# What this gives on each is in TEST-07's SESSION-NOTES. `test-gate.sh`
# prints the 1-minute load at its start and end, which is the number to
# quote.
#
# Run the gate beside it with GATE_ANYWAY=1: the gate otherwise waits for
# these builds to finish, which they never do.
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BASE="${GATE_LOAD_DIR:-$HOME/lunalux/scratch/gate-load}"
LOADERS=2

threads() {
    nproc 2>/dev/null || sysctl -n hw.logicalcpu 2>/dev/null || echo 8
}

load_now() {
    if [ -r /proc/loadavg ]; then
        cut -d' ' -f1 /proc/loadavg
    else
        sysctl -n vm.loadavg | awk '{print $2}'
    fi
}

case "${1:-}" in
start)
    shift
    JOBS=$(( $(threads) / 2 ))
    [ "$JOBS" -lt 1 ] && JOBS=1
    while [ $# -gt 0 ]; do
        case "$1" in
            -j) JOBS="$2"; shift 2 ;;
            *) echo "unknown option: $1" >&2; exit 2 ;;
        esac
    done
    mkdir -p "$BASE"
    for n in $(seq "$LOADERS"); do
        dir="$BASE/$n"
        if [ -f "$dir/pid" ] && kill -0 "$(cat "$dir/pid")" 2>/dev/null; then
            echo "loader $n is already running (pid $(cat "$dir/pid"))"
            continue
        fi
        mkdir -p "$dir/src"
        rsync -a --delete --exclude target --exclude .git --exclude fixtures/validation \
            "$ROOT/" "$dir/src/"
        (
            cd "$dir/src" || exit 1
            while :; do
                touch crates/st2110-core/src/lib.rs
                cargo build --workspace --all-features --tests -j "$JOBS" >/dev/null 2>&1
            done
        ) > "$dir/log" 2>&1 &
        echo $! > "$dir/pid"
        echo "loader $n: pid $!, -j $JOBS, in $dir"
    done
    echo "$(threads) hardware threads; 1-minute load now $(load_now). The first builds are cold."
    ;;
status)
    for n in $(seq "$LOADERS"); do
        pidfile="$BASE/$n/pid"
        if [ -f "$pidfile" ] && kill -0 "$(cat "$pidfile")" 2>/dev/null; then
            echo "loader $n: running (pid $(cat "$pidfile"))"
        else
            echo "loader $n: not running"
        fi
    done
    echo "1-minute load $(load_now) on $(threads) threads"
    ;;
stop)
    for n in $(seq "$LOADERS"); do
        pidfile="$BASE/$n/pid"
        [ -f "$pidfile" ] || continue
        pid=$(cat "$pidfile")
        # The loop's subshell, then the cargo and rustc it started.
        pkill -P "$pid" 2>/dev/null
        kill "$pid" 2>/dev/null
        rm -f "$pidfile"
    done
    # Anything still building in a loader copy (BSD and GNU pkill both take -f).
    pkill -f "$BASE/[0-9]+/src" 2>/dev/null
    sleep 1
    pgrep -f "$BASE/" >/dev/null && pkill -9 -f "$BASE/" 2>/dev/null
    if [ "${2:-}" = "--clean" ]; then
        rm -rf "$BASE"
        echo "stopped; $BASE removed"
    else
        echo "stopped; the loader copies stay in $BASE (stop --clean removes them)"
    fi
    ;;
*)
    sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
    ;;
esac
