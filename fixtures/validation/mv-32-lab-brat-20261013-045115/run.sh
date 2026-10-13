#!/bin/bash
# MV-32 machine run: prawnstar sends a pattern; on lab-brat, wall 1 takes
# it and sends it on twice (raw, PyroWave 1 bpp) as two NMOS senders; wall
# 2 is one difference tile whose A and B are routed to them through
# lab-brat's engine — the Connections page's own call. Then A is unrouted
# and routed again. 45 s of wall 2, the bench rule.
set -u
ENGINE="/Users/engineer/Desktop/Project 2110/worktrees/MV-32-diff-tile"
cd "$ENGINE" || exit 1
CP=/tmp/mv32-labbrat.sock
R() { ssh -o ControlPath=$CP lab-brat "$@"; }
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/mv-32-lab-brat-$STAMP"
mkdir -p "$OUT"
cp "$0" "$OUT/run.sh"
log() { echo "$(date +%H:%M:%S) $*" | tee -a "$OUT/marks.txt"; }

# The gate lock on both machines (mkdir form, as lib-gate-lock.sh on macOS).
source scripts/lib-gate-lock.sh
gate_lock_acquire
R 'for i in $(seq 1 120); do mkdir /tmp/lunalux-gate.lock.d 2>/dev/null && echo "MV-32 from prawnstar since $(date +%T)" > /tmp/lunalux-gate.lock.info && exit 0; sleep 1; done; echo "lab-brat lock busy"; exit 1' || exit 1
cleanup() {
    R 'pkill -f /tmp/mv32/lunalux-multiview; sleep 1; rmdir /tmp/lunalux-gate.lock.d 2>/dev/null; rm -f /tmp/lunalux-gate.lock.info' 2>/dev/null
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    gate_lock_release
}
trap cleanup EXIT

log "pattern gradient 1080p60 on prawnstar en5 -> 239.20.32.1:5004"
target/release/lunalux-pattern gradient --size 1920x1080 --rate 60 --dest 239.20.32.1:5004 \
    --iface en5 --no-nmos --sdp-out "$OUT/source.sdp" --duration 75 > "$OUT/pattern.log" 2>&1 &
PATTERN_PID=$!
for i in $(seq 1 100); do [ -s "$OUT/source.sdp" ] && break; sleep 0.1; done
scp -q -o ControlPath=$CP "$OUT/source.sdp" lab-brat:/tmp/mv32/source.sdp

log "wall 1 on lab-brat: the source, sent on as MV-32 raw and MV-32 PyroWave"
R 'cd /tmp/mv32 && nohup ./lunalux-multiview --name "MV-32 source" --sdp source.sdp --headless --labels off --iface en0 \
    --resend --codec pyrowave --resend-bpp 1 --resend-dest 239.20.32.2:5004 --resend-size 1920x1080 \
    --resend-labels off --resend-label "MV-32 PyroWave" \
    --resend20 --resend20-dest 239.20.32.3:5004 --resend20-size 1920x1080 \
    --resend20-labels off --resend20-label "MV-32 raw" --duration 65 > wall1.log 2>&1 &'
sleep 4
log "wall 2 on lab-brat: one difference tile, 45 s"
R 'cd /tmp/mv32 && nohup ./lunalux-multiview --name "MV-32 check" --layout difference --headless --iface en0 \
    --duration 45 --snapshot wall2.png --snapshot-after 40 > wall2.log 2>&1 &'
START=$(date +%s)
at() { while [ $(( $(date +%s) - START )) -lt "$1" ]; do sleep 0.2; done; }

# Find the two senders and the two receivers in lab-brat's Connections.
ids=""
for i in $(seq 1 20); do
    R 'curl -s -m 3 127.0.0.1:7810/api/connections' > "$OUT/connections-before.json"
    ids=$(python3 - "$OUT/connections-before.json" <<'PY'
import json, sys
view = json.load(open(sys.argv[1]))
found = {}
for node in view.get("nodes", []):
    if not node.get("is_self"):
        continue
    for device in node.get("devices", []):
        for s in device.get("sources", []):
            name = s.get("name", "")
            if s.get("essence") == "video" and name.endswith("MV-32 raw"):
                found["raw"] = (node["key"], s["id"], name)
            if s.get("essence") == "video" and name.endswith("MV-32 PyroWave"):
                found["coded"] = (node["key"], s["id"], name)
        for r in device.get("destinations", []):
            name = r.get("name", "")
            if r.get("essence") == "video" and "MV-32 check" in name and name.endswith(" · A"):
                found["a"] = (node["key"], r["id"], name)
            if r.get("essence") == "video" and "MV-32 check" in name and name.endswith(" · B"):
                found["b"] = (node["key"], r["id"], name)
if len(found) < 4:
    sys.exit(1)
for k in ("raw", "coded", "a", "b"):
    print(*found[k], sep="\t")
PY
) && break
    sleep 1
done
[ -n "$ids" ] || { log "Connections never showed the senders and the A/B receivers"; exit 1; }
echo "$ids" > "$OUT/ids.txt"
log "found: $(cut -f3 "$OUT/ids.txt" | tr '\n' '|')"
line() { sed -n "${1}p" "$OUT/ids.txt"; }
patch() { # sender-line receiver-line name
    local s r body
    s=$(line "$1"); r=$(line "$2")
    body=$(printf '{"from_node":"%s","sender":"%s","to_node":"%s","receiver":"%s","follow_audio":false}' \
        "$(echo "$s" | cut -f1)" "$(echo "$s" | cut -f2)" "$(echo "$r" | cut -f1)" "$(echo "$r" | cut -f2)")
    R "curl -s -m 5 -X POST 127.0.0.1:7810/api/connections/patch -H 'Content-Type: application/json' -d '$body'" > "$OUT/$3.json"
    log "$3: $(head -c 200 "$OUT/$3.json")"
}
unpatch() { # receiver-line name
    local r body
    r=$(line "$1")
    body=$(printf '{"node":"%s","receiver":"%s"}' "$(echo "$r" | cut -f1)" "$(echo "$r" | cut -f2)")
    R "curl -s -m 5 -X POST 127.0.0.1:7810/api/connections/unpatch -H 'Content-Type: application/json' -d '$body'" > "$OUT/$2.json"
    log "$2: $(head -c 200 "$OUT/$2.json")"
}

patch 1 3 route-raw-to-a
patch 2 4 route-pyrowave-to-b
at 14
PAGE=$(R 'grep -o "settings at http://127.0.0.1:[0-9]*" /tmp/mv32/wall2.log | grep -o "[0-9]*$"')
R "curl -s -m 3 127.0.0.1:$PAGE/api/v1/wall" > "$OUT/wall2-api-routed.json"
log "wall 2's page ($PAGE) saved"
at 20
unpatch 3 unroute-a
at 27
R "curl -s -m 3 127.0.0.1:$PAGE/api/v1/wall" > "$OUT/wall2-api-a-unrouted.json"
patch 1 3 route-raw-to-a-again
at 47
sleep 2
R 'cat /tmp/mv32/wall2.log' > "$OUT/wall2.log"
R 'cat /tmp/mv32/wall1.log' > "$OUT/wall1.log"
scp -q -o ControlPath=$CP lab-brat:/tmp/mv32/wall2.png "$OUT/wall2.png" 2>/dev/null
log "done; evidence in $OUT"
grep "difference tile" "$OUT/wall2.log"
