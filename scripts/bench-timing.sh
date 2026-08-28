#!/bin/bash
# Runs the timing-precision test suite (R-15): every test marked
# `#[ignore]` because it asserts a hardware timing fact — an absolute-wait
# clock, a sub-millisecond budget, a real burst cadence — that a shared or
# virtualized CI runner cannot judge. `cargo test`'s default set is what CI
# runs and trusts; this is the human-at-the-bench half of the suite.
#
#   bash scripts/bench-timing.sh          # quick: the timing suite only
#   bash scripts/bench-timing.sh full     # + the full-rate acceptance runs
#   bash scripts/bench-timing.sh list     # show what quick mode would run
#
# Two modes, because `--ignored` sweeps up two unrelated things. R-15's
# timing tests are *short* — they assert precision, not endurance, and the
# whole set is well under a minute. The pre-existing "full-rate" runs
# (rx/tx_throughput, session_throughput, multistream_receive,
# sender_loopback, and the 45-second self-interop run) each take a minute
# or more by design. Lumping them together would mean there is no quick way
# to check timing precision, which defeats the point of moving these tests
# somewhere a human actually runs them.
#
# This is hardware measurement, not CI: run it on a real, otherwise-idle
# Mac, and read the results afterwards rather than trusting a bare pass/
# fail — a run on a busy machine is not evidence either way. Quick mode
# fits the project's 45-second bench cap. **Full mode does not** and is the
# owner's to start deliberately; an interactive session must not launch it
# on its own initiative.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

MODE="${1:-quick}"

# The full-rate runs, matched by name. Checked against every currently
# ignored test: these six patterns catch all 14 full-rate runs and none of
# the 15 timing tests. If you add a full-rate test, add it here or name it
# so one of these catches it — and note `45_seconds` is what separates
# `bars_over_loopback_is_clean_for_45_seconds` (endurance, excluded) from
# `bars_over_loopback_is_clean` (precision, included).
FULL_RATE_PATTERNS=(1080p60 full_rate 45_seconds batching_beats the_cost_of_a_tap the_drain_instrument)

SKIPS=()
if [ "$MODE" != "full" ]; then
    for pattern in "${FULL_RATE_PATTERNS[@]}"; do
        SKIPS+=(--skip "$pattern")
    done
fi

if [ "$MODE" = "list" ]; then
    echo "==> Tests quick mode would run:"
    cargo test --workspace --all-features -- --ignored --list "${SKIPS[@]}"
    exit $?
fi

TIMESTAMP=$(date -u +%Y%m%d-%H%M%S)
RESULTS="fixtures/validation/bench-timing-${MODE}-${TIMESTAMP}"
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
    echo "mode: $MODE"
} | tee "$RESULTS/machine.txt"

if [ "$MODE" = "full" ]; then
    echo "==> Full mode: the timing suite AND the full-rate acceptance runs."
    echo "    This is a multi-minute hardware measurement. Ctrl-C now if"
    echo "    you meant the quick timing pass."
else
    echo "==> Quick mode: timing precision only, no full-rate endurance runs."
    echo "    Use 'bench-timing.sh full' for the long acceptance measurement."
fi
cargo test --workspace --all-features -- --ignored --nocapture "${SKIPS[@]}" \
    2>&1 | tee "$RESULTS/output.log"
STATUS=${PIPESTATUS[0]}

echo "finished (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)" >>"$RESULTS/machine.txt"
echo "exit status: $STATUS" >>"$RESULTS/machine.txt"

echo "==> Results: $RESULTS"
exit "$STATUS"
