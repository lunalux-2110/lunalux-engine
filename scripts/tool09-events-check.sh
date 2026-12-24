#!/bin/bash
# TOOL-09's acceptance, rehearsed by machine on Mac A: a source stopped
# for a second is in Events with its time, its length and its cause.
#
#   scripts/tool09-events-check.sh [seconds-stopped]
#
# This branch's build: a scratch Bench of its own (ports 7930/7931, its own
# results folder and send group, no PTP follower — the installed engine's
# is the machine's, ADR 0030) with one pattern row, and a one-tile wall
# attached to it. Its first tile is routed to the row through the scratch Bench,
# the row is stopped for a second (by default) and started again, and the
# scratch Bench's /api/v1/events — what System → Events reads — is kept.
# About 30 s; the installed engine is not touched.
#
# Evidence: fixtures/validation/tool09-events-<time>/
#   events.json   what System → Events was given, newest first
#   bench.txt     the scratch Bench's own words
#   wall.txt      the wall's
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.."

STOPPED=${1:-1}
STAMP=$(date +%Y%m%d-%H%M%S)
OUT="$PWD/fixtures/validation/tool09-events-$STAMP"
mkdir -p "$OUT/results"
BENCH=127.0.0.1:7930
PIDS=""
ROW='{"sender": 0, "pattern": "bars", "width": 1280, "height": 720, "rate": 30, "moving": true}'

source scripts/lib-gate-lock.sh
cleanup() {
    for row in 0 1; do
        curl -s -X POST "$BENCH/api/v1/demo/stop" -d "{\"sender\": $row}" > /dev/null 2>&1
    done
    for pid in $PIDS; do kill "$pid" 2>/dev/null; done
    wait 2>/dev/null
    gate_lock_release
}
trap cleanup EXIT INT TERM HUP

cargo build --release -q -p lunalux-bench -p lunalux-multiview -p lunalux-pattern || exit 1

# The machine's settings, with the scratch Bench's own ports, results,
# name and send group, and PTP off.
python3 - "$HOME/Library/Application Support/LunaLux/config.toml" "$OUT/config.toml" "$OUT" "${LUNALUX_MAC_A}" <<'PY' || exit 1
import re, sys
text = open(sys.argv[1]).read()
def put(section, key, value):
    global text
    # The header itself, at the start of a line: a comment can name a
    # section too.
    start = re.search(rf"(?m)^\[{section}\]", text).start()
    end = text.find("\n[", start + 1)
    end = len(text) if end == -1 else end
    body = text[start:end]
    if re.search(rf"(?m)^{key} = ", body):
        body = re.sub(rf"(?m)^{key} = .*$", f"{key} = {value}", body, count=1)
    else:
        body = body.rstrip("\n") + f"\n{key} = {value}\n"
    text = text[:start] + body + text[end:]
put("bench", "port", "7930")
put("bench", "results", f'"{sys.argv[3]}/results"')
put("node", "port", "7931")
put("node", "label", f'"{sys.argv[4]} TOOL-09 scratch"')
put("ptp", "enabled", "false")
put("send", "first_group", '"239.20.9.1"')
put("send", "group_count", "2")
open(sys.argv[2], "w").write(text)
assert '\nfirst_group = "239.20.9.1"' in text, "the scratch send group did not take"
PY

gate_lock_acquire
trap cleanup EXIT INT TERM HUP

target/release/lunalux --config "$OUT/config.toml" > "$OUT/bench.txt" 2>&1 &
PIDS="$PIDS $!"
for _ in $(seq 1 40); do curl -s "$BENCH/api/v1/connections" > /dev/null && break; sleep 0.25; done

# The sender first (agent-workflow: a receiver starts after its sender).
curl -s -X POST "$BENCH/api/v1/demo/start" -H 'Content-Type: application/json' -d "$ROW"; echo
sleep 2
target/release/lunalux-multiview --config "$OUT/config.toml" --node-service-port 7930 --name T09 \
    --layout 2x2 --labels on --duration 30 > "$OUT/wall.txt" 2>&1 &
PIDS="$PIDS $!"

# Route the tile to the row through the scratch Bench, as the page does.
for _ in $(seq 1 30); do
    curl -s "$BENCH/api/v1/connections" > "$OUT/connections.json"
    python3 - "$OUT/connections.json" > "$OUT/route.json" <<'PY' && break
import json, sys
view = json.load(open(sys.argv[1]))
sender = receiver = None
for node in view.get("nodes", []):
    if not node.get("is_self"):
        continue
    for device in node.get("devices", []):
        for s in device.get("sources", []):
            if s.get("name", "").endswith("Pattern 1") \
                    and (s.get("destination") or "").startswith("239.20.9.1:"):
                sender = (node["key"], s["id"])
        for r in device.get("destinations", []):
            if r.get("essence") == "video" and "T09" in r.get("name", "") \
                    and r.get("name", "").endswith("1") and not receiver:
                receiver = (node["key"], r["id"])
if not (sender and receiver):
    sys.exit(1)
print(json.dumps({"from_node": sender[0], "sender": sender[1],
                  "to_node": receiver[0], "receiver": receiver[1], "follow_audio": False}))
PY
    sleep 1
done
[ -s "$OUT/route.json" ] || { echo "the scratch Connections never showed the row and the tile"; exit 1; }
curl -s -X POST "$BENCH/api/v1/connections/patch" -H 'Content-Type: application/json' -d @"$OUT/route.json"; echo

sleep 6
echo "==> stopping the source for ${STOPPED} s"
curl -s -X POST "$BENCH/api/v1/demo/stop" -d '{"sender": 0}'; echo
sleep "$STOPPED"
curl -s -X POST "$BENCH/api/v1/demo/start" -H 'Content-Type: application/json' -d "$ROW"; echo
sleep 8

curl -s "$BENCH/api/v1/events" | python3 -m json.tool > "$OUT/events.json"
python3 - "$OUT/events.json" <<'PY'
import json, sys, datetime
answer = json.load(open(sys.argv[1]))
print(f"Events on {answer['machine']}, newest first:")
for e in answer["events"]:
    at = datetime.datetime.fromtimestamp(e["at_unix_ms"] / 1000).strftime("%H:%M:%S.%f")[:-3]
    print(f"  {at}  {e['what']:<22} {e['stream']:<36} {e['detail']}  [{e['cause'] or ''}]")
whats = [e["what"] for e in answer["events"]]
dropped = [e for e in answer["events"] if e["what"] in ("Dropout", "Picture back")]
ok = dropped and all("Black for" in e["detail"] for e in dropped) and dropped[0]["cause"]
print("OK: the dropout is there, with its length and cause" if ok else "NOT OK: no dropout with its length and cause")
sys.exit(0 if ok else 1)
PY
