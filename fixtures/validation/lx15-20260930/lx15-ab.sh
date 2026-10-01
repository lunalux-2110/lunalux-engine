#!/bin/bash
# LX-15 A/B on the-brain: installed main vs the branch copy, 4/8/12 tiles, 20 s.
#   bash lx15-ab.sh standard|large [tiles...]
set -u
P="$1"; shift
TILES=("${@:-4 8 12}"); [ $# -eq 0 ] && TILES=(4 8 12)
cd ~/lunalux/scratch/lx15
SUF=""; [ "$P" = large ] && SUF="-large"
export RUNS=~/lunalux/scratch/lx15/runs
for t in "${TILES[@]}"; do
  for build in main branch; do
    BIN=~/.local/bin; [ $build = branch ] && BIN=~/lunalux/scratch/lx15/bin
    echo "=== $build $P $t tiles"
    bash src/scripts/lx10-many-4k.sh --tiles "$t" --duration 20 --bin "$BIN" \
      --sdp sdp/wall-a$SUF.sdp --sdp sdp/wall-b$SUF.sdp --label "$build-$P" 2>&1 | tail -n +2
  done
done
