#!/bin/bash
# LX-01: run the gate on real Linux, from this Mac, in one command.
#
#   bash scripts/linux-gate.sh [host]          # default host: the-brain
#
# CI is retired (see the project's `ci-is-retired` note), which left
# "Linux keeps us honest on portability" with nothing behind it. This is
# what is behind it now: `the-brain`, a real Linux box on the bench, run
# over SSH so a session never has to ask the owner to carry anything.
#
# What it does: rsync this worktree over (never the media NIC — `ssh
# the-brain` resolves to the management side), run `scripts/test-gate.sh`
# there, then `cargo clippy --all-targets -D warnings` — the same bar a
# macOS session is held to — stream both back live, and fail if either
# fails. Clippy was added by TEST-01: before it, two Linux-only clippy
# failures sat on main unnoticed (LX-05), because nothing on Linux ran it.
#
# Each worktree gets its own remote directory and its own target/, keyed
# by the worktree's folder name, so parallel sessions do not share a build
# (the same rule as `parallel-sessions-need-worktrees` locally). Builds are
# incremental across runs: the first sync is a cold build (~3 min), later
# ones are warm.
#
# Notes:
# - The remote gate refuses to start if another cargo/rustc is running
#   there. That is deliberate: two sessions gating the same box is the
#   measured cause of 20-40 minute runs, and this box is shared.
# - `.git` is not copied. The remote tree is a build scratch, not a
#   checkout: commit locally, sync, gate.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

HOST="${1:-the-brain}"
NAME="$(basename "$PWD")"
REMOTE="lunalux-gate/$NAME"

command -v rsync >/dev/null 2>&1 || { echo "linux-gate: rsync not on PATH" >&2; exit 1; }
ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" true 2>/dev/null || {
    echo "linux-gate: cannot ssh $HOST (needs a key and a ~/.ssh/config entry)" >&2
    exit 1
}

# rsync will not create a missing parent, and `lunalux-gate/` is missing
# the first time any worktree is gated on a fresh box.
ssh -o BatchMode=yes "$HOST" "mkdir -p ~/$REMOTE" || exit 1

echo "==> syncing $NAME -> $HOST:$REMOTE"
# No --info=stats1: macOS ships an rsync that does not have it.
rsync -a --delete \
    --exclude '.git' \
    --exclude 'target' \
    --exclude 'spikes' \
    ./ "$HOST:$REMOTE/" || exit 1

# `bash -l` so rustup's ~/.cargo/bin is on PATH: a non-login SSH command
# on Ubuntu gets a PATH without it, which is how you get "cargo: not
# found" on a box that plainly has cargo.
echo "==> gate on $HOST ($REMOTE)"
ssh -o BatchMode=yes "$HOST" \
    "bash -lc 'cd ~/$REMOTE && CARGO_TARGET_DIR=\$HOME/$REMOTE/target bash scripts/test-gate.sh'"
STATUS=$?

# Run whatever the tests said: a clippy failure is worth knowing about in
# the same trip, and it shares the gate's target/, so it is mostly warm.
echo "==> clippy on $HOST ($REMOTE)"
ssh -o BatchMode=yes "$HOST" \
    "bash -lc 'cd ~/$REMOTE && CARGO_TARGET_DIR=\$HOME/$REMOTE/target cargo clippy --workspace --all-targets --all-features -- -D warnings'"
CLIPPY=$?

echo "==> $HOST gate exit: $STATUS, clippy exit: $CLIPPY"
if [ "$STATUS" -ne 0 ]; then
    exit "$STATUS"
fi
exit "$CLIPPY"
