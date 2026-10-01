#!/bin/bash
# T-01: the one command briefs mean by "the suite" — the same test
# inventory `cargo test --workspace --all-features --no-fail-fast` (CI's
# own line) runs, tiered for wall clock rather than for coverage.
#
# Uses `cargo nextest` for the unit/integration tests when it is on
# PATH: per-test process parallelism, measured during T-01 at roughly
# 13x this machine's plain-`cargo test` wall clock on a workspace whose
# binaries are already built (see T-01 SESSION-NOTES for the numbers
# and why the difference is that large — it is not really about test
# speed). Falls back to plain `cargo test` when nextest is not
# installed, because CLAUDE.md promises `cargo test` alone keeps working
# for a contributor with no extra tools — nextest is a dev *tool*, not a
# workspace dependency (ADR 0003 untouched).
#
#   brew install cargo-nextest        # or: cargo install cargo-nextest
#   bash scripts/test-gate.sh
#
# Doc-tests always run separately via `cargo test --doc`: nextest does
# not execute them (github.com/nextest-rs/nextest, tracked upstream),
# and they are not optional — they are real assertions, just ones this
# tool can't parallelize for us.
#
# What this does *not* run: R-15's hardware-timing suite
# (`scripts/bench-timing.sh`, needs a real Mac and the owner's go-ahead)
# and the pre-existing full-rate acceptance runs (`session_throughput`,
# `rx_throughput`/`tx_throughput`, `sender_loopback`,
# `self_interop::..._for_45_seconds`, `multistream_receive`) — both are
# `#[ignore]`d for reasons unrelated to this brief and stay opt-in.
# TOOL-07: a machine-wide lock, so a second gate started while this one is
# already running *waits* instead of racing it for CPU — the measured cause
# of spurious failures like codec_acceptance's "the producer kept up"
# (TEST-03). Taken before the pgrep preflight below, so two gates queue
# here rather than both passing that check and starting together.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
source scripts/lib-gate-lock.sh
gate_lock_acquire

# ---------------------------------------------------------------- preflight
# T-01's real finding: the suite is fast (~20s warm, ~2min cold) and every
# 20-40 minute run anyone has watched was the *environment* — another build
# racing this one, or macOS's per-binary first-run malware assessment
# (syspolicyd) degrading under load. Measured on this Mac: a freshly linked
# binary's first exec costs ~0.18s idle and 15-37s under contention, and a
# gate links ~77 of them. So: don't start into a fight we know we lose.
# (The gate lock above already keeps two *gates* from racing; this catches
# a foreign, non-gate cargo/rustc — another session's `cargo build`, an
# editor's `cargo check`.)
#
# TEST-05: *wait* for it rather than refuse. A gate beside another
# session's ordinary build is normal now, and a refusal just handed the
# wait to whoever ran the gate. Bounded (GATE_FOREIGN_WAIT, 15 min), one
# line every 30s naming what it waits for, exit 75 only after the bound.
# Waited for *after* taking the lock, not before: a gate queued at the lock
# must not see the running gate's own cargo as foreign and time out on it.
# GATE_ANYWAY=1 skips the wait, for the rare deliberate case.
GATE_FOREIGN_WAIT="${GATE_FOREIGN_WAIT:-900}"

# The foreign builds, one line each: cargo's own command and the directory
# it runs in (which session it is), or a bare rustc count when no cargo is
# visible. Empty when nothing is building. This shell has no children yet.
foreign_builds() {
    # BSD pgrep: -x takes one full-match regex; a comma list matches nothing.
    local pids pid cwd cargos rustcs
    pids=$(pgrep -x 'cargo|rustc' 2>/dev/null) || return 0
    cargos=$(pgrep -x cargo 2>/dev/null)
    for pid in $cargos; do
        cwd=$(lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p')
        echo "  pid $pid: $(ps -o command= -p "$pid" 2>/dev/null | sed "s|^[^ ]*/||" | cut -c1-70) (in ${cwd:-?})"
    done
    if [ -z "$cargos" ]; then
        rustcs=$(echo "$pids" | wc -l | tr -d ' ')
        echo "  $rustcs rustc process(es) with no cargo visible"
    fi
}

if [ "${GATE_ANYWAY:-}" != "1" ] && [ -n "$(foreign_builds)" ]; then
    echo "test-gate: waiting for another build to finish (up to ${GATE_FOREIGN_WAIT}s):" >&2
    foreign_builds >&2
    WAITED=0
    while [ -n "$(foreign_builds)" ]; do
        if [ "$WAITED" -ge "$GATE_FOREIGN_WAIT" ]; then
            echo "test-gate: still building after ${WAITED}s — giving up (exit 75)." >&2
            echo "test-gate: two builds contending is the measured cause of 20-40 minute runs." >&2
            echo "test-gate: wait for it, kill it, or GATE_ANYWAY=1 to proceed regardless." >&2
            exit 75
        fi
        sleep 2
        WAITED=$((WAITED + 2))
        if [ $((WAITED % 30)) -eq 0 ]; then
            echo "test-gate: still waiting (${WAITED}s) for:" >&2
            foreign_builds >&2
        fi
    done
    echo "test-gate: the other build finished after ${WAITED}s; starting." >&2
fi
# A target/ grown across many branches feeds both the linker and Spotlight.
# 4-6GB is normal after a few branches; T-01 caught it at 36GB.
TARGET_KB=$(du -sk target 2>/dev/null | cut -f1 || echo 0)
if [ "${TARGET_KB:-0}" -gt 20000000 ]; then
    echo "test-gate: target/ is $((TARGET_KB / 1048576))GB — a 'cargo clean' is cheaper than the slowdown it causes (T-01)." >&2
fi

# TEST-07: "under load" as a number. The 1-minute load average, beside the
# number of hardware threads it is shared among, at the start and the end.
load_now() {
    local load threads
    if [ -r /proc/loadavg ]; then
        load=$(cut -d' ' -f1 /proc/loadavg)
        threads=$(nproc 2>/dev/null || echo '?')
    else
        load=$(sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}')
        threads=$(sysctl -n hw.logicalcpu 2>/dev/null || echo '?')
    fi
    echo "${load:-?} on ${threads} threads"
}

# The per-test kill, read from the profile so the summary cannot drift from
# it: `slow-timeout = { period = "16s", terminate-after = 3 }`.
test_kill_after() {
    local line period after
    line=$(grep -m1 '^slow-timeout' .config/nextest.toml 2>/dev/null) || return 0
    period=$(echo "$line" | sed -n 's/.*period *= *"\([0-9]*\)s".*/\1/p')
    after=$(echo "$line" | sed -n 's/.*terminate-after *= *\([0-9]*\).*/\1/p')
    [ -n "$period" ] && [ -n "$after" ] && echo $((period * after))
}

GATE_LOAD_START=$(load_now)
echo "==> load average (1 min) at start: $GATE_LOAD_START"
GATE_T0=$(date +%s)
STATUS=0

if command -v cargo-nextest >/dev/null 2>&1; then
    echo "==> cargo nextest run --workspace --all-features --no-fail-fast"
    cargo nextest run --workspace --all-features --no-fail-fast || STATUS=$?
else
    echo "==> cargo-nextest not on PATH; falling back to cargo test (brew install cargo-nextest for the faster path)"
    echo "==> cargo test --workspace --all-features --no-fail-fast"
    cargo test --workspace --all-features --no-fail-fast || STATUS=$?
fi

# TEST-04: plain `cargo test` (which is what doc-tests always run as, since
# nextest doesn't execute them) stops at the very first failing crate's doc
# example and never runs the rest of the workspace's — proven here by
# breaking lunalux-config's first doc-test: without this flag the run
# reported only that one crate and exited, five more crates' doc-tests
# (lunalux-log, lunalux-net, lunalux-nmos, lunalux-stream, st2110-core)
# never executed at all. Same fix, same reason, as the nextest line above.
echo "==> cargo test --doc --workspace --all-features --no-fail-fast"
cargo test --doc --workspace --all-features --no-fail-fast || STATUS=$?

GATE_T1=$(date +%s)
GATE_ELAPSED=$((GATE_T1 - GATE_T0))
GATE_KILL=$(test_kill_after)
if command -v cargo-nextest >/dev/null 2>&1 && [ -n "$GATE_KILL" ]; then
    GATE_KILL_NOTE="a test still running after ${GATE_KILL}s is killed and reported (nextest slow-timeout)"
else
    GATE_KILL_NOTE="no per-test timeout (plain cargo test): a hung test holds this gate"
fi
echo "==> gate wall clock: ${GATE_ELAPSED}s; load (1 min) ${GATE_LOAD_START} at start, $(load_now) at end; ${GATE_KILL_NOTE}"
# Nominal is ~20s warm / ~130s cold on the dev Mac. Way past cold-run
# territory means the environment is fighting you — say so rather than
# letting the number scroll away (the owner watched 20-40 minute runs
# with nothing on screen naming a cause).
if [ "$GATE_ELAPSED" -gt 400 ]; then
    echo "test-gate: ${GATE_ELAPSED}s is far beyond a cold run (~130s). Suspect the environment," >&2
    echo "test-gate: not the suite: another build, a huge target/, or syspolicyd under load —" >&2
    echo "test-gate: see CLAUDE.md 'When the gate is slow'." >&2
fi

exit "$STATUS"
