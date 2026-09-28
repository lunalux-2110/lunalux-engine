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
# gate links ~77 of them. So: refuse to start into a fight we know we lose.
# GATE_ANYWAY=1 overrides, for the rare deliberate case. (The gate lock
# above already keeps two *gates* from racing; this still catches a
# foreign, non-gate cargo/rustc — e.g. a manual `cargo build`.)
if [ "${GATE_ANYWAY:-}" != "1" ]; then
    # BSD pgrep: -x takes one full-match regex; a comma list matches nothing.
    OTHERS=$(pgrep -x 'cargo|rustc' 2>/dev/null | wc -l | tr -d ' ')
    if [ "${OTHERS:-0}" -gt 0 ]; then
        echo "test-gate: another cargo/rustc is already running (pgrep)." >&2
        echo "test-gate: two builds contending is the measured cause of 20-40 minute runs." >&2
        echo "test-gate: wait for it, kill it, or GATE_ANYWAY=1 to proceed regardless." >&2
        exit 75
    fi
fi
# A target/ grown across many branches feeds both the linker and Spotlight.
# 4-6GB is normal after a few branches; T-01 caught it at 36GB.
TARGET_KB=$(du -sk target 2>/dev/null | cut -f1 || echo 0)
if [ "${TARGET_KB:-0}" -gt 20000000 ]; then
    echo "test-gate: target/ is $((TARGET_KB / 1048576))GB — a 'cargo clean' is cheaper than the slowdown it causes (T-01)." >&2
fi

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
echo "==> gate wall clock: ${GATE_ELAPSED}s"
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
