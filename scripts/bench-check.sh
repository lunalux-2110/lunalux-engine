#!/bin/bash
# LunaLux bench check — tells you the state of the bench in plain English.
# Read-only: changes nothing. Run any time to see if things are ready.
#
#   bash scripts/bench-check.sh
set -u
BOX="${BOX:-10.0.0.2}"
PORT="${PORT:-8090}"
IFACE="${IFACE:-en5}"
API="http://$BOX:$PORT"

echo "LunaLux bench check"
echo "==================="

if ! ping -c 1 -W 2000 "$BOX" >/dev/null 2>&1; then
    echo "✗ Cannot reach the Blackmagic box at $BOX."
    echo "  Check: is it powered on, and is the Cat6a cable connected to $IFACE?"
    exit 1
fi
echo "✓ Blackmagic box reachable at $BOX"

python3 - "$API" <<"PYEOF"
import json, sys, subprocess, re

api = sys.argv[1]

def get(path):
    r = subprocess.run(["curl", "-s", "-m", "5", api + path],
                       capture_output=True, text=True)
    return r.stdout

try:
    senders = json.loads(get("/x-nmos/node/v1.3/senders"))
except Exception:
    print("✗ NMOS API not responding — cannot list senders.")
    sys.exit(1)

# Video senders are those whose description has no /Audio or /Ancillary suffix.
video = sorted([s for s in senders if "/" not in s["description"]],
               key=lambda s: s["description"])

print()
print("Video senders on the box:")
for s in video:
    sid = s["id"]
    try:
        active = json.loads(get("/x-nmos/connection/v1.1/single/senders/%s/active" % sid))
        on = active.get("master_enable", False)
        tp = (active.get("transport_params") or [{}])[0]
        dest = "%s:%s" % (tp.get("destination_ip", "?"), tp.get("destination_port", "?"))
    except Exception:
        on, dest = False, "?"
    sdp = get("/x-nmos/connection/v1.1/single/senders/%s/transportfile" % sid)
    m = re.search(r"width=(\d+); *height=(\d+); *exactframerate=([\d/]+)", sdp)
    fmt = "%sx%s@%s" % (m.group(1), m.group(2), m.group(3)) if m else "no format (no video input?)"
    print("  %-8s %-13s %-24s -> %s" % (s["description"],
                                        "TRANSMITTING" if on else "off", fmt, dest))
    print("           id=%s" % sid)
PYEOF

echo
echo "Measuring actual traffic on $IFACE for 3 seconds..."
A=$(netstat -I "$IFACE" -b 2>/dev/null | awk 'NR==2{print $5}')
sleep 3
B=$(netstat -I "$IFACE" -b 2>/dev/null | awk 'NR==2{print $5}')
RATE=$(( (B - A) / 3 ))
echo "  $IFACE is receiving ~$RATE packets/second"
echo
if [ "$RATE" -lt 1000 ]; then
    echo "✗ NO VIDEO ARRIVING."
    echo "  The box may report a sender as on, but nothing is being transmitted."
    echo "  Most likely cause: the test pattern generator is powered off, or its"
    echo "  cable is not plugged into the SDI IN of the channel listed above."
    echo "  Fix that, then run this check again."
else
    echo "✓ Video is flowing. Expected: 720p60 ~113,000/s, 1080p60 ~255,000/s."
    echo "  Ready to run:  bash scripts/bench-run.sh"
fi
