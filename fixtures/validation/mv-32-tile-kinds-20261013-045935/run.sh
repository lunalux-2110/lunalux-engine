#!/bin/bash
# MV-32: a tile of a normal 2x2 wall made a difference tile by the page's
# own PATCH, and back; what lab-brat's Connections shows each time.
set -u
ENGINE="/Users/engineer/Desktop/Project 2110/worktrees/MV-32-diff-tile"
cd "$ENGINE" || exit 1
CP=/tmp/mv32-labbrat.sock
R() { ssh -o ControlPath=$CP lab-brat "$@"; }
OUT="fixtures/validation/mv-32-tile-kinds-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"
cp "$0" "$OUT/run.sh"
source scripts/lib-gate-lock.sh
gate_lock_acquire
R 'for i in $(seq 1 120); do mkdir /tmp/lunalux-gate.lock.d 2>/dev/null && echo "MV-32 from prawnstar since $(date +%T)" > /tmp/lunalux-gate.lock.info && exit 0; sleep 1; done; exit 1' || exit 1
cleanup() {
    R 'pkill -f /tmp/mv32/lunalux-multiview; sleep 1; rmdir /tmp/lunalux-gate.lock.d 2>/dev/null; rm -f /tmp/lunalux-gate.lock.info' 2>/dev/null
    ssh -o ControlPath=$CP -O cancel -L 17840:127.0.0.1:7840 lab-brat 2>/dev/null
    gate_lock_release
}
trap cleanup EXIT

R 'cd /tmp/mv32 && nohup ./lunalux-multiview --name "MV-32 quad" --layout 2x2 --headless --iface en0 --duration 45 > quad.log 2>&1 &'
sleep 8
receivers() { # what lab-brat's Connections lists for this wall
    R 'curl -s -m 3 127.0.0.1:7810/api/connections' > "$OUT/$1.json"
    python3 - "$OUT/$1.json" <<'PY' | tee "$OUT/$1.txt"
import json, sys
for node in json.load(open(sys.argv[1])).get("nodes", []):
    if node.get("is_self"):
        for device in node.get("devices", []):
            for r in device.get("destinations", []):
                if "MV-32 quad" in r.get("name", "") and r.get("essence") == "video":
                    print("  ", r["name"])
PY
}
PATCHW() { R "curl -s -m 5 -X PATCH 127.0.0.1:7840/api/v1/wall -H 'Content-Type: application/json' -d '$1'" > "$OUT/$2.json"; python3 -c '
import json,sys; w=json.load(open(sys.argv[1]))
print("  page says:", w.get("error") or [(t["key"], "difference" if t["difference"] else "picture") for t in w["tiles"]], "tile_kinds:", w.get("wall",{}).get("tile_kinds"))' "$OUT/$2.json"; }

echo "as opened:"; receivers before
echo "tile 4 made a difference tile:"; PATCHW '{"tile_kinds":{"4":"difference"}}' made-difference; sleep 1; receivers difference-1s; sleep 5; receivers difference-6s
ssh -o ControlPath=$CP -O forward -L 17840:127.0.0.1:7840 lab-brat
CHROME="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
[ -x "$CHROME" ] && "$CHROME" --headless=new --disable-gpu --window-size=1000,1100 --virtual-time-budget=3000 \
    --screenshot="$OUT/page-tile-4-difference.png" http://127.0.0.1:17840/ > /dev/null 2>&1
echo "and a picture again:"; PATCHW '{"tile_kinds":{"4":"picture"}}' made-picture; sleep 6; receivers picture-6s
echo "a kind that is not one:"; PATCHW '{"tile_kinds":{"4":"grey"}}' refused
R 'cat /tmp/mv32/quad.log' > "$OUT/quad.log"
echo "evidence: $OUT"
