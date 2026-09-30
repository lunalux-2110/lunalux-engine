#!/bin/bash
# LX-14: is the real-time ladder safe? The wall receiving four tiles while
# this box sends three 1080p60 patterns and the PyroWave re-send — ~8.1 Gb/s
# out, a shape that fits 10 GbE (MV-22: both re-sends and the rows do not).
#
# Run on the-brain:
#
#   bash scripts/lx14-ladder.sh              # pacers at SCHED_FIFO 20, as shipped
#   bash scripts/lx14-ladder.sh --demote     # every lunalux-tx thread put back to
#                                            # ordinary priority once the wall is up
#
# The demotion needs no privilege: lowering one's own threads' class is
# allowed to any user. It is the comparison the ladder is judged against —
# the receive readers (FIFO 30) and sessions (25) are untouched either way.
# Each run is lx11-linux-resend.sh's own 45 s run; its folder has the
# per-tile loss and the layers. What this adds is `ladder.txt` there: each
# sender thread's class before and after, as the kernel reports it.
set -u
DEMOTE=""
if [ "${1:-}" = --demote ]; then DEMOTE=yes; shift; fi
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
    echo "# $([ -n "$DEMOTE" ] && echo demoted || echo as shipped), $(date +%T)"
    echo "## before"
    for t in $(senders); do echo "$t $(chrt -p "$t" | tr '\n' ' ')"; done
    if [ -n "$DEMOTE" ]; then
        for t in $(senders); do chrt -o -p 0 "$t" || echo "could not demote $t"; done
    fi
    echo "## after"
    for t in $(senders); do echo "$t $(chrt -p "$t" | tr '\n' ' ')"; done
} >"$OUT/ladder.txt" 2>&1

wait "$RUN"
cat "$LOG"
cat "$OUT/ladder.txt"
rm -f "$LOG"
