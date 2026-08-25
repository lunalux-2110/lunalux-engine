#!/bin/bash
# LunaLux bench run — measures packet loss for whatever the box is currently
# sending. Does everything itself: finds the sender, fetches its SDP, turns it
# on if needed, measures, and explains the result in plain English.
#
#   bash scripts/bench-run.sh            # 45 s on SDI 1
#   SECS=20 bash scripts/bench-run.sh    # shorter
#   CH="SDI 2" bash scripts/bench-run.sh # another channel
#
# You only ever need to: turn the generator on, pick its format, run this.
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
SECS="${SECS:-45}"
CH="${CH:-SDI 1}"

RESULTS="${RESULTS:-$(setting bench results)}"
OUT="${RESULTS:-fixtures/validation}/bench-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"

echo "LunaLux bench run  ($CH, ${SECS}s)"
echo "=================================="

# --- find the sender, fetch its SDP, enable it if needed -------------------
INFO=$(python3 - "$API" "$CH" "$OUT" <<"PYEOF"
import json, sys, subprocess, re
api, want, out = sys.argv[1], sys.argv[2], sys.argv[3]

def curl(*args):
    return subprocess.run(["curl", "-s", "-m", "5", *args],
                          capture_output=True, text=True).stdout

senders = json.loads(curl(api + "/x-nmos/node/v1.3/senders"))
match = [s for s in senders if s["description"] == want]
if not match:
    print("ERROR|no video sender called '%s' on the box" % want); sys.exit(0)
sid = match[0]["id"]

sdp = curl(api + "/x-nmos/connection/v1.1/single/senders/%s/transportfile" % sid)
if "m=video" not in sdp:
    print("ERROR|the box returned no usable SDP for %s" % want); sys.exit(0)
open(out + "/stream.sdp", "w").write(sdp)

m = re.search(r"width=(\d+); *height=(\d+); *exactframerate=([\d/]+)", sdp)
fmt = "%sx%s@%s" % m.groups() if m else "unknown"

active = json.loads(curl(api + "/x-nmos/connection/v1.1/single/senders/%s/active" % sid))
if not active.get("master_enable", False):
    curl("-X", "PATCH", "-H", "Content-Type: application/json",
         "-d", json.dumps({"master_enable": True,
                           "activation": {"mode": "activate_immediate"}}),
         api + "/x-nmos/connection/v1.1/single/senders/%s/staged" % sid)
    print("INFO|turned the %s sender on" % want)

# expected packet rate, for the verdict later
exp = 0
if m:
    w, h, r = int(m.group(1)), int(m.group(2)), m.group(3)
    rate = eval(r) if "/" in r else float(r)   # e.g. 60000/1001
    exp = int(w * h * 2.5 / 1220 * rate)
print("OK|%s|%d|%s" % (fmt, exp, sid))
PYEOF
)

while IFS= read -r line; do
    case "$line" in
        ERROR\|*) echo "✗ ${line#ERROR|}"; exit 1 ;;
        INFO\|*)  echo "  ${line#INFO|}" ;;
        OK\|*)    IFS='|' read -r _ FMT EXPECTED SID <<< "$line" ;;
    esac
done <<< "$INFO"

echo "  Format the box is sending: $FMT  (expect ~$(printf "%'d" "$EXPECTED") packets/second)"

# --- is video actually flowing? -------------------------------------------
# NOTE: this MUST join the multicast group first. A NIC hardware-filters
# multicast traffic nobody has joined, so an interface counter read without
# a join shows ~0 even while the stream is arriving perfectly.
ARRIVING=$(python3 - "$OUT/stream.sdp" "$IFACE" <<"PYEOF"
import re, socket, struct, sys, time
sdp = open(sys.argv[1]).read()
grp = re.search(r"c=IN IP4 ([\d.]+)", sdp).group(1)
port = int(re.search(r"m=video (\d+)", sdp).group(1))
# local address on the bench interface
import subprocess
local = subprocess.run(["ipconfig", "getifaddr", sys.argv[2]],
                       capture_output=True, text=True).stdout.strip() or "0.0.0.0"
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
s.bind(("", port))
s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
             struct.pack("4s4s", socket.inet_aton(grp), socket.inet_aton(local)))
s.settimeout(2)
n, t0 = 0, time.time()
try:
    while time.time() - t0 < 2.0:
        s.recv(2000); n += 1
except socket.timeout:
    pass
print(int(n / 2))
PYEOF
)
if [ "${ARRIVING:-0}" -lt 1000 ]; then
    echo "✗ No video arriving (only ${ARRIVING:-0} packets/second on the stream's"
    echo "  multicast group). Check that the generator is on and feeding $CH."
    exit 1
fi
echo "  Arriving on the group: $(printf "%'d" "$ARRIVING")+ packets/second (sampled)"

# --- measure --------------------------------------------------------------
echo
echo "Measuring for ${SECS}s (nothing to do — this is automatic)..."
cargo build --release -q -p lunalux-probe || exit 1
snap() { netstat -s -p udp > "$OUT/$1.udp.txt"; netstat -s -p ip > "$OUT/$1.ip.txt";
         netstat -I "$IFACE" -b > "$OUT/$1.if.txt"; }
{ sysctl net.link.generic.system 2>/dev/null; sw_vers; date; } > "$OUT/env.txt"
snap before
target/release/lunalux-probe live "$OUT/stream.sdp" --iface "$IFACE" --json --interval 5 \
    --duration "$SECS" > "$OUT/run.jsonl" 2> "$OUT/run.stderr.log"
snap after

# --- explain --------------------------------------------------------------
echo
python3 - "$OUT" "$FMT" "$EXPECTED" <<"PYEOF"
import json, sys, re
out, fmt, expected = sys.argv[1], sys.argv[2], int(sys.argv[3])
lines = [l for l in open(out + "/run.jsonl") if l.strip()]
if not lines:
    print("✗ The measurement produced no data. See %s/run.stderr.log" % out)
    print(open(out + "/run.stderr.log").read().strip()[:300]); sys.exit(1)
d = json.loads(lines[-1])
placed, lost = d["packets_placed"], d["packets_lost"]
total = placed + lost
pct = 100.0 * lost / total if total else 0.0

def counter(path, needle):
    for line in open(out + "/" + path):
        if needle in line:
            return int(re.search(r"(\d[\d,]*)", line).group(1).replace(",", ""))
    return 0

ip_delta = counter("after.ip.txt", "total packets received") - counter("before.ip.txt", "total packets received")
sock_drop = counter("after.udp.txt", "dropped due to full socket buffers") - counter("before.udp.txt", "dropped due to full socket buffers")

print("RESULT for %s" % fmt)
print("=" * 40)
print("  packets we received : %s" % f"{placed:,}")
print("  packets lost        : %s  (%.1f%%)" % (f"{lost:,}", pct))
print("  frames completed    : %s of %s" % (f"{d['frames_completed']:,}", f"{d['frames_completed']+d['frames_damaged']:,} assembled"))
print("  kernel socket drops : %s   (0 = our receive code kept up)" % f"{sock_drop:,}")
print("  IP layer saw        : %s packets during the run" % f"{ip_delta:,}")
print()
if total == 0:
    print("✗ MEASUREMENT FAILED — we received no packets at all.")
    print("  The stream is on the wire but our receiver saw none of it.")
    print("  Usually means the wrong network interface. See run.stderr.log.")
elif pct < 1.0:
    print("✓ CLEAN. This format works end to end on this Mac.")
elif sock_drop > 0:
    print("✗ Loss in OUR socket buffer — the receive code could not keep up.")
else:
    print("✗ Loss BELOW our code: packets vanished inside the kernel before")
    print("  reaching us (socket drops are zero). This is the dispatch-ceiling")
    print("  problem in research/04.")
print()
print("Everything saved in: %s" % out)
print('Next: start a Claude session and say "analyze %s".' % out)
PYEOF
