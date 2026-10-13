#!/bin/bash
# P-07's acceptance, on this machine: a real `lunalux-bench` launches a
# real viewer and a real sender, then is `kill -9`ed — the worst case,
# no signal and no chance for Bench to reap anything — and both children
# must be gone on their own, through `parent_watch.rs`'s `_exit`.
#
#   bash scripts/p07-parent-watch.sh
#
# Everything is on `lo0`: the pattern sender's multicast never leaves this
# machine, so the run costs the bench network nothing. It takes about
# twenty seconds, inside the project's 45 s cap (CLAUDE.md).
#
# Writes `/api/v1/ps` and `pgrep` before and after, plus how long each child
# took to follow Bench down, under the evidence folder below.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

OUT="fixtures/validation/2026-09-03-p-07-parent-watch-hard-exit"
PORT=$((39000 + RANDOM % 2000))
NODE_PORT=$((PORT + 1))
CFG="${TMPDIR:-/tmp}/lunalux-p07-config-$$.toml"

for bin in lunalux-bench viewer-dev lunalux-pattern; do
    [ -x "target/release/$bin" ] || {
        echo "p07: build first (cargo build --release -p lunalux-bench \
-p lunalux-viewer-dev -p lunalux-pattern)" >&2
        exit 1
    }
done
mkdir -p "$OUT"

# A pause that does not upset a shell whose `sleep` builtin is restricted;
# the same idiom scripts/g01-loopback.sh uses.
pause() { sleep "$1" & wait $!; }

# Anything this script started must not survive it — a stray sender is
# what P-01 and TR-04 both paid for. `BENCH` is deliberately not killed
# here on the success path: the whole point is that it is already dead.
cleanup() {
    [ -n "${BENCH:-}" ] && kill -9 "$BENCH" 2>/dev/null
    rm -f "$CFG"
}
trap cleanup EXIT INT TERM

{
    date
    hostname
    echo "commit: $(git rev-parse --short HEAD) $(git symbolic-ref --short HEAD 2>/dev/null)"
    echo "page port: $PORT  node port: $NODE_PORT  config: $CFG"
    sysctl -n hw.model machdep.cpu.brand_string
} > "$OUT/env.txt" 2>&1

./target/release/lunalux-bench --config "$CFG" --port "$PORT" \
    --node-port "$NODE_PORT" --iface lo0 --results "$OUT/results" \
    > "$OUT/bench-stdout.txt" 2>&1 &
BENCH=$!
echo "bench pid $BENCH"

for _ in $(seq 1 100); do
    curl -fsS "http://127.0.0.1:$PORT/api/v1/status" -o /dev/null 2>/dev/null && break
    pause 0.2
done
curl -fsS "http://127.0.0.1:$PORT/api/v1/status" -o /dev/null 2>/dev/null || {
    echo "p07: the page never answered on $PORT" >&2
    exit 1
}

# The Test Pattern Sender panel, with its "watch" box ticked: one
# `lunalux-pattern` and one `viewer-dev`, both spawned through Bench's own
# launcher, which is what puts `--watch-parent <bench pid>` on them.
curl -fsS -X POST "http://127.0.0.1:$PORT/api/v1/demo/start" \
    -d '{"pattern":"bars","channel":"","group_index":0,
         "width":640,"height":360,"rate":25,"watch":true}' \
    > "$OUT/demo-start.json" 2>&1
echo "demo/start: $(cat "$OUT/demo-start.json")"

# Wait for the viewer to actually exist, not just for the sender: the
# viewer is the process the wedge was found in.
for _ in $(seq 1 100); do
    pgrep -f 'target/release/viewer-dev' > /dev/null && break
    pause 0.2
done

curl -fsS "http://127.0.0.1:$PORT/api/v1/demo" > "$OUT/demo-state.json" 2>&1
curl -fsS "http://127.0.0.1:$PORT/api/v1/ps" > "$OUT/ps-before.json" 2>&1
pgrep -fl 'target/release/(viewer-dev|lunalux-pattern|lunalux-bench)' \
    > "$OUT/pgrep-before.txt" 2>&1
echo "--- before ---"; cat "$OUT/pgrep-before.txt"

VIEWER=$(pgrep -f 'target/release/viewer-dev' | head -1)
SENDER=$(pgrep -f 'target/release/lunalux-pattern' | head -1)
[ -n "$VIEWER" ] || { echo "p07: no viewer came up; nothing to prove" >&2; exit 1; }
[ -n "$SENDER" ] || { echo "p07: no sender came up; nothing to prove" >&2; exit 1; }

# Let the window get a few frames in, so the render loop is genuinely
# running when its parent is shot — an idle process proves less.
pause 3

kill -9 "$BENCH"
KILLED_AT=$(python3 -c 'import time; print(time.time())')
echo "--- kill -9 $BENCH at $KILLED_AT ---"

# Both pids are watched in one loop, not one after the other: polling the
# viewer to its 15 s deadline first would date the sender's death from
# whenever that loop happened to end, which is a measurement of this
# script and not of the sender.
VIEWER_GONE=never
SENDER_GONE=never
for _ in $(seq 1 150); do
    now=$(python3 -c 'import time; print(time.time())')
    [ "$VIEWER_GONE" = never ] && ! kill -0 "$VIEWER" 2>/dev/null && VIEWER_GONE=$now
    [ "$SENDER_GONE" = never ] && ! kill -0 "$SENDER" 2>/dev/null && SENDER_GONE=$now
    [ "$VIEWER_GONE" != never ] && [ "$SENDER_GONE" != never ] && break
    pause 0.1
done

pause 0.5
pgrep -fl 'target/release/(viewer-dev|lunalux-pattern|lunalux-bench)' \
    > "$OUT/pgrep-after.txt" 2>&1
echo "--- after ---"; cat "$OUT/pgrep-after.txt"; echo "(empty means gone)"

{
    echo "bench pid       $BENCH  (kill -9 at $KILLED_AT)"
    echo "viewer-dev pid  $VIEWER  gone at $VIEWER_GONE"
    echo "pattern pid     $SENDER  gone at $SENDER_GONE"
    python3 - "$KILLED_AT" "$VIEWER_GONE" "$SENDER_GONE" <<'PY'
import sys
killed, viewer, sender = sys.argv[1], sys.argv[2], sys.argv[3]
for name, when in (("viewer-dev", viewer), ("lunalux-pattern", sender)):
    if when == "never":
        print(f"{name}: STILL RUNNING 15s after its parent was killed")
    else:
        print(f"{name}: followed its parent down in {float(when) - float(killed):.2f}s")
PY
} | tee "$OUT/timing.txt"
