#!/bin/bash
# PTP-06 — hardware timestamps into the follower, on Linux.
#
#   bash scripts/ptp06-hardware-check.sh [iface] [domain] [no-phc-iface]
#
# Run this **on the Linux box with the PHC** (the-brain), from a real
# terminal. It is about ninety seconds of measurement and then a verdict,
# and every artifact lands in a timestamped folder under
# fixtures/validation/ for a session on another machine to read
# afterwards.
#
# What it establishes, in order:
#
#   1. What the NIC says it can do (`ethtool -T`, and the follower's own
#      reading of the same ioctl).
#   2. A NIC with no PHC is refused **by name** — a sentence saying which
#      capability is missing, never a crash and never a silent downgrade.
#   3. The follower locks on **hardware** timestamps and how far off it
#      is, over 40 s.
#   4. The same follower on **software** timestamps, same NIC, same
#      grandmaster — the honest comparison, and the Linux half of the
#      Mac-versus-Linux line (ADR 0027 §5).
#   5. The machine's PTP service publishes that clock into the shared
#      region, a **second process** reads it back, and the region says
#      `mechanism=hardware` (ADR 0030 §4, §6).
#
# ------------------------------------------------------------------ root
#
# It needs no root at run time and asks for none. Hardware timestamping
# needs two capabilities and one group, granted **once** to this checkout:
#
#   sudo usermod -aG clock "$USER"        # read /dev/ptpN   (log out/in)
#   sudo setcap cap_net_admin,cap_net_bind_service=ep <binary>
#
# The script checks for both and prints those two lines if either is
# missing, rather than reaching for sudo behind you. `cargo build` clears
# file capabilities, so the setcap line is re-run after every rebuild —
# `--grant` does both for you if you would rather it asked for the
# password once.
#
# It leaves the NIC exactly as it found it: hardware timestamping is
# switched **off** at the start (a known-good state, not whatever the
# last run left) and off again at the end.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

GRANT=0
ARGS=()
for arg in "$@"; do
    case "$arg" in
        --grant) GRANT=1 ;;
        *) ARGS+=("$arg") ;;
    esac
done
set -- "${ARGS[@]+"${ARGS[@]}"}"

IFACE="${1:-ens6}"
DOMAIN="${2:-127}"
NO_PHC="${3:-lo}"
SECONDS_RUN=40
PORT=7830
NODE_PORT=7831
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="fixtures/validation/ptp06-hardware-$STAMP"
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

[ "$(uname -s)" = "Linux" ] || {
    echo "ptp06: this is the Linux half of ADR 0030 §4 — run it on the box with the PHC." >&2
    exit 1
}

mkdir -p "$OUT"
FAILED=0
step()  { echo; echo "==> $*"; }
pass()  { echo "    PASS  $*"; }
fail()  { echo "    FAIL  $*"; FAILED=1; }
note()  { echo "    ....  $*"; }

# The region this run publishes into. An explicit path rather than the
# per-user default, so this script never collides with a Bench somebody
# left running and never leaves anything in the real one.
REGION="$WORK/ptp-clock.v1"
export LUNALUX_PTP_CLOCK="$REGION"

cleanup() {
    trap - EXIT INT TERM
    [ -n "${BENCH_PID:-}" ] && kill "$BENCH_PID" 2>/dev/null
    wait 2>/dev/null
    # The NIC goes back to not stamping, whatever happened above. The
    # follower's own Drop does this on a clean exit; this is for the
    # runs that did not get one.
    hwstamp_ctl -i "$IFACE" -t 0 -r 0 >/dev/null 2>&1
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

echo "PTP-06 hardware timestamp check"
echo "  machine   $(hostname)   $(uname -r)"
echo "  interface $IFACE   domain $DOMAIN"
echo "  region    $REGION"
echo "  evidence  $OUT"

# ------------------------------------------------ 0. privileges, granted once
if [ "$GRANT" = 1 ]; then
    step "granting this checkout what hardware timestamping needs (asks for sudo once)"
    sudo setcap cap_net_admin,cap_net_bind_service=ep "$PTPWATCH" "$BENCH" || exit 1
    echo "    granted: $(getcap "$PTPWATCH")"
    if ! id -nG | tr ' ' '\n' | grep -qx clock; then
        sudo usermod -aG clock "$USER" || exit 1
        # A group added to your account is not a group this shell has:
        # the set is fixed at login. Saying so beats the check below
        # failing two lines later for a reason that looks like the
        # usermod not having worked.
        cat <<EOF

    $USER is now in the 'clock' group, but **this shell is not** — a
    process's groups are fixed when it starts. Log out and back in (or
    start a new shell with: newgrp clock) and run this again without
    --grant.
EOF
        exit 0
    fi
    pass "already in the 'clock' group"
fi

MISSING=0
for bin in "$PTPWATCH" "$BENCH"; do
    getcap "$bin" 2>/dev/null | grep -q cap_net_admin || {
        echo "  !! $bin has no capabilities"; MISSING=1
    }
done
id -nG | tr ' ' '\n' | grep -qx clock || {
    echo "  !! $USER is not in the 'clock' group, so /dev/ptpN is unreadable"
    MISSING=1
}
if [ "$MISSING" = 1 ]; then
    cat >&2 <<EOF

This checkout has not been granted what a hardware-timestamped follower
needs. It needs no root to *run* — it needs these once:

  sudo setcap cap_net_admin,cap_net_bind_service=ep $PTPWATCH $BENCH
  sudo usermod -aG clock $USER     # then log out and back in

or re-run this script with --grant and it will ask for the password once.
(cargo build clears file capabilities, so the setcap line comes back after
every rebuild.)
EOF
    exit 1
fi

# Known-good before anything measures: not whatever the last run left on
# the card.
hwstamp_ctl -i "$IFACE" -t 0 -r 0 > "$OUT/00-hwtstamp-reset.txt" 2>&1
pgrep -x ptp4l > /dev/null 2>&1 && {
    echo
    echo "!! ptp4l is running on this machine. It disciplines the PHC underneath"
    echo "!! this follower, which is a second servo fighting ours (ADR 0030 §4)."
    echo "!! Stop it and run this again."
    exit 1
}
pgrep -x phc2sys > /dev/null 2>&1 && {
    echo "!! phc2sys is running — same problem. Stop it and run this again."
    exit 1
}

# ------------------------------------------------------- 1. what the NIC has
step "what $IFACE says it can timestamp"
ethtool -T "$IFACE" > "$OUT/01-ethtool-T.txt" 2>&1
"$PTPWATCH" --stamping --interface "$IFACE" > "$OUT/02-stamping.txt" 2>&1
STAMPING_RC=$?
cat "$OUT/02-stamping.txt" | sed 's/^/    /'
if [ $STAMPING_RC -eq 0 ] && grep -q "^mechanism=hardware" "$OUT/02-stamping.txt"; then
    pass "hardware timestamping is available on $IFACE"
else
    fail "$IFACE cannot do hardware timestamps — the rest of this run is not PTP-06's subject"
fi

# ----------------------------------------- 2. a NIC with no PHC, named
step "a NIC with no PTP hardware clock ($NO_PHC) must be refused by name"
"$PTPWATCH" --stamping --interface "$NO_PHC" > "$OUT/03-no-phc.txt" 2>&1
cat "$OUT/03-no-phc.txt" | sed 's/^/    /'
if grep -q "^mechanism=software" "$OUT/03-no-phc.txt" \
   && grep -q "^why=.*$NO_PHC" "$OUT/03-no-phc.txt"; then
    pass "named the interface and the missing capability, and did not crash"
else
    fail "the fallback was silent, unnamed, or fatal"
fi

# --------------------------------------------- 3. the hardware follower
step "the follower on hardware timestamps, ${SECONDS_RUN}s"
"$PTPWATCH" --interface "$IFACE" --domain "$DOMAIN" --timestamps hardware \
    --seconds "$SECONDS_RUN" --csv --machine "$(hostname)-hw" \
    > "$OUT/04-hardware-run.txt" 2>&1
HW_RC=$?
sed -n '1,40p' "$OUT/04-hardware-run.txt" | sed 's/^/    /'
if [ $HW_RC -eq 0 ]; then
    pass "locked on hardware timestamps"
else
    fail "the hardware run did not end locked (exit $HW_RC)"
fi
grep -q "hardware timestamps" "$OUT/04-hardware-run.txt" \
    && pass "and the report says hardware, which is what it got" \
    || fail "the report does not name hardware timestamps"

# The number the brief is about. p95 of |offset|, in nanoseconds, out of
# the report the follower already prints.
HW_P95=$(awk '/^ *\|offset\|/ {found=1} found && /p95/ {print $0}' \
    "$OUT/04-hardware-run.txt" | head -1)
python3 scripts/ptp06-verdict.py "$OUT/04-hardware-run.txt" > "$OUT/05-hardware-verdict.txt" 2>&1
VERDICT_RC=$?
cat "$OUT/05-hardware-verdict.txt" | sed 's/^/    /'
[ $VERDICT_RC -eq 0 ] && pass "sub-microsecond on hardware timestamps" \
                      || fail "the hardware offset is not sub-microsecond"

# ------------------------------------ 4. the same NIC, software, for scale
step "the same follower on software timestamps, ${SECONDS_RUN}s — the comparison"
"$PTPWATCH" --interface "$IFACE" --domain "$DOMAIN" --timestamps software \
    --seconds "$SECONDS_RUN" --machine "$(hostname)-sw" \
    > "$OUT/06-software-run.txt" 2>&1
sed -n '1,40p' "$OUT/06-software-run.txt" | sed 's/^/    /'
python3 scripts/ptp06-verdict.py --compare "$OUT/04-hardware-run.txt" "$OUT/06-software-run.txt" \
    > "$OUT/07-comparison.txt" 2>&1
cat "$OUT/07-comparison.txt" | sed 's/^/    /'

# ------------------------------- 5. the shared clock, read by a second process
step "the machine's PTP service publishes it, and a second process reads it"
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
"$BENCH" --config "$WORK/config.toml" > "$OUT/08-bench.log" 2>&1 &
BENCH_PID=$!

PTP_URL="http://127.0.0.1:$PORT/node-service/v1/ptp"
LOCKED=0
for _ in $(seq 1 30); do
    sleep 1
    kill -0 "$BENCH_PID" 2>/dev/null || { echo "bench died:"; cat "$OUT/08-bench.log"; break; }
    curl -s --max-time 3 "$PTP_URL" > "$WORK/ptp.json" 2>/dev/null || continue
    if grep -q '"locked":true' "$WORK/ptp.json"; then LOCKED=1; break; fi
done
cp "$WORK/ptp.json" "$OUT/09-ptp-status.json" 2>/dev/null
if [ "$LOCKED" = 1 ]; then
    pass "the service locked"
else
    fail "the service never locked in 30 s"
fi
grep -q '"mechanism":"hardware"' "$OUT/09-ptp-status.json" 2>/dev/null \
    && pass "the control channel says hardware timestamps" \
    || fail "the control channel does not report hardware timestamps"
RECONCILE=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1])).get("reconcile_ns"))' \
    "$OUT/09-ptp-status.json" 2>/dev/null)
note "PHC-to-CLOCK_MONOTONIC_RAW reconciliation: ${RECONCILE} ns"

"$PTPWATCH" --host-clock --seconds 10 > "$OUT/10-second-reader.log" 2>&1
sed -n '1,4p' "$OUT/10-second-reader.log" | sed 's/^/    /'
READS=$(grep -c "locked=true" "$OUT/10-second-reader.log")
[ "$READS" -gt 0 ] \
    && pass "a second process read the clock locked, $READS times" \
    || fail "the second process never saw a locked clock"
grep -q "mechanism=hardware" "$OUT/10-second-reader.log" \
    && pass "and the region itself says hardware — no control channel needed" \
    || fail "the region does not carry the mechanism"

python3 scripts/ptp06-verdict.py --region "$OUT/10-second-reader.log" \
    > "$OUT/11-region-verdict.txt" 2>&1
REGION_RC=$?
cat "$OUT/11-region-verdict.txt" | sed 's/^/    /'
[ $REGION_RC -eq 0 ] && pass "the published error is sub-microsecond too" \
                     || fail "the published error is not sub-microsecond"

curl -s --max-time 8 "http://127.0.0.1:$PORT/api/v1/shutdown" > /dev/null 2>&1
for _ in $(seq 1 50); do kill -0 "$BENCH_PID" 2>/dev/null || break; sleep 0.1; done
kill "$BENCH_PID" 2>/dev/null; wait "$BENCH_PID" 2>/dev/null; BENCH_PID=

step "and the card is left the way it was found"
ethtool -T "$IFACE" > "$OUT/12-ethtool-T-after.txt" 2>&1
if diff -q "$OUT/01-ethtool-T.txt" "$OUT/12-ethtool-T-after.txt" > /dev/null; then
    pass "the NIC's timestamping capabilities read the same as before"
else
    note "ethtool output differs — see 12-ethtool-T-after.txt"
fi

# ------------------------------------------------------------- verdict
{
    echo "PTP-06 hardware timestamp check — $STAMP"
    echo "machine:   $(hostname)   $(uname -r)"
    echo "interface: $IFACE   domain: $DOMAIN"
    echo "verdict:   $([ $FAILED -eq 0 ] && echo PASS || echo FAIL)"
    echo
    cat "$OUT/05-hardware-verdict.txt" 2>/dev/null
    echo
    cat "$OUT/07-comparison.txt" 2>/dev/null
} > "$OUT/00-summary.txt"

echo
echo "--------------------------------------------------------------------"
if [ $FAILED -eq 0 ]; then
    echo " PASS — the follower locks on the NIC's own clock, sub-microsecond,"
    echo "        and publishes it into a region a second process reads."
else
    echo " FAIL — see the logs; every step's output is in the folder."
fi
echo " evidence: $OUT"
echo "--------------------------------------------------------------------"
exit $FAILED
