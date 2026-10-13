#!/bin/bash
# MV-07's machine half: a wall tile advertises what it can decode, so a
# controller can route a PyroWave sender to it — and is told video/raw
# alone when the wall has no decoder.
#
#   scripts/mv07-tile-caps-check.sh --codec-dir DIR
#
#   scripts/mv07-tile-caps-check.sh --codec-dir ../lunalux-codec-pyrowave/build
#
# **This script builds no plugin.** Point `--codec-dir` at a directory
# holding the PyroWave dylib (`lunalux-codec-pyrowave`'s `scripts/build.sh`
# puts it in that repo's `build/`).
#
# Everything runs on this machine, on loopback, with its own Bench on its
# own ports — the Bench already running here is not touched:
#
#   lunalux-bench                        the node and Connections
#   lunalux-multiview --resend           a wall re-sending itself as
#                                        PyroWave: a real NMOS sender
#   lunalux-multiview --layout 2x2       the wall under test, tiles empty
#
# 1. With the codec in its codec directory, the wall's tiles advertise
#    video/raw and video/pyrowave on the node; a controller patches the
#    PyroWave sender onto a tile; the tile shows it (the wall says so, and
#    a snapshot is taken).
# 2. The same wall restarted with an empty codec directory advertises
#    video/raw alone — a restart is how a changed codec folder reaches the
#    node.
#
# Patched over IS-05 directly — the same PATCH Connections sends — and not
# through Bench's Connections page: that page finds nodes by DNS-SD, which
# finds nothing on a loopback-only run, not even this machine's own node
# (as lunalux-obs's n10-acceptance.sh says). What the page does with a
# tile's media types is Bench's `cannot_decode` and its unit tests; the
# page itself, on a real network, is the owner's bench step.
#
# About 40 s of traffic in all, inside the project's 45 s cap. Evidence goes
# to fixtures/validation/mv-07-<timestamp>/.
set -u

cd "$(dirname "$0")/.."

CODEC_DIR=""
while [ $# -gt 0 ]; do
    case "$1" in
        --codec-dir) CODEC_DIR="$2"; shift 2 ;;
        -h|--help) sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "mv07: unknown argument $1" >&2; exit 2 ;;
    esac
done
[ -n "$CODEC_DIR" ] || { echo "mv07: --codec-dir is required" >&2; exit 2; }
CODEC_DIR="$(cd "$CODEC_DIR" && pwd)" || exit 2
ls "$CODEC_DIR"/lunalux-codec-pyrowave.* > /dev/null 2>&1 ||
    { echo "mv07: no PyroWave plugin in $CODEC_DIR" >&2; exit 2; }

OUT="fixtures/validation/mv-07-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT/no-codecs"
CONFIG="$OUT/config.toml"
BENCH_PORT=$((7900 + RANDOM % 200))
NODE_PORT=$((8100 + RANDOM % 200))
RESEND_PORT=$((46000 + (RANDOM % 400) * 4))
API="http://127.0.0.1:$BENCH_PORT"

PIDS=""
FAILURES=0
check() {
    if [ "$1" -eq 0 ]; then echo "PASS: $2"; else echo "FAIL: $2"; FAILURES=$((FAILURES + 1)); fi
}
cleanup() {
    status=$?
    for pid in $PIDS; do kill "$pid" 2>/dev/null; done
    wait 2>/dev/null
    exit $status
}
trap cleanup EXIT INT TERM HUP QUIT

cargo build --release -q -p lunalux-bench -p lunalux-multiview || exit 1
BENCH=target/release/lunalux-bench
WALL=target/release/lunalux-multiview

# A settings file of this run's own: its ports, loopback everywhere.
"$BENCH" --config "$CONFIG" --check > /dev/null || exit 1
python3 - "$CONFIG" "$BENCH_PORT" "$NODE_PORT" "$OUT" <<'PY'
import re, sys
path, bench_port, node_port, results = sys.argv[1:5]
text = open(path).read()
def set_key(text, section, key, value):
    start = text.index(f"[{section}]")
    end = text.find("\n[", start + 1)
    end = len(text) if end == -1 else end
    body = re.sub(rf"(?m)^{key} = .*$", f"{key} = {value}", text[start:end], count=1)
    return text[:start] + body + text[end:]
text = set_key(text, "bench", "port", bench_port)
text = set_key(text, "bench", "results", f'"{results}"')
text = set_key(text, "node", "port", node_port)
text = set_key(text, "node", "interface", '"lo0"')
text = set_key(text, "network", "interface", '"lo0"')
open(path, "w").write(text)
PY

"$BENCH" --config "$CONFIG" > "$OUT/bench.log" 2>&1 &
PIDS="$PIDS $!"
for _ in $(seq 1 40); do curl -s "$API/api/v1/connections" > /dev/null && break; sleep 0.25; done

echo "=== the sender: a wall re-sending itself as PyroWave to 127.0.0.1:$RESEND_PORT"
"$WALL" --config "$CONFIG" --synthetic 2 --layout 2x2 --no-nmos \
    --resend --resend-dest "127.0.0.1:$RESEND_PORT" --resend-size 1280x720 \
    --codec pyrowave --codec-dir "$CODEC_DIR" --duration 40 > "$OUT/sender.log" 2>&1 &
PIDS="$PIDS $!"

NODE="http://127.0.0.1:$NODE_PORT"

# Tile $1 as this machine's node advertises it: "<receiver id> <media types>".
tile() {
    curl -s --max-time 5 "$NODE/x-nmos/node/v1.3/receivers" | python3 -c '
import json, sys
for receiver in json.load(sys.stdin):
    if receiver["label"].endswith("multiview." + sys.argv[1]) and \
            receiver["description"].startswith("A tile of the LunaLux multiviewer"):
        print(receiver["id"], ",".join(receiver["caps"].get("media_types", [])))
' "$1" 2>/dev/null
}

# The PyroWave sender (the re-sending wall's), by its media type on the node.
pyrowave_sender() {
    python3 - "$NODE" <<'PY2'
import json, sys, urllib.request
node = sys.argv[1]
get = lambda path: json.load(urllib.request.urlopen(node + path, timeout=5))
flows = {f["id"]: f.get("media_type") for f in get("/x-nmos/node/v1.3/flows")}
for sender in get("/x-nmos/node/v1.3/senders"):
    if flows.get(sender.get("flow_id")) == "video/pyrowave":
        print(sender["id"])
        break
PY2
}

# Wait until tile $1 advertises exactly $2; its receiver id goes in TILE_ID.
wait_for_tile() {
    local found=""
    for _ in $(seq 1 40); do
        found=$(tile "$1")
        [ "${found#* }" = "$2" ] && break
        sleep 0.25
    done
    echo "  node: $1 is ${found:-not there} (want $2)"
    TILE_ID="${found%% *}"
    [ "${found#* }" = "$2" ]
}

# Route the PyroWave sender onto receiver $1 the way a controller does: an
# IS-05 PATCH with the sender's own transport file.
route() {
    local sender
    for _ in $(seq 1 40); do
        sender=$(pyrowave_sender)
        [ -n "$sender" ] && break
        sleep 0.25
    done
    [ -n "$sender" ] || { echo "  no PyroWave sender on the node"; return 1; }
    curl -s --max-time 5 "$NODE/x-nmos/connection/v1.1/single/senders/$sender/transportfile" \
        > "$OUT/pyrowave.sdp"
    python3 - "$NODE" "$1" "$sender" "$OUT/pyrowave.sdp" <<'PY2'
import json, sys, urllib.request
node, receiver, sender, sdp = sys.argv[1:5]
body = json.dumps({
    "sender_id": sender,
    "master_enable": True,
    "transport_file": {"type": "application/sdp", "data": open(sdp).read()},
    "activation": {"mode": "activate_immediate"},
}).encode()
request = urllib.request.Request(
    f"{node}/x-nmos/connection/v1.1/single/receivers/{receiver}/staged",
    data=body, method="PATCH", headers={"Content-Type": "application/json"})
with urllib.request.urlopen(request, timeout=5) as answer:
    print(f"  IS-05 PATCH {sender} -> {receiver}: {answer.status}")
    sys.exit(0 if 200 <= answer.status < 300 else 1)
PY2
}

echo "=== 1. the wall under test, with the codec"
"$WALL" --config "$CONFIG" --layout 2x2 --codec-dir "$CODEC_DIR" --duration 18 \
    --snapshot "$OUT/wall.png" --snapshot-after 12 > "$OUT/wall.log" 2>&1 &
WALL_PID=$!
PIDS="$PIDS $WALL_PID"
wait_for_tile "Tile 1" "video/raw,video/pyrowave"
check $? "with the codec installed, the tile advertises video/raw and video/pyrowave"
route "$TILE_ID"
check $? "a controller's IS-05 patch of the PyroWave sender onto the tile is taken"
wait "$WALL_PID"
grep "tiles accept\|Tile 1\|pyrowave\|cannot" "$OUT/wall.log" | sed 's/^/  wall: /'
grep -q "tile Tile 1 ←" "$OUT/wall.log" && ! grep -q "cannot show that" "$OUT/wall.log" &&
    [ -s "$OUT/wall.png" ]
check $? "the tile took the stream and showed it (the wall's own log; the snapshot is wall.png)"

echo "=== 2. the same wall restarted with no codecs"
"$WALL" --config "$CONFIG" --layout 2x2 --codec-dir "$OUT/no-codecs" --duration 8 \
    > "$OUT/wall-no-codecs.log" 2>&1 &
WALL_PID=$!
PIDS="$PIDS $WALL_PID"
wait_for_tile "Tile 1" "video/raw" && grep -q "tiles accept video/raw$" "$OUT/wall-no-codecs.log"
check $? "restarted without the codec, the tile advertises video/raw alone — Connections' gate then refuses PyroWave"
wait "$WALL_PID"
grep "tiles accept\|Tile 1\|cannot" "$OUT/wall-no-codecs.log" | sed 's/^/  wall: /'

echo
if [ "$FAILURES" -eq 0 ]; then
    echo "MV-07: all checks passed. Evidence: $OUT"
else
    echo "MV-07: $FAILURES check(s) FAILED. Evidence: $OUT"
fi
exit $((FAILURES > 0))
