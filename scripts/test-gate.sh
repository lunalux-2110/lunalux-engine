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
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

STATUS=0

if command -v cargo-nextest >/dev/null 2>&1; then
    echo "==> cargo nextest run --workspace --all-features"
    cargo nextest run --workspace --all-features || STATUS=$?
else
    echo "==> cargo-nextest not on PATH; falling back to cargo test (brew install cargo-nextest for the faster path)"
    echo "==> cargo test --workspace --all-features --no-fail-fast"
    cargo test --workspace --all-features --no-fail-fast || STATUS=$?
fi

echo "==> cargo test --doc --workspace --all-features"
cargo test --doc --workspace --all-features || STATUS=$?

exit "$STATUS"
