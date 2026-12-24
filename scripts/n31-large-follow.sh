#!/bin/bash
# N-31's first acceptance, rehearsed by machine: a wall on the Linux box sends
# its uncompressed output to a Viewer window on Mac A; Large packets is
# ticked on that output mid-route, and later unticked. The window must stay
# whole — one brief NO SIGNAL at most — because the engine hosting the
# output hands the window the new description within a second (the route
# follows its sender).
#
#   scripts/n31-large-follow.sh
#
# On the Linux box, this branch's build from a scratch folder: a Bench of its
# own (own ports, no PTP follower of its own) and a 2x2 wall attached to it
# (`--name`, nothing saved) whose uncompressed output goes to 239.20.31.20.
# On Mac A, the receiver: this branch's wall with one tile, attached to
# Mac A's engine and routed to the Linux box's output through the Linux box's
# scratch Bench. A wall tile rather than a Viewer window because the Viewer
# app writes no run log to time its NO SIGNAL by; both are lunalux-view's
# one receive path. A real Viewer window is the owner's eyes-on.
#
# Evidence: fixtures/validation/n31-large-<time>/
#   rx.jsonl      the receiving tile's run log: every `signal` change
#   bench.txt     the scratch Bench's words: "...was handed the new one (N ms)"
#   marks.txt     when each tick and untick was made (UTC)
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.."

STAMP=$(date +%Y%m%d-%H%M%S)
OUT="$PWD/fixtures/validation/n31-large-$STAMP"
SCRATCH="lunalux/scratch/n31"
mkdir -p "$OUT"
PIDS=""
IFACE=$(sed -n '/^\[network\]/,/^\[/s/^interface = "\(.*\)"/\1/p' \
    "$HOME/Library/Application Support/LunaLux/config.toml")
HERE=$(ipconfig getifaddr "$IFACE")
WALL_API="127.0.0.1:7840/api/v1/wall"

source scripts/lib-gate-lock.sh
cleanup() {
    for pid in $PIDS; do kill "$pid" 2>/dev/null; done
    # A headless Bench makes a wall of its own (MV-14): it goes too.
    ssh ${LUNALUX_LINUX} "kill \$(cat ~/$SCRATCH/bench.pid 2>/dev/null) 2>/dev/null; pkill -f '[l]unalux/scratch/n31/src/target/release/lunalux' ; rm -rf ~/$SCRATCH/walls ; true" 2>/dev/null
    wait 2>/dev/null
    gate_lock_release
}
trap cleanup EXIT INT TERM HUP

mark() {
    python3 -c 'import datetime; print(datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:-3])' \
        | sed "s/$/ $1/" >> "$OUT/marks.txt"
}

cargo build --release -q -p lunalux-multiview || exit 1
echo "==> building this branch on ${LUNALUX_LINUX} ($SCRATCH)"
ssh ${LUNALUX_LINUX} "mkdir -p ~/$SCRATCH/src" || exit 1
rsync -a --delete --exclude .git --exclude target --exclude spikes --exclude fixtures \
    ./ "${LUNALUX_LINUX}:$SCRATCH/src/" || exit 1
ssh ${LUNALUX_LINUX} "bash -l -c 'cd ~/$SCRATCH/src && source scripts/lib-gate-lock.sh && gate_lock_acquire \
    && cargo build --release -q -p lunalux-bench -p lunalux-multiview'" || exit 1
ssh ${LUNALUX_LINUX} "test -f ~/$SCRATCH/config.toml" || {
    echo "run scripts/n31-route-settle.sh once first: it writes the scratch Bench's settings"; exit 1; }


gate_lock_acquire
# gate_lock_acquire sets its own EXIT trap; this one releases the lock too.
trap cleanup EXIT INT TERM HUP
ssh ${LUNALUX_LINUX} "cd ~/lunalux/engine && source scripts/lib-gate-lock.sh && gate_lock_acquire \
    && echo locked && sleep 120" > "$OUT/${LUNALUX_LINUX}-lock.txt" 2>&1 &
LOCK=$!
PIDS="$PIDS $LOCK"
until grep -q locked "$OUT/${LUNALUX_LINUX}-lock.txt" 2>/dev/null; do
    sleep 1
    kill -0 $LOCK 2>/dev/null || { echo "could not take ${LUNALUX_LINUX}'s lock"; exit 1; }
done

# The sender first (agent-workflow: a receiver starts after its sender).
ssh ${LUNALUX_LINUX} "cd ~/$SCRATCH && export XDG_RUNTIME_DIR=/run/user/\$(id -u) WAYLAND_DISPLAY=wayland-0; \
    ~/$SCRATCH/src/target/release/lunalux --config config.toml --headless > bench.txt 2>&1 &
    echo \$! > bench.pid
    for _ in \$(seq 1 40); do curl -s 127.0.0.1:7930/api/v1/connections > /dev/null && break; sleep 0.25; done
    ~/$SCRATCH/src/target/release/lunalux-multiview --config config.toml --node-service-port 7930 --name N31 \
        --layout 2x2 --labels on --duration 50 > wall.txt 2>&1" &
WALL=$!
PIDS="$PIDS $WALL"
for _ in $(seq 1 40); do
    ssh -n ${LUNALUX_LINUX} "curl -s $WALL_API" > /dev/null 2>&1 && break
    sleep 0.5
done
ssh -n ${LUNALUX_LINUX} "curl -s -X PATCH $WALL_API -H 'Content-Type: application/json' -d \
    '{\"resend20\": {\"enabled\": true, \"group\": \"239.20.31.20\", \"port\": 20002, \"size\": \"1920x1080\", \"large_packets\": false}}'" \
    > "$OUT/wall-on.json"
mark "wall output on, standard packets"

target/release/lunalux-multiview --name N31rx --layout 2x2 --labels on --duration 45 \
    --log "$OUT/rx.jsonl" > "$OUT/rx.txt" 2>&1 &
PIDS="$PIDS $!"

# Route the wall's output to the window through the scratch Bench.
for _ in $(seq 1 30); do
    ssh -n ${LUNALUX_LINUX} "curl -s 127.0.0.1:7930/api/v1/connections" > "$OUT/connections-before.json"
    python3 - "$OUT/connections-before.json" "$HERE" > "$OUT/route.txt" <<'PY' && break
import json, sys
view = json.load(open(sys.argv[1]))
sender = receiver = None
for node in view.get("nodes", []):
    for device in node.get("devices", []):
        for s in device.get("sources", []):
            if (s.get("destination") or "").startswith("239.20.31.20:") and node.get("is_self"):
                sender = (node["key"], s["id"])
        for r in device.get("destinations", []):
            full = r.get("name", "") + " " + (r.get("also_called") or "")
            # This machine's node; the receiving wall is the only one on it.
            if f"({sys.argv[2]})" in node["key"] and r.get("essence") == "video" \
                    and r.get("name", "").endswith("Tile 1"):
                receiver = (node["key"], r["id"])
if not (sender and receiver):
    sys.exit(1)
print(*sender, *receiver, sep="\t")
PY
    sleep 1
done
[ -s "$OUT/route.txt" ] || { echo "the scratch Connections never showed the output and the window"; exit 1; }
IFS=$'\t' read -r from sender to receiver < "$OUT/route.txt"
body=$(python3 -c 'import json, sys; print(json.dumps(dict(zip(
    ["from_node", "sender", "to_node", "receiver"], sys.argv[1:]), follow_audio=False)))' \
    "$from" "$sender" "$to" "$receiver")
mark "route"
ssh -n ${LUNALUX_LINUX} "curl -s -X POST 127.0.0.1:7930/api/v1/connections/patch -H 'Content-Type: application/json' \
    -d '$body'" > "$OUT/patch.json"
cat "$OUT/patch.json"; echo

sleep 10
mark "large packets ticked"
ssh -n ${LUNALUX_LINUX} "curl -s -X PATCH $WALL_API -H 'Content-Type: application/json' \
    -d '{\"resend20\": {\"large_packets\": true}}'" > "$OUT/large-on.json"
sleep 12
mark "large packets unticked"
ssh -n ${LUNALUX_LINUX} "curl -s -X PATCH $WALL_API -H 'Content-Type: application/json' \
    -d '{\"resend20\": {\"large_packets\": false}}'" > "$OUT/large-off.json"
sleep 10
mark "end"
curl -s 127.0.0.1:7930/api/v1/connections > /dev/null 2>&1
ssh -n ${LUNALUX_LINUX} "curl -s 127.0.0.1:7930/api/v1/connections" > "$OUT/connections-after.json"

wait "$WALL"
scp -q "${LUNALUX_LINUX}:$SCRATCH/bench.txt" "${LUNALUX_LINUX}:$SCRATCH/wall.txt" "$OUT/" 2>/dev/null
ssh -n ${LUNALUX_LINUX} "rm -f ~/$SCRATCH/bench.txt ~/$SCRATCH/wall.txt"
echo "evidence in $OUT"
