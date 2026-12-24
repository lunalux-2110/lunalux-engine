#!/bin/bash
# LX-01: run the gate on real Linux, from this Mac, in one command.
#
#   bash scripts/linux-gate.sh [host]          # default host: the Linux box
#
# CI is retired (see the project's `ci-is-retired` note), which left
# "Linux keeps us honest on portability" with nothing behind it. This is
# what is behind it now: `the Linux box`, a real Linux box on the bench, run
# over SSH so a session never has to ask the owner to carry anything.
#
# What it does: rsync this worktree over (never the media NIC — `ssh
# the Linux box` resolves to the management side), run `scripts/test-gate.sh`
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
# - The remote gate waits for another cargo/rustc running there to finish
#   (up to 15 min, then exit 75 — TEST-05; it used to refuse outright).
#   Deliberate: two builds on the same box is the measured cause of 20-40
#   minute runs, and this box is shared.
# - TOOL-07: this box also holds a machine-wide gate lock across the
#   whole trip (test-gate.sh + clippy), so a second session's
#   linux-gate.sh *waits* for this one instead of contending with it —
#   the same lock scripts/test-gate.sh takes locally, held on the remote
#   box instead. See scripts/lib-gate-lock.sh.
# - `.git` is not copied. The remote tree is a build scratch, not a
#   checkout: commit locally, sync, gate.
# - LX-08: the copies live in ~/lunalux/gate/<worktree> (the layout in
#   docs/linux-dev-box.md), and each trip ends by pruning them: the three
#   most recently used are kept, and so is anything used within a day,
#   because another session may be syncing into it outside the lock. The
#   rest are taken out of reach under the gate lock and deleted after it
#   is released. Before this, the Linux box collected 25 of them, 330 GB, on a
#   458 GB disk. The rule is scripts/lib-linux-layout.sh's, shared with
#   linux-tidy.sh. Copies under the old ~/lunalux-gate are pruned by the
#   same rule, so that folder drains on its own.
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1

HOST="${1:-${LUNALUX_LINUX}}"
NAME="$(basename "$PWD")"
REMOTE="lunalux/gate/$NAME"

command -v rsync >/dev/null 2>&1 || { echo "linux-gate: rsync not on PATH" >&2; exit 1; }
ssh -o ConnectTimeout=5 -o BatchMode=yes "$HOST" true 2>/dev/null || {
    echo "linux-gate: cannot ssh $HOST (needs a key and a ~/.ssh/config entry)" >&2
    exit 1
}

# rsync will not create a missing parent, and `lunalux/gate/` is missing
# the first time any worktree is gated on a fresh box. The marker says this
# copy is in use as of now (LX-08: the prune's clock).
ssh -o BatchMode=yes "$HOST" "mkdir -p ~/$REMOTE && touch ~/$REMOTE/.gate-used" || exit 1

echo "==> syncing $NAME -> $HOST:$REMOTE"
# No --info=stats1: macOS ships an rsync that does not have it.
# An excluded file is also safe from --delete, which keeps the marker.
rsync -a --delete \
    --exclude '.git' \
    --exclude 'target' \
    --exclude 'spikes' \
    --exclude '.gate-used' \
    ./ "$HOST:$REMOTE/" || exit 1

# `bash -l` so rustup's ~/.cargo/bin is on PATH: a non-login SSH command
# on Ubuntu gets a PATH without it, which is how you get "cargo: not
# found" on a box that plainly has cargo.
#
# TOOL-07: the gate and the clippy step run in ONE ssh session, both under
# the same machine-wide gate lock (scripts/lib-gate-lock.sh, synced over
# with the rest of scripts/) — so a second session's linux-gate.sh queues
# behind this whole trip, not just the test half. The remote test-gate.sh
# gets GATE_LOCK_HELD=1 so it does not try to acquire the lock again
# itself: flock does not nest across separate opens of the same file, and
# a nested acquire here would deadlock this session against itself. Two
# exit codes cross back as marker lines, because one ssh call only hands
# us one final status.
echo "==> gate + clippy on $HOST ($REMOTE) (queues behind the machine's gate lock if another session holds it)"
GATE_LOG="$(mktemp)"
ssh -o BatchMode=yes "$HOST" \
    "bash -lc '
        cd ~/$REMOTE &&
        export CARGO_TARGET_DIR=\$HOME/$REMOTE/target &&
        source scripts/lib-gate-lock.sh &&
        gate_lock_acquire &&
        {
            GATE_LOCK_HELD=1 bash scripts/test-gate.sh
            echo TOOL07_GATE_STATUS:\$?
            cargo clippy --workspace --all-targets --all-features -- -D warnings
            echo TOOL07_CLIPPY_STATUS:\$?
            source scripts/lib-linux-layout.sh
            echo \"==> pruning gate copies (keeping the last \$GATE_KEEP_COUNT, and any used within a day)\"
            gate_copies_stale \"\$HOME/$REMOTE\" | while read -r stale; do
                gate_copy_stage \"\$stale\" || echo \"    could not move \$stale aside\"
            done
            gate_lock_release
            gate_copies_purge
        }
    '" | tee "$GATE_LOG"

STATUS=$(grep -o 'TOOL07_GATE_STATUS:[0-9]*' "$GATE_LOG" | tail -1 | cut -d: -f2)
CLIPPY=$(grep -o 'TOOL07_CLIPPY_STATUS:[0-9]*' "$GATE_LOG" | tail -1 | cut -d: -f2)
rm -f "$GATE_LOG"
# A missing marker (dropped connection, failed lock acquire) reads as a
# failure, not a silent pass.
STATUS="${STATUS:-1}"
CLIPPY="${CLIPPY:-1}"

echo "==> $HOST gate exit: $STATUS, clippy exit: $CLIPPY"
if [ "$STATUS" -ne 0 ]; then
    exit "$STATUS"
fi
exit "$CLIPPY"
