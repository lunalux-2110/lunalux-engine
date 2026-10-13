#!/bin/bash
# R-50's row half: a wall tile patched to a stream that never arrives says
# "Joined, nothing arriving." on this machine's rows, and the wall's run
# log says once that the tile's group was joined again.
#
#   scripts/r50-row-check.sh
#
# Everything runs on this machine, on loopback, with its own Settings on
# its own ports — the engine already running here is not touched:
#
#   lunalux-bench                  Settings: the node, Connections and
#                                  Utilization, read over its API
#   lunalux-multiview --layout 2x2 the wall under test, tiles empty
#
# Tile 1 is patched over IS-05 (the PATCH Connections sends) with a
# description of a group nobody sends to. After four seconds the row is
# read from /api/v1/utilization (and /api/v1/connections, which on a
# loopback-only run is empty: Connections finds nodes by DNS-SD, and that
# finds nothing on loopback — mv07-tile-caps-check.sh says the same; the
# Connections row's reason is `judge_from_receivers` and its unit test).
# The wall's run log is read for its join_retaken event and its rejoins
# count.
#
# No traffic at all: nothing is sent. Evidence goes to
# fixtures/validation/r50-row-<timestamp>/.
set -u

cd "$(dirname "$0")/.."

OUT="fixtures/validation/r50-row-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"
CONFIG="$OUT/config.toml"
BENCH_PORT=$((7900 + RANDOM % 200))
NODE_PORT=$((8100 + RANDOM % 200))
API="http://127.0.0.1:$BENCH_PORT"
NODE="http://127.0.0.1:$NODE_PORT"
GROUP=239.20.50.77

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

"$WALL" --config "$CONFIG" --layout 2x2 --duration 14 --log "$OUT/wall.jsonl" \
    > "$OUT/wall.log" 2>&1 &
PIDS="$PIDS $!"

# Tile 1's receiver id, as this machine's node advertises it.
TILE_ID=""
for _ in $(seq 1 40); do
    TILE_ID=$(curl -s --max-time 5 "$NODE/x-nmos/node/v1.3/receivers" | python3 -c '
import json, sys
for receiver in json.load(sys.stdin):
    if receiver["label"].endswith("multiview.Tile 1"):
        print(receiver["id"])
' 2>/dev/null)
    [ -n "$TILE_ID" ] && break
    sleep 0.25
done
[ -n "$TILE_ID" ]
check $? "the wall's Tile 1 is on the node"

cat > "$OUT/silent.sdp" <<SDP
v=0
o=- 1 1 IN IP4 127.0.0.1
s=r50-nobody-sends
t=0 0
m=video 5004 RTP/AVP 96
c=IN IP4 $GROUP/32
a=source-filter: incl IN IP4 $GROUP 127.0.0.1
a=rtpmap:96 raw/90000
a=fmtp:96 sampling=YCbCr-4:2:2;width=1280;height=720;exactframerate=50;depth=10;colorimetry=BT709;PM=2110GPM;SSN=ST2110-20:2017;TP=2110TPN
a=mediaclk:direct=0
SDP
python3 - "$NODE" "$TILE_ID" "$OUT/silent.sdp" <<'PY'
import json, sys, urllib.request
node, receiver, sdp = sys.argv[1:4]
body = json.dumps({
    "sender_id": None,
    "master_enable": True,
    "transport_file": {"type": "application/sdp", "data": open(sdp).read()},
    "activation": {"mode": "activate_immediate"},
}).encode()
request = urllib.request.Request(
    f"{node}/x-nmos/connection/v1.1/single/receivers/{receiver}/staged",
    data=body, method="PATCH", headers={"Content-Type": "application/json"})
with urllib.request.urlopen(request, timeout=5) as answer:
    print(f"  IS-05 PATCH (nobody sends to it) -> Tile 1: {answer.status}")
    sys.exit(0 if 200 <= answer.status < 300 else 1)
PY
check $? "Tile 1 is patched to a group nobody sends to"

sleep 4
curl -s --max-time 5 "$API/api/v1/connections" > "$OUT/connections.json"
curl -s --max-time 5 "$API/api/v1/utilization" > "$OUT/utilization.json"
python3 - "$OUT" "$TILE_ID" <<'PY'
import json, sys
out, tile = sys.argv[1:3]
want = "Joined, nothing arriving."
rows = []
for node in json.load(open(f"{out}/connections.json")).get("nodes", []):
    for device in node.get("devices", []):
        for d in device.get("destinations", []):
            if d.get("id") == tile:
                rows.append(("connections", d.get("signal"), d.get("signal_reason")))
lunalux = json.load(open(f"{out}/utilization.json")).get("lunalux") or {}
for s in lunalux.get("sessions") or []:
    report = s.get("report") or {}
    if s.get("id") == tile:
        rows.append((f"utilization {s.get('label')}", report.get("signal"), report.get("reason")))
for where, signal, reason in rows:
    print(f"  {where}: signal={signal} reason={reason!r}")
ok = any(reason == want and signal is False for _, signal, reason in rows)
sys.exit(0 if ok else 1)
PY
check $? "the tile's row says no signal, 'Joined, nothing arriving.'"

wait $(echo "$PIDS" | awk '{print $NF}') 2>/dev/null
grep -h '"join_retaken"' "$OUT"/wall.jsonl* 2>/dev/null | head -3 | sed 's/^/  log: /'
[ "$(grep -h -c '"join_retaken"' "$OUT"/wall.jsonl* 2>/dev/null | paste -sd+ - | bc)" = 1 ]
check $? "the wall's run log says once that the tile's group was joined again"
grep -ho '"rejoins":[0-9]*' "$OUT"/wall.jsonl* 2>/dev/null | sort | uniq -c | sed 's/^/  log: /'

echo
[ "$FAILURES" -eq 0 ] && echo "r50 row check: all passed ($OUT)" || echo "r50 row check: $FAILURES failed ($OUT)"
exit "$FAILURES"
