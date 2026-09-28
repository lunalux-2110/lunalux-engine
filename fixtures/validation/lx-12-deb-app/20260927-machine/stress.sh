#!/bin/bash
# LX-12: run the describe-vs-wgpu stress N times as fresh processes.
# Usage: stress.sh <binary> <runs> [mode]   (mode: race | codec-first | gpu-first)
# exit 139 = crashed (SIGSEGV); 124 = still there after 20 s (hung).
bin=$1; n=${2:-200}; mode=${3:-race}; crashed=0; hung=0; ok=0
codecs="$HOME/Library/Application Support/LunaLux/codecs"
for i in $(seq 1 "$n"); do
  timeout -s KILL 20 "$bin" "$codecs" "$mode" >/dev/null 2>&1; rc=$?
  case $rc in
    0) ok=$((ok+1)) ;;
    124|137) hung=$((hung+1)); echo "run $i: hung" ;;
    *) crashed=$((crashed+1)); echo "run $i: exit $rc" ;;
  esac
done
echo "$bin $mode: $crashed crashed, $hung hung, $ok clean, of $n"
