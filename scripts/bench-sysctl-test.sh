#!/bin/bash
# Tests whether kernel input-polling settings fix 1080p60.
# (Round 2: queue DEPTH was already tested 2026-08-19 — 256/1024/4096 made
#  no difference. This round tests the polling cadence, the new prime
#  suspect after that result.)
#
# Run it like this (needs your password once; restores everything after,
# even on Ctrl-C):
#
#     sudo bash scripts/bench-sysctl-test.sh
#
# Before you run it: generator on 1080p60 into SDI 1.
set -u
cd "$(dirname "$0")/.." || exit 1

if [ "$EUID" -ne 0 ]; then
    echo "This one needs sudo (it changes kernel settings, then puts them back):"
    echo "    sudo bash scripts/bench-sysctl-test.sh"
    exit 1
fi

K_POLL=net.link.generic.system.rxpoll
K_IVAL=net.link.generic.system.rxpoll_interval_time
ORIG_POLL=$(sysctl -n $K_POLL)
ORIG_IVAL=$(sysctl -n $K_IVAL)
restore() {
    sysctl -w "$K_POLL=$ORIG_POLL"  >/dev/null 2>&1
    sysctl -w "$K_IVAL=$ORIG_IVAL" >/dev/null 2>&1
    echo; echo "Kernel settings restored ($K_POLL=$ORIG_POLL, interval=$ORIG_IVAL)."
}
trap restore EXIT INT TERM

RUNAS="${SUDO_USER:-$USER}"
# NOTE: SECS must be forwarded explicitly — sudo strips the environment.
run_test() { sudo -u "$RUNAS" env "PATH=/Users/$RUNAS/.cargo/bin:$PATH" SECS=20 bash scripts/bench-run.sh; }

banner() { echo; echo "================================================"; echo "$1"; echo; }

banner "1 of 4: baseline (polling as-is: rxpoll=$ORIG_POLL, interval=${ORIG_IVAL}ns)"
run_test

banner "2 of 4: polling interval 1ms -> 200us"
sysctl -w "$K_IVAL=200000" >/dev/null 2>&1 && run_test || echo "✗ setting refused"
sysctl -w "$K_IVAL=$ORIG_IVAL" >/dev/null 2>&1

banner "3 of 4: polling interval 1ms -> 50us"
sysctl -w "$K_IVAL=50000" >/dev/null 2>&1 && run_test || echo "✗ setting refused"
sysctl -w "$K_IVAL=$ORIG_IVAL" >/dev/null 2>&1

banner "4 of 4: polling OFF (pure interrupt mode)"
sysctl -w "$K_POLL=0" >/dev/null 2>&1 && run_test || echo "✗ setting refused"

banner "Done. Compare the four loss percentages above:"
echo "  - if any run is clean (<1%), that setting is the fix for 1080p60"
echo "  - if all stay ~40-50%, kernel tuning is exhausted and the BPF"
echo "    receive path (already proven at full rate) is the way forward"
