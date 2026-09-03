#!/bin/bash
# G-01's measurement: 30 s of one `lunalux-pattern` pattern at 1080p60
# into a real `lunalux-probe live` over unicast loopback, with PNG
# snapshots — the brief's acceptance run, and the baseline it is compared
# against.
#
#   bash scripts/g01-loopback.sh <case> <pattern> [pattern args...]
#
#   bash scripts/g01-loopback.sh baseline-bars bars
#   bash scripts/g01-loopback.sh grid-scroll2 grid --scroll 2
#
# Writes one folder per case under the evidence root: both tools' `--json`
# stats lines, the generated SDP, the receiver's PNG snapshots, and the
# environment it ran in. Run the static-pattern baseline and the grid back
# to back on an otherwise idle machine — "beyond the static pattern's
# baseline" is only a comparison if both halves saw the same machine.
#
# Fixed at 30 s: the brief's own acceptance length, and inside the
# project's 45 s bench-run cap (see CLAUDE.md — a longer run is the
# owner's call, not a session's).
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

CASE="${1:?usage: g01-loopback.sh <case> <pattern> [pattern args...]}"
shift
[ $# -ge 1 ] || { echo "g01: name a pattern (bars, grid, ...)" >&2; exit 1; }
SECS=30
OUT="fixtures/validation/2026-09-03-g-01-scrolling-grid/$CASE"
PORT=$((41000 + RANDOM % 2000))

for bin in lunalux-probe lunalux-pattern; do
    [ -x "target/release/$bin" ] || {
        echo "g01: build first (cargo build --release -p lunalux-pattern -p lunalux-probe)" >&2
        exit 1
    }
done
mkdir -p "$OUT/png"

# Both tools read the settings file unless told otherwise, and a developer
# whose own config names an interface would be measuring something CI
# could never reproduce. `lunalux-config` never creates a file, so a path
# that is deliberately absent means "built-in defaults and nothing else".
export LUNALUX_CONFIG=/tmp/lunalux-tests-deliberately-absent-settings.toml

# A trap rather than a `kill` at the bottom: this also fires on Ctrl-C and
# on any early exit, which is what keeps a sender from surviving the
# script and taxing the next measurement (the orphaned-load-generator
# failure P-01 and TR-04 both paid for).
cleanup() {
    [ -n "${SENDER:-}" ] && kill "$SENDER" 2>/dev/null
    [ -n "${PROBE:-}" ] && kill "$PROBE" 2>/dev/null
}
trap cleanup EXIT INT TERM

{
    date
    hostname
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "case: $CASE  pattern: $*  secs=$SECS port=$PORT"
    sysctl -n hw.model machdep.cpu.brand_string hw.ncpu
    echo "--- load before the run"
    uptime
    # `top`'s first sample reports every process at 0.0%, which looks
    # exactly like an idle machine and is not one; read the second.
    top -l 2 -n 8 -o cpu -stats pid,cpu,command 2>/dev/null | tail -10
} > "$OUT/env.txt" 2>&1

./target/release/lunalux-probe live --addr 127.0.0.1 --port "$PORT" \
    --width 1920 --height 1080 --json --interval 1 --duration "$SECS" \
    --png-every 450 --png-on-damage --png-dir "$OUT/png" \
    > "$OUT/probe.jsonl" 2> "$OUT/probe-stderr.txt" &
PROBE=$!

# Nothing is sent to a socket that does not exist yet: wait for the
# receiver's own "joined" line, the same handshake the self-interop tests
# use.
for _ in $(seq 1 100); do
    grep -q "probe live: joined" "$OUT/probe-stderr.txt" 2>/dev/null && break
    sleep 0.1 & wait $!
done

# Outlives the receiver's deadline on purpose, like a real source that
# never stops on its own — so the run ends the way M2-05 describes rather
# than with the sender politely bowing out first.
./target/release/lunalux-pattern "$@" --size 1920x1080 --rate 60 \
    --dest "127.0.0.1:$PORT" --sdp-out "$OUT/stream.sdp" \
    --duration $((SECS + 5)) --interval 1 --json \
    > "$OUT/pattern.jsonl" 2> "$OUT/pattern-stderr.txt" &
SENDER=$!

wait "$PROBE"
PROBE_STATUS=$?
kill "$SENDER" 2>/dev/null
wait "$SENDER" 2>/dev/null
echo "probe exit: $PROBE_STATUS" >> "$OUT/env.txt"
echo "g01: $CASE -> $OUT (probe exit $PROBE_STATUS)"
