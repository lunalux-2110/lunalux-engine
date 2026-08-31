#!/bin/bash
# P-04's measurement: what *starting* and *stopping* a sender costs the
# streams already arriving on this machine.
#
#   bash scripts/p04-sender-startup.sh <arm> [streams] [receiver]
#
#     arm       quiet   — N streams arriving, nothing else happens (baseline)
#               start   — ...and a further sender starts half way through
#               restart — ...and that sender is then stopped and started again
#               steady  — N+1 senders from the beginning, receiver on N
#                         (isolates the extra sender's *steady state* from
#                         its transition: `start` minus `steady` is the
#                         transition's own cost)
#     streams   how many streams arrive (default 3, the count the owner
#               was running when the bench showed this)
#     receiver  viewer  — lunalux-viewer-dev on every stream: the owner's
#                         own configuration, and what the acceptance is
#                         written against. Totals only, printed on exit.
#               probe   — lunalux-probe on the first stream, 100 ms JSON
#                         lines: coarser coverage, but it says *when*
#                         something happened, which totals cannot.
#
# Everything runs on loopback. That is deliberate and it is also this
# harness's one real limitation: lo0 has no driver queue and no NIC, so
# the "does a burst of packets compete with the receivers for the same TX
# path" half of P-04's question is not askable here. Point it at a real
# interface (IFACE=en5) with the converter feeding the streams to ask that.
#
# Run length is capped at 45 s (CLAUDE.md), and every sender is given its
# own --duration as well as being killed by the trap, so nothing here can
# outlive the script — P-01 lost three days of measurements to load
# generators that did.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

ARM="${1:?usage: p04-sender-startup.sh <quiet|start|restart|steady> [streams] [receiver]}"
STREAMS="${2:-3}"
RECEIVER="${3:-viewer}"
IFACE="${IFACE:-lo0}"
SECS="${SECS:-30}"
if [ "$SECS" -gt 45 ]; then
    echo "p04: $SECS s exceeds the 45 s cap; get the owner's go-ahead" >&2
    exit 1
fi

PATTERN="${PATTERN:-target/release/lunalux-pattern}"
PROBE="${PROBE:-target/release/lunalux-probe}"
VIEWER="${VIEWER:-target/release/viewer-dev}"
for bin in "$PATTERN" "$PROBE" "$VIEWER"; do
    [ -x "$bin" ] || { echo "p04: build first (cargo build --release)" >&2; exit 1; }
done

OUT="fixtures/validation/2026-08-31-p-04-sender-startup/$ARM-$STREAMS-$RECEIVER"
mkdir -p "$OUT"

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT INT TERM
# A backgrounded sleep waited on, not a foreground one: bash defers a
# pending trap until the foreground command returns, so a plain `sleep`
# would sit on Ctrl-C for its whole duration (P-01 learned this here).
sleep_i() { sleep "$1" & wait $!; }

# The extra sender: the one whose start and stop is the whole subject.
NEW_GROUP=239.21.10.99
NEW_PORT=5099
new_sender() {
    "$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" --multicast-loop \
        --dest "$NEW_GROUP:$NEW_PORT" --ttl 1 --duration "$1" \
        --sdp-out "$OUT/new.sdp" --interval 1 --json --startup-timing \
        >> "$OUT/new.jsonl" 2>> "$OUT/new-timing.txt" &
    NEW=$!
    PIDS+=("$NEW")
}

{
    date
    hostname
    sw_vers
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "arm: $ARM  streams=$STREAMS receiver=$RECEIVER iface=$IFACE secs=$SECS"
    sysctl -n hw.model machdep.cpu.brand_string hw.ncpu
    ifconfig "$IFACE"
    echo "--- load before the run"
    uptime
    # The second sample, not the first: `top`'s first reports every
    # process at 0.0%, which looks exactly like an idle machine.
    top -l 2 -n 8 -o cpu -stats pid,cpu,command 2>/dev/null | tail -10
} > "$OUT/env.txt" 2>&1

# The streams that are already arriving — the converter's three, stood in
# for by this machine's own senders because the bench is not available.
BACKGROUND="$STREAMS"
[ "$ARM" = steady ] && BACKGROUND=$((STREAMS + 1))
SDPS=()
for i in $(seq 1 "$BACKGROUND"); do
    GROUP=239.21.10.$i
    PORT=$((5000 + i))
    [ "$i" -gt "$STREAMS" ] && { GROUP=$NEW_GROUP; PORT=$NEW_PORT; }
    "$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" --multicast-loop \
        --dest "$GROUP:$PORT" --ttl 1 --duration $((SECS + 12)) \
        --sdp-out "$OUT/bg$i.sdp" --interval 1 --json \
        > "$OUT/bg$i.jsonl" 2> "$OUT/bg$i.err" &
    PIDS+=($!)
    [ "$i" -le "$STREAMS" ] && SDPS+=(--sdp "$OUT/bg$i.sdp")
done
# Long enough for every sender's pacer to settle before anything is
# believed, and for the streams to exist before the receiver joins them.
sleep_i 6

if [ "$RECEIVER" = viewer ]; then
    "$VIEWER" "${SDPS[@]}" --iface "$IFACE" --duration "$SECS" \
        > "$OUT/receiver.out" 2> "$OUT/receiver.err" &
else
    "$PROBE" live "$OUT/bg1.sdp" --iface "$IFACE" --duration "$SECS" \
        --interval 0.1 --json > "$OUT/receiver.jsonl" 2> "$OUT/receiver.err" &
fi
RX=$!
PIDS+=("$RX")

# What the whole machine was doing while it happened, once a second.
: > "$OUT/threads.txt"
(
    while kill -0 "$RX" 2>/dev/null; do
        { date +%s; ps -eo pid=,pcpu=,ucomm= | grep -E 'lunalux|viewer-dev' | grep -v grep; echo; } \
            >> "$OUT/threads.txt" 2>&1
        sleep 1
    done
) &
SAMPLER=$!
PIDS+=("$SAMPLER")

: > "$OUT/events.txt"
stamp() { echo "$(python3 -c 'import time; print(f"{time.time():.3f}")') $1" >> "$OUT/events.txt"; }
stamp "receiver-started"

case "$ARM" in
    start)
        sleep_i $((SECS / 2))
        stamp "new-sender-start"
        new_sender $((SECS / 2))
        ;;
    restart)
        # Start, let it settle, stop it the way an operator does, and
        # start it again straight after: the sequence the owner reports
        # as "hiccups and missed marker frames".
        sleep_i $((SECS / 4))
        stamp "new-sender-start"
        new_sender $((SECS / 2))
        sleep_i $((SECS / 4))
        stamp "new-sender-stop"
        kill -TERM "$NEW" 2>/dev/null
        wait "$NEW" 2>/dev/null
        stamp "new-sender-stopped"
        new_sender $((SECS / 4))
        stamp "new-sender-restarted"
        ;;
esac

wait "$RX" 2>/dev/null
stamp "receiver-finished"
kill "$SAMPLER" 2>/dev/null
echo "p04: $OUT"
