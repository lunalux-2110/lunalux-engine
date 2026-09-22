#!/bin/bash
# PTP-05 — the cross-domain grandmaster scanner, and its cost to the
# running follower.
#
#   bash scripts/ptp05-scan-check.sh [iface] [domain]
#
# Two questions, both answered in about a minute of listening:
#
#   1. Does the scanner find what is actually on this network — the
#      converter's own grandmaster on domain 127, with its identity and
#      class — through the node service and from a terminal?
#   2. Does running it disturb the follower? The brief's acceptance is
#      "offset before/after within noise", so this samples the live
#      offset for a window BEFORE a scan, runs scans across the next
#      window, and compares the two distributions.
#
# It never touches this machine's settings: it runs its own Bench on its
# own ports with its own config file. Everything lands in a timestamped
# folder under fixtures/validation/.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

IFACE="${1:-en5}"
DOMAIN="${2:-127}"
PORT=7824
NODE_PORT=7825
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/ptp-05-gm-scanner-$STAMP"
WORK="$(mktemp -d)"

BENCH=./target/release/lunalux-bench
PTPWATCH=./target/release/lunalux-ptpwatch
for bin in "$BENCH" "$PTPWATCH"; do
    [ -x "$bin" ] || {
        echo "build them first:" >&2
        echo "  cargo build --release -p lunalux-bench -p lunalux-ptpwatch" >&2
        exit 1
    }
done

mkdir -p "$OUT"
FAILED=0
step()  { echo; echo "==> $*"; }
pass()  { echo "    PASS  $*"; }
fail()  { echo "    FAIL  $*"; FAILED=1; }

cleanup() {
    trap - EXIT INT TERM
    [ -n "${BENCH_PID:-}" ] && kill "$BENCH_PID" 2>/dev/null
    wait 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

REGION="${LUNALUX_PTP_CLOCK:-$HOME/Library/Caches/LunaLux/ptp-clock.v1}"
echo "PTP-05 grandmaster scanner check"
echo "  interface $IFACE   expecting a grandmaster on domain $DOMAIN"
echo "  evidence  $OUT"

if [ -e "$REGION" ]; then
    echo
    echo "!! A LunaLux PTP service is already publishing on this machine, so"
    echo "!! this script cannot start its own. Quit the running Bench (or"
    echo "!! switch PTP off in its Settings) and run this again."
    exit 1
fi

# ------------------------------------------------ 1. from a terminal
step "the scanner, from a terminal, with no service running at all"
"$PTPWATCH" --scan --interface "$IFACE" --seconds 5 \
    > "$OUT/01-scan-no-service.txt" 2>&1
RC=$?
cat "$OUT/01-scan-no-service.txt"
if [ $RC -eq 0 ] && grep -qE "^$DOMAIN " "$OUT/01-scan-no-service.txt"; then
    pass "found a grandmaster on domain $DOMAIN without a follower running"
else
    fail "no grandmaster on domain $DOMAIN (exit $RC)"
fi

# ------------------------------------------- 2. the service, and the page
step "starting the PTP service so there is a lock to disturb"
cat > "$WORK/config.toml" <<EOF
version = 1

[network]
interface = "$IFACE"

[ptp]
enabled = true
interface = "$IFACE"
domain = $DOMAIN

[bench]
port = $PORT
results = "$WORK/results"

[node]
port = $NODE_PORT
EOF
"$BENCH" --config "$WORK/config.toml" > "$OUT/02-bench.log" 2>&1 &
BENCH_PID=$!

PTP="http://127.0.0.1:$PORT/node-service/v1/ptp"
LOCKED=0
for _ in $(seq 1 30); do
    sleep 1
    kill -0 "$BENCH_PID" 2>/dev/null || { echo "bench died:"; cat "$OUT/02-bench.log"; exit 1; }
    curl -s --max-time 3 "$PTP" 2>/dev/null | grep -q '"locked":true' && { LOCKED=1; break; }
done
[ "$LOCKED" = 1 ] && pass "the follower is locked" \
                  || fail "the follower never locked — the disturbance test cannot mean anything"

# --------------------------------------- 3. the endpoint finds the same GM
step "the same answer over the node service's control channel"
curl -s --max-time 40 "http://127.0.0.1:$PORT/node-service/v1/ptp-scan?seconds=5" \
    > "$OUT/03-scan-endpoint.json"
python3 - "$OUT/03-scan-endpoint.json" "$DOMAIN" <<'PY'
import json, sys
report = json.load(open(sys.argv[1]))
want = int(sys.argv[2])
masters = report.get("masters", [])
print(f"   heard {report.get('announces')} Announce of {report.get('messages')} "
      f"message(s) on domain(s) {report.get('domains')}")
for m in masters:
    print(f"   domain {m['domain']:>3}  {m['identity']}  pri1={m['priority1']} "
          f"pri2={m['priority2']} class={m['clock_class']} steps={m['steps_removed']} "
          f"{'PTP' if m['traceable'] else 'arbitrary'} "
          f"x{m['announces']} every {m['announce_interval_s']}s from {m['source']}")
sys.exit(0 if any(m["domain"] == want for m in masters) else 1)
PY
[ $? -eq 0 ] && pass "the endpoint finds the grandmaster on domain $DOMAIN too" \
             || fail "the endpoint did not find a grandmaster on domain $DOMAIN"

# ------------------------------- 4. does scanning perturb the lock?
step "the brief's question: does scanning disturb the follower?"
sample() {   # sample <seconds> <outfile>
    local n="$1" file="$2"
    : > "$file"
    for _ in $(seq 1 "$n"); do
        curl -s --max-time 2 "$PTP" \
            | python3 -c 'import json,sys
d=json.load(sys.stdin)
v=d.get("offset_now_us")
print(v if v is not None else "")' >> "$file"
        sleep 1
    done
}

echo "    sampling the offset for 20s with nothing else running…"
sample 20 "$OUT/04-offset-quiet.txt"

echo "    sampling for 20s while scans run back to back…"
( for _ in $(seq 1 4); do
      curl -s --max-time 30 "http://127.0.0.1:$PORT/node-service/v1/ptp-scan?seconds=5" \
          >> "$OUT/05-scans-during.json"
      echo >> "$OUT/05-scans-during.json"
  done ) &
SCANS=$!
sample 20 "$OUT/06-offset-scanning.txt"
wait "$SCANS" 2>/dev/null

python3 scripts/ptp05-disturbance.py \
    "$OUT/04-offset-quiet.txt" "$OUT/06-offset-scanning.txt" \
    > "$OUT/07-disturbance.txt" 2>&1
RC=$?
cat "$OUT/07-disturbance.txt"
[ $RC -eq 0 ] && pass "scanning does not move the follower out of noise" \
             || fail "the offset moved while scanning — see 07-disturbance.txt"

# ------------------------------------------------------------- verdict
{
    echo "PTP-05 grandmaster scanner check — $STAMP"
    echo "machine:   $(hostname)"
    echo "interface: $IFACE   expected domain: $DOMAIN"
    echo "verdict:   $([ $FAILED -eq 0 ] && echo PASS || echo FAIL)"
} > "$OUT/00-summary.txt"

echo
echo "--------------------------------------------------------------------"
if [ $FAILED -eq 0 ]; then
    echo " PASS — the scanner finds what is there, and costs the lock nothing."
else
    echo " FAIL — see the logs; every step's output is in the folder."
fi
echo " evidence: $OUT"
echo "--------------------------------------------------------------------"
exit $FAILED
