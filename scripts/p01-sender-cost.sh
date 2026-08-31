#!/bin/bash
# P-01's measurement: what one 1080p60 send costs this machine, split by
# thread, on whichever interface you point it at.
#
#   bash scripts/p01-sender-cost.sh <label> <iface> <dest> [seconds]
#
# Writes one folder per case under the evidence root: the tool's own JSON
# stats lines, per-thread CPU sampled once a second (`ps -M`), a `sample`
# profile of the whole process, and the environment it ran in. Nothing
# here starts or stops anything else on the machine.
#
# Run length is capped at 45 s deliberately (see CLAUDE.md): 45 s
# characterises every failure this project has had, and a longer run is
# the owner's call, not a session's.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

LABEL="${1:?usage: p01-sender-cost.sh <label> <iface> <dest> [seconds]}"
IFACE="${2:?missing interface}"
DEST="${3:?missing destination}"
SECS="${4:-40}"
if [ "$SECS" -gt 45 ]; then
    echo "p01: $SECS s exceeds the 45 s cap; run it at 45 or get the owner's go-ahead" >&2
    exit 1
fi

# Overridable so a before/after pair can be measured with two binaries
# built from two commits, rather than by rebuilding between runs.
BIN="${BIN:-target/release/lunalux-pattern}"
[ -x "$BIN" ] || { echo "p01: build first (cargo build --release)" >&2; exit 1; }

OUT="fixtures/validation/2026-08-30-p-01-sender-cost/$LABEL"
mkdir -p "$OUT"

# P-01's own harness left a `kill $LOADPIDS` in place that did not take,
# and orphaned load generators from exactly that gap cost TR-04 three days
# of contaminated measurements (twelve of them, 634% CPU). A trap is what
# a plain `kill` at the bottom of the script is not: it also fires on
# Ctrl-C or any early `exit`, not only the successful path, so the sender
# and the sampler below never survive this script by accident.
cleanup() {
    [ -n "${SAMPLER:-}" ] && kill "$SAMPLER" 2>/dev/null
    [ -n "${PID:-}" ] && kill "$PID" 2>/dev/null
}
trap cleanup EXIT INT TERM

# Bash defers a pending trap until the *foreground* command it is blocked
# on returns — so a plain `sleep N` here would sit on a signal for up to N
# seconds before cleanup ran. `wait` on a backgrounded sleep does not: it
# is interrupted immediately, which is what makes the trap above actually
# fire promptly instead of just being correct on paper.
sleep_interruptibly() { sleep "$1" & wait $!; }

{
    date
    hostname
    sw_vers
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "case: $LABEL  iface=$IFACE dest=$DEST secs=$SECS"
    echo "binary: $BIN"
    sysctl -n hw.model machdep.cpu.brand_string hw.ncpu
    ifconfig "$IFACE"
    # What else the machine was doing. Recorded because it turned out to
    # matter: P-01 found twelve orphaned busy-loops from an abandoned
    # session eating 634% CPU, which had been silently taxing every
    # measurement on this Mac — TR-04's included — for three days.
    echo "--- load before the run"
    uptime
    # Two samples, and read the second: `top`'s first sample reports every
    # process at 0.0%, which looks exactly like an idle machine and is not
    # one.
    top -l 2 -n 8 -o cpu -stats pid,cpu,command 2>/dev/null | tail -10
} > "$OUT/env.txt" 2>&1

"$BIN" bars --size 1920x1080 --rate 60 --iface "$IFACE" --dest "$DEST" \
    --duration "$SECS" --interval 1 --json --sdp-out "$OUT/stream.sdp" \
    > "$OUT/stats.jsonl" 2> "$OUT/stderr.txt" &
PID=$!

# Let the pacer settle before anything is believed: the first second is
# socket setup and the first frame's lead-in, not steady state.
sleep_interruptibly 6

sample "$PID" 20 -f "$OUT/sample.txt" > "$OUT/sample-run.txt" 2>&1 &
SAMPLER=$!

: > "$OUT/threads.txt"
while kill -0 "$PID" 2>/dev/null; do
    { date +%s; ps -M "$PID"; echo; } >> "$OUT/threads.txt" 2>&1
    sleep_interruptibly 1
done
wait "$SAMPLER" 2>/dev/null
wait "$PID" 2>/dev/null

echo "p01: $OUT"
