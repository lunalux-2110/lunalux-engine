#!/bin/bash
# LX-12 rehearsal of lx06-deb-check.sh's step 4, on a scratch Bench beside
# the owner's (page 7898, node 7897, its own settings folder, PTP off, one
# slot), so the dev install on 7810 is not touched. The binaries under test
# sit together in <bindir>: Bench runs the viewer it finds beside itself.
#   rehearse.sh <bindir> <rounds> <label>
set -u
bindir=$1; rounds=${2:-5}; label=${3:-$(basename "$bindir")}
R=$HOME/lx12-rehearsal; CFG=$R/cfg-$label; UNIT=lx12-bench-$label
SLOT="LX12 Rehearsal"
rm -rf "$CFG"; mkdir -p "$CFG" "$R/results"
awk -v results="$R/results" -v slot="$SLOT" '
  /^\[/ { sec=$0 }
  sec=="[ptp]"    && /^enabled *=/ { print "enabled = false"; next }
  sec=="[viewer]" && /^slots *=/   { print "slots = \"" slot "\""; next }
  sec=="[node]"   && /^label *=/   { print "label = \"LX-12 rehearsal\""; next }
  sec=="[node]"   && /^port *=/    { print "port = 7897"; next }
  sec=="[bench]"  && /^port *=/    { print "port = 7898"; next }
  sec=="[bench]"  && /^results *=/ { print "results = \"" results "\""; next }
  { print }' ~/.config/lunalux/config.toml > "$CFG/config.toml"

start() { systemd-run --user --unit="$UNIT" --collect --quiet \
    "$bindir/lunalux-bench" --config "$CFG/config.toml" --port 7898 --node-port 7897; }
stop() { systemctl --user stop "$UNIT" 2>/dev/null; }
up() { for _ in $(seq 1 30); do curl -s --max-time 1 http://127.0.0.1:7898/api/slots >/dev/null && return 0; sleep 0.5; done; return 1; }

stop; start; up || { echo "the scratch Bench did not come up"; stop; exit 1; }
python3 - <<'PY' || { stop; exit 1; }
import glob, json, os, subprocess, urllib.request
def get(url):
    with urllib.request.urlopen(url, timeout=3) as r:
        return json.load(r)
addr = subprocess.run(["ip", "-4", "-o", "addr", "show", "ens6"], capture_output=True,
                      text=True).stdout.split()[3].split("/")[0]
slot = [s for s in get("http://127.0.0.1:7898/api/slots")["slots"] if not s["window"]][0]
receiver = next(r for r in get(f"http://{addr}:7897/x-nmos/node/v1.3/receivers")
                if r["label"] == slot["label"])
sdp = "\r\n".join(["v=0", f"o=- 1 0 IN IP4 {addr}", "s=LX-12 rehearsal", "t=0 0",
    "m=video 5004 RTP/AVP 97", "c=IN IP4 239.21.99.12/64",
    f"a=source-filter: incl IN IP4 239.21.99.12 {addr}", "a=rtpmap:97 pyrowave/90000",
    "a=fmtp:97 sampling=YCbCr-4:4:4;width=1920;height=1080;exactframerate=60;depth=10;"
    "colorimetry=BT709;SSN=ST2110-22:2019;TP=2110TPW",
    "a=ts-refclk:localmac=00-00-00-00-00-00", "a=mediaclk:direct=0", "a=sendonly", ""])
body = json.dumps({"master_enable": True, "activation": {"mode": "activate_immediate"},
                   "transport_file": {"type": "application/sdp", "data": sdp}}).encode()
req = urllib.request.Request(
    f"http://{addr}:7897/x-nmos/connection/v1.1/single/receivers/{receiver['id']}/staged",
    data=body, method="PATCH", headers={"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=5) as r:
    print(f"routed {slot['name']} over IS-05: HTTP {r.status}")
PY
SINCE=$(date '+%Y-%m-%d %H:%M:%S')
back=0; stayed=0
for round in $(seq 1 "$rounds"); do
    sleep 3
    stop; start; up
    pid=""
    for _ in $(seq 1 20); do
        sleep 1
        pid=$(pgrep -f -- "$bindir/lunalux-viewer-dev --slot $SLOT" | head -1)
        [ -n "$pid" ] && break
    done
    sleep 5
    if [ -n "$pid" ]; then back=$((back+1)); fi
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then stayed=$((stayed+1)); s="still up 5 s later"; else s="NOT up 5 s later"; fi
    echo "restart $round: window $([ -n "$pid" ] && echo "came back (pid $pid)" || echo "did NOT come back"), $s"
done
curl -s --max-time 2 http://127.0.0.1:7898/api/slots | python3 -c 'import json,sys; [print("slot note:", s["name"], "|", s["note"]) for s in json.load(sys.stdin)["slots"]]'
stop
crashes=$(journalctl -k --since "$SINCE" --no-pager -o short | grep -E "lunalux|viewer-dev" | grep -E "segfault|general protection|trap")
journalctl --user -u "$UNIT" --since "$SINCE" --no-pager -o cat | grep -E "window (stopped|could not)" | sort | uniq -c
echo "$label: $back of $rounds came back, $stayed stayed up; kernel-logged crashes: $( [ -n "$crashes" ] && echo "$crashes" | wc -l || echo 0)"
[ -n "$crashes" ] && echo "$crashes"
