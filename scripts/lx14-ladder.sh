#!/bin/bash
# LX-14: is the real-time ladder safe? The wall receiving four tiles while
# this box sends three 1080p60 patterns and the PyroWave re-send — ~8.1 Gb/s
# out, a shape that fits 10 GbE (MV-22: both re-sends and the rows do not).
#
# Run on the Linux box:
#
#   bash scripts/lx14-ladder.sh [lx11 options]
#
# Each run is lx11-linux-resend.sh's own 45 s run; its folder has the
# per-tile loss and the layers. What this adds is `ladder.txt` there: each
# sender thread's class as the kernel reports it, so a run says the pacers
# really were at SCHED_FIFO 20 while the tiles were received.
#
# There is no "pacers demoted" comparison, and it cannot be done from
# outside: the kernel refuses to change the scheduling of a process whose
# permitted capabilities exceed the caller's (commoncap's cap_safe_nice),
# and every capped LunaLux binary holds cap_sys_nice. `chrt` against them
# is EPERM without root (tried 2026-09-30).
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
LOG=$(mktemp)
bash "$HERE/lx11-linux-resend.sh" --pattern-rows --no-raw "$@" >"$LOG" 2>&1 &
RUN=$!

# The wall's folder, once the script has made it.
OUT=""
for _ in $(seq 1 1200); do
    OUT=$(sed -n 's/^==> \(\/.*lx11\/[0-9-]*\)$/\1/p' "$LOG" | head -1)
    [ -n "$OUT" ] && pgrep -x lunalux-multivi >/dev/null && break
    sleep 1
done
[ -n "$OUT" ] || { echo "the wall never started"; cat "$LOG"; exit 1; }
sleep 6

senders() {
    local pid t
    for pid in $(pgrep -x lunalux-multivi) $(pgrep -x lunalux-pattern); do
        for t in /proc/"$pid"/task/*; do
            [ "$(cat "$t/comm" 2>/dev/null)" = lunalux-tx ] && echo "${t##*/}"
        done
    done
}
{
    echo "# the senders' pacers, $(date +%T)"
    for t in $(senders); do echo "$t $(chrt -p "$t" | tr '\n' ' ')"; done
} >"$OUT/ladder.txt" 2>&1

wait "$RUN"
cat "$LOG"
cat "$OUT/ladder.txt"
rm -f "$LOG"
