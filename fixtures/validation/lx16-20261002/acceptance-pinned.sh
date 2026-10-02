#!/bin/bash
# LX-16 acceptance on the automatic path: the-brain's receive interrupts
# pinned the way the installer pins them, and the wall finding the free
# CPUs itself (no LUNALUX_RX_CPUS). Run it on this Mac, in a real terminal:
#
#   bash fixtures/validation/lx16-20261002/acceptance-pinned.sh
#
# 1. Asks for your password on the-brain once, to pin ens6's interrupts
#    (lunalux-receive-cpus apply: CPUs 0-1,8-9, until the next restart;
#    `... unpin` undoes it).
# 2. Six 34 s walls, each holding the-brain's gate lock: SDI 1 on four
#    tiles three times, then SDI 1-3 plus the-brain's own pattern three
#    times. About 8 minutes; nothing to watch.
# 3. Prints each run's summary. Everything lands in a-*/ beside this
#    script, for a session to read.
set -euo pipefail
cd "$(dirname "$0")"
WALL='~/lunalux/gate/LX-16/target/release/lunalux-multiview'

echo "=== pinning the-brain's receive interrupts (your password, once)"
ssh -t the-brain 'sudo bash ~/lunalux/gate/LX-16/scripts/deb/lunalux-receive-cpus apply'
ssh the-brain 'bash ~/lunalux/gate/LX-16/scripts/deb/lunalux-receive-cpus show'

for n in 1 2 3; do
    echo "=== a$n: SDI 1 on four tiles"
    python3 lx16-run.py one-sdi1 "a$n-sdi1-4tile-pinned" --bin "$WALL" --no-perf | grep -v PATCH
done
for n in 4 5 6; do
    echo "=== a$n: SDI 1, 2, 3 and the-brain's own pattern"
    python3 lx16-run.py four "a$n-four-pinned" --bin "$WALL" --no-perf | grep -v PATCH
done
echo "=== done. Results: $(pwd)/a*-pinned/summary.txt"
