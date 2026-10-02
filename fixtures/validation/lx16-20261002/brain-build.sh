#!/bin/bash
# LX-16: this worktree's build on the-brain, for the measurement runs.
#
#   bash fixtures/validation/lx16-20261002/brain-build.sh [cargo test args...]
#
# Syncs the worktree to its gate copy (~/lunalux/gate/LX-16, the same copy
# and excludes linux-gate.sh uses), then under the-brain's gate lock: runs
# `cargo test` with the given arguments if any, builds the release wall, and
# grants that copy cap_sys_nice (`sudo -n setcap`, as installed binaries
# have it; MV-29 item 5). Nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/../../.."
HOST=the-brain
REMOTE=lunalux/gate/LX-16
ssh -o BatchMode=yes "$HOST" "mkdir -p ~/$REMOTE && touch ~/$REMOTE/.gate-used"
rsync -a --delete --exclude '.git' --exclude 'target' --exclude 'spikes' --exclude '.gate-used' \
    ./ "$HOST:$REMOTE/"
TEST=""
if [ $# -gt 0 ]; then
    TEST="cargo test $(printf '%q ' "$@") 2>&1 | tail -40 &&"
fi
ssh "$HOST" "bash -lc 'cd ~/$REMOTE && . scripts/lib-gate-lock.sh && gate_lock_acquire &&
  echo \"LX-16 build (brain-build.sh) since \$(date +%H:%M:%S)\" > \"\$GATE_LOCK_INFO\" &&
  $TEST
  cargo build --release -p lunalux-multiview 2>&1 | tail -3 &&
  sudo -n /usr/sbin/setcap cap_sys_nice=ep target/release/lunalux-multiview &&
  /usr/sbin/getcap target/release/lunalux-multiview'"
