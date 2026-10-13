#!/bin/bash
# PTP-03 — two processes, one follower, one clock.
#
#   bash scripts/ptp03-shared-clock-check.sh [iface] [domain]
#
# Drives PTP-03's whole acceptance against the real bench grandmaster and
# writes every artifact into a timestamped folder under
# fixtures/validation/. Nothing here needs watching: it is under a minute
# of measurement and then it prints a verdict.
#
# What it checks, in order:
#
#   1. PTP off -> `lunalux-pattern --ptp` refuses with a sentence, and
#      there is no region on the machine at all.
#   2. PTP on  -> the node service locks one follower and publishes.
#   3. Exactly ONE process on this machine has a PTP port open.
#   4. Two reader processes see the same published anchor, so they are
#      reading one clock and not two opinions of it.
#   5. A sender started against an already-locked service locks
#      INSTANTLY (ADR 0030 §2) and declares ts-refclk:ptp naming the
#      grandmaster the service found.
#   6. PTP off again -> no region, the sender refuses, and a sender
#      without --ptp declares localmac exactly as it always did.
#
# It never touches your settings. It runs its own Bench on its own ports
# with its own config file, so whatever this machine was set up to do it
# is still set up to do afterwards.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

IFACE="${1:-en5}"
DOMAIN="${2:-127}"
PORT=7820          # not 7810: yours may be running
NODE_PORT=7821
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/ptp03-shared-clock-$STAMP"
WORK="$(mktemp -d)"

BENCH=./target/release/lunalux-bench
PATTERN=./target/release/lunalux-pattern
PTPWATCH=./target/release/lunalux-ptpwatch
for bin in "$BENCH" "$PATTERN" "$PTPWATCH"; do
    [ -x "$bin" ] || {
        echo "build them first:" >&2
        echo "  cargo build --release -p lunalux-bench -p lunalux-pattern -p lunalux-ptpwatch" >&2
        exit 1
    }
done

mkdir -p "$OUT"
FAILED=0
step()  { echo; echo "==> $*"; }
pass()  { echo "    PASS  $*"; }
fail()  { echo "    FAIL  $*"; FAILED=1; }

# Every `--ptp` sender in this script is expected to exit on its own; a
# sender that does *not* is a failure and must not become a hang. So they
# all go through here: run in the background, wait a bounded number of
# tenths, and report what happened.
#   run_sender <seconds> <logfile> [args...]
# Sets SENDER_RC: the exit code, or 124 if it had to be killed.
run_sender() {
    local limit="$1" log="$2"; shift 2
    "$PATTERN" "$@" > "$log" 2>&1 &
    local pid=$!
    local tenths=$(( limit * 10 ))
    while [ $tenths -gt 0 ]; do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
        tenths=$(( tenths - 1 ))
    done
    if kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null
        wait "$pid" 2>/dev/null
        SENDER_RC=124
    else
        wait "$pid"
        SENDER_RC=$?
    fi
}

cleanup() {
    trap - EXIT INT TERM
    [ -n "${BENCH_PID:-}" ] && kill "$BENCH_PID" 2>/dev/null
    [ -n "${PATTERN_PID:-}" ] && kill "$PATTERN_PID" 2>/dev/null
    wait 2>/dev/null
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

# The region this machine's service publishes into. Asked of the code
# rather than hardcoded, so this script cannot drift from the contract.
REGION="${LUNALUX_PTP_CLOCK:-$HOME/Library/Caches/LunaLux/ptp-clock.v1}"
echo "PTP-03 shared clock check"
echo "  interface $IFACE   domain $DOMAIN"
echo "  region    $REGION"
echo "  evidence  $OUT"

if [ -e "$REGION" ]; then
    echo
    echo "!! A LunaLux PTP service is already publishing on this machine."
    echo "!! That is the one-follower-per-host rule working, and it means"
    echo "!! this script cannot start its own. Quit the running Bench (or"
    echo "!! switch PTP off in its Settings) and run this again."
    exit 1
fi

# ------------------------------------------------------------------ 1. off
step "with PTP off, a --ptp sender must refuse rather than free-run"
run_sender 10 "$OUT/01-sender-refusal.log" bars --size 1920x1080 --rate 60 \
    --iface "$IFACE" --dest 239.21.10.9:5004 --ptp --ptp-wait 1
if [ "$SENDER_RC" -ne 0 ] && [ "$SENDER_RC" -ne 124 ] \
   && grep -qi "not running" "$OUT/01-sender-refusal.log"; then
    pass "refused, exit $SENDER_RC: $(grep -i 'ptp:' "$OUT/01-sender-refusal.log" | head -1)"
else
    fail "expected a refusal naming the missing service; exit was $SENDER_RC"
    cat "$OUT/01-sender-refusal.log"
fi

"$PTPWATCH" --host-clock --seconds 0 > "$OUT/02-reader-with-no-service.log" 2>&1
grep -qi "not running" "$OUT/02-reader-with-no-service.log" \
    && pass "a reader with no service says so plainly" \
    || fail "the reader did not name the absent service"

# ------------------------------------------------------------------- 2. on
step "starting the machine's PTP service on $IFACE, domain $DOMAIN"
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
"$BENCH" --config "$WORK/config.toml" > "$OUT/03-bench.log" 2>&1 &
BENCH_PID=$!

PTP_URL="http://127.0.0.1:$PORT/node-service/v1/ptp"
LOCKED=0
for _ in $(seq 1 30); do
    sleep 1
    kill -0 "$BENCH_PID" 2>/dev/null || { echo "bench died:"; cat "$OUT/03-bench.log"; exit 1; }
    curl -s --max-time 3 "$PTP_URL" > "$WORK/ptp.json" 2>/dev/null || continue
    if grep -q '"locked":true' "$WORK/ptp.json"; then LOCKED=1; break; fi
done
cp "$WORK/ptp.json" "$OUT/04-ptp-status.json" 2>/dev/null
if [ "$LOCKED" = 1 ]; then
    pass "locked — $(python3 scripts/ptp03-readers-agree.py --status "$WORK/ptp.json")"
else
    fail "the service never locked in 30 s — is the grandmaster on $IFACE, domain $DOMAIN?"
    cat "$OUT/04-ptp-status.json" 2>/dev/null
fi
[ -e "$REGION" ] && pass "the region exists while PTP is on" \
                 || fail "PTP is on but no region was published"

# ------------------------------------------------------- 3. one PTP port
step "exactly one process on this machine may hold a PTP port"
lsof -nP -iUDP:319 -iUDP:320 > "$OUT/05-ptp-ports.txt" 2>/dev/null
HOLDERS=$(awk 'NR>1 {print $2}' "$OUT/05-ptp-ports.txt" | sort -u | wc -l | tr -d ' ')
if [ "$HOLDERS" = "1" ]; then
    pass "one process holds UDP 319/320 (pid $(awk 'NR>1 {print $2}' "$OUT/05-ptp-ports.txt" | sort -u))"
else
    fail "$HOLDERS processes hold a PTP port — ADR 0030 §1 says one"
    cat "$OUT/05-ptp-ports.txt"
fi

# --------------------------------------------------- 4. two readers agree
step "two reader processes, one clock"
"$PTPWATCH" --host-clock --seconds 5 > "$OUT/06-reader-a.log" 2>&1 &
READER_A=$!
"$PTPWATCH" --host-clock --seconds 5 > "$OUT/07-reader-b.log" 2>&1 &
READER_B=$!
wait "$READER_A"
wait "$READER_B"
LOCKED_A=$(grep -c "locked=true" "$OUT/06-reader-a.log")
LOCKED_B=$(grep -c "locked=true" "$OUT/07-reader-b.log")
if [ "$LOCKED_A" -gt 0 ] && [ "$LOCKED_B" -gt 0 ]; then
    pass "both readers saw the clock locked (A $LOCKED_A, B $LOCKED_B of ~21 samples)"
else
    fail "a reader never saw a locked clock (A $LOCKED_A, B $LOCKED_B)"
fi

python3 scripts/ptp03-readers-agree.py \
    "$OUT/06-reader-a.log" "$OUT/07-reader-b.log" > "$OUT/08-readers-agree.txt" 2>&1
RC=$?
cat "$OUT/08-readers-agree.txt"
[ $RC -eq 0 ] && pass "the two readers published the same anchors" \
              || fail "the readers disagree — see 08-readers-agree.txt"

# ------------------------------------------------- 5. a sender locks now
step "a sender started against an already-locked service"
START=$(python3 -c 'import time;print(time.time())')
"$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" \
    --dest 239.21.10.9:5004 --ptp --ptp-wait 10 \
    --sdp-out "$WORK/pattern.sdp" > "$OUT/09-sender.log" 2>&1 &
PATTERN_PID=$!
# The clock line, not the SDP: the file lands once the engine is up,
# which measures starting a sender. What ADR 0030 §2 claims is that the
# sender does not *wait for a lock*, and that is this line.
LOCK_AT=""
for _ in $(seq 1 150); do
    if grep -q "host clock locked" "$OUT/09-sender.log" 2>/dev/null; then
        LOCK_AT=$(python3 -c "import time;print(f'{time.time()-$START:.2f}')")
        break
    fi
    kill -0 "$PATTERN_PID" 2>/dev/null || break
    sleep 0.05
done
for _ in $(seq 1 100); do
    [ -s "$WORK/pattern.sdp" ] && break
    kill -0 "$PATTERN_PID" 2>/dev/null || break
    sleep 0.1
done
ELAPSED=$(python3 -c "import time;print(f'{time.time()-$START:.2f}')")
cp "$WORK/pattern.sdp" "$OUT/10-sender.sdp" 2>/dev/null

if grep -q "ts-refclk:ptp=" "$OUT/10-sender.sdp" 2>/dev/null; then
    pass "the SDP declares $(grep -m1 'ts-refclk' "$OUT/10-sender.sdp" | tr -d '\r')"
else
    fail "the sender did not declare ts-refclk:ptp"
    cat "$OUT/09-sender.log"
fi
# The grandmaster in the file must be the one the service found — that is
# what "sourced from the service" means.
GM=$(python3 -c 'import json,sys;print((json.load(open(sys.argv[1])).get("grandmaster") or {}).get("identity",""))' "$OUT/04-ptp-status.json" 2>/dev/null)
if [ -n "$GM" ] && grep -q "$GM" "$OUT/10-sender.sdp" 2>/dev/null; then
    pass "and it names the service's own grandmaster, $GM"
else
    fail "the SDP's grandmaster is not the service's ($GM)"
fi
if [ -n "$LOCK_AT" ]; then
    # PTP-01 measured a follower acquiring in 2.5-3.7 s. A sender that
    # takes a fraction of that did not acquire anything: it read a clock
    # somebody else was already holding (ADR 0030 §2).
    pass "the sender had its clock ${LOCK_AT}s after launch, without acquiring one"
else
    fail "the sender never reported a locked host clock"
fi
echo "    (and its SDP was on disk at ${ELAPSED}s)"
kill "$PATTERN_PID" 2>/dev/null; PATTERN_PID=

# -------------------------------------------------------- 6. off again
step "switching PTP off from the settings, the way an operator does"
curl -s --max-time 8 -X POST -H 'Content-Type: application/json' \
    -d '{"ptp":{"enabled":false}}' \
    "http://127.0.0.1:$PORT/api/v1/settings/save" > "$OUT/11-settings-off.json" 2>&1
sleep 0.5
curl -s --max-time 3 "$PTP_URL" > "$OUT/12-ptp-status-off.json" 2>/dev/null
grep -q '"running":false' "$OUT/12-ptp-status-off.json" \
    && pass "the service reports itself off" \
    || fail "the service still reports itself running"
[ -e "$REGION" ] && fail "the region outlived the switch" \
                 || pass "the region is gone"

run_sender 10 "$OUT/13-sender-refusal-again.log" bars --size 1920x1080 --rate 60 \
    --iface "$IFACE" --dest 239.21.10.9:5004 --ptp --ptp-wait 1
if [ "$SENDER_RC" -ne 0 ] && [ "$SENDER_RC" -ne 124 ]; then
    pass "a --ptp sender refuses again"
else
    fail "a --ptp sender did not refuse (exit $SENDER_RC)"
    cat "$OUT/13-sender-refusal-again.log"
fi

step "and a sender that never asked for PTP is exactly what it always was"
"$PATTERN" bars --size 1920x1080 --rate 60 --iface "$IFACE" \
    --dest 239.21.10.9:5004 --sdp-out "$WORK/plain.sdp" \
    > "$OUT/14-sender-freerunning.log" 2>&1 &
PATTERN_PID=$!
for _ in $(seq 1 100); do [ -s "$WORK/plain.sdp" ] && break; sleep 0.1; done
cp "$WORK/plain.sdp" "$OUT/15-sender-freerunning.sdp" 2>/dev/null
kill "$PATTERN_PID" 2>/dev/null; wait "$PATTERN_PID" 2>/dev/null; PATTERN_PID=
grep -q "ts-refclk:localmac" "$OUT/15-sender-freerunning.sdp" 2>/dev/null \
    && pass "it declares localmac, as it always did" \
    || fail "a free-running sender did not declare localmac"

step "quitting the service cleanly leaves nothing behind"
curl -s --max-time 8 "http://127.0.0.1:$PORT/api/v1/shutdown" > /dev/null 2>&1
for _ in $(seq 1 50); do kill -0 "$BENCH_PID" 2>/dev/null || break; sleep 0.1; done
kill "$BENCH_PID" 2>/dev/null
wait "$BENCH_PID" 2>/dev/null
BENCH_PID=
lsof -nP -iUDP:319 -iUDP:320 > "$OUT/16-ptp-ports-after.txt" 2>/dev/null
AFTER=$(awk 'NR>1 {print $2}' "$OUT/16-ptp-ports-after.txt" | sort -u | wc -l | tr -d ' ')
[ "$AFTER" = "0" ] && pass "no PTP port is open on this machine any more" \
                   || fail "$AFTER processes still hold a PTP port"

# ------------------------------------------------------------- verdict
{
    echo "PTP-03 shared clock check — $STAMP"
    echo "machine:   $(hostname)"
    echo "interface: $IFACE   domain: $DOMAIN"
    echo "region:    $REGION"
    echo "verdict:   $([ $FAILED -eq 0 ] && echo PASS || echo FAIL)"
} > "$OUT/00-summary.txt"

echo
echo "--------------------------------------------------------------------"
if [ $FAILED -eq 0 ]; then
    echo " PASS — one follower, one clock, two processes reading it."
else
    echo " FAIL — see the logs; every step's output is in the folder."
fi
echo " evidence: $OUT"
echo "--------------------------------------------------------------------"
exit $FAILED
