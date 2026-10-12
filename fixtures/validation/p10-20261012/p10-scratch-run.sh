#!/bin/bash
# P-10 scratch run: a Bench from this branch on loopback, its own ports and
# label; Pattern 1 (720p grid) with Tone, then Tone off/on/off/on by Apply.
# Records the picture's and the tone's pids and the node's senders each step.
set -u
cd "/Users/engineer/Desktop/Project 2110/worktrees/P-10"
S="$1"; OUT="$S/evidence.txt"; : > "$OUT"
source scripts/lib-gate-lock.sh
gate_lock_acquire
target/debug/lunalux-bench --config "$S/config.toml" > "$S/bench.log" 2>&1 &
BENCH=$!
trap 'kill $BENCH 2>/dev/null; wait $BENCH 2>/dev/null; gate_lock_release' EXIT
API=http://127.0.0.1:7850
for i in $(seq 1 50); do curl -sf $API/api/demo >/dev/null && break; sleep 0.2; done
say() { echo "$*" | tee -a "$OUT"; }
pids() { pgrep -f "lunalux-pattern $1 .*239.99.41.1" | tr '\n' ' '; }
senders() { curl -s http://127.0.0.1:7851/x-nmos/node/v1.3/senders | python3 -c 'import json,sys; print(", ".join(sorted(s["label"] for s in json.load(sys.stdin))))'; }
body() { echo "{\"sender\":0,\"pattern\":\"grid\",\"width\":1280,\"height\":720,\"rate\":60,\"tone\":$1,\"shape\":\"embed\"}"; }
step() {
  local t0=$(python3 -c 'import time;print(time.time())')
  say "== $1: $(curl -s -X POST -d "$(body $2)" $API/api/demo/start)"
  # how long until the node agrees
  for i in $(seq 1 100); do
    if [ "$2" = true ]; then senders | grep -q "/Audio" && break; else senders | grep -q "/Audio" || break; fi
    sleep 0.05
  done
  local t1=$(python3 -c 'import time;print(time.time())')
  say "   node agrees after $(python3 -c "print(round(($t1-$t0)*1000))") ms: $(senders)"
  say "   picture pid: $(pids grid)  tone pid: $(pids tone)"
}
step "Start with Tone" true
sleep 9   # the arrival check on loopback multicast (nothing loops back on macOS) before Live
say "   phase: $(curl -s $API/api/demo | python3 -c 'import json,sys; print(json.load(sys.stdin)["senders"][0]["state"]["phase"])')"
step "Tone off" false; sleep 2
step "Tone on" true; sleep 2
step "Tone off" false; sleep 2
step "Tone on" true; sleep 2
say "== the row's status line source: $(curl -s $API/api/demo | python3 -c 'import json,sys; s=json.load(sys.stdin)["senders"][0]["state"]; print(repr(s["message"]), s.get("receivers"))')"
say "== the sound's file on the node:"
curl -s http://127.0.0.1:7851/x-nmos/node/v1.3/senders | python3 -c '
import json,sys,urllib.request
for s in json.load(sys.stdin):
    sdp=urllib.request.urlopen(s["manifest_href"]).read().decode()
    print(" ", s["label"], "|", [l for l in sdp.splitlines() if l.startswith(("o=","m="))])' | tee -a "$OUT"
say "== row log (last 12):"
curl -s $API/api/demo | python3 -c 'import json,sys; [print("  ",l) for l in json.load(sys.stdin)["senders"][0]["state"]["log"][-12:]]' | tee -a "$OUT"
curl -s -X POST -d '{"sender":0}' $API/api/demo/stop >/dev/null
sleep 1
say "== after Stop: picture $(pids grid) tone $(pids tone) senders: $(senders)"
say "   status: $(curl -s $API/api/demo | python3 -c 'import json,sys; s=json.load(sys.stdin)["senders"][0]; print(s["state"]["phase"], repr(s["state"]["message"]), s["settings"]["pattern"], s["settings"]["shape"])')"
