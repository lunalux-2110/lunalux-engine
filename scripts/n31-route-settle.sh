#!/bin/bash
# N-31: what happens in the first 45 s after a route on the Linux box's wall.
#
#   scripts/n31-route-settle.sh [tiles]
#
# Bench day 3: "after routing SDI 1-3 ... after 15-20 seconds there was a
# black hitch. then it was fine. seems nmos related." This puts 1080p60
# sources on Mac A (terminal patterns, which register with Mac A's
# engine like any LunaLux sender), and on the Linux box runs this branch's
# build from a scratch folder — a Bench of its own (its own ports, its own
# node, no PTP follower of its own: the installed engine's clock is read)
# and a 2x2 wall attached to it (`--name`, so nothing is saved). The
# sources are routed to tiles 1..N through that Bench's Connections
# (`/api/v1/connections/patch`, what the page sends), a second apart, about
# six seconds in. Then it watches, for the wall's 45 s:
#
#   wall.jsonl   the wall's run log: each tile's `signal` changes, re-joins,
#                and every stream's counters once a second
#   bench.jsonl  the scratch Bench's run log (patches, re-patches)
#   ptp.txt      the Linux box's PTP clock every 250 ms (state, error, steps)
#   marks.txt    when each route was asked for (UTC)
#
# Each machine's gate lock is held while it works. Nothing is installed;
# the scratch folder is removed at the end. Evidence:
# fixtures/validation/n31-route-<time>/.
set -u
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.."

TILES=${1:-3}
STAMP=$(date +%Y%m%d-%H%M%S)
OUT="fixtures/validation/n31-route-$STAMP"
SCRATCH="lunalux/scratch/n31"
mkdir -p "$OUT"
IFACE=$(sed -n '/^\[network\]/,/^\[/s/^interface = "\(.*\)"/\1/p' \
    "$HOME/Library/Application Support/LunaLux/config.toml")
PATTERN=target/release/lunalux-pattern
PIDS=""

source scripts/lib-gate-lock.sh
cleanup() {
    for pid in $PIDS; do kill "$pid" 2>/dev/null; done
    # A headless Bench makes a wall of its own (MV-14): it goes too.
    ssh ${LUNALUX_LINUX} "kill \$(cat ~/$SCRATCH/bench.pid 2>/dev/null) 2>/dev/null; pkill -f '[l]unalux/scratch/n31/src/target/release/lunalux' ; rm -rf ~/$SCRATCH/walls ; pkill -f '[p]tpwatch --host-clock' ; true" \
        2>/dev/null
    wait 2>/dev/null
    gate_lock_release
}
trap cleanup EXIT INT TERM HUP

cargo build --release -q -p lunalux-pattern || exit 1

echo "==> building this branch on ${LUNALUX_LINUX} ($SCRATCH)"
ssh ${LUNALUX_LINUX} "mkdir -p ~/$SCRATCH/src" || exit 1
rsync -a --delete --exclude .git --exclude target --exclude spikes --exclude fixtures \
    ./ "${LUNALUX_LINUX}:$SCRATCH/src/" || exit 1
ssh ${LUNALUX_LINUX} "bash -l -c 'cd ~/$SCRATCH/src && source scripts/lib-gate-lock.sh && gate_lock_acquire \
    && cargo build --release -q -p lunalux-bench -p lunalux-multiview'" || exit 1

# A settings file of the scratch Bench's own: its own ports and results,
# a run log, a name nobody will take for the engine, and no PTP follower
# (the installed engine's is the machine's one, ADR 0030).
ssh ${LUNALUX_LINUX} "python3 - ~/.config/lunalux/config.toml ~/$SCRATCH/config.toml ~/$SCRATCH ${LUNALUX_LINUX}" <<'PY' || exit 1
import re, sys
text = open(sys.argv[1]).read()
def put(section, key, value):
    global text
    start = text.index(f"[{section}]")
    end = text.find("\n[", start + 1)
    end = len(text) if end == -1 else end
    body = re.sub(rf"(?m)^{key} = .*$", f"{key} = {value}", text[start:end], count=1)
    text = text[:start] + body + text[end:]
put("bench", "port", "7930")
put("bench", "results", f'"{sys.argv[3]}/results"')
put("bench", "logging", "true")
put("node", "port", "7931")
put("node", "label", f'"{sys.argv[4]} N31 scratch"')
put("ptp", "enabled", "false")
open(sys.argv[2], "w").write(text)
PY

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

# Sources first, so nothing is routed to a stream that is not there yet.
kinds=(grid bars gradient latency)
for n in $(seq 1 "$TILES"); do
    "$PATTERN" "${kinds[$((n - 1))]}" --size 1920x1080 --rate 60 --dest "239.20.31.$n:5004" \
        --iface "$IFACE" --ptp --duration 100 --label "N31 $n" \
        > "$OUT/pattern-$n.txt" 2>&1 &
    PIDS="$PIDS $!"
done

ssh ${LUNALUX_LINUX} "cd ~/$SCRATCH && export XDG_RUNTIME_DIR=/run/user/\$(id -u) WAYLAND_DISPLAY=wayland-0; \
    ~/$SCRATCH/src/target/release/lunalux --config config.toml --headless > bench.txt 2>&1 &
    echo \$! > bench.pid
    for _ in \$(seq 1 40); do curl -s 127.0.0.1:7930/api/v1/connections > /dev/null && break; sleep 0.25; done
    ~/.local/bin/lunalux-ptpwatch --host-clock --seconds 45 > ptp.txt 2>&1 &
    ~/$SCRATCH/src/target/release/lunalux-multiview --config config.toml --node-service-port 7930 --name N31 \
        --layout 2x2 --labels on --duration 45 --log wall.jsonl > wall.txt 2>&1" &
WALL=$!
PIDS="$PIDS $WALL"
START=$(date +%s)
sleep 4

# Wait for the scratch Bench's Connections to see the sources and tiles.
for _ in $(seq 1 30); do
    ssh ${LUNALUX_LINUX} "curl -s 127.0.0.1:7930/api/v1/connections" > "$OUT/connections-before.json"
    python3 - "$OUT/connections-before.json" "$TILES" > "$OUT/routes.txt" <<'PY' && break
import json, sys
view = json.load(open(sys.argv[1]))
tiles = int(sys.argv[2])
senders, receivers = {}, {}
for node in view.get("nodes", []):
    for device in node.get("devices", []):
        for s in device.get("sources", []):
            d = s.get("destination") or ""
            if d.startswith("239.20.31.") and s.get("essence") == "video":
                senders[int(d.split(".")[3].split(":")[0])] = (node["key"], s["id"])
        if not node.get("is_self"):
            continue
        for r in device.get("destinations", []):
            full = r.get("name", "") + " " + (r.get("also_called") or "")
            if r.get("essence") != "video":
                continue
            for n in range(1, 5):
                if f"Tile {n}" in full or f"Tile {'ABCD'[n - 1]}" in full:
                    receivers[n] = (node["key"], r["id"])
if len(senders) < tiles or len(receivers) < tiles:
    sys.exit(1)
for n in range(1, tiles + 1):
    print(*senders[n], *receivers[n], sep="\t")
PY
    sleep 1
done
[ -s "$OUT/routes.txt" ] || { echo "the scratch Connections never showed the sources and tiles"; exit 1; }

n=0
while IFS=$'\t' read -r from sender to receiver; do
    n=$((n + 1))
    python3 -c 'import datetime; print(datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:-3])' \
        | sed "s/$/ route $n (+$(( $(date +%s) - START )) s)/" >> "$OUT/marks.txt"
    body=$(python3 -c 'import json, sys; print(json.dumps(dict(zip(
        ["from_node", "sender", "to_node", "receiver"], sys.argv[1:]), follow_audio=False)))' \
        "$from" "$sender" "$to" "$receiver")
    ssh -n ${LUNALUX_LINUX} "curl -s -X POST 127.0.0.1:7930/api/v1/connections/patch -H 'Content-Type: application/json' \
        -d '$body'" \
        > "$OUT/patch-$n.json"
    sleep 1
done < "$OUT/routes.txt"
echo "routed; watching until the wall closes"

wait "$WALL"
ssh ${LUNALUX_LINUX} "kill \$(cat ~/$SCRATCH/bench.pid 2>/dev/null) 2>/dev/null; sleep 1; \
    cp ~/$SCRATCH/results/logs/bench/*.jsonl ~/$SCRATCH/bench.jsonl 2>/dev/null; true"
scp -q "${LUNALUX_LINUX}:$SCRATCH/wall.jsonl" "${LUNALUX_LINUX}:$SCRATCH/wall.txt" "${LUNALUX_LINUX}:$SCRATCH/ptp.txt" \
    "${LUNALUX_LINUX}:$SCRATCH/bench.txt" "${LUNALUX_LINUX}:$SCRATCH/bench.jsonl" "$OUT/" 2>/dev/null
ssh ${LUNALUX_LINUX} "rm -rf ~/$SCRATCH/results ~/$SCRATCH/*.jsonl ~/$SCRATCH/*.txt"
echo "evidence in $OUT"
