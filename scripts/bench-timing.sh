#!/bin/bash
# Runs the timing-precision test suite (R-15): every test marked
# `#[ignore]` because it asserts a hardware timing fact — an absolute-wait
# clock, a sub-millisecond budget, a real burst cadence — that a shared or
# virtualized CI runner cannot judge. `cargo test`'s default set is what CI
# runs and trusts; this is the human-at-the-bench half of the suite.
#
#   bash scripts/bench-timing.sh
#
# This is hardware measurement, not CI: run it on a real, otherwise-idle
# Mac, and read the results afterwards rather than trusting a bare pass/
# fail — a run on a busy machine is not evidence either way. Per project
# policy, do not let an interactive session start this on its own
# initiative for longer than 45 seconds without the owner's go-ahead; the
# suite this invokes was not designed to fit that cap (several of its
# tests run a minute or more each by design), so an unattended 45-second
# timeout here would just report every one of them as unfinished. It
# exists for the owner to run at the bench, not for a session to run
# unsupervised.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

TIMESTAMP=$(date -u +%Y%m%d-%H%M%S)
RESULTS="fixtures/validation/bench-timing-${TIMESTAMP}"
mkdir -p "$RESULTS"

# --- the machine this result belongs to ---------------------------------
# A timing result without the machine it came from is not a result: two
# identical-looking runs on different hardware (or the same hardware under
# different load) are not the same evidence.
{
    echo "started (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "host: $(hostname)"
    echo "kernel: $(uname -srm)"
    if [ "$(uname -s)" = "Darwin" ]; then
        echo "model: $(sysctl -n hw.model 2>/dev/null || echo unknown)"
        echo "chip: $(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
        echo "macOS: $(sw_vers -productVersion 2>/dev/null || echo unknown) \
(build $(sw_vers -buildVersion 2>/dev/null || echo unknown))"
        echo "load average: $(sysctl -n vm.loadavg 2>/dev/null || echo unknown)"
    else
        echo "model: $(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2- | sed 's/^ //' || echo unknown)"
        echo "distro: $(. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME" || echo unknown)"
        echo "load average: $(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
    fi
    echo "rustc: $(rustc --version 2>/dev/null || echo unknown)"
} | tee "$RESULTS/machine.txt"

echo "==> Running the timing suite (this is the ~10+ minute measurement, not a CI job)"
cargo test --workspace --all-features -- --ignored --nocapture \
    2>&1 | tee "$RESULTS/output.log"
STATUS=${PIPESTATUS[0]}

echo "finished (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)" >>"$RESULTS/machine.txt"
echo "exit status: $STATUS" >>"$RESULTS/machine.txt"

echo "==> Results: $RESULTS"
exit "$STATUS"
