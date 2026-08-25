#!/bin/bash
# LunaLux bench check — tells you the state of the bench in plain English.
# Read-only: changes nothing. Run any time to see if things are ready.
#
#   bash scripts/bench-check.sh
set -u
cd "$(dirname "$0")/.." || exit 1
export PATH="$HOME/.cargo/bin:$PATH"

# --- this machine's settings ----------------------------------------------
# R-01 moved the bench's addresses out of these scripts and into the
# settings file every LunaLux tool now reads, so a second machine needs no
# edits here. `lunalux-bench --print-settings` renders what the settings
# file plus any flags resolve to — the same values the tools themselves run
# on — and `setting <table> <key>` picks one out of it. Environment
# variables still win, so `BOX=... bash scripts/...` works as it always did.
#
# These scripts are stopgaps that R-02 retires (release-requirements.md
# R2). Until then they at least stop being wired to one bench.
bench_binary() {
    for candidate in target/release/lunalux-bench target/debug/lunalux-bench; do
        if [ -x "$candidate" ]; then echo "$candidate"; return 0; fi
    done
    cargo build --release -q -p lunalux-bench >&2 || return 1
    echo target/release/lunalux-bench
}
SETTINGS=$("$(bench_binary)" --print-settings 2>/dev/null || true)
setting() {
    printf '%s\n' "$SETTINGS" | awk -v table="[$1]" -v key="$2" '
        /^\[/ { in_table = ($0 == table); next }
        in_table && $1 == key {
            sub(/^[^=]*= */, "")
            gsub(/^"|"$/, "")
            print
            exit
        }'
}
BOX="${BOX:-$(setting device address)}"
PORT="${PORT:-$(setting device port)}"
IFACE="${IFACE:-$(setting network interface)}"
if [ -z "${BOX:-}" ] || [ -z "${IFACE:-}" ]; then
    echo "✗ This machine has no video device address or no network interface set."
    echo "  Start LunaLux Bench and fill them in on the Settings panel, or pass"
    echo "  BOX=<address> IFACE=<interface> to this script."
    exit 1
fi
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
# NOTE: this MUST join the multicast group before counting. A NIC
# hardware-filters multicast nobody has joined, so an interface counter read
# without a join shows ~0 even while the stream is arriving perfectly
# (research/04, "two tooling bugs this exposed"). bench-run.sh was fixed for
# this; this script was not, and it cost an M2-09 bench session by reporting
# "NO VIDEO ARRIVING" for a stream that was arriving at full wire rate.
echo "Measuring actual traffic on $IFACE for 3 seconds..."
RATE=$(python3 - "$API" "$IFACE" <<"PYARRIVE"
import json, re, socket, struct, subprocess, sys, time

api, iface = sys.argv[1], sys.argv[2]

def curl(*args):
    return subprocess.run(["curl", "-s", "-m", "5", *args],
                          capture_output=True, text=True).stdout

def fail():
    print(0)
    sys.exit(0)

# Listen for the first sender the box says is actually transmitting.
try:
    senders = json.loads(curl(api + "/x-nmos/node/v1.3/senders"))
except Exception:
    fail()

group = port = None
for sender in senders:
    active = curl(api + "/x-nmos/connection/v1.1/single/senders/%s/active" % sender["id"])
    try:
        if not json.loads(active).get("master_enable", False):
            continue
    except Exception:
        continue
    sdp = curl(api + "/x-nmos/connection/v1.1/single/senders/%s/transportfile" % sender["id"])
    addr = re.search(r"c=IN IP4 ([0-9.]+)", sdp)
    media = re.search(r"m=video ([0-9]+)", sdp)
    if addr and media:
        group, port = addr.group(1), int(media.group(1))
        break
if group is None:
    fail()

local = subprocess.run(["ipconfig", "getifaddr", iface],
                       capture_output=True, text=True).stdout.strip()
if not local:
    fail()

sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
sock.bind(("", port))
sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                struct.pack("4s4s", socket.inet_aton(group), socket.inet_aton(local)))
sock.settimeout(2)
seen, started = 0, time.time()
try:
    while time.time() - started < 3.0:
        sock.recv(2000)
        seen += 1
except socket.timeout:
    pass
print(int(seen / 3))
PYARRIVE
)
RATE=${RATE:-0}
echo "  $IFACE is receiving ~$RATE packets/second on the sender's group"
echo "  (sampled through a plain UDP socket, which at 1080p60 reads about half"
echo "   the wire — that is the ceiling research/04 measured, not a fault. This"
echo "   only has to prove video is arriving.)"
echo
if [ "$RATE" -lt 1000 ]; then
    echo "✗ NO VIDEO ARRIVING."
    echo "  The box may report a sender as on, but nothing is being transmitted."
    echo "  Most likely cause: the test pattern generator is powered off, or its"
    echo "  cable is not plugged into the SDI IN of the channel listed above."
    echo "  Fix that, then run this check again."
else
    echo "✓ Video is flowing. Expected through a socket: 720p60 ~113,000/s,"
    echo "  1080p60 ~125,000/s (half the wire). LunaLux itself receives the"
    echo "  full rate over the BPF path — see ADR 0012."
    echo "  Ready to run:  bash scripts/bench-run.sh"
fi
